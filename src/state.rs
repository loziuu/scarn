//! The work's state. Only the harness writes it; agents read the rendered
//! `state.md`. Lives outside the repo, in `~/.scarn/work/<project>/<slug>/`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::home;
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
    #[serde(skip)]
    pub legacy: Option<Legacy>,
}

pub fn work_root() -> PathBuf {
    home().join(".scarn/work")
}

/// `~/.scarn/work/<git root with / replaced by ->`
pub fn project_dir(root: &Path) -> PathBuf {
    work_root().join(root.to_string_lossy().replace('/', "-"))
}

pub fn slug_dir(root: &Path, slug: &str) -> PathBuf {
    project_dir(root).join(slug)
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

impl State {
    pub fn dir(&self) -> PathBuf {
        slug_dir(&self.project, &self.slug)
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

    pub fn md_path(&self) -> PathBuf {
        self.dir().join("state.md")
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
        let _ = writeln!(
            o,
            "- Excluded (not this work's): {}",
            if self.excluded.is_empty() { "none".into() } else { self.excluded.join(", ") }
        );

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
