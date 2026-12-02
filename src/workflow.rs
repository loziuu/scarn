//! The state machine: routes, the build loop, limits and the human gates.
//! Everything deterministic lives here; agents only do the judgement work.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::agent::{self, Invocation};
use crate::config::{AgentConfig, Config, StepKind};
use crate::git;
use crate::kb::{self, Knowledge, Raggamuffin};
use crate::prompt;
use crate::results::*;
use crate::state::{Kind, Next, ProofLine, State, project_dir};
use crate::ui::{self, Paused};

fn pause<T>() -> Result<T> {
    Err(Paused.into())
}

/// How a run ended, if it didn't fail.
pub enum Outcome {
    Done,
    Paused,
}

/// Appends a line to a gate's body.
macro_rules! line {
    ($buf:expr) => { $buf.push('\n') };
    ($buf:expr, $($t:tt)*) => {{ let _ = writeln!($buf, $($t)*); }};
}

pub struct Engine {
    pub cfg: Config,
    pub st: State,
    kb: Option<Box<dyn Knowledge + Send + Sync>>,
}

/// One step run, before it runs.
struct Req {
    step: StepKind,
    tpl: &'static str,
    mode: String,
    schema: &'static str,
    vars: Vec<(&'static str, String)>,
    readonly: bool,
    /// What this run must address, shown at the top of the prompt.
    feedback: Vec<String>,
}

impl Req {
    fn new(step: StepKind, tpl: &'static str, schema: &'static str) -> Req {
        Req { step, tpl, mode: String::new(), schema, vars: vec![], readonly: false, feedback: vec![] }
    }
    fn mode(mut self, m: &str) -> Req {
        self.mode = m.into();
        self
    }
    fn var(mut self, k: &'static str, v: impl Into<String>) -> Req {
        self.vars.push((k, v.into()));
        self
    }
    fn readonly(mut self) -> Req {
        self.readonly = true;
        self
    }
    fn feedback(mut self, f: Vec<String>) -> Req {
        self.feedback = f;
        self
    }
}

struct Prepared {
    name: String,
    agent_name: String,
    agent: AgentConfig,
    prompt: String,
    prompt_file: PathBuf,
    report: PathBuf,
    readonly: bool,
}

impl Engine {
    pub fn new(cfg: Config, st: State) -> Engine {
        let kb: Option<Box<dyn Knowledge + Send + Sync>> = if cfg.kb.enabled { Some(Box::new(Raggamuffin::new(&cfg.kb))) } else { None };
        Engine { cfg, st, kb }
    }

    fn root(&self) -> &Path {
        &self.st.project
    }

    fn save(&self) -> Result<()> {
        ui::state(&self.st);
        self.st.save()
    }

    fn log(&mut self, msg: impl AsRef<str>) {
        let line = format!(
            "{} r{}p{}: {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M"),
            self.st.round,
            self.st.build_pass,
            msg.as_ref()
        );
        ui::info(msg.as_ref());
        self.st.log.push(line);
    }

    pub fn run(&mut self) -> Result<Outcome> {
        ui::state(&self.st);
        loop {
            if self.st.next == Next::Done {
                return Ok(Outcome::Done);
            }
            let step = match self.st.next {
                Next::Profile => self.profile(),
                Next::Triage => self.triage(),
                Next::Environment => self.environment(),
                Next::Design => self.design(),
                Next::Diagnose => self.diagnose(),
                Next::Pin => self.run_tests("pin"),
                Next::Implement => self.implement(),
                Next::TestArea => self.run_tests("area"),
                Next::ReviewPass => self.review_pass(),
                Next::Final => self.final_check(),
                Next::FireDrill => self.fire_drill(),
                Next::Acceptance => self.acceptance(),
                Next::Done => unreachable!(),
            };
            match step {
                Ok(next) => {
                    self.st.next = next;
                    self.save()?;
                }
                Err(e) if e.is::<Paused>() => {
                    self.save()?;
                    return Ok(Outcome::Paused);
                }
                Err(e) => {
                    self.save()?;
                    return Err(e);
                }
            }
        }
    }

    // ---------------------------------------------------------------- agents

