//! The state machine: runs the frozen workflow's entries in order, follows
//! their `on_fail` edges within their limits, and holds the human gates.
//! Everything deterministic lives here; agents only do the judgement work.
//! What the steps and workflows are comes from files (`defs`).

pub mod defs;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::agent::{self, Invocation, NoSession, RunOutput, Stopped};
use crate::config::{AgentConfig, Config};
use crate::git;
use crate::kb::{self, KnowledgeBases};
use crate::prompt;
use crate::results::*;
use crate::state::{Held, Pos, ProofLine, RunAgent, Session, State, StepRun, project_dir};
use crate::ui::{self, Paused};
use defs::{Contract, Entry, Layers, OnMax, Workflow};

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

/// Runs one prepared step and returns the agent's output: `agent::run_full`,
/// or a script in the engine tests.
type Runner = dyn Fn(&Prepared) -> Result<RunOutput> + Send + Sync;

pub struct Engine {
    pub cfg: Config,
    pub st: State,
    kb: Option<KnowledgeBases>,
    layers: Layers,
    runner: Box<Runner>,
    /// The last step run's summary and report, for a generic gate.
    last: Option<(String, PathBuf)>,
}

/// One step run, before it runs.
struct Req {
    /// The step's name: its agent, its label and its report's name.
    step: String,
    /// A harness step (profile, triage, environment): its agent comes
    /// from `[steps]`. Otherwise `agent` is the entry's, already resolved.
    builtin: bool,
    agent: Option<String>,
    /// The prompt template, wrapped by `common.md`.
    body: String,
    mode: String,
    schema: &'static str,
    vars: Vec<(&'static str, String)>,
    readonly: bool,
    kb: bool,
    /// What this run must address, shown at the top of the prompt.
    feedback: Vec<String>,
    /// Continue the session kept under this key in `State::sessions`, and
    /// keep this run's there.
    session: Option<String>,
}

impl Req {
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
    fn session(mut self, key: &str) -> Req {
        self.session = Some(key.into());
        self
    }
}

#[derive(Clone)]
struct Prepared {
    // Read by the engine tests' scripted runner.
    #[cfg_attr(not(test), allow(dead_code))]
    step: String,
    #[cfg_attr(not(test), allow(dead_code))]
    mode: String,
    name: String,
    agent_name: String,
    agent: AgentConfig,
    prompt: String,
    prompt_file: PathBuf,
    report: PathBuf,
    readonly: bool,
    cwd: PathBuf,
    /// Resumes the agent's earlier session; empty for a fresh one.
    extra_args: Vec<String>,
}

/// What an entry's run means for the route.
enum Flow {
    Pass,
    /// The step failed; `pending` says what's wrong.
    Fail,
    /// Somewhere else first: the environment detour, an escalation.
    Goto(Pos),
}

fn run_agent(p: &Prepared) -> Result<RunOutput> {
    agent::run_full(&Invocation {
        agent_name: &p.agent_name,
        agent: &p.agent,
        prompt: &p.prompt,
        prompt_file: &p.prompt_file,
        out_file: &p.report,
        cwd: &p.cwd,
        readonly: p.readonly,
        label: &p.name,
        extra_args: &p.extra_args,
    })
}

impl Engine {
    pub fn new(cfg: Config, st: State) -> Engine {
        let layers = Layers::new(Some(&st.project));
        Engine::with(cfg, st, layers, Box::new(run_agent))
    }

