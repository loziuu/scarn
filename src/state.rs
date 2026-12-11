//! The work's state. Only the harness writes it; agents read the rendered
//! `state.md`. Lives outside the repo, in `~/.scarn/work/<project>/<slug>/`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::agent::Usage;
use crate::config::home;
use crate::git;
use crate::kb::Hit;
use crate::workflow::defs::Workflow;

/// Where the work is: a harness step, or an entry of the frozen workflow
/// (its index, stable because the workflow is frozen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Pos {
    #[default]
    Profile,
    Triage,
    Environment,
    Entry(usize),
    Final,
    Acceptance,
    Done,
}

/// An `on_fail` edge whose limit was reached when the user paused (or
/// `on_max: stop` paused): resume asks what to do before anything runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub from: usize,
    pub to: usize,
    /// Where "accept as is and go on" leads.
    pub accept: Pos,
}

/// What a `state.json` from before workflows had instead of a cursor.
/// Read once and migrated (`workflow::defs::migrate`), never written.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Legacy {
    pub kind: Option<String>,
    pub next: String,
    pub after_env: Option<String>,
}

/// An agent session a step can continue on its next run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub agent: String,
    pub id: String,
}

/// One start of a pipeline row's work: one agent, or several in parallel
/// (the final check). The dashboard's step history reads these.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StepRun {
    /// The row: an entry id, or profile | triage | environment | final | acceptance.
    pub step: String,
    pub round: u32,
    pub pass: u32,
    pub agents: Vec<RunAgent>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunAgent {
    /// Label and file stem: `r1p2-test`.
    pub name: String,
    /// The agent CLI's name from the config.
    pub agent: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProofLine {
    pub criterion: String,
    /// test | manual | code-read | measured
    pub kind: String,
    /// Test name and file, steps, file:line, or command → baseline → now.
    pub evidence: String,
    /// The data and why it can really occur.
    pub data: String,
    /// fails before | passes before (weak: why) | passes as required | new API | couldn't run
    pub before: String,
    /// For manual checks: ✅/❌ and the screenshot, once firedrill ran.
    pub checked: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct State {
    pub slug: String,
    pub request: String,
    pub project: PathBuf,
    pub created: String,
    pub start: String,
    /// The resolved workflow, frozen when triage is approved (or on an
    /// escalation switch).
    pub workflow: Option<Workflow>,
    pub design_doc: Option<String>,
    pub profile: Option<PathBuf>,
    pub profile_declined: bool,
    pub round: u32,
    pub build_pass: u32,
    /// Snapshot the last review covered.
    pub reviewed: Option<String>,
    pub last_review_report: Option<PathBuf>,
    pub at: Pos,
    /// Where to go once the environment is up.
    pub after_env: Option<Pos>,
    /// `from→to` entry ids → times that `on_fail` edge was taken this round.
    pub loops: BTreeMap<String, u32>,
    /// `from→to` → extra iterations the user allowed this round.
    pub loop_allowance: BTreeMap<String, u32>,
    /// Entry id → the session its next run continues. Implement keeps one
    /// across build passes, so it doesn't read the code again; forgotten
    /// whenever the loop counters start over (new round, approach, workflow).
    pub sessions: BTreeMap<String, Session>,
    pub held: Option<Held>,
    pub excluded: Vec<String>,
    pub criteria: Vec<String>,
    pub proof: Vec<ProofLine>,
    pub decisions: Vec<String>,
    pub diagnosis: Option<String>,
    /// What the next step must address: test failures, review fixes,
    /// what acceptance sent back.
    pub pending: Vec<String>,
    pub drops: Vec<String>,
    pub caught: Vec<String>,
    pub final_summary: Vec<String>,
    pub kb_queries: Vec<String>,
    pub context: Vec<Hit>,
    pub env_started: Vec<String>,
    /// The conversation this work was started from, if it came from chat.
    pub chat_context: String,
    pub log: Vec<String>,
    /// Every agent start, in order, recorded right before it runs. Works
    /// from before this field load with none.
    pub runs: Vec<StepRun>,
    #[serde(skip)]
    pub legacy: Option<Legacy>,
}

/// The folder under the project's dir that holds the chats, not work.
pub const CHATS: &str = "chats";

pub fn work_root() -> PathBuf {
    home().join(".scarn/work")
}

/// `~/.scarn/work/<git root with / replaced by ->`. Windows roots also
/// lose `\` and the drive's `:`, which can't appear in a folder name.
pub fn project_dir(root: &Path) -> PathBuf {
    work_root().join(root.to_string_lossy().replace(['/', '\\', ':'], "-"))
}

pub fn slug_dir(root: &Path, slug: &str) -> PathBuf {
    project_dir(root).join(slug)
}

/// The folder of existing work named by the user: a plain folder name
/// (nothing like `../other`) that holds a state.
fn work_dir(root: &Path, slug: &str) -> Result<PathBuf> {
    let dir = slug_dir(root, slug);
    let plain = !slug.is_empty() && !slug.contains(['/', '\\']) && slug != "." && slug != "..";
    if !plain || !dir.join("state.json").is_file() {
        bail!("no work named `{slug}` here");
    }
    Ok(dir)
}

pub fn slugify(request: &str) -> String {
    let words: Vec<String> = request
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
        .map(|w| w.to_lowercase())
        .collect();
    let s = words.join("-");
    if s.is_empty() { "work".into() } else { s.chars().take(48).collect() }
}

const EXCLUDED_SHOWN: usize = 50;

impl State {
    pub fn dir(&self) -> PathBuf {
        slug_dir(&self.project, &self.slug)
    }

    /// The pipeline row a position shows as: the entry's id, or the harness
    /// step's name (reserved, so never an entry id). Runs are recorded under
    /// it, not the position, because an escalation can switch the workflow
    /// and its indexes.
    pub fn row_key(&self, at: Pos) -> String {
        match at {
            Pos::Profile => "profile".into(),
            Pos::Triage => "triage".into(),
            Pos::Environment => "environment".into(),
            Pos::Entry(i) => self.workflow.as_ref().and_then(|w| w.entries.get(i)).map(|e| e.id.clone()).unwrap_or_default(),
            Pos::Final => "final".into(),
            Pos::Acceptance | Pos::Done => "acceptance".into(),
        }
    }

    pub fn load(dir: &Path) -> Result<State> {
        let p = dir.join("state.json");
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        State::parse(&text).with_context(|| format!("parsing {}", p.display()))
    }

    /// Work saved before workflows has `kind`/`next`/`after_env`: they're
    /// kept aside in `legacy` for the migration.
    pub fn parse(text: &str) -> Result<State> {
        let mut v: serde_json::Value = serde_json::from_str(text)?;
        let mut legacy = None;
        if let Some(o) = v.as_object_mut()
            && o.contains_key("next")
            && !o.contains_key("at")
        {
            let s = |v: Option<serde_json::Value>| v.and_then(|x| x.as_str().map(str::to_string));
            legacy = Some(Legacy {
                kind: s(o.remove("kind")),
                next: s(o.remove("next")).unwrap_or_else(|| "Profile".into()),
                after_env: s(o.remove("after_env")),
            });
            o.remove("pass_limit_from");
        }
        let mut st: State = serde_json::from_value(v)?;
        st.legacy = legacy;
        Ok(st)
    }

    pub fn is_done(&self) -> bool {
        match &self.legacy {
            Some(l) => l.next == "Done",
            None => self.at == Pos::Done,
        }
    }

    /// The workflow's name, or what's shown before triage picked one.
    pub fn workflow_name(&self) -> &str {
        self.workflow.as_ref().map(|w| w.name.as_str()).unwrap_or("-")
    }

    /// A position as the user knows it: the entry id or the harness step.
    pub fn label(&self, p: Pos) -> String {
        match p {
            Pos::Entry(i) => self.workflow.as_ref().and_then(|w| w.entries.get(i)).map(|e| e.id.clone()).unwrap_or_else(|| format!("entry {i}")),
            Pos::Profile => "profile".into(),
            Pos::Triage => "triage".into(),
            Pos::Environment => "environment".into(),
            Pos::Final => "final check".into(),
            Pos::Acceptance => "acceptance".into(),
            Pos::Done => "done".into(),
        }
    }

    /// Where the work is now.
    pub fn position(&self) -> String {
        match &self.legacy {
            Some(l) => l.next.clone(),
            None => self.label(self.at),
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("state.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, dir.join("state.json"))?;
        std::fs::write(dir.join("state.md"), self.render())?;
        Ok(())
    }

    /// The excluded paths for a prompt or `state.md`: at most
    /// `EXCLUDED_SHOWN` of them, then a count, so a huge list can't flood
    /// every step's prompt. `state.json` keeps the full list.
    pub fn excluded_list(&self, code: bool) -> String {
        if self.excluded.is_empty() {
            return "none".into();
        }
        let shown: Vec<String> =
            self.excluded.iter().take(EXCLUDED_SHOWN).map(|p| if code { format!("`{p}`") } else { p.clone() }).collect();
        let mut s = shown.join(", ");
        if self.excluded.len() > EXCLUDED_SHOWN {
            let _ = write!(s, ", …and {} more (all in `{}`)", self.excluded.len() - EXCLUDED_SHOWN, self.dir().join("state.json").display());
        }
        s
    }

    pub fn md_path(&self) -> PathBuf {
        self.dir().join("state.md")
    }

    /// What the work's agents spent, from the Claude streams and Copilot
    /// usage files under `reports/` (so work from before this was counted is
    /// counted too). Agents that don't report usage add nothing.
    pub fn spent(&self) -> Usage {
        let mut total = Usage::default();
        for e in std::fs::read_dir(self.dir().join("reports")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let read = || std::fs::read_to_string(e.path()).ok();
            let u = if name.ends_with(".stream.jsonl") {
                read().as_deref().and_then(crate::agent::spent)
            } else if name.ends_with(".usage.json") {
                read().as_deref().and_then(crate::agent::copilot_spent)
            } else {
                None
            };
            if let Some(u) = u {
                total.add(&u);
            }
        }
        total
    }

    /// Renames the work: its folder moves to the new slug, so
    /// `/resume <new>` continues it. Returns the new slug (the name,
    /// slugified). The caller makes sure the work isn't running.
    pub fn rename(root: &Path, slug: &str, name: &str) -> Result<String> {
        let new = slugify(name);
        if new == slug {
            return Ok(new);
        }
        if new == CHATS {
            bail!("`{CHATS}` is where the chats are kept; pick another name");
        }
        let (from, to) = (work_dir(root, slug)?, slug_dir(root, &new));
        let mut st = State::load(&from)?;
        if to.exists() {
            bail!("there's already work named `{new}`");
        }
        // A worktree left by a final check that was cut short would move
        // with the folder and lose its link to the repo.
        git::worktree_remove(root, &from.join("before"));
        std::fs::rename(&from, &to)?;
        let moved = |p: &mut Option<PathBuf>| {
            if let Some(rest) = p.as_ref().and_then(|p| p.strip_prefix(&from).ok()) {
                *p = Some(to.join(rest));
            }
        };
        moved(&mut st.last_review_report);
        moved(&mut st.profile);
        st.log.push(format!("{} renamed from {slug}", chrono::Local::now().format("%Y-%m-%d %H:%M")));
        st.slug = new.clone();
        st.save()?;
        Ok(new)
    }

    /// Deletes the work's state and reports; code changes stay.
    pub fn delete(root: &Path, slug: &str) -> Result<()> {
        let dir = work_dir(root, slug)?;
        git::worktree_remove(root, &dir.join("before"));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    pub fn list(root: &Path) -> Vec<State> {
        let mut v: Vec<State> = std::fs::read_dir(project_dir(root))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| State::load(&e.path()).ok())
            .collect();
        v.sort_by(|a, b| a.created.cmp(&b.created));
        v
    }

    /// What agents read.
    pub fn render(&self) -> String {
        let mut o = String::new();
        let none = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        let _ = writeln!(o, "# {}\n", self.request);
        let _ = writeln!(o, "- Project: {}", self.project.display());
        let _ = writeln!(o, "- Start: {}", self.start);
        let _ = writeln!(o, "- Workflow: {}", self.workflow_name());
        let _ = writeln!(o, "- Route: {}", self.workflow.as_ref().map(|w| w.route()).unwrap_or_else(|| "-".into()));
        let _ = writeln!(o, "- Design doc: {}", none(&self.design_doc));
        let _ = writeln!(o, "- Profile: {}", self.profile.as_ref().map(|p| p.display().to_string()).unwrap_or("-".into()));
        let _ = writeln!(o, "- Round: {}, build pass: {}", self.round, self.build_pass);
        let _ = writeln!(o, "- Reviewed up to: {}", none(&self.reviewed));
        let _ = writeln!(o, "- Next: {}", self.position());
        let _ = writeln!(o, "- Excluded (not this work's): {}", self.excluded_list(false));

        let _ = writeln!(o, "\n## Acceptance criteria\n");
        if self.criteria.is_empty() {
            let _ = writeln!(o, "Not set yet.");
        }
        for (i, c) in self.criteria.iter().enumerate() {
            let _ = writeln!(o, "{}. {}", i + 1, c);
        }
        if self.design_doc.is_some() {
            let _ = writeln!(o, "\n(The design doc is the source of truth for the criteria.)");
        }

        if let Some(d) = &self.diagnosis {
            let _ = writeln!(o, "\n## Diagnosis\n\n{d}");
        }

        let _ = writeln!(o, "\n## Proof\n");
        if self.proof.is_empty() {
            let _ = writeln!(o, "None yet.");
        }
        for p in &self.proof {
            let _ = writeln!(o, "- {} → [{}] {} → data: {} → before: {}{}", p.criterion, p.kind, p.evidence, p.data, p.before,
                if p.checked.is_empty() { String::new() } else { format!(" → checked: {}", p.checked) });
        }

        if !self.pending.is_empty() {
            let _ = writeln!(o, "\n## To address next\n");
            for p in &self.pending {
                let _ = writeln!(o, "- {p}");
            }
        }

        if !self.chat_context.is_empty() {
            let _ = writeln!(
                o,
                "\n## From the chat that started this\n\nThe user discussed this request with an agent before starting the work; \
                 decisions made there count as theirs.\n\n{}",
                self.chat_context
            );
        }

        let _ = writeln!(o, "\n## Decisions\n");
        if self.decisions.is_empty() {
            let _ = writeln!(o, "None yet.");
        }
        for d in &self.decisions {
            let _ = writeln!(o, "- {d}");
        }

        let _ = writeln!(o, "\n## Knowledge base sources\n");
        if self.context.is_empty() {
            let _ = writeln!(o, "None retrieved.");
        }
        for h in &self.context {
            let _ = writeln!(o, "- {} → {} (query: \"{}\")", h.label, h.url, h.query);
        }

        if !self.drops.is_empty() {
            let _ = writeln!(o, "\n## Review findings dropped\n");
            for d in &self.drops {
                let _ = writeln!(o, "- {d}");
            }
        }

        let _ = writeln!(o, "\n## Log\n");
        for l in &self.log {
            let _ = writeln!(o, "- {l}");
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_dir_is_one_plain_folder() {
        let name = |root: &str| project_dir(Path::new(root)).strip_prefix(work_root()).unwrap().to_string_lossy().into_owned();
        assert_eq!(name("/Users/me/repo"), "-Users-me-repo");
        assert_eq!(name("C:/Users/me/repo"), "C--Users-me-repo");
        assert_eq!(name("C:\\Users\\me\\repo"), "C--Users-me-repo");
    }

    /// Saved work under a fake HOME's project dir, with one Claude run.
    fn saved(root: &Path, slug: &str) -> State {
        let st = State { slug: slug.into(), project: root.to_path_buf(), request: "fix it".into(), ..Default::default() };
        st.save().unwrap();
        let reports = st.dir().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        let result = r#"{"type":"result","is_error":false,"total_cost_usd":0.5,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":1000,"output_tokens":90}}"#;
        std::fs::write(reports.join("r1p1-test.stream.jsonl"), format!("{{\"type\":\"system\",\"subtype\":\"init\"}}\n{result}\n")).unwrap();
        std::fs::write(reports.join("r1p1-test.md"), "done").unwrap();
        std::fs::write(reports.join("r1p1-text.md"), r#"{"type":"result","total_cost_usd":9}"#).unwrap();
        st
    }

    #[test]
    fn spent_adds_up_the_saved_claude_streams() {
        let root = tempfile::tempdir().unwrap();
        let st = saved(root.path(), "fix-it");
        let u = st.spent();
        assert_eq!((u.cost, u.tokens()), (0.5, 1100), "only .stream.jsonl counts");
        std::fs::write(st.dir().join("reports/r1p2-review.stream.jsonl"), r#"{"type":"result","total_cost_usd":0.25,"usage":{"output_tokens":5}}"#).unwrap();
        let u = st.spent();
        assert_eq!((u.cost, u.tokens()), (0.75, 1105));
        assert_eq!(State { slug: "none".into(), project: root.path().into(), ..Default::default() }.spent(), Usage::default());
    }

    #[test]
    fn spent_also_adds_up_copilot_usage_files() {
        let root = tempfile::tempdir().unwrap();
        let st = saved(root.path(), "fix-it");
        let reports = st.dir().join("reports");
        std::fs::write(reports.join("r1p2-review.usage.json"), r#"{"totalNanoAiu":2000000000,"tokenDetails":{"output":{"tokenCount":7}}}"#).unwrap();
        std::fs::write(reports.join("r1p3-review.usage.json"), "garbage").unwrap();
        let u = st.spent();
        assert_eq!((u.cost, u.credits, u.tokens()), (0.5, 2.0, 1107));
    }

    #[test]
    fn spent_adds_pi_streams_as_dollars_and_keeps_copilot_credits_apart() {
        let root = tempfile::tempdir().unwrap();
        let st = saved(root.path(), "pi-and-copilot");
        let reports = st.dir().join("reports");
        let reply = |cost: f64, output: u64| {
            format!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"stopReason":"stop","usage":{{"input":100,"output":{output},"cacheRead":0,"cacheWrite":0,"cost":{{"total":{cost}}}}}}}}}"#)
        };
        // What `run_full` saves for pi: a session header, then its messages
        // (with turn_end/agent_end repeating the last one).
        let head = r#"{"type":"session","version":3,"id":"pi-1","timestamp":"2026-12-11T12:00:00Z","cwd":"/r"}"#;
        let repeat = r#"{"type":"turn_end","message":{"role":"assistant","usage":{"input":100,"cost":{"total":0.15}}}}
{"type":"agent_end","messages":[{"role":"assistant","usage":{"input":100,"cost":{"total":0.15}}}]}
{"type":"agent_settled","aborted":false}"#;
        std::fs::write(reports.join("r1p2-implement.stream.jsonl"), [head, &reply(0.1, 10), &reply(0.15, 20), repeat].join("\n")).unwrap();
        std::fs::write(reports.join("r1p2-review.usage.json"), r#"{"totalNanoAiu":2000000000,"tokenDetails":{"output":{"tokenCount":7}}}"#).unwrap();
        let u = st.spent();
        assert!((u.cost - 0.75).abs() < 1e-9 && u.credits == 2.0, "{u:?}");
        assert_eq!(u.tokens(), 1100 + 230 + 7);
        // pi resumed the same session: its stream holds only the new messages.
        std::fs::write(reports.join("r1p3-implement.stream.jsonl"), [head, &reply(0.05, 5)].join("\n")).unwrap();
        let u = st.spent();
        assert!((u.cost - 0.8).abs() < 1e-9, "{u:?}");
        assert_eq!(u.tokens(), 1100 + 230 + 7 + 105);
        assert_eq!(crate::ui::money(&u), "$0.80 + 2.0 AIC");
        let rows = crate::report::work_rows(&[(st.clone(), u)]);
        assert!(rows[0].contains("$0.80 + 2.0 AIC"), "scarn list: {rows:?}");
    }

    #[test]
    fn rename_moves_the_work_and_its_paths() {
        let root = tempfile::tempdir().unwrap();
        let mut st = saved(root.path(), "fix-it");
        st.last_review_report = Some(st.dir().join("reports/r1p1-test.md"));
        st.profile = Some(PathBuf::from("/elsewhere/profile.md"));
        st.save().unwrap();
        saved(root.path(), "taken");

        assert_eq!(State::rename(root.path(), "fix-it", "Login: Bug!").unwrap(), "login-bug");
        assert!(!slug_dir(root.path(), "fix-it").exists());
        let moved = State::load(&slug_dir(root.path(), "login-bug")).unwrap();
        assert_eq!(moved.slug, "login-bug");
        assert_eq!(moved.last_review_report, Some(slug_dir(root.path(), "login-bug").join("reports/r1p1-test.md")));
        assert_eq!(moved.profile, Some(PathBuf::from("/elsewhere/profile.md")), "paths outside the work stay");
        assert!(moved.log.last().unwrap().ends_with("renamed from fix-it"));
        assert_eq!(moved.spent().cost, 0.5, "reports moved along");

        assert!(State::rename(root.path(), "login-bug", "taken").unwrap_err().to_string().contains("already work named `taken`"));
        assert!(State::rename(root.path(), "login-bug", "Chats").unwrap_err().to_string().contains("chats"));
        assert!(State::rename(root.path(), "nope", "x").unwrap_err().to_string().contains("no work named `nope`"));
        assert_eq!(State::rename(root.path(), "login-bug", "login bug").unwrap(), "login-bug", "same name: nothing to do");
        assert_eq!(State::list(root.path()).iter().map(|s| s.slug.as_str()).collect::<Vec<_>>().len(), 2);
    }

    #[test]
    fn delete_removes_only_that_work() {
        let root = tempfile::tempdir().unwrap();
        saved(root.path(), "a");
        saved(root.path(), "b");
        State::delete(root.path(), "a").unwrap();
        assert_eq!(State::list(root.path()).into_iter().map(|s| s.slug).collect::<Vec<_>>(), ["b"]);
        assert!(State::delete(root.path(), "a").is_err());
        let other = tempfile::tempdir().unwrap();
        saved(other.path(), "c");
        let escape = format!("../{}/c", project_dir(other.path()).file_name().unwrap().to_string_lossy());
        assert!(State::delete(root.path(), &escape).unwrap_err().to_string().contains("no work named"));
        assert!(slug_dir(other.path(), "c").exists(), "another project's work is out of reach");
    }

    #[test]
    fn excluded_list_caps_what_it_shows() {
        let mut st = State { slug: "w".into(), ..Default::default() };
        assert_eq!(st.excluded_list(true), "none");
        st.excluded = vec!["a.rs".into(), "b.rs".into()];
        assert_eq!(st.excluded_list(true), "`a.rs`, `b.rs`");
        assert_eq!(st.excluded_list(false), "a.rs, b.rs");
        st.excluded = (0..EXCLUDED_SHOWN + 7).map(|i| format!("f{i}")).collect();
        let s = st.excluded_list(false);
        assert_eq!(s.matches(", f").count(), EXCLUDED_SHOWN - 1);
        assert!(s.contains("…and 7 more"), "{s}");
        assert!(!s.contains(&format!("f{EXCLUDED_SHOWN}")), "{s}");
    }
}