    fn common_vars(&self, step: StepKind, agent: &AgentConfig) -> HashMap<String, String> {
        let st = &self.st;
        let mut v = HashMap::new();
        let mut put = |k: &str, val: String| {
            v.insert(k.to_string(), val);
        };
        put("git_root", st.project.display().to_string());
        put("state_md", st.md_path().display().to_string());
        put("slug_dir", st.dir().display().to_string());
        put(
            "profile",
            st.profile.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(not written yet)".into()),
        );
        put("start", st.start.clone());
        put(
            "excluded",
            if st.excluded.is_empty() { "none".into() } else { st.excluded.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ") },
        );
        put("request", st.request.clone());
        put("kind", st.kind.map(|k| k.label()).unwrap_or("not decided").into());
        put("round", st.round.to_string());
        put("pass", st.build_pass.to_string());
        put("env_notes", project_dir(&st.project).join("env.md").display().to_string());
        put("exclude_pathspec", st.excluded.iter().map(|p| format!("':(exclude){p}'")).collect::<Vec<_>>().join(" "));
        let kb_block = if self.cfg.kb.steps.contains(&step) { kb::prompt_block(&st.context, self.cfg.kb.max_chars) } else { String::new() };
        put("kb", kb_block);
        let mut notes = String::new();
        if agent.has("kb-mcp") && self.cfg.kb.steps.contains(&step) {
            notes.push_str("- You also have the team's knowledge-base tools (`search_knowledge`, `find_symbol`, `symbol_relations`): search further where the context below doesn't cover something.\n");
        }
        put("agent_notes", notes);
        v
    }

    fn report_name(&self, tpl: &str, mode: &str) -> String {
        let mut base = format!("r{}p{}-{}", self.st.round, self.st.build_pass, tpl);
        if !mode.is_empty() {
            base.push('-');
            base.push_str(mode);
        }
        let reports = self.st.dir().join("reports");
        let mut name = base.clone();
        let mut n = 2;
        while reports.join(format!("{name}.md")).exists() {
            name = format!("{base}-a{n}");
            n += 1;
        }
        name
    }

    fn prepare(&self, req: &Req) -> Result<Prepared> {
        let (agent_name, agent) = self.cfg.agent_for(req.step)?;
        let mut vars = self.common_vars(req.step, agent);
        vars.insert("mode".into(), req.mode.clone());
        for (k, v) in &req.vars {
            vars.insert(k.to_string(), v.clone());
        }
        vars.insert(
            "feedback".into(),
            if req.feedback.is_empty() {
                String::new()
            } else {
                format!("\n## What to address in this run\n\n{}\n", req.feedback.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n"))
            },
        );
        vars.insert("schema".into(), req.schema.to_string());
        let body = prompt::render(&prompt::template(&format!("{}.md", req.tpl))?, &vars);
        vars.insert("body".into(), body);
        let text = prompt::render(&prompt::template("common.md")?, &vars);

        let name = self.report_name(req.tpl, &req.mode);
        let dir = self.st.dir();
        std::fs::create_dir_all(dir.join("reports"))?;
        std::fs::create_dir_all(dir.join("prompts"))?;
        Ok(Prepared {
            agent_name: agent_name.to_string(),
            agent: agent.clone(),
            prompt: text,
            prompt_file: dir.join("prompts").join(format!("{name}.md")),
            report: dir.join("reports").join(format!("{name}.md")),
            readonly: req.readonly,
            name,
        })
    }

    fn execute(&self, p: &Prepared) -> Result<String> {
        agent::run(&Invocation {
            agent_name: &p.agent_name,
            agent: &p.agent,
            prompt: &p.prompt,
            prompt_file: &p.prompt_file,
            out_file: &p.report,
            cwd: self.root(),
            readonly: p.readonly,
            label: &p.name,
            extra_args: &[],
        })
    }

    fn parse_out<T: DeserializeOwned + Serialize>(p: &Prepared, out: &str) -> Result<T> {
        let t: T = parse(out)?;
        std::fs::write(p.report.with_extension("json"), serde_json::to_string_pretty(&t)?)?;
        Ok(t)
    }

    /// Runs a step until it returns a result with no open questions,
    /// asking the user whatever the agent couldn't decide.
    fn invoke<T: DeserializeOwned + Serialize + HasCommon>(&mut self, mut req: Req) -> Result<(T, PathBuf)> {
        let mut ask_rounds = 0;
        loop {
            let p = self.prepare(&req)?;
            ui::step(&format!(
                "{}{} → {}",
                req.step,
                if req.mode.is_empty() { String::new() } else { format!(" ({})", req.mode) },
                p.agent_name
            ));
            let out = match self.execute(&p) {
                Ok(o) => o,
                Err(e) => {
                    ui::warn(&format!("{} failed", p.name));
                    let body = format!("{e:#}\n\nPrompt: {}\nOutput: {}", p.prompt_file.display(), p.report.display());
                    match ui::choose_in("The agent failed", &body, &["Run it again", "Pause"])? {
                        0 => continue,
                        _ => return pause(),
                    }
                }
            };
            let t: T = match Self::parse_out(&p, &out) {
                Ok(t) => t,
                Err(e) => {
                    ui::warn(&format!("{}: {e:#}", p.name));
                    let body = format!("{e:#}\n\nThe agent's report is in {}", p.report.display());
                    match ui::choose_in("Couldn't read the step's result", &body, &["Run it again", "Pause"])? {
                        0 => continue,
                        _ => return pause(),
                    }
                }
            };
            let asks = t.common().asks.clone();
            if !asks.is_empty() && ask_rounds < self.cfg.limits.ask_rounds {
                ask_rounds += 1;
                let answers = self.ask_user(req.step, &asks)?;
                req.feedback.extend(answers);
                self.save()?;
                continue;
            }
            if !t.common().summary.is_empty() {
                ui::info(t.common().summary.trim());
            }
            return Ok((t, p.report));
        }
    }

    fn ask_user(&mut self, step: StepKind, asks: &[Ask]) -> Result<Vec<String>> {
        let mut answers = vec![];
        for a in asks {
            let answer = ui::question(step.name(), a)?;
            let line = format!("{} → {}", a.question, answer);
            self.st.decisions.push(line.clone());
            answers.push(format!("The user decided: {line}"));
        }
        Ok(answers)
    }

    fn escalate(&mut self, why: &str) -> Result<Option<Next>> {
        ui::warn(&format!("This needs more than its route: {why}"));
        match ui::choose_in(
            "Bigger than its route",
            why,
            &["Switch to the feature route (design, then approval)", "Carry on as is", "Pause"],
        )? {
            0 => {
                self.st.kind = Some(Kind::Feature);
                self.st.decisions.push(format!("Escalated to design: {why}"));
                self.log("escalated to design");
                Ok(Some(Next::Design))
            }
            1 => {
                self.st.decisions.push(format!("Carry on despite: {why}"));
                Ok(None)
            }
            _ => pause(),
        }
    }

    fn kb_fetch(&mut self, step: StepKind) {
        if !self.cfg.kb.steps.contains(&step) {
            return;
        }
        let Some(kb) = &self.kb else { return };
        let mut queries = vec![self.st.request.clone()];
        queries.extend(self.st.kb_queries.iter().cloned());
        let mut added = 0;
        let before = self.st.context.len();
        let mut failed = None;
        for q in &queries {
            match kb.search(q, self.cfg.kb.top_k) {
                Ok(hits) => {
                    for h in hits {
                        if h.score >= self.cfg.kb.min_score && !self.st.context.iter().any(|c| c.key() == h.key()) {
                            self.st.context.push(h);
                            added += 1;
                        }
                    }
                }
                Err(e) => {
                    failed = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        match failed {
            Some(e) => self.log(format!("knowledge base unavailable, going on without it: {e}")),
            None if added > 0 => {
                let list = self.st.context[before..].iter().map(|h| format!("{:.2}  {}\n      {}", h.score, h.label, h.url)).collect::<Vec<_>>().join("\n");
                ui::panel(&format!("knowledge base: {added} new sources for {step}"), &list);
                self.st.log.push(format!("{} r{}p{}: knowledge base: {added} new sources for {step}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M"), self.st.round, self.st.build_pass));
            }
            None => {}
        }
    }

    // ----------------------------------------------------------------- steps

    fn profile(&mut self) -> Result<Next> {
        let path = self.cfg.profile_path(self.root());
        if path.exists() {
            self.st.profile = Some(path.clone());
            self.log(format!("using profile {}", path.display()));
            return Ok(Next::Triage);
        }
        let write_it = !self.st.profile_declined
            && ui::confirm(&format!(
                "No project profile at {}. Generate it? (a checked-in summary of stack, tests and conventions that every step works from)",
                path.display()
            ))?;
        let target = if write_it {
            path
        } else {
            self.st.profile_declined = true;
            self.st.dir().join("profile.md")
        };
        let mode_instructions = if write_it {
            "Analyze the project and write the profile."
        } else {
            "The user doesn't want a profile checked in: analyze the project the same way and write it to that path, outside the repo."
        };
        let req = Req::new(StepKind::Profile, "profile", SCHEMA_PROFILE)
            .mode("write")
            .var("profile_target", target.display().to_string())
            .var("profile", target.display().to_string())
            .var("mode_instructions", mode_instructions);
        self.invoke::<ProfileResult>(req)?;
        if !target.exists() {
            bail!("the profile step finished but {} doesn't exist", target.display());
        }
        if let Some(rel) = git::relative(self.root(), &target)
            && !self.st.excluded.contains(&rel)
        {
            // The user reviews the profile, not code review.
            self.st.excluded.push(rel);
        }
        self.st.profile = Some(target.clone());
        self.log(format!("profile written to {}", target.display()));
        Ok(Next::Triage)
    }

    fn triage(&mut self) -> Result<Next> {
        self.kb_fetch(StepKind::Triage);
        let mut feedback = vec![];
        loop {
            let req = Req::new(StepKind::Triage, "triage", SCHEMA_TRIAGE).readonly().feedback(feedback.clone());
            let (t, _) = self.invoke::<TriageResult>(req)?;
            let mut kind = Kind::parse(&t.kind);
            let mut b = String::new();
            line!(b, "Kind: {}  ({})", kind.map(|k| k.label()).unwrap_or("unknown"), t.kind);
            if let Some(k) = kind {
                line!(b, "Route: {}", k.route());
            }
            if !t.touches.is_empty() {
                line!(b, "Touches: {}", t.touches.join(", "));
            }
            line!(b);
            line!(b, "{}", t.evidence.trim());
            line!(b);
            line!(b, "Acceptance criteria:");
            for (i, c) in t.criteria.iter().enumerate() {
                line!(b, "  {}. {c}", i + 1);
            }
            match ui::choose_in("Triage: approve?", &b, &["Approve", "Change the kind", "Give feedback and triage again", "Pause"])? {
                0 if kind.is_some() => {}
                0 => {
                    ui::warn("The kind isn't one of feature/bug/refactor/small: pick one.");
                    kind = Some(Kind::ALL[ui::choose("Kind:", &["feature", "bug", "refactor", "small change"])?]);
                }
                1 => {
                    kind = Some(Kind::ALL[ui::choose("Kind:", &["feature", "bug", "refactor", "small change"])?]);
                    self.st.decisions.push(format!("Kind set by the user: {}", kind.unwrap().label()));
                }
                2 => {
                    let f = ui::multiline("What should change?")?;
                    self.st.decisions.push(format!("Triage feedback: {f}"));
                    feedback.push(format!("The user's feedback on your previous proposal: {f}"));
                    continue;
                }
                _ => return pause(),
            }
            let kind = kind.unwrap();
            self.st.kind = Some(kind);
            self.st.criteria = t.criteria.clone();
            self.st.kb_queries = t.kb_queries.clone();
            self.st.after_env = Some(kind.first());
            self.log(format!("triage: {} ({} criteria)", kind.label(), t.criteria.len()));
            // Fetch with triage's sharper queries, for the steps after it.
            self.kb_fetch(StepKind::Triage);
            return Ok(Next::Environment);
        }
    }

    fn environment(&mut self) -> Result<Next> {
        let env_json = project_dir(self.root()).join("env.json");
        let who = match std::fs::read_to_string(&env_json).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) {
            Some(v) if v["who"].is_string() => v["who"].as_str().unwrap().to_string(),
            _ => {
                let c = ui::choose(
                    "Who gets the test environment running for this project?",
                    &["Me: the agent checks and tells me what's missing", "The agent: it starts what exists, asks before creating anything"],
                )?;
                let who = if c == 0 { "the user" } else { "you (the agent)" };
                std::fs::create_dir_all(project_dir(self.root()))?;
                std::fs::write(&env_json, serde_json::json!({ "who": who }).to_string())?;
                who.to_string()
            }
        };
        let mut feedback = vec![];
        loop {
            let req = Req::new(StepKind::Environment, "environment", SCHEMA_ENV).var("who", who.clone()).feedback(feedback.clone());
            let (r, _) = self.invoke::<EnvResult>(req)?;
            self.st.env_started.extend(r.started.iter().cloned());
            if r.ok {
                self.log("test environment is up");
                let first = self.st.kind.map(Kind::first).unwrap_or(Next::Implement);
                return Ok(self.st.after_env.take().unwrap_or(first));
            }
            let mut b = String::new();
            for m in &r.missing {
                line!(b, "{}: {}", m.what, m.check);
                line!(b, "    $ {}", m.start_command);
            }
            match ui::choose_in("The test environment isn't ready", &b, &["It's up now (or try again): check again", "Pause"])? {
                0 => feedback = vec!["The user says it should be up now: check again.".into()],
                _ => return pause(),
            }
        }
    }

    fn design(&mut self) -> Result<Next> {
        self.kb_fetch(StepKind::Design);
        let mut feedback = self.st.pending.clone();
        loop {
            let req = Req::new(StepKind::Design, "design", SCHEMA_DESIGN).feedback(feedback.clone());
            let (d, _) = self.invoke::<DesignResult>(req)?;
            let mut b = String::new();
            line!(b, "Doc: {}", d.design_doc);
            line!(b);
            line!(b, "Decisions:");
            for x in &d.decisions {
                line!(b, "  - {x}");
            }
            line!(b);
            line!(b, "Acceptance criteria:");
            for (i, c) in d.criteria.iter().enumerate() {
                line!(b, "  {}. {c}", i + 1);
            }
            match ui::choose_in("Design: approve?", &b, &["Approve", "Give feedback and revise", "Pause"])? {
                0 => {
                    self.st.design_doc = Some(d.design_doc.clone());
                    if !d.criteria.is_empty() {
                        self.st.criteria = d.criteria.clone();
                    }
                    self.st.pending.clear();
                    self.log(format!("design approved: {}", d.design_doc));
                    return Ok(Next::Implement);
                }
                1 => {
                    let f = ui::multiline("What should change?")?;
                    self.st.decisions.push(format!("Design feedback: {f}"));
                    feedback = vec![format!("The user's feedback on the design: {f}")];
                }
                _ => return pause(),
            }
        }
    }

    fn diagnose(&mut self) -> Result<Next> {
        self.kb_fetch(StepKind::Diagnose);
        let mut feedback = self.st.pending.clone();
        loop {
            let req = Req::new(StepKind::Diagnose, "diagnose", SCHEMA_DIAGNOSE).feedback(feedback.clone());
            let (d, _) = self.invoke::<DiagnoseResult>(req)?;
            if let Some(why) = &d.common.escalate
                && let Some(n) = self.escalate(why)?
            {
                return Ok(n);
            }
            let mut b = String::new();
            line!(b, "Failing test: {}", d.test);
            line!(b, "{}", d.failing_output.trim());
            line!(b);
            line!(b, "Root cause: {}", d.root_cause.trim());
            if !d.same_mistake_elsewhere.is_empty() {
                line!(b, "Same mistake elsewhere: {}", d.same_mistake_elsewhere.join(", "));
            }
            line!(b);
            line!(b, "Recommended: {}", d.recommendation);
            let mut opts: Vec<String> = d.options.iter().map(|o| format!("{}: {}", o.name, o.description)).collect();
            let n = opts.len();
            opts.push("Give feedback and diagnose again".into());
            opts.push("Pause".into());
            let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
            let c = ui::choose_in("Diagnosis: which fix?", &b, &refs)?;
            if c < n {
                let chosen = &d.options[c];
                self.st.decisions.push(format!("Fix chosen: {}: {}", chosen.name, chosen.description));
                self.st.diagnosis = Some(format!(
                    "Reproducing test: {}\n\nRoot cause: {}\n\nSame mistake elsewhere: {}\n\nChosen fix: {}: {}",
                    d.test,
                    d.root_cause.trim(),
                    if d.same_mistake_elsewhere.is_empty() { "none found".into() } else { d.same_mistake_elsewhere.join(", ") },
                    chosen.name,
                    chosen.description
                ));
                self.st.proof.push(ProofLine {
                    criterion: "the reported bug no longer happens".into(),
                    kind: "test".into(),
                    evidence: d.test.clone(),
                    data: "from diagnosis".into(),
                    before: "fails before".into(),
                    checked: String::new(),
                });
                self.st.pending.clear();
                self.log(format!("diagnosis approved, fix: {}", chosen.name));
                return Ok(Next::Implement);
            } else if c == n {
                let f = ui::multiline("What's wrong with the diagnosis?")?;
                self.st.decisions.push(format!("Diagnosis feedback: {f}"));
                feedback = vec![format!("The user's feedback on the diagnosis: {f}")];
            } else {
                return pause();
            }
        }
    }

    fn implement(&mut self) -> Result<Next> {
        let used = self.st.build_pass - self.st.pass_limit_from;
        if used >= self.cfg.limits.passes {
            let mut b = format!("{used} build passes this round and it still isn't clean.\n\nWhat keeps coming back:\n");
            for p in &self.st.pending {
                line!(b, "  - {p}");
            }
            line!(b);
            line!(b, "Recent log:");
            for l in self.st.log.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
                line!(b, "  {l}");
            }
            line!(b);
            line!(b, "That usually means the approach is wrong, not the details.");
            match ui::choose_in(
                "Pass limit reached",
                &b,
                &["Back to the design / diagnosis", "Keep going (restart the pass limit)", "Pause"],
            )? {
                0 => {
                    self.st.decisions.push("Pass limit hit: back to design/diagnosis".into());
                    return Ok(if self.st.kind == Some(Kind::Bug) { Next::Diagnose } else { Next::Design });
                }
                1 => {
                    self.st.pass_limit_from = self.st.build_pass;
                    self.log(format!("pass limit restarts after pass {}: the user chose to keep going", self.st.build_pass));
                }
                _ => return pause(),
            }
        }
        self.st.build_pass += 1;
        self.save()?;
        let req = Req::new(StepKind::Implement, "implement", SCHEMA_IMPLEMENT).feedback(self.st.pending.clone());
        let (r, _) = self.invoke::<ImplementResult>(req)?;
        if let Some(why) = &r.common.escalate
            && let Some(n) = self.escalate(why)?
        {
            return Ok(n);
        }
        let what = if self.st.pending.is_empty() { "built" } else { "fixed" };
        self.st.pending.clear();
        self.log(format!("build pass {}: {what}; {}", self.st.build_pass, r.changed_files.join(", ")));
        Ok(Next::TestArea)
    }

    fn test_req(&self, mode: &str) -> Req {
        let before = self.st.dir().join("before");
        let instructions = match mode {
            "pin" => format!(
                "**Pin mode** (a refactor's first step): write tests that pin the current behaviour of the code being \
                 restructured and make sure they pass on the code as it is now. They are the proof that nothing changed; \
                 their `before` is `passes as required`. Run the pinned tests and the tests around that code. A git \
                 worktree of Start is at `{}` should you need it.",
                before.display()
            ),
            "final" => "**Final mode** (once the build loop is clean): run every suite, linter and type check the profile \
                 lists. Write and change no tests. Re-run each measured criterion's command for a current \"now\". \
                 Report the proof list from the state file with its current status (`before` stays as it is there)."
                .into(),
            _ => format!(
                "**Area mode** (inside the build loop): for each acceptance criterion, find or write the test that proves \
                 it, in the project's style and at the level that actually exercises the behaviour, edge cases included. \
                 For a bug, the reproducing test from the diagnosis must now pass; add tests for the other places that \
                 shared the mistake, and one that the surrounding behaviour didn't change. Run the proof tests, the tests \
                 covering the area the change touches (the profile says which; otherwise the test modules next to the \
                 changed code, named in your report) and the quick checks (compile, type check, fast linters). Not the \
                 full suite.\n\n\
                 **Then check each proof fails without the change**: a test that passes with or without it proves \
                 nothing. A git worktree of the code at Start is at `{before}`: copy the proof tests (and the helpers \
                 they need) into it and run only them there. Reuse the real tree's dependencies by symlink (`node_modules`, \
                 env files); install nothing (mark those `couldn't run (why)`). In a compiled language, tests using the new \
                 API won't compile there: mark them `new API`. Don't run it alongside another test run sharing a database. \
                 Skip tests whose Proof line already has a `before` result and whose files didn't change since the \
                 `Reviewed` snapshot, and the diagnosis's reproducing test (it already failed). \"Behaves as before\" \
                 criteria and pinned tests must **pass** before. A test that passes before: sharpen it, or mark it \
                 `passes before (weak: why)`.",
                before = before.display()
            ),
        };
        Req::new(StepKind::Test, "test", SCHEMA_TEST).mode(mode).var("mode_instructions", instructions)
    }

    fn apply_test(&mut self, r: &TestResult, mode: &str) {
        if !r.proof.is_empty() {
            // Keep what firedrill found for manual criteria.
            let old = std::mem::take(&mut self.st.proof);
            self.st.proof = r
                .proof
                .iter()
                .cloned()
                .map(|mut p| {
                    if let Some(o) = old.iter().find(|o| o.criterion == p.criterion && !o.checked.is_empty()) {
                        p.checked = o.checked.clone();
                    }
                    p
                })
                .collect();
        }
        let suites: Vec<String> = r.suites.iter().map(|s| format!("{}: {} passed, {} failed", s.name, s.passed, s.failed)).collect();
        if mode == "final" {
            self.st.final_summary = suites.clone();
        }
        self.log(format!(
            "test ({mode}): {}; {} code failures{}",
            if suites.is_empty() { "no suites reported".into() } else { suites.join("; ") },
            r.code_failures.len(),
            if r.changed_files.is_empty() { String::new() } else { format!("; tests: {}", r.changed_files.join(", ")) }
        ));
    }

    fn run_tests(&mut self, mode: &str) -> Result<Next> {
        let before = self.st.dir().join("before");
        git::worktree_add(self.root(), &before, &self.st.start.clone())?;
        let res = self.invoke::<TestResult>(self.test_req(mode));
        git::worktree_remove(self.root(), &before);
        let (r, _) = res?;
        let here = if mode == "pin" { Next::Pin } else { Next::TestArea };
        if let Some(why) = &r.common.escalate
            && let Some(n) = self.escalate(why)?
        {
            return Ok(n);
        }
        if !r.env_down.is_empty() {
            self.log(format!("test environment down: {}", r.env_down.iter().map(|m| m.what.as_str()).collect::<Vec<_>>().join(", ")));
            self.st.after_env = Some(here);
            return Ok(Next::Environment);
        }
        self.apply_test(&r, mode);
        if !r.code_failures.is_empty() {
            if mode == "pin" {
                ui::warn("Pinned tests fail on the unchanged code: the pinning step should have fixed its own tests.");
                self.st.pending = r.code_failures.iter().map(|f| format!("Pinned test failing before any change: {f}")).collect();
                return Ok(Next::Pin);
            }
            self.st.pending = r.code_failures.iter().map(|f| format!("Test failure: {f}")).collect();
            return Ok(Next::Implement);
        }
        Ok(if mode == "pin" { Next::Implement } else { Next::ReviewPass })
    }

    fn review_req(&self, mode: &str, snapshot: &str) -> Req {
        let from = if mode == "final" { self.st.start.clone() } else { self.st.reviewed.clone().unwrap_or_else(|| self.st.start.clone()) };
        let instructions = if mode == "final" {
            "**Final mode**: everything since Start, whatever earlier passes covered. A fix can break something elsewhere.".to_string()
        } else {
            let mut s = "**Pass mode** (inside the build loop).".to_string();
            if self.st.reviewed.is_some() {
                s.push_str(" Only what changed since the last review is in range.");
                if let Some(p) = &self.st.last_review_report {
                    s.push_str(&format!(
                        " Also check in the code that the previous review's fixes were really made: its report is `{}`.",
                        p.display()
                    ));
                }
            }
            s
        };
        Req::new(StepKind::Review, "review", SCHEMA_REVIEW)
            .mode(mode)
            .readonly()
            .var("snapshot", snapshot)
            .var("from", from)
            .var("mode_instructions", instructions)
            .feedback(self.st.pending.clone())
    }

    /// Returns true when the review asks for fixes.
    fn apply_review(&mut self, r: &ReviewResult, report: PathBuf, snapshot: &str, mode: &str) -> bool {
        self.st.reviewed = Some(snapshot.to_string());
        self.st.last_review_report = Some(report);
        for d in &r.drops {
            self.st.drops.push(format!("{} ({})", d.finding, d.why));
        }
        if !r.unrelated_files.is_empty() {
            ui::warn(&format!("Review saw changed files that look unrelated: {}", r.unrelated_files.join(", ")));
        }
        let fixes: Vec<String> = r.fixes.iter().map(|f| format!("{}: {} → {}", f.file, f.problem, f.fix)).collect();
        self.log(format!("review ({mode}): {} fixes, {} dropped{}", fixes.len(), r.drops.len(),
            if fixes.is_empty() { String::new() } else { format!(": {}", fixes.join("; ")) }));
        self.st.caught.extend(r.fixes.iter().map(|f| format!("{}: {}", f.file, f.problem)));
        if fixes.is_empty() {
            self.st.pending.clear();
            false
        } else {
            self.st.pending = fixes;
            true
        }
    }

    fn review_pass(&mut self) -> Result<Next> {
        let s = git::snapshot(self.root())?;
        let (r, report) = self.invoke::<ReviewResult>(self.review_req("pass", &s))?;
        Ok(if self.apply_review(&r, report, &s, "pass") { Next::Implement } else { Next::Final })
    }

    fn final_check(&mut self) -> Result<Next> {
        let s = git::snapshot(self.root())?;
        let test = self.prepare(&self.test_req("final"))?;
        let review = self.prepare(&self.review_req("final", &s))?;
        ui::step(&format!("final check: test → {}, review → {} (in parallel)", test.agent_name, review.agent_name));
        let (t_out, r_out) = std::thread::scope(|sc| {
            let t = sc.spawn(|| self.execute(&test));
            let r = sc.spawn(|| self.execute(&review));
            (t.join().expect("test thread"), r.join().expect("review thread"))
        });

        // Anything that failed, didn't parse or has questions runs again on
        // its own, where the usual retry and ask handling applies.
        let t: TestResult = match t_out.and_then(|o| Self::parse_out::<TestResult>(&test, &o)) {
            Ok(t) if t.common.asks.is_empty() => t,
            _ => self.invoke::<TestResult>(self.test_req("final"))?.0,
        };
        let (r, r_report): (ReviewResult, PathBuf) = match r_out.and_then(|o| Self::parse_out::<ReviewResult>(&review, &o)) {
            Ok(r) if r.common.asks.is_empty() => (r, review.report.clone()),
            _ => self.invoke::<ReviewResult>(self.review_req("final", &s))?,
        };

        if !t.env_down.is_empty() {
            self.st.after_env = Some(Next::Final);
            self.log("final check: test environment down");
            return Ok(Next::Environment);
        }
        self.apply_test(&t, "final");
        let needs_fixes = self.apply_review(&r, r_report, &s, "final");
        if !t.code_failures.is_empty() {
            self.st.pending.extend(t.code_failures.iter().map(|f| format!("Test failure: {f}")));
        }
        if needs_fixes || !t.code_failures.is_empty() {
            return Ok(Next::Implement);
        }
        self.log("final check clean");
        Ok(Next::FireDrill)
    }

    fn fire_drill(&mut self) -> Result<Next> {
        let manual: Vec<ProofLine> = self.st.proof.iter().filter(|p| p.kind == "manual").cloned().collect();
        if manual.is_empty() {
            return Ok(Next::Acceptance);
        }
        let (name, agent) = self.cfg.agent_for(StepKind::Firedrill)?;
        if !agent.has("browser") {
            self.log(format!(
                "{} manual criteria stay manual: agent `{name}` (firedrill) has no `browser` capability",
                manual.len()
            ));
            return Ok(Next::Acceptance);
        }
        let mut b = String::new();
        for m in &manual {
            line!(b, "- {}: {}", m.criterion, m.evidence);
        }
        if !ui::confirm_in("Manual checks: let the agent launch the app (servers, test data, a browser) to check these?", &b)? {
            self.log("manual checks left to the user");
            return Ok(Next::Acceptance);
        }
        let list = manual.iter().map(|m| format!("- {} (steps: {})", m.criterion, m.evidence)).collect::<Vec<_>>().join("\n");
        let (r, _) = self.invoke::<FireDrillResult>(Req::new(StepKind::Firedrill, "firedrill", SCHEMA_FIREDRILL).var("manual", list))?;
        let snap = git::snapshot(self.root()).unwrap_or_default();
        let mut failed = vec![];
        for c in &r.checks {
            if let Some(p) = self.st.proof.iter_mut().find(|p| p.criterion == c.criterion) {
                p.checked = format!("{} {} @ {}", if c.ok { "✅" } else { "❌" }, c.screenshot, &snap[..snap.len().min(10)]);
            }
            if !c.ok {
                failed.push(format!("Manual check failed: {}: {}", c.criterion, c.note));
            }
        }
        self.log(format!("manual checks: {} ok, {} failed", r.checks.len() - failed.len(), failed.len()));
        if failed.is_empty() {
            Ok(Next::Acceptance)
        } else {
            self.st.pending = failed;
            Ok(Next::Implement)
        }
    }

    fn acceptance(&mut self) -> Result<Next> {
        let st = &self.st;
        let mut b = String::new();
        if let Some(d) = &st.design_doc {
            line!(b, "Design doc: {d}");
            line!(b);
        }
        line!(b, "Criteria:");
        for (i, c) in st.criteria.iter().enumerate() {
            line!(b, "  {}. {c}", i + 1);
        }
        line!(b);
        line!(b, "Proof:");
        for p in &st.proof {
            let icon = match p.kind.as_str() {
                "code-read" => "🔎",
                "manual" if p.checked.starts_with('✅') => "✅",
                "manual" if p.checked.starts_with('❌') => "❌",
                "manual" => "👀",
                _ => "✅",
            };
            line!(b, "  {icon} {}", p.criterion);
            line!(b, "     {} [{}]; data: {}; before: {}{}", p.evidence, p.kind, p.data, p.before,
                if p.checked.is_empty() { String::new() } else { format!("; checked: {}", p.checked) });
        }
        line!(b);
        line!(b, "Final check:");
        for s in &st.final_summary {
            line!(b, "  {s}");
        }
        line!(b, "  review: clean");
        line!(b);
        line!(b, "Build passes: {} this round, round {}", st.build_pass, st.round);
        if !st.caught.is_empty() {
            line!(b, "Review caught along the way:");
            for c in &st.caught {
                line!(b, "  - {c}");
            }
        }
        if !st.drops.is_empty() {
            line!(b, "Review findings dropped (disagree? say so):");
            for d in &st.drops {
                line!(b, "  - {d}");
            }
        }
        if let Ok(s) = git::snapshot(self.root())
            && let Ok(stat) = git::diff_stat(self.root(), &st.start, &s, &st.excluded)
        {
            line!(b);
            line!(b, "Diff since Start:");
            for l in stat.lines() {
                line!(b, "  {l}");
            }
        }
        line!(b);
        line!(b, "Reports: {}", st.dir().join("reports").display());

        if ui::confirm_in(&format!("Acceptance: {}: is the work done correctly?", st.request), &b)? {
            return self.done();
        }
        let f = ui::multiline("What's not okay?")?;
        if self.st.round >= self.cfg.limits.rounds {
            ui::warn(&format!(
                "Round {} rejected too. Repeated rejections usually mean the design or diagnosis is wrong, not the code.",
                self.st.round
            ));
        }
        let c = ui::choose(
            "Where should it go back to?",
            &[
                "Implement: behaviour missing or wrong (then the whole build loop)",
                "Tests: works, but proof is missing, weak or on unrealistic data",
                "Review: works, but needs cleaning",
                "Diagnosis: the bug's cause was misread",
                "Design: a criterion was wrong or the scope changed",
                "Pause",
            ],
        )?;
        let next = match c {
            0 => Next::Implement,
            1 => Next::TestArea,
            2 => Next::ReviewPass,
            3 => Next::Diagnose,
            4 => Next::Design,
            _ => return pause(),
        };
        self.st.round += 1;
        self.st.build_pass = 0;
        self.st.pass_limit_from = 0;
        self.st.pending = vec![format!("Acceptance (round {}) sent back: {f}", self.st.round - 1)];
        self.st.decisions.push(format!("Acceptance round {} rejected: {f}", self.st.round - 1));
        self.log(format!("acceptance rejected, back to {next:?}: {f}"));
        Ok(next)
    }

    fn done(&mut self) -> Result<Next> {
        self.log("accepted");
        let profile_in_repo = self.st.profile.as_ref().is_some_and(|p| git::relative(self.root(), p).is_some());
        if profile_in_repo && !self.st.profile_declined {
            let target = self.st.profile.clone().unwrap();
            let req = Req::new(StepKind::Profile, "profile", SCHEMA_PROFILE)
                .mode("update")
                .var("profile_target", target.display().to_string())
                .var(
                    "mode_instructions",
                    "**Update mode**: this work is accepted. Add what it taught about the project (a new convention, a new \
                     module, a decision that applies beyond it), fix anything stale, move the \"Updated\" line. Change only \
                     what changed, and list your changes in the report.",
                );
            if let Err(e) = self.invoke::<ProfileResult>(req) {
                ui::warn(&format!("profile update skipped: {e:#}"));
            } else {
                ui::info("The profile changed: review it with the rest of the diff.");
            }
        }
        if !self.st.env_started.is_empty() {
            ui::warn(&format!("Started for the tests during this work: {} (stop them if you don't need them)", self.st.env_started.join(", ")));
        }
        Ok(Next::Done)
    }
}

const SCHEMA_PROFILE: &str = r#"{"summary": "", "asks": [], "escalate": null, "profile_path": "path written"}"#;
const SCHEMA_TRIAGE: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "kind": "feature | bug | refactor | small",
 "evidence": "what in the code makes it that kind (and the knowledge-base pages that bear on it, with URLs)",
 "touches": ["layer: main files"],
 "criteria": ["each provable by a test or a measurement"],
 "kb_queries": ["2-5 precise searches for this area"]}"#;
const SCHEMA_ENV: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "ok": true,
 "missing": [{"what": "", "check": "command and its result", "start_command": "exact command"}],
 "started": ["what you started this run"]}"#;