    fn with(cfg: Config, st: State, layers: Layers, runner: Box<Runner>) -> Engine {
        let kb = KnowledgeBases::from_config(&cfg.kb);
        Engine { cfg, st, kb, layers, runner, last: None }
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
            if self.st.at == Pos::Done {
                return Ok(Outcome::Done);
            }
            let step = match (self.st.held, self.st.at) {
                (Some(h), _) => self.limit_reached(h),
                (None, Pos::Profile) => self.profile(),
                (None, Pos::Triage) => self.triage(),
                (None, Pos::Environment) => self.environment(),
                (None, Pos::Entry(i)) => self.run_entry(i),
                (None, Pos::Final) => self.final_check(),
                (None, Pos::Acceptance) => self.acceptance(),
                (None, Pos::Done) => unreachable!(),
            };
            match step {
                Ok(next) => {
                    self.st.at = next;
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

    // ----------------------------------------------------------- the route

    fn wf(&self) -> Result<&Workflow> {
        self.st.workflow.as_ref().context("the work has no workflow yet: triage didn't finish")
    }

    fn entry(&self, i: usize) -> Result<Entry> {
        self.wf()?.entries.get(i).cloned().with_context(|| format!("workflow `{}` has no entry {i}", self.st.workflow_name()))
    }

    /// The workflow's first entry.
    fn start(&self) -> Pos {
        match &self.st.workflow {
            Some(w) if !w.entries.is_empty() => Pos::Entry(0),
            _ => Pos::Acceptance,
        }
    }

    /// Where entry `i` passing leads: the final check right after the last
    /// test/review entry (D5), else the next entry, else acceptance.
    fn after(&self, i: usize) -> Pos {
        let Some(w) = &self.st.workflow else { return Pos::Acceptance };
        if w.final_after() == Some(i) {
            Pos::Final
        } else if i + 1 < w.entries.len() {
            Pos::Entry(i + 1)
        } else {
            Pos::Acceptance
        }
    }

    fn after_final(&self) -> Pos {
        match self.st.workflow.as_ref().and_then(|w| w.final_after().map(|a| (a, w.entries.len()))) {
            Some((a, n)) if a + 1 < n => Pos::Entry(a + 1),
            _ => Pos::Acceptance,
        }
    }

    fn run_entry(&mut self, i: usize) -> Result<Pos> {
        let e = self.entry(i)?;
        let mut extra: Vec<String> = vec![];
        loop {
            self.last = None;
            let flow = match e.contract {
                Contract::Design => self.design(&e, &extra)?,
                Contract::Diagnose => self.diagnose(&e, &extra)?,
                Contract::Implement => self.implement(&e, &extra)?,
                Contract::Test => self.test(i, &e, &extra)?,
                Contract::Review => self.review(&e, &extra)?,
                Contract::Firedrill => self.fire_drill(&e, &extra)?,
                Contract::Generic => self.generic(&e, &extra)?,
            };
            match flow {
                Flow::Goto(p) => return Ok(p),
                Flow::Fail => return self.failed(i, Pos::Entry(i), self.after(i)),
                Flow::Pass => {
                    // Design and diagnose have their own gate dialogs.
                    if e.gate
                        && !matches!(e.contract, Contract::Design | Contract::Diagnose)
                        && let Some(f) = self.gate(&e)?
                    {
                        extra = vec![f];
                        continue;
                    }
                    return Ok(self.after(i));
                }
            }
        }
    }

    /// `gate: true` on a step with no dialog of its own.
    fn gate(&mut self, e: &Entry) -> Result<Option<String>> {
        let mut b = String::new();
        match &self.last {
            Some((summary, report)) => {
                line!(b, "{}", summary.trim());
                line!(b);
                line!(b, "Report: {}", report.display());
            }
            None => line!(b, "Nothing ran this time (skipped)."),
        }
        match ui::choose_in(&format!("{}: approve?", e.id), &b, &["Approve", "Give feedback and run again", "Pause"])? {
            0 => {
                self.log(format!("{} approved", e.id));
                Ok(None)
            }
            1 => {
                let f = ui::multiline("What should change?")?;
                self.st.decisions.push(format!("{} feedback: {f}", e.id));
                Ok(Some(format!("The user's feedback on your previous run: {f}")))
            }
            _ => pause(),
        }
    }

    /// Entry `i` failed (or the final check failed on it): follow its
    /// `on_fail`, or ask. `again` re-runs what failed, `go_on` skips it.
    fn failed(&mut self, i: usize, again: Pos, go_on: Pos) -> Result<Pos> {
        let e = self.entry(i)?;
        if let Some(t) = &e.on_fail {
            let j = self.wf()?.index(t).with_context(|| format!("`on_fail: {t}` isn't an entry of workflow `{}`", self.st.workflow_name()))?;
            return self.follow(i, j, go_on);
        }
        let mut b = String::from("What's wrong:\n");
        for p in &self.st.pending {
            line!(b, "  - {p}");
        }
        match ui::choose_in(&format!("{} failed", e.id), &b, &["Run it again", "Go on anyway", "Pause"])? {
            0 => Ok(again),
            1 => {
                self.went_on(&format!("{} failed", e.id));
                Ok(go_on)
            }
            _ => pause(),
        }
    }

    /// Going on with what a step still flagged: recorded, then dropped so
    /// later steps don't treat it as theirs.
    fn went_on(&mut self, why: &str) {
        let left = std::mem::take(&mut self.st.pending);
        self.st.decisions.push(if left.is_empty() { format!("Went on: {why}") } else { format!("Went on: {why}, leaving: {}", left.join("; ")) });
        self.log(format!("went on: {why}"));
    }

    fn edge(&self, from: usize, to: usize) -> Result<(String, Entry)> {
        let f = self.entry(from)?;
        let t = self.entry(to)?;
        Ok((format!("{}→{}", f.id, t.id), f))
    }

    /// Takes the `on_fail` edge from → to if its limit allows, else
    /// applies `on_max`. `accept` is where going on leads.
    fn follow(&mut self, from: usize, to: usize, accept: Pos) -> Result<Pos> {
        let (key, f) = self.edge(from, to)?;
        let taken = self.st.loops.get(&key).copied().unwrap_or(0);
        let limit = f.max + self.st.loop_allowance.get(&key).copied().unwrap_or(0);
        if taken < limit {
            *self.st.loops.entry(key).or_default() += 1;
            return Ok(Pos::Entry(to));
        }
        match f.on_max {
            OnMax::Continue => {
                self.went_on(&format!("{key} reached its limit ({} this round, on_max: continue)", f.max));
                Ok(accept)
            }
            OnMax::Stop => {
                self.st.held = Some(Held { from, to, accept });
                ui::warn(&format!("{key} reached its limit ({taken} this round): paused (on_max: stop)."));
                self.log(format!("{key}: limit reached, paused"));
                pause()
            }
            OnMax::Ask => {
                let h = Held { from, to, accept };
                self.st.held = Some(h);
                self.limit_reached(h)
            }
        }
    }

    /// The limit dialog. While it's unanswered (paused), `held` keeps it
    /// for `resume`.
    fn limit_reached(&mut self, h: Held) -> Result<Pos> {
        let (key, f) = self.edge(h.from, h.to)?;
        let taken = self.st.loops.get(&key).copied().unwrap_or(0);
        let to = self.entry(h.to)?;
        let mut b = format!("{key} taken {taken} times this round and it still isn't clean.\n\nWhat keeps coming back:\n");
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
        let gated: Vec<(usize, String)> =
            self.wf()?.entries.iter().enumerate().take(h.from).filter(|(_, e)| e.gate).map(|(i, e)| (i, e.id.clone())).collect();
        let mut opts = vec![format!("Allow {} more", f.max), "Accept as is and go on".to_string()];
        opts.extend(gated.iter().map(|(_, id)| format!("Back to {id}")));
        opts.push("Pause".into());
        let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
        let c = ui::choose_in(&format!("{} → {}: limit reached", f.id, to.id), &b, &refs)?;
        match c {
            0 => {
                *self.st.loop_allowance.entry(key.clone()).or_default() += f.max;
                *self.st.loops.entry(key.clone()).or_default() += 1;
                self.st.held = None;
                self.st.decisions.push(format!("{key} limit reached: the user allowed {} more", f.max));
                self.log(format!("{key}: {} more allowed", f.max));
                Ok(Pos::Entry(h.to))
            }
            1 => {
                self.st.held = None;
                self.went_on(&format!("{key} limit reached, the user accepted it as is"));
                Ok(h.accept)
            }
            c if c < 2 + gated.len() => {
                let (g, id) = gated[c - 2].clone();
                self.st.held = None;
                // A new approach: its loops start from zero.
                self.st.loops.clear();
                self.st.sessions.clear();
                self.st.decisions.push(format!("{key} limit reached: back to {id}"));
                self.log(format!("{key}: limit reached, back to {id}"));
                Ok(Pos::Entry(g))
            }
            _ => pause(),
        }
    }

    /// The result asked to escalate: offer the other workflows.
    fn escalate(&mut self, why: &str) -> Result<Option<Pos>> {
        ui::warn(&format!("This needs more than its route: {why}"));
        let current = self.st.workflow_name().to_string();
        let (all, _) = defs::load_all(&self.layers, &self.cfg);
        let others: Vec<Workflow> = all.into_iter().filter(|w| w.name != current).collect();
        let mut opts: Vec<String> = others.iter().map(|w| format!("Switch to {}: {}", w.name, w.description)).collect();
        opts.push("Carry on as is".into());
        opts.push("Pause".into());
        let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
        let c = ui::choose_in("Bigger than its route", why, &refs)?;
        if c < others.len() {
            let w = others[c].clone();
            self.st.decisions.push(format!("Escalated to {}: {why}", w.name));
            self.log(format!("escalated to {}", w.name));
            Ok(Some(self.switch_to(w)))
        } else if c == others.len() {
            self.st.decisions.push(format!("Carry on despite: {why}"));
            Ok(None)
        } else {
            pause()
        }
    }

    fn escalated(&mut self, c: &Common) -> Result<Option<Pos>> {
        match &c.escalate {
            Some(why) => self.escalate(&why.clone()),
            None => Ok(None),
        }
    }

    /// Freezes another workflow into the state; the work keeps everything
    /// else and starts at its first entry.
    fn switch_to(&mut self, w: Workflow) -> Pos {
        self.st.workflow = Some(w);
        self.st.loops.clear();
        self.st.loop_allowance.clear();
        self.st.sessions.clear();
        self.st.held = None;
        self.start()
    }

    // ---------------------------------------------------------------- agents

    fn common_vars(&self, kb: bool, agent: &AgentConfig) -> HashMap<String, String> {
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
        put("excluded", st.excluded_list(true));
        put("request", st.request.clone());
        put("kind", st.workflow.as_ref().map(|w| w.name.clone()).unwrap_or_else(|| "not decided".into()));
        put("round", st.round.to_string());
        put("pass", st.build_pass.to_string());
        put("env_notes", project_dir(&st.project).join("env.md").display().to_string());
        put("exclude_pathspec", st.excluded.iter().map(|p| format!("':(exclude){p}'")).collect::<Vec<_>>().join(" "));
        let kb_block = if kb { kb::prompt_block(&st.context, self.cfg.kb.max_chars) } else { String::new() };
        put("kb", kb_block);
        let mut notes = String::new();
        if agent.has("kb-mcp") && kb {
            notes.push_str("- You also have the team's knowledge-base tools (`search_knowledge`, `find_symbol`, `symbol_relations`): search further where the context below doesn't cover something.\n");
        }
        put("agent_notes", notes);
        v
    }

    /// A harness step's request: its prompt from `prompts/`.
    fn builtin_req(&self, step: &str, schema: &'static str) -> Result<Req> {
        Ok(Req {
            step: step.into(),
            builtin: true,
            agent: None,
            body: prompt::template(&format!("{step}.md"))?,
            mode: String::new(),
            schema,
            vars: vec![],
            readonly: false,
            kb: self.cfg.builtin_kb(step),
            feedback: vec![],
            session: None,
        })
    }

    /// An entry's request: the step file's body, read now (D10: bodies stay
    /// live), with the entry's resolved options.
    fn entry_req(&self, e: &Entry, schema: &'static str) -> Result<Req> {
        let step = defs::load_step(&self.layers, &e.step).with_context(|| format!("entry `{}` of workflow `{}`", e.id, self.st.workflow_name()))?;
        Ok(Req {
            step: e.step.clone(),
            builtin: false,
            agent: e.agent.clone(),
            body: step.body,
            mode: e.mode.clone(),
            schema,
            vars: vec![],
            readonly: e.readonly,
            kb: e.kb,
            feedback: vec![],
            session: None,
        })
    }

    fn report_name(&self, step: &str, mode: &str) -> String {
        let mut base = format!("r{}p{}-{}", self.st.round, self.st.build_pass, step);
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
        let (agent_name, agent) =
            if req.builtin { self.cfg.agent_for(&req.step)? } else { self.cfg.agent_named(req.agent.as_deref()).with_context(|| format!("step `{}`", req.step))? };
        let mut vars = self.common_vars(req.kb, agent);
        vars.insert("mode".into(), req.mode.clone());
        for (k, v) in &req.vars {
            vars.insert(k.to_string(), v.clone());
        }
        let kept = req.session.as_ref().and_then(|k| self.st.sessions.get(k)).filter(|s| s.agent == agent_name);
        let extra_args: Vec<String> = match (kept, &agent.resume) {
            (Some(s), Some(args)) => args.iter().map(|a| a.replace("{session_id}", &s.id)).collect(),
            _ => vec![],
        };
        let mut feedback = req.feedback.clone();
        if !extra_args.is_empty() {
            feedback.insert(
                0,
                "This session did the previous run of this step. Other steps ran since and may have changed or added files \
                 (tests, for one): check `git status`, and re-read a file before you edit it."
                    .into(),
            );
        }
        vars.insert(
            "feedback".into(),
            if feedback.is_empty() {
                String::new()
            } else {
                format!("\n## What to address in this run\n\n{}\n", feedback.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n"))
            },
        );
        vars.insert("schema".into(), req.schema.to_string());
        let body = prompt::render(&req.body, &vars);
        vars.insert("body".into(), body);
        let text = prompt::render(&prompt::template("common.md")?, &vars);

        let name = self.report_name(&req.step, &req.mode);
        let dir = self.st.dir();
        std::fs::create_dir_all(dir.join("reports"))?;
        std::fs::create_dir_all(dir.join("prompts"))?;
        Ok(Prepared {
            step: req.step.clone(),
            mode: req.mode.clone(),
            agent_name: agent_name.to_string(),
            agent: agent.clone(),
            prompt: text,
            prompt_file: dir.join("prompts").join(format!("{name}.md")),
            report: dir.join("reports").join(format!("{name}.md")),
            readonly: req.readonly,
            cwd: self.root().to_path_buf(),
            extra_args,
            name,
        })
    }

    /// Writes the run into the state's index, under the row the work is
    /// at, right before its agents start; the dashboard's history reads it.
    /// It's saved with the rest of the state at the end of the step.
    fn record(&mut self, agents: &[&Prepared]) {
        if agents.is_empty() {
            return;
        }
        let step = self.st.row_key(self.st.at);
        let agents = agents.iter().map(|p| RunAgent { name: p.name.clone(), agent: p.agent_name.clone() }).collect();
        self.st.runs.push(StepRun { step, round: self.st.round, pass: self.st.build_pass, agents });
        ui::state(&self.st);
    }

    /// Runs the step; a kept session that's gone (expired, or the agent's
    /// history was cleared) falls back to a fresh one.
    fn execute(&self, p: &Prepared) -> Result<RunOutput> {
        match (self.runner)(p) {
            Err(e) if !p.extra_args.is_empty() && e.downcast_ref::<NoSession>().is_some() => {
                ui::warn(&format!("{}: couldn't continue its earlier session ({e:#}); starting a new one", p.name));
                (self.runner)(&Prepared { extra_args: vec![], ..p.clone() })
            }
            r => r,
        }
    }

    fn parse_out<T: DeserializeOwned + Serialize + HasCommon>(p: &Prepared, out: &str) -> Result<T> {
        let t: T = parse(out)?;
        t.validate()?;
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
            self.record(&[&p]);
            let out = match self.execute(&p) {
                Ok(o) => {
                    if let (Some(key), Some(id)) = (&req.session, o.session_id) {
                        self.st.sessions.insert(key.clone(), Session { agent: p.agent_name.clone(), id });
                    }
                    o.report
                }
                Err(e) => {
                    // Whatever the session holds now, don't build on it.
                    if let Some(key) = &req.session {
                        self.st.sessions.remove(key);
                    }
                    // The user pressed Ctrl-C: pause at once, the cursor stays,
                    // and resuming runs this step again.
                    if e.is::<Stopped>() {
                        self.log(format!("{} stopped by the user: paused", req.step));
                        return pause();
                    }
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
                let answers = self.ask_user(&req.step, &asks)?;
                req.feedback.extend(answers);
                self.save()?;
                continue;
            }
            if !t.common().summary.is_empty() {
                ui::info(t.common().summary.trim());
            }
            self.last = Some((t.common().summary.clone(), p.report.clone()));
            return Ok((t, p.report));
        }
    }

    fn ask_user(&mut self, step: &str, asks: &[Ask]) -> Result<Vec<String>> {
        let mut answers = vec![];
        for a in asks {
            let answer = ui::question(step, a)?;
            let line = format!("{} → {}", a.question, answer);
            self.st.decisions.push(line.clone());
            answers.push(format!("The user decided: {line}"));
        }
        Ok(answers)
    }

    fn kb_fetch(&mut self, step: &str, on: bool) {
        if !on {
            return;
        }
        let Some(kb) = &self.kb else { return };
        let mut queries = vec![self.st.request.clone()];
        queries.extend(self.st.kb_queries.iter().cloned());
        let found = kb.search(&queries, None);
        let before = self.st.context.len();
        for h in found.hits {
            if !self.st.context.iter().any(|c| c.key() == h.key()) {
                self.st.context.push(h);
            }
        }
        let added = self.st.context.len() - before;
        if !found.failed.is_empty() {
            self.log(format!("knowledge base unavailable, going on without it: {}", found.failed.join("; ")));
        }
        if added > 0 {
            let list = self.st.context[before..].iter().map(|h| format!("{:.2}  {}\n      {}", h.score, h.label, h.url)).collect::<Vec<_>>().join("\n");
            ui::panel(&format!("knowledge base: {added} new sources for {step}"), &list);
            self.st.log.push(format!("{} r{}p{}: knowledge base: {added} new sources for {step}",
                chrono::Local::now().format("%Y-%m-%d %H:%M"), self.st.round, self.st.build_pass));
        }
    }

    // ------------------------------------------------------- harness steps

    fn profile(&mut self) -> Result<Pos> {
        let path = self.cfg.profile_path(self.root());
        if path.exists() {
            self.st.profile = Some(path.clone());
            self.log(format!("using profile {}", path.display()));
            return Ok(Pos::Triage);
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
        let req = self
            .builtin_req("profile", SCHEMA_PROFILE)?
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
        Ok(Pos::Triage)
    }

    fn pick_workflow(workflows: &[Workflow]) -> Result<usize> {
        let labels: Vec<String> = workflows.iter().map(|w| format!("{}: {}", w.name, w.description)).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        ui::choose("Workflow:", &refs)
    }

    fn triage(&mut self) -> Result<Pos> {
        let kb = self.cfg.builtin_kb("triage");
        self.kb_fetch("triage", kb);
        let (workflows, broken) = defs::load_all(&self.layers, &self.cfg);
        for e in &broken {
            ui::warn(&format!("Left out of triage: {e:#}"));
        }
        if workflows.is_empty() {
            bail!("no workflow loads, so triage has nothing to pick from (`scarn doctor` lists the problems)");
        }
        let list = defs::prompt_list(&workflows);
        let mut feedback = vec![];
        loop {
            let req = self.builtin_req("triage", SCHEMA_TRIAGE)?.readonly().var("workflows", list.clone()).feedback(feedback.clone());
            let (t, _) = self.invoke::<TriageResult>(req)?;
            let mut pick = workflows.iter().position(|w| w.name == t.workflow.trim());
            let mut b = String::new();
            line!(b, "Workflow: {}  ({})", pick.map(|i| workflows[i].name.as_str()).unwrap_or("unknown"), t.workflow);
            if let Some(i) = pick {
                line!(b, "Route: {}", workflows[i].route());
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
            match ui::choose_in("Triage: approve?", &b, &["Approve", "Change the workflow", "Give feedback and triage again", "Pause"])? {
                0 if pick.is_some() => {}
                0 => {
                    ui::warn(&format!("`{}` isn't one of the workflows: pick one.", t.workflow));
                    pick = Some(Self::pick_workflow(&workflows)?);
                }
                1 => {
                    let i = Self::pick_workflow(&workflows)?;
                    pick = Some(i);
                    self.st.decisions.push(format!("Workflow set by the user: {}", workflows[i].name));
                }
                2 => {
                    let f = ui::multiline("What should change?")?;
                    self.st.decisions.push(format!("Triage feedback: {f}"));
                    feedback.push(format!("The user's feedback on your previous proposal: {f}"));
                    continue;
                }
                _ => return pause(),
            }
            let w = workflows[pick.unwrap()].clone();
            self.st.criteria = t.criteria.clone();
            self.st.kb_queries = t.kb_queries.clone();
            self.log(format!("triage: {} ({} criteria)", w.name, t.criteria.len()));
            let needs_env = w.needs_environment();
            let first = self.switch_to(w);
            // Fetch with triage's sharper queries, for the steps after it.
            self.kb_fetch("triage", kb);
            if needs_env {
                self.st.after_env = Some(first);
                return Ok(Pos::Environment);
            }
            return Ok(first);
        }
    }

    fn environment(&mut self) -> Result<Pos> {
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
            let req = self.builtin_req("environment", SCHEMA_ENV)?.var("who", who.clone()).feedback(feedback.clone());
            let (r, _) = self.invoke::<EnvResult>(req)?;
            self.st.env_started.extend(r.started.iter().cloned());
            if r.ok {
                self.log("test environment is up");
                let first = self.start();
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

    // ------------------------------------------------------------ contracts

    fn design(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        self.kb_fetch(&e.step, e.kb);
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        loop {
            let req = self.entry_req(e, SCHEMA_DESIGN)?.feedback(feedback.clone());
            let (d, _) = self.invoke::<DesignResult>(req)?;
            if let Some(p) = self.escalated(&d.common)? {
                return Ok(Flow::Goto(p));
            }
            if e.gate {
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
                    0 => {}
                    1 => {
                        let f = ui::multiline("What should change?")?;
                        self.st.decisions.push(format!("Design feedback: {f}"));
                        feedback = vec![format!("The user's feedback on the design: {f}")];
                        continue;
                    }
                    _ => return pause(),
                }
            }
            self.st.design_doc = Some(d.design_doc.clone());
            if !d.criteria.is_empty() {
                self.st.criteria = d.criteria.clone();
            }
            self.st.pending.clear();
            self.log(format!("design {}: {}", if e.gate { "approved" } else { "done (no gate)" }, d.design_doc));
            return Ok(Flow::Pass);
        }
    }

    fn diagnose(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        self.kb_fetch(&e.step, e.kb);
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        loop {
            let req = self.entry_req(e, SCHEMA_DIAGNOSE)?.feedback(feedback.clone());
            let (d, _) = self.invoke::<DiagnoseResult>(req)?;
            if let Some(p) = self.escalated(&d.common)? {
                return Ok(Flow::Goto(p));
            }
            if !e.gate {
                // The option named in the recommendation, else the first.
                let rec = d.recommendation.to_lowercase();
                let chosen = d
                    .options
                    .iter()
                    .find(|o| !o.name.is_empty() && rec.contains(&o.name.to_lowercase()))
                    .or(d.options.first())
                    .cloned()
                    .unwrap_or(FixOption { name: d.recommendation.clone(), description: String::new() });
                self.apply_diagnosis(&d, &chosen, false);
                return Ok(Flow::Pass);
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
                let chosen = d.options[c].clone();
                self.apply_diagnosis(&d, &chosen, true);
                return Ok(Flow::Pass);
            } else if c == n {
                let f = ui::multiline("What's wrong with the diagnosis?")?;
                self.st.decisions.push(format!("Diagnosis feedback: {f}"));
                feedback = vec![format!("The user's feedback on the diagnosis: {f}")];
            } else {
                return pause();
            }
        }
    }

    fn apply_diagnosis(&mut self, d: &DiagnoseResult, chosen: &FixOption, by_user: bool) {
        self.st.decisions.push(format!("Fix chosen{}: {}: {}", if by_user { "" } else { " (no gate: the recommendation)" }, chosen.name, chosen.description));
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
        self.log(format!("diagnosis {}, fix: {}", if by_user { "approved" } else { "done (no gate)" }, chosen.name));
    }

    fn implement(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        self.st.build_pass += 1;
        self.save()?;
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        let req = self.entry_req(e, SCHEMA_IMPLEMENT)?.feedback(feedback).session(&e.id);
        let (r, _) = self.invoke::<ImplementResult>(req)?;
        if let Some(p) = self.escalated(&r.common)? {
            return Ok(Flow::Goto(p));
        }
        let what = if self.st.pending.is_empty() { "built" } else { "fixed" };
        self.st.pending.clear();
        self.log(format!("build pass {}: {what}; {}", self.st.build_pass, r.changed_files.join(", ")));
        Ok(Flow::Pass)
    }

    fn test_req(&self, e: &Entry, mode: &str) -> Result<Req> {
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
        Ok(self.entry_req(e, SCHEMA_TEST)?.mode(mode).var("mode_instructions", instructions))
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

    fn test(&mut self, i: usize, e: &Entry, extra: &[String]) -> Result<Flow> {
        let mode = e.mode.clone();
        let before = self.st.dir().join("before");
        git::worktree_add(self.root(), &before, &self.st.start.clone())?;
        // What a failure sent here (on_fail: test) is this run's feedback.
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        let res = self.test_req(e, &mode).and_then(|r| self.invoke::<TestResult>(r.feedback(feedback)));
        git::worktree_remove(self.root(), &before);
        let (r, _) = res?;
        if let Some(p) = self.escalated(&r.common)? {
            return Ok(Flow::Goto(p));
        }
        if !r.env_down.is_empty() {
            self.log(format!("test environment down: {}", r.env_down.iter().map(|m| m.what.as_str()).collect::<Vec<_>>().join(", ")));
            self.st.after_env = Some(Pos::Entry(i));
            return Ok(Flow::Goto(Pos::Environment));
        }
        self.apply_test(&r, &mode);
        if r.code_failures.is_empty() {
            self.st.pending.clear();
            return Ok(Flow::Pass);
        }
        if mode == "pin" {
            ui::warn("Pinned tests fail on the unchanged code: the pinning step should have fixed its own tests.");
            self.st.pending = r.code_failures.iter().map(|f| format!("Pinned test failing before any change: {f}")).collect();
        } else {
            self.st.pending = r.code_failures.iter().map(|f| format!("Test failure: {f}")).collect();
        }
        Ok(Flow::Fail)
    }

    fn review_req(&self, e: &Entry, mode: &str, snapshot: &str) -> Result<Req> {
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
        Ok(self
            .entry_req(e, SCHEMA_REVIEW)?
            .mode(mode)
            // Review always runs read-only, whatever is set (D7).
            .readonly()
            .var("snapshot", snapshot)
            .var("from", from)
            .var("mode_instructions", instructions)
            .feedback(self.st.pending.clone()))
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

    fn review(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        let s = git::snapshot(self.root())?;
        let mut req = self.review_req(e, &e.mode, &s)?;
        req.feedback.extend(extra.iter().cloned());
        let (r, report) = self.invoke::<ReviewResult>(req)?;
        if let Some(p) = self.escalated(&r.common)? {
            return Ok(Flow::Goto(p));
        }
        Ok(if self.apply_review(&r, report, &s, &e.mode) { Flow::Fail } else { Flow::Pass })
    }

    /// The workflow's last test and review entries once more, in parallel,
    /// on everything since Start (D5).
    fn final_check(&mut self) -> Result<Pos> {
        let w = self.wf()?.clone();
        let (ti, ri) = w.final_entries();
        let te = ti.map(|i| w.entries[i].clone());
        let re = ri.map(|i| w.entries[i].clone());
        let s = git::snapshot(self.root())?;
        let test = match &te {
            Some(e) => Some(self.prepare(&self.test_req(e, "final")?)?),
            None => None,
        };
        let review = match &re {
            Some(e) => Some(self.prepare(&self.review_req(e, "final", &s)?)?),
            None => None,
        };
        let parts: Vec<String> = [test.as_ref().map(|p| format!("test → {}", p.agent_name)), review.as_ref().map(|p| format!("review → {}", p.agent_name))]
            .into_iter()
            .flatten()
            .collect();
        ui::step(&format!("final check: {}{}", parts.join(", "), if parts.len() > 1 { " (in parallel)" } else { "" }));
        self.record(&[test.as_ref(), review.as_ref()].into_iter().flatten().collect::<Vec<_>>());
        let (t_out, r_out) = std::thread::scope(|sc| {
            let t = test.as_ref().map(|p| sc.spawn(|| self.execute(p)));
            let r = review.as_ref().map(|p| sc.spawn(|| self.execute(p)));
            (t.map(|h| h.join().expect("test thread")), r.map(|h| h.join().expect("review thread")))
        });
        // Ctrl-C stops both (they're both workflow runs): pause, don't run
        // either again on its own.
        let stopped = |o: &Option<Result<RunOutput>>| matches!(o, Some(Err(e)) if e.is::<Stopped>());
        if stopped(&t_out) || stopped(&r_out) {
            self.log("final check stopped by the user: paused");
            return pause();
        }

        // Anything that failed, didn't parse or has questions runs again on
        // its own, where the usual retry and ask handling applies.
        let t: Option<TestResult> = match (&te, &test, t_out) {
            (Some(e), Some(p), Some(out)) => Some(match out.and_then(|o| Self::parse_out::<TestResult>(p, &o.report)) {
                Ok(t) if t.common.asks.is_empty() => t,
                _ => self.invoke::<TestResult>(self.test_req(e, "final")?)?.0,
            }),
            _ => None,
        };
        let r: Option<(ReviewResult, PathBuf)> = match (&re, &review, r_out) {
            (Some(e), Some(p), Some(out)) => Some(match out.and_then(|o| Self::parse_out::<ReviewResult>(p, &o.report)) {
                Ok(r) if r.common.asks.is_empty() => (r, p.report.clone()),
                _ => self.invoke::<ReviewResult>(self.review_req(e, "final", &s)?)?,
            }),
            _ => None,
        };

        if let Some(t) = &t
            && !t.env_down.is_empty()
        {
            self.st.after_env = Some(Pos::Final);
            self.log("final check: test environment down");
            return Ok(Pos::Environment);
        }
        if let Some(t) = &t {
            self.apply_test(t, "final");
        }
        let needs_fixes = match r {
            Some((r, report)) => self.apply_review(&r, report, &s, "final"),
            None => {
                self.st.pending.clear();
                false
            }
        };
        let test_failed = t.as_ref().is_some_and(|t| !t.code_failures.is_empty());
        if let Some(t) = &t {
            self.st.pending.extend(t.code_failures.iter().map(|f| format!("Test failure: {f}")));
        }
        if !needs_fixes && !test_failed {
            self.log("final check clean");
            return Ok(self.after_final());
        }
        // Both failed: whichever on_fail target comes first in the workflow.
        let target = |i: usize| w.entries[i].on_fail.as_deref().and_then(|t| w.index(t)).unwrap_or(usize::MAX);
        let failing = [if needs_fixes { ri } else { None }, if test_failed { ti } else { None }];
        let i = failing.into_iter().flatten().min_by_key(|&i| target(i)).expect("something failed");
        self.failed(i, Pos::Final, self.after_final())
    }

    fn fire_drill(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        let manual: Vec<ProofLine> = self.st.proof.iter().filter(|p| p.kind == "manual").cloned().collect();
        if manual.is_empty() {
            return Ok(Flow::Pass);
        }
        let (name, agent) = self.cfg.agent_named(e.agent.as_deref())?;
        if !agent.has("browser") {
            let name = name.to_string();
            self.log(format!(
                "{} manual criteria stay manual: agent `{name}` ({}) has no `browser` capability",
                manual.len(),
                e.id
            ));
            return Ok(Flow::Pass);
        }
        let mut b = String::new();
        for m in &manual {
            line!(b, "- {}: {}", m.criterion, m.evidence);
        }
        if !ui::confirm_in("Manual checks: let the agent launch the app (servers, test data, a browser) to check these?", &b)? {
            self.log("manual checks left to the user");
            return Ok(Flow::Pass);
        }
        let list = manual.iter().map(|m| format!("- {} (steps: {})", m.criterion, m.evidence)).collect::<Vec<_>>().join("\n");
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        let req = self.entry_req(e, SCHEMA_FIREDRILL)?.var("manual", list).feedback(feedback);
        let (r, _) = self.invoke::<FireDrillResult>(req)?;
        if let Some(p) = self.escalated(&r.common)? {
            return Ok(Flow::Goto(p));
        }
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
            self.st.pending.clear();
            Ok(Flow::Pass)
        } else {
            self.st.pending = failed;
            Ok(Flow::Fail)
        }
    }

    /// Any user step: `status` pass or fail, `notes` for the step a
    /// failure goes back to.
    fn generic(&mut self, e: &Entry, extra: &[String]) -> Result<Flow> {
        self.kb_fetch(&e.step, e.kb);
        let mut feedback = self.st.pending.clone();
        feedback.extend(extra.iter().cloned());
        let req = self.entry_req(e, SCHEMA_GENERIC)?.feedback(feedback);
        let (r, _) = self.invoke::<GenericResult>(req)?;
        if let Some(p) = self.escalated(&r.common)? {
            return Ok(Flow::Goto(p));
        }
        if r.status.trim() == "pass" {
            self.st.pending.clear();
            self.log(format!("{}: pass", e.id));
            return Ok(Flow::Pass);
        }
        self.st.pending = if r.notes.is_empty() { vec![format!("{} failed: {}", e.id, r.common.summary.trim())] } else { r.notes.clone() };
        self.log(format!("{}: fail: {}", e.id, self.st.pending.join("; ")));
        Ok(Flow::Fail)
    }

    fn acceptance(&mut self) -> Result<Pos> {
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
        let entries = self.wf()?.entries.clone();
        let mut opts: Vec<String> = entries.iter().map(|e| format!("{}: {}", e.id, e.description)).collect();
        opts.push("Pause".into());
        let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
        let c = ui::choose("Where should it go back to?", &refs)?;
        let Some(back) = entries.get(c) else { return pause() };
        self.st.round += 1;
        self.st.build_pass = 0;
        // A new round: every loop counter starts again.
        self.st.loops.clear();
        self.st.loop_allowance.clear();
        self.st.sessions.clear();
        self.st.pending = vec![format!("Acceptance (round {}) sent back: {f}", self.st.round - 1)];
        self.st.decisions.push(format!("Acceptance round {} rejected: {f}", self.st.round - 1));
        self.log(format!("acceptance rejected, back to {}: {f}", back.id));
        Ok(Pos::Entry(c))
    }

    fn done(&mut self) -> Result<Pos> {
        self.log("accepted");
        let profile_in_repo = self.st.profile.as_ref().is_some_and(|p| git::relative(self.root(), p).is_some());
        if profile_in_repo && !self.st.profile_declined {
            let target = self.st.profile.clone().unwrap();
            let req = self.builtin_req("profile", SCHEMA_PROFILE).map(|r| {
                r.mode("update").var("profile_target", target.display().to_string()).var(
                    "mode_instructions",
                    "**Update mode**: this work is accepted. Add what it taught about the project (a new convention, a new \
                     module, a decision that applies beyond it), fix anything stale, move the \"Updated\" line. Change only \
                     what changed, and list your changes in the report.",
                )
            });
            if let Err(e) = req.and_then(|r| self.invoke::<ProfileResult>(r)) {
                ui::warn(&format!("profile update skipped: {e:#}"));
            } else {
                ui::info("The profile changed: review it with the rest of the diff.");
            }
        }
        if !self.st.env_started.is_empty() {
            ui::warn(&format!("Started for the tests during this work: {} (stop them if you don't need them)", self.st.env_started.join(", ")));
        }
        Ok(Pos::Done)
    }
}

const SCHEMA_PROFILE: &str = r#"{"summary": "", "asks": [], "escalate": null, "profile_path": "path written"}"#;
const SCHEMA_TRIAGE: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "workflow": "one of the workflow names listed above",
 "evidence": "what in the code makes it fit that workflow (and the knowledge-base pages that bear on it, with URLs)",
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
const SCHEMA_GENERIC: &str = r#"{"summary": "", "asks": [], "escalate": null,
 "status": "pass | fail",
 "notes": ["for fail: what is wrong, for the step it goes back to"]}"#;