const SCHEMA_DESIGN: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "design_doc": "path, empty if you returned asks instead",
 "decisions": ["decision: why"],
 "criteria": ["numbered acceptance criteria from the doc, in order"]}"#;
const SCHEMA_DIAGNOSE: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "test": "name and file of the failing test",
 "failing_output": "the relevant failure lines",
 "root_cause": "",
 "options": [{"name": "minimal fix", "description": "what, trade-offs, what else it touches"}],
 "recommendation": "which option and why",
 "same_mistake_elsewhere": ["file:line"]}"#;
const SCHEMA_IMPLEMENT: &str = r#"{"summary": "", "asks": [], "escalate": null, "changed_files": ["path"]}"#;
const SCHEMA_TEST: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "ran": ["exactly what ran"],
 "suites": [{"name": "", "command": "", "passed": 0, "failed": 0}],
 "code_failures": ["test, file: what failed and the relevant output"],
 "proof": [{"criterion": "", "kind": "test | manual | code-read | measured", "evidence": "", "data": "", "before": ""}],
 "env_down": [{"what": "", "check": "", "start_command": ""}],
 "changed_files": ["test files added or changed"]}"#;
const SCHEMA_REVIEW: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "verdict": "clean | fix | ask",
 "how_ran": "your own review, or which built-in review tool",
 "fixes": [{"file": "", "problem": "", "fix": ""}],
 "drops": [{"finding": "", "why": ""}],
 "unrelated_files": []}"#;
const SCHEMA_FIREDRILL: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "checks": [{"criterion": "", "steps": "", "screenshot": "path", "ok": true, "note": ""}]}"#;
