//! Engine tests: a scripted frontend answers the dialogs, a scripted runner
//! stands in for the agents, and each test works in its own temp git repo.
//! The expected sequences are the ones the engine before workflows took
//! (`Engine::run` matching on `Next`), traced from its code.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::config::{AgentConfig, OutputFormat, PromptVia, StepSetting};
use crate::ui::Frontend;

/// What the user does in the thread, built from the round it acts on.
type Ev = Box<dyn Fn(&Thread) -> ThreadEvent + Send>;

#[derive(Default)]
struct Script {
    /// What happened, in order: agent runs (`step` or `step:mode`) and
    /// dialogs (`? <title>`).
    seq: Mutex<Vec<String>>,
    warnings: Mutex<Vec<String>>,
    /// Agent results by `step:mode` or `step`, used once each.
    outputs: Mutex<HashMap<String, VecDeque<Value>>>,
    /// Dialog answers: the first whose key is in the title is used once.
    answers: Mutex<Vec<(String, usize)>>,
    /// The last prompt and agent per `step:mode`.
    prompts: Mutex<HashMap<String, (String, String)>>,
    /// Every run's `step:mode`, the args it resumed with, and the session
    /// id it got back (`s1`, `s2`, … in run order).
    runs: Mutex<Vec<(String, Vec<String>, String)>>,
    /// The next resumed run finds its session gone.
    lose_session: Mutex<bool>,
    /// Runs the user stops with Ctrl-C: `step:mode` (or `step`) and which
    /// of its runs, from 0.
    stop: Mutex<Vec<(String, usize)>>,
    /// Thread events, the dashboard's way: the first whose key is in the
    /// open round's first open card's title is used once. Without one, the
    /// round is settled with the dialogs (the default `settle`).
    events: Mutex<Vec<(String, Ev)>>,
    /// Whether each run (`step:mode`) was read-only, the last time it ran.
    readonly: Mutex<HashMap<String, bool>>,
    /// Each run's (`step:mode`) label, the last time it ran.
    labels: Mutex<HashMap<String, String>>,
    /// Set while `settle` runs: every dialog the engine raises must come
    /// through it, so the dashboard can show it as a card (T1).
    in_settle: std::sync::atomic::AtomicBool,
    /// Runs (`step:mode` or `step`) that fail once, as a crashed agent does.
    fail: Mutex<Vec<String>>,
    /// Dialogs raised outside `settle`; `H`'s drop fails the test on any.
    outside: Mutex<Vec<String>>,
}

impl Script {
    fn dialog(&self, title: &str) {
        if !self.in_settle.load(std::sync::atomic::Ordering::SeqCst) {
            self.outside.lock().unwrap().push(title.to_string());
        }
    }

    fn answer(&self, title: &str, default: Option<usize>) -> usize {
        let mut a = self.answers.lock().unwrap();
        if let Some(i) = a.iter().position(|(k, _)| title.contains(k.as_str())) {
            return a.remove(i).1;
        }
        default.unwrap_or_else(|| panic!("unscripted dialog: {title}"))
    }

    fn default_answer(title: &str) -> Option<usize> {
        let approve = ["Triage: approve?", "Design: approve?", "Diagnosis: which fix?", "Who gets the test environment"];
        (approve.iter().any(|t| title.starts_with(t)) || title.ends_with(": approve?")).then_some(0)
    }
}

struct FakeUi(Arc<Script>);

impl Frontend for FakeUi {
    fn step(&self, _: &str) {}
    fn info(&self, _: &str) {}
    fn warn(&self, text: &str) {
        self.0.warnings.lock().unwrap().push(text.to_string());
    }
    fn panel(&self, _: &str, _: &str) {}
    fn choose(&self, title: &str, _: &str, options: &[&str]) -> Result<usize> {
        self.0.dialog(title);
        self.0.seq.lock().unwrap().push(format!("? {title}"));
        let i = self.0.answer(title, Script::default_answer(title));
        assert!(i < options.len(), "{title}: answer {i} of {options:?}");
        Ok(i)
    }
    fn confirm(&self, title: &str, _: &str) -> Result<bool> {
        self.0.dialog(title);
        self.0.seq.lock().unwrap().push(format!("? {title}"));
        Ok(self.0.answer(title, Some(1)) == 1)
    }
    fn input(&self, _: &str) -> Result<String> {
        Ok(String::new())
    }
    fn multiline(&self, prompt: &str) -> Result<String> {
        self.0.dialog(prompt);
        Ok("not like that".into())
    }
    fn question(&self, _: &str, ask: &Ask) -> Result<String> {
        self.0.dialog(&ask.question);
        Ok(ask.recommendation.clone().or_else(|| ask.options.first().cloned()).unwrap_or_else(|| "yes".into()))
    }
    fn agent_started(&self, _: &str, _: &str) {}
    fn agent_line(&self, _: &str, _: &str) {}
    fn agent_finished(&self, _: &str, _: u64, _: bool, _: Option<crate::agent::Usage>) {}
    fn state(&self, _: &State) {}
    fn chat_read(&self) -> Option<String> {
        None
    }
    fn chat_message(&self, _: &str, _: &str, _: &str) {}
    fn chat_info(&self, _: &str, _: bool, _: usize, _: &crate::agent::Usage) {}
    fn chat_clear(&self) {}
    fn workflow_active(&self, _: bool) {}
    fn side_chat(&self) -> bool {
        false
    }
    fn close(&self, _: &str) {}
    fn settle(&self, t: &Thread) -> Result<ThreadEvent> {
        let title = t.open().and_then(|r| r.open_cards().next()).map(|c| c.title.clone()).unwrap_or_default();
        let ev = {
            let mut evs = self.0.events.lock().unwrap();
            evs.iter().position(|(k, _)| title.contains(k.as_str())).map(|i| evs.remove(i).1)
        };
        match ev {
            Some(f) => Ok(f(t)),
            None => {
                use std::sync::atomic::Ordering::SeqCst;
                self.0.in_settle.store(true, SeqCst);
                let r = ui::settle_with_dialogs(self, t);
                self.0.in_settle.store(false, SeqCst);
                r
            }
        }
    }
}

fn open_id(t: &Thread) -> String {
    t.open().expect("an open round").id.clone()
}

fn say(text: &'static str) -> Ev {
    Box::new(move |t| ThreadEvent::Say { round: open_id(t), text: text.into() })
}

fn settle(card: usize, pick: Option<usize>, text: &'static str, how: How) -> Ev {
    Box::new(move |t| ThreadEvent::Settle { round: open_id(t), card, pick, text: text.into(), how })
}

/// `Alt-Y`: the card's latest proposal.
fn accept(card: usize) -> Ev {
    Box::new(move |t| {
        let p = t.open().unwrap().proposal(card).expect("a proposal").clone();
        ThreadEvent::Settle { round: open_id(t), card, pick: p.option, text: p.answer, how: How::Proposal }
    })
}

fn default_output(step: &str) -> Value {
    match step {
        "triage" => json!({"workflow": "feature", "criteria": ["it works"]}),
        "environment" => json!({"ok": true}),
        "design" => json!({"design_doc": "docs/x.md", "criteria": ["it works"]}),
        "diagnose" => json!({"test": "t", "options": [{"name": "minimal", "description": "d"}], "recommendation": "minimal"}),
        "profile" | "implement" | "test" | "review" | "firedrill" => json!({}),
        _ => json!({"status": "pass"}),
    }
}

struct H {
    script: Arc<Script>,
    repo: tempfile::TempDir,
}

const ACCEPT: &str = "? Acceptance: req: is the work done correctly?";

fn git(root: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git").current_dir(root).args(args).output().unwrap().status.success();
    assert!(ok, "git {args:?}");
}

impl H {
    fn new() -> H {
        let script = Arc::new(Script::default());
        ui::set_test_frontend(Box::leak(Box::new(FakeUi(script.clone()))));
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q"]);
        std::fs::create_dir_all(root.join(".scarn")).unwrap();
        std::fs::write(root.join(".scarn/profile.md"), "# profile\n").unwrap();
        std::fs::write(root.join("README.md"), "hi\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
        std::fs::create_dir_all(project_dir(root)).unwrap();
        std::fs::write(project_dir(root).join("env.json"), r#"{"who":"the user"}"#).unwrap();
        H { script, repo }
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    /// A file in the repo layer (`.scarn/...`).
    fn file(&self, rel: &str, text: &str) {
        let p = self.root().join(".scarn").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn out(&self, key: &str, v: Value) -> &H {
        self.script.outputs.lock().unwrap().entry(key.into()).or_default().push_back(v);
        self
    }

    fn answer(&self, title: &str, i: usize) -> &H {
        self.script.answers.lock().unwrap().push((title.into(), i));
        self
    }

    /// The user acts on the card titled `key` in the thread.
    fn event(&self, key: &str, ev: Ev) -> &H {
        self.script.events.lock().unwrap().push((key.into(), ev));
        self
    }

    fn state(&self) -> State {
        State {
            slug: format!("t-{}", self.root().file_name().unwrap().to_string_lossy()),
            request: "req".into(),
            project: self.root().to_path_buf(),
            start: crate::git::head(self.root()).unwrap(),
            round: 1,
            ..Default::default()
        }
    }

    fn cfg(&self) -> Config {
        let mut cfg = Config::load(None).unwrap();
        cfg.kb.enabled = false;
        let fake = |caps: Vec<String>| AgentConfig {
            command: "true".into(),
            args: vec![],
            readonly_args: None,
            prompt_via: PromptVia::Stdin,
            output: OutputFormat::Text,
            usage: None,
            resume: None,
            chat_args: vec![],
            capabilities: caps,
            env: Default::default(),
        };
        cfg.agents.insert("fake".into(), fake(vec!["browser".into()]));
        cfg.agents.insert("other".into(), fake(vec![]));
        cfg.default_agent = "fake".into();
        cfg
    }

    fn engine(&self, st: State) -> Engine {
        self.engine_with(self.cfg(), st)
    }

    fn engine_with(&self, cfg: Config, st: State) -> Engine {
        let script = self.script.clone();
        let runner = move |p: &Prepared| -> Result<RunOutput> {
            let key = if p.mode.is_empty() { p.step.clone() } else { format!("{}:{}", p.step, p.mode) };
            script.seq.lock().unwrap().push(key.clone());
            let session = {
                let mut runs = script.runs.lock().unwrap();
                let id = format!("s{}", runs.len() + 1);
                runs.push((key.clone(), p.extra_args.clone(), id.clone()));
                id
            };
            if !p.extra_args.is_empty() && std::mem::take(&mut *script.lose_session.lock().unwrap()) {
                return Err(anyhow::anyhow!("No conversation found").context(NoSession));
            }
            let nth = script.runs.lock().unwrap().iter().filter(|r| r.0 == key).count() - 1;
            if script.stop.lock().unwrap().iter().any(|(k, n)| (*k == key || *k == p.step) && *n == nth) {
                return Err(agent::Stopped.into());
            }
            {
                let mut fail = script.fail.lock().unwrap();
                if let Some(i) = fail.iter().position(|k| *k == key || *k == p.step) {
                    fail.remove(i);
                    return Err(anyhow::anyhow!("exit status 1"));
                }
            }
            script.prompts.lock().unwrap().insert(key.clone(), (p.prompt.clone(), p.agent_name.clone()));
            script.readonly.lock().unwrap().insert(key.clone(), p.readonly);
            script.labels.lock().unwrap().insert(key.clone(), p.name.clone());
            let mut outs = script.outputs.lock().unwrap();
            let v = [key.as_str(), p.step.as_str()]
                .iter()
                .find_map(|k| outs.get_mut(*k).and_then(|q| q.pop_front()))
                .unwrap_or_else(|| default_output(&p.step));
            Ok(RunOutput { report: format!("report\n```json\n{v}\n```\n"), session_id: Some(session), usage: None })
        };
        let layers = Layers { repo: Some(self.root().join(".scarn")), global: None };
        Engine::with(cfg, st, layers, Box::new(runner))
    }

    /// Runs new work from the start; returns the engine to look at.
    fn run(&self) -> (Outcome, Engine) {
        let mut e = self.engine(self.state());
        let o = e.run().unwrap();
        (o, e)
    }

    /// The sequence, with the final check's parallel pair as `final`.
    fn seq(&self) -> Vec<String> {
        let raw = std::mem::take(&mut *self.script.seq.lock().unwrap());
        let mut out = vec![];
        let mut i = 0;
        while i < raw.len() {
            let pair = raw.get(i + 1).map(|n| [raw[i].as_str(), n.as_str()]);
            if matches!(pair, Some(["test:final", "review:final"]) | Some(["review:final", "test:final"])) {
                out.push("final".to_string());
                i += 2;
            } else {
                // A workflow with only one of them runs it alone.
                out.push(if raw[i].ends_with(":final") { "final".to_string() } else { raw[i].clone() });
                i += 1;
            }
        }
        out
    }

    /// The runs of `key`: the args each resumed with.
    fn resumed(&self, key: &str) -> Vec<Vec<String>> {
        self.script.runs.lock().unwrap().iter().filter(|r| r.0 == key).map(|r| r.1.clone()).collect()
    }

    /// A config whose fake agent can resume sessions, as Claude's preset does.
    fn resuming_cfg(&self) -> Config {
        let mut cfg = self.cfg();
        cfg.agents.get_mut("fake").unwrap().resume = Some(v(&["--resume", "{session_id}"]));
        cfg
    }

    fn prompt(&self, key: &str) -> (String, String) {
        self.script.prompts.lock().unwrap().get(key).cloned().unwrap_or_else(|| panic!("{key} didn't run"))
    }
}

/// Every engine test also checks that no dialog came past the thread: in
/// the dashboard, each one is a card and none is a popup (T1, T2).
impl Drop for H {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let outside = self.script.outside.lock().unwrap();
            assert!(outside.is_empty(), "dialogs raised outside `settle`: {outside:?}");
        }
    }
}

fn v(s: &[&str]) -> Vec<String> {
    s.iter().map(|x| x.to_string()).collect()
}

/// The part every shipped workflow shares, from implement to the end.
fn tail() -> Vec<&'static str> {
    vec!["implement", "test:area", "review:pass", "final", ACCEPT, "profile:update"]
}

fn with_head(head: &[&'static str], rest: Vec<&'static str>) -> Vec<String> {
    let mut all = vec!["triage", "? Triage: approve?", "environment"];
    all.extend_from_slice(head);
    all.extend(rest);
    v(&all)
}

#[test]
fn unnumber_drops_the_agents_own_numbering() {
    let mut c: Vec<String> = ["1. a", " 2) b", "10. c", "no number", "2026 was a year", "3.5 stays"].map(String::from).to_vec();
    unnumber(&mut c);
    assert_eq!(c, ["a", "b", "c", "no number", "2026 was a year", "3.5 stays"]);
}

// -------------------------------------------- 1. the shipped workflows

#[test]
fn feature_happy_path_gates_design_only() {
    let h = H::new();
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Done));
    assert_eq!(h.seq(), with_head(&["design", "? Design: approve?"], tail()));
    assert_eq!(e.st.workflow.as_ref().unwrap().name, "feature");
    assert_eq!(e.st.at, Pos::Done);
    assert_eq!(e.st.build_pass, 1);
}

#[test]
fn bug_happy_path_gates_diagnose_only() {
    let h = H::new();
    h.out("triage", json!({"workflow": "bug"}));
    let (_, e) = h.run();
    assert_eq!(h.seq(), with_head(&["diagnose", "? Diagnosis: which fix?"], tail()));
    assert!(e.st.diagnosis.as_ref().unwrap().contains("Chosen fix: minimal"));
    assert_eq!(e.st.proof[0].criterion, "the reported bug no longer happens");
}

#[test]
fn refactor_pins_first_and_small_goes_straight_to_the_loop() {
    let h = H::new();
    h.out("triage", json!({"workflow": "refactor"}));
    h.run();
    assert_eq!(h.seq(), with_head(&["test:pin"], tail()));

    let h = H::new();
    h.out("triage", json!({"workflow": "small"}));
    h.run();
    assert_eq!(h.seq(), with_head(&[], tail()));
}

#[test]
fn a_test_failure_and_a_review_fix_go_back_to_implement() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"}))
        .out("test:area", json!({"code_failures": ["t1 fails"]}))
        .out("review:pass", json!({"fixes": [{"file": "a.rs", "problem": "p", "fix": "f"}]}));
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        with_head(
            &["implement", "test:area", "implement", "test:area", "review:pass", "implement", "test:area", "review:pass"],
            vec!["final", ACCEPT, "profile:update"]
        )
    );
    assert_eq!(e.st.build_pass, 3);
    // The failure reached implement as what to address.
    assert!(h.prompt("implement").0.contains("What to address in this run"));
}

#[test]
fn a_final_check_failure_and_a_firedrill_failure_go_back_to_implement() {
    let h = H::new();
    let manual = json!({"proof": [{"criterion": "looks right", "kind": "manual", "evidence": "open it"}]});
    h.out("triage", json!({"workflow": "small"}))
        .out("test:area", manual)
        .out("test:final", json!({"code_failures": ["late failure"]}))
        .out("firedrill", json!({"checks": [{"criterion": "looks right", "ok": false, "note": "wrong colour"}]}));
    let (_, e) = h.run();
    let drill = "? Manual checks: let the agent launch the app (servers, test data, a browser) to check these?";
    assert_eq!(
        h.seq(),
        with_head(
            &["implement", "test:area", "review:pass", "final", "implement", "test:area", "review:pass", "final", drill, "firedrill"],
            vec!["implement", "test:area", "review:pass", "final", drill, "firedrill", ACCEPT, "profile:update"]
        )
    );
    assert!(e.st.proof[0].checked.starts_with('❌'), "{:?}", e.st.proof);
}

#[test]
fn env_down_detours_through_environment_and_returns() {
    let h = H::new();
    let down = json!({"env_down": [{"what": "db", "check": "pg_isready", "start_command": "x"}]});
    h.out("triage", json!({"workflow": "small"})).out("test:area", down.clone()).out("test:final", down);
    h.run();
    assert_eq!(
        h.seq(),
        with_head(
            &["implement", "test:area", "environment", "test:area", "review:pass"],
            vec!["final", "environment", "final", ACCEPT, "profile:update"]
        )
    );
}

#[test]
fn a_pin_failure_reruns_pin() {
    let h = H::new();
    h.out("triage", json!({"workflow": "refactor"})).out("test:pin", json!({"code_failures": ["pinned fails"]}));
    let (_, e) = h.run();
    assert_eq!(h.seq(), with_head(&["test:pin", "test:pin"], tail()));
    assert!(h.script.warnings.lock().unwrap().iter().any(|w| w.starts_with("Pinned tests fail")));
    assert_eq!(e.st.loops.get("pin→pin"), Some(&1));
}

#[test]
fn an_acceptance_rejection_goes_back_to_the_chosen_entry_in_a_new_round() {
    let h = H::new();
    h.answer("Acceptance", 0).answer("Where should it go back to?", 2);
    let (_, e) = h.run();
    let mut want = with_head(&["design", "? Design: approve?", "implement", "test:area", "review:pass", "final", ACCEPT, "? Where should it go back to?"], vec![]);
    want.extend(v(&["test:area", "review:pass", "final", ACCEPT, "profile:update"]));
    assert_eq!(h.seq(), want);
    assert_eq!(e.st.round, 2);
    assert_eq!(e.st.build_pass, 0, "the new round starts its passes again");
    assert!(e.st.decisions.iter().any(|d| d.starts_with("Acceptance round 1 rejected")));
}

// ------------------------------------------------- 6. limits and on_max

const LIMITED: &str = "description: limits\nsteps:\n  - design:\n      gate: true\n  - implement\n  - test:\n      on_fail: implement\n      max: 1\n      on_max: ON_MAX\n";

fn limited(h: &H, on_max: &str) {
    h.file("workflows/lim.yaml", &LIMITED.replace("ON_MAX", on_max));
    h.out("triage", json!({"workflow": "lim"}));
}

fn fail_tests(h: &H, n: usize) {
    for _ in 0..n {
        h.out("test:area", json!({"code_failures": ["still red"]}));
    }
}

const LIMIT: &str = "? test → implement: limit reached";

#[test]
fn ask_allows_more_iterations_then_accepts() {
    let h = H::new();
    limited(&h, "ask");
    fail_tests(&h, 3);
    h.answer("limit reached", 0).answer("limit reached", 1);
    let (_, e) = h.run();
    let loop_ = ["implement", "test:area"];
    let mut want = with_head(&["design", "? Design: approve?"], vec![]);
    want.extend(v(&loop_));
    want.extend(v(&loop_));
    want.push(LIMIT.into());
    want.extend(v(&loop_));
    want.push(LIMIT.into());
    want.extend(v(&["final", ACCEPT, "profile:update"]));
    assert_eq!(h.seq(), want);
    assert_eq!(e.st.loop_allowance.get("test→implement"), Some(&1));
    assert!(e.st.decisions.iter().any(|d| d.contains("accepted it as is") && d.contains("still red")));
}

/// Allowing more gives the edge `max` more runs, not one.
#[test]
fn allowing_more_gives_the_edge_max_more_runs() {
    let h = H::new();
    h.file("workflows/lim2.yaml", &LIMITED.replace("max: 1", "max: 2").replace("ON_MAX", "ask"));
    h.out("triage", json!({"workflow": "lim2"}));
    fail_tests(&h, 5);
    h.answer("limit reached", 0).answer("limit reached", 1);
    let (_, e) = h.run();
    let lim = "? test → implement: limit reached";
    let mut want = with_head(&["design", "? Design: approve?"], vec![]);
    for _ in 0..3 {
        want.extend(v(&["implement", "test:area"]));
    }
    want.push(lim.into());
    for _ in 0..2 {
        want.extend(v(&["implement", "test:area"]));
    }
    want.push(lim.into());
    want.extend(v(&["final", ACCEPT, "profile:update"]));
    assert_eq!(h.seq(), want);
    assert_eq!(e.st.loops.get("test→implement"), Some(&4));
}

#[test]
fn ask_can_go_back_to_an_earlier_gated_entry() {
    let h = H::new();
    limited(&h, "ask");
    fail_tests(&h, 2);
    h.answer("limit reached", 2);
    let (_, e) = h.run();
    let mut want = with_head(&["design", "? Design: approve?", "implement", "test:area", "implement", "test:area", LIMIT], vec![]);
    want.extend(v(&["design", "? Design: approve?", "implement", "test:area", "final", ACCEPT, "profile:update"]));
    assert_eq!(h.seq(), want);
    assert!(e.st.decisions.iter().any(|d| d == "test→implement limit reached: back to design"));
}

#[test]
fn ask_can_pause_and_resume_asks_again() {
    let h = H::new();
    limited(&h, "ask");
    fail_tests(&h, 2);
    h.answer("limit reached", 3);
    let mut e = h.engine(h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    assert!(e.st.held.is_some());
    h.seq();
    // Resume: the dialog comes first, before anything runs.
    h.answer("limit reached", 1);
    let mut e = h.engine(e.st.clone());
    e.run().unwrap();
    assert_eq!(h.seq(), v(&[LIMIT, "final", ACCEPT, "profile:update"]));
}

#[test]
fn continue_goes_on_and_stop_pauses() {
    let h = H::new();
    limited(&h, "continue");
    fail_tests(&h, 2);
    let (_, e) = h.run();
    assert_eq!(h.seq(), with_head(&["design", "? Design: approve?", "implement", "test:area", "implement", "test:area"], vec!["final", ACCEPT, "profile:update"]));
    assert!(e.st.pending.is_empty());

    let h = H::new();
    limited(&h, "stop");
    fail_tests(&h, 2);
    let mut e = h.engine(h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    assert_eq!(e.st.held.map(|x| (x.from, x.to)), Some((2, 1)));
    assert!(!h.seq().iter().any(|s| s.contains("limit reached")), "stop doesn't ask");
    h.answer("limit reached", 1);
    h.engine(e.st.clone()).run().unwrap();
    assert_eq!(h.seq()[0], LIMIT, "on resume scarn asks");
}

#[test]
fn a_new_round_resets_the_loop_counters() {
    let h = H::new();
    limited(&h, "ask");
    fail_tests(&h, 1);
    h.answer("Acceptance", 0).answer("Where should it go back to?", 1);
    // Round 1 passes on the second try; round 2 fails once more: allowed
    // again, no limit dialog.
    h.out("test:area", json!({}));
    h.out("test:area", json!({"code_failures": ["red again"]}));
    let (_, e) = h.run();
    assert!(!h.seq().iter().any(|s| s.contains("limit reached")));
    assert_eq!(e.st.round, 2);
    assert_eq!(e.st.loops.get("test→implement"), Some(&1));
}

// ---------------------------------------------------------- 7. gates

#[test]
fn only_gated_entries_stop() {
    let h = H::new();
    h.file("workflows/open.yaml", "description: d\nsteps:\n  - design\n  - implement:\n      gate: true\n  - test\n");
    h.out("triage", json!({"workflow": "open"}));
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        with_head(&["design", "implement", "? implement: approve?", "test:area", "final", ACCEPT, "profile:update"], vec![])
    );
    assert_eq!(e.st.design_doc.as_deref(), Some("docs/x.md"), "an ungated design approves on its own");
}

// -------------------------------------------------- 8. a generic step

const CHECK: &str = "---\ndescription: Checks the docs.\nresult: generic\n---\nCheck the docs for {{request}}.\n";

#[test]
fn a_generic_step_passes_fails_back_and_asks() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file("workflows/docs.yaml", "description: d\nsteps:\n  - implement\n  - docs_check:\n      on_fail: implement\n");
    h.out("triage", json!({"workflow": "docs"}))
        .out("docs_check", json!({"status": "fail", "notes": ["README misses the flag"]}))
        .out("docs_check", json!({"asks": [{"question": "Which section?", "options": ["Usage"]}]}))
        .out("docs_check", json!({"status": "maybe"}))
        .answer("Couldn't read the step's result", 0);
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        v(&[
            "triage", "? Triage: approve?", "implement", "docs_check", "implement", "docs_check", "docs_check",
            "? Couldn't read the step's result", "docs_check", ACCEPT, "profile:update"
        ])
    );
    assert!(h.prompt("implement").0.contains("- README misses the flag"), "notes are the target's feedback");
    assert!(h.prompt("docs_check").0.contains("Check the docs for req."), "the body is rendered");
    assert!(e.st.decisions.iter().any(|d| d == "Which section? → Usage"));
}

#[test]
fn a_failure_sent_to_test_reaches_it_as_feedback() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file("workflows/tback.yaml", "description: d\nsteps:\n  - implement\n  - test\n  - docs_check:\n      on_fail: test\n");
    h.out("triage", json!({"workflow": "tback"})).out("docs_check", json!({"status": "fail", "notes": ["no test for the flag"]}));
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        with_head(&["implement", "test:area", "final", "docs_check", "test:area", "final", "docs_check", ACCEPT, "profile:update"], vec![])
    );
    let p = h.prompt("test:area").0;
    let at = p.find("What to address in this run").expect("the rerun has feedback");
    assert!(p[at..].contains("- no test for the flag"), "the notes are the test's feedback");
    assert!(e.st.pending.is_empty());
}

#[test]
fn a_failure_sent_to_firedrill_reaches_it_as_feedback() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file("workflows/fback.yaml", "description: d\nsteps:\n  - implement\n  - test\n  - firedrill\n  - docs_check:\n      on_fail: firedrill\n");
    let manual = json!({"proof": [{"criterion": "looks right", "kind": "manual", "evidence": "open it"}]});
    h.out("triage", json!({"workflow": "fback"}))
        .out("test:area", manual)
        .out("docs_check", json!({"status": "fail", "notes": ["screenshot the empty state too"]}));
    let (_, e) = h.run();
    let drill = "? Manual checks: let the agent launch the app (servers, test data, a browser) to check these?";
    assert_eq!(
        h.seq(),
        with_head(&["implement", "test:area", "final", drill, "firedrill", "docs_check", drill, "firedrill", "docs_check", ACCEPT, "profile:update"], vec![])
    );
    let p = h.prompt("firedrill").0;
    let at = p.find("What to address in this run").expect("the rerun has feedback");
    assert!(p[at..].contains("- screenshot the empty state too"), "the notes are the firedrill's feedback");
    assert!(e.st.pending.is_empty());
}

#[test]
fn a_generic_failure_without_on_fail_asks() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file("workflows/docs.yaml", "description: d\nsteps:\n  - docs_check\n  - implement\n");
    h.out("triage", json!({"workflow": "docs"}))
        .out("docs_check", json!({"status": "fail", "notes": ["n1"]}))
        .out("docs_check", json!({"status": "fail", "notes": ["n2"]}))
        .answer("docs_check failed", 0)
        .answer("docs_check failed", 1);
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        v(&["triage", "? Triage: approve?", "docs_check", "? docs_check failed", "docs_check", "? docs_check failed", "implement", ACCEPT, "profile:update"])
    );
    assert!(e.st.decisions.iter().any(|d| d.contains("docs_check failed") && d.contains("n2")));
}

// ---------------------------------------------------- 9. the final check

#[test]
fn the_final_check_follows_the_later_of_test_and_review_with_their_options() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file(
        "workflows/rev.yaml",
        "description: d\nsteps:\n  - implement\n  - review:\n      agent: other\n      on_fail: implement\n  - test:\n      on_fail: review\n  - docs_check\n",
    );
    h.out("triage", json!({"workflow": "rev"}));
    h.run();
    assert_eq!(
        h.seq(),
        with_head(&["implement", "review:pass", "test:area", "final", "docs_check", ACCEPT, "profile:update"], vec![])
    );
    assert_eq!(h.prompt("review:final").1, "other");
    assert_eq!(h.prompt("test:final").1, "fake");
}

#[test]
fn both_failing_in_the_final_check_go_to_the_earlier_target() {
    let h = H::new();
    h.file("workflows/two.yaml", "description: d\nsteps:\n  - implement\n  - test:\n      on_fail: implement\n  - review:\n      on_fail: test\n");
    h.out("triage", json!({"workflow": "two"}))
        .out("test:final", json!({"code_failures": ["f"]}))
        .out("review:final", json!({"fixes": [{"file": "a", "problem": "b", "fix": "c"}]}));
    let (_, e) = h.run();
    assert_eq!(
        h.seq(),
        with_head(&["implement", "test:area", "review:pass", "final", "implement", "test:area", "review:pass", "final", ACCEPT, "profile:update"], vec![])
    );
    assert_eq!(e.st.loops.get("test→implement"), Some(&1));

    // Only review fails: its own target.
    let h = H::new();
    h.file("workflows/two.yaml", "description: d\nsteps:\n  - implement\n  - test:\n      on_fail: implement\n  - review:\n      on_fail: test\n");
    h.out("triage", json!({"workflow": "two"})).out("review:final", json!({"fixes": [{"file": "a", "problem": "b", "fix": "c"}]}));
    h.run();
    assert_eq!(h.seq(), with_head(&["implement", "test:area", "review:pass", "final", "test:area", "review:pass", "final", ACCEPT, "profile:update"], vec![]));
}

#[test]
fn no_test_and_no_review_means_no_final_check_and_no_environment() {
    let h = H::new();
    h.file("steps/docs_check.md", CHECK);
    h.file("workflows/docs.yaml", "description: d\nsteps:\n  - implement\n  - docs_check\n  - acceptance\n");
    h.out("triage", json!({"workflow": "docs"}));
    h.run();
    assert_eq!(h.seq(), v(&["triage", "? Triage: approve?", "implement", "docs_check", ACCEPT, "profile:update"]));
}

// ------------------------------------------------------------ 10. triage

#[test]
fn triage_lists_the_workflows_that_load_and_saves_the_choice() {
    let h = H::new();
    h.file("workflows/docs.yaml", "description: Docs only.\nwhen: Only docs change.\nsteps:\n  - implement\n");
    h.file("workflows/kaputt.yaml", "description: b\nsteps:\n  - nosuchstep\n");
    h.out("triage", json!({"workflow": "docs"}));
    let (_, e) = h.run();
    let prompt = h.prompt("triage").0;
    assert!(prompt.contains("- **feature**: New behaviour"), "{prompt}");
    assert!(prompt.contains("- **docs**: Docs only. When: Only docs change."));
    assert!(!prompt.contains("kaputt"));
    assert!(h.script.warnings.lock().unwrap().iter().any(|w| w.contains("kaputt.yaml")));
    let w = e.st.workflow.as_ref().unwrap();
    assert_eq!((w.name.as_str(), w.entries.len()), ("docs", 1));
    // Saved: state.json has it.
    let saved = State::load(&e.st.dir()).unwrap();
    assert_eq!(saved.workflow.as_ref().unwrap().name, "docs");
}

#[test]
fn an_unknown_workflow_name_makes_the_user_pick_and_change_switches_it() {
    let h = H::new();
    h.out("triage", json!({"workflow": "nonsense"})).answer("Workflow:", 3);
    let (_, e) = h.run();
    assert_eq!(e.st.workflow.as_ref().unwrap().name, "small");
    assert!(h.seq().contains(&"? Workflow:".to_string()));

    let h = H::new();
    h.answer("Triage: approve?", 1).answer("Workflow:", 1);
    let (_, e) = h.run();
    assert_eq!(e.st.workflow.as_ref().unwrap().name, "bug");
    assert!(e.st.decisions.contains(&"Workflow set by the user: bug".to_string()));
}

// ------------------------------------------------- 11. frozen workflows

#[test]
fn resume_uses_the_frozen_workflow_after_its_file_changed() {
    let h = H::new();
    h.file("workflows/mine.yaml", "description: d\nsteps:\n  - implement:\n      gate: true\n  - test\n");
    h.out("triage", json!({"workflow": "mine"})).answer("implement: approve?", 2);
    let mut e = h.engine(h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    h.file("workflows/mine.yaml", "description: d\nsteps:\n  - implement\n");
    h.seq();
    let st = State::load(&e.st.dir()).unwrap();
    h.engine(st).run().unwrap();
    assert_eq!(h.seq(), v(&["implement", "? implement: approve?", "test:area", "final", ACCEPT, "profile:update"]));
}

// ----------------------------------------- 2. a step body wrapped by common

#[test]
fn a_repo_step_file_is_rendered_inside_common() {
    let h = H::new();
    h.file("steps/review.md", "---\ndescription: Mine.\nresult: review\n---\nMY REVIEW in {{mode}} mode from {{from}}\n");
    h.out("triage", json!({"workflow": "small"}));
    h.run();
    let (p, _) = h.prompt("review:pass");
    let start = crate::git::head(h.root()).unwrap();
    assert!(p.starts_with("You are running one step of a software workflow driven by **scarn**"), "{p}");
    assert!(p.contains(&format!("MY REVIEW in pass mode from {start}")));
    assert!(p.contains("## How to finish") && p.contains("\"verdict\": \"clean | fix | ask\""));
}

// ------------------------------------------- tools block (docs/tools.md TL6)

#[test]
fn every_step_is_told_its_tools_and_read_only_steps_only_readonly_ones() {
    let h = H::new();
    h.file("tools/db.md", "---\ndescription: Query the dev database.\nrun: ./db.sh\nusage: '\"<sql>\"'\nreadonly: true\n---\n");
    h.file("tools/deploy.md", "---\ndescription: Deploy to dev.\nrun: ./deploy.sh\n---\n");
    h.out("triage", json!({"workflow": "small"}));
    h.run();
    let p = h.prompt("implement").0;
    assert!(p.contains("## Tools scarn provides"), "{p}");
    // `H` sets `[kb] enabled = false`: that turns the `kb` tool off too.
    assert!(!p.contains("scarn kb"), "{p}");
    assert!(p.contains("- `scarn tools run db \"<sql>\"`: Query the dev database.") && p.contains("- `scarn tools run deploy`: Deploy to dev."), "{p}");
    for step in ["review:pass", "triage", "test:area"] {
        let (p, ro) = (h.prompt(step).0, h.script.readonly.lock().unwrap()[step]);
        assert!(p.contains("## Tools scarn provides") && p.contains("scarn tools run db"), "{step}: {p}");
        assert_eq!(p.contains("scarn tools run deploy"), !ro, "{step}: read-only {ro}");
    }
    assert!(h.script.readonly.lock().unwrap()["review:pass"], "review runs read-only");
}

#[test]
fn without_tools_a_step_gets_no_tools_heading() {
    let h = H::new();
    let mut cfg = h.cfg();
    cfg.kb.sources.insert("x".into(), crate::config::KbSource { url: Some("http://x".into()), enabled: false, ..Default::default() });
    h.out("triage", json!({"workflow": "small"}));
    h.engine_with(cfg, h.state()).run().unwrap();
    for step in ["triage", "implement", "review:pass"] {
        assert!(!h.prompt(step).0.contains("Tools scarn provides"), "{step}");
    }
}

#[test]
fn escalation_offers_the_other_workflows() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"}))
        .out("implement", json!({"escalate": "needs a new endpoint"}))
        .answer("Bigger than its route", 0);
    let (_, e) = h.run();
    let seq = h.seq();
    assert_eq!(&seq[..6], &v(&["triage", "? Triage: approve?", "environment", "implement", "? Bigger than its route", "design"])[..]);
    assert_eq!(e.st.workflow.as_ref().unwrap().name, "feature");
}

// ------------------------------------------- implement's kept session

/// Runs the small workflow with a resuming agent: test fails once, review
/// has one fix, so implement runs three times.
fn three_build_passes(h: &H) -> Engine {
    three_build_passes_with(h, h.resuming_cfg())
}

fn three_build_passes_with(h: &H, cfg: Config) -> Engine {
    h.out("triage", json!({"workflow": "small"}))
        .out("test:area", json!({"code_failures": ["t1 fails"]}))
        .out("review:pass", json!({"fixes": [{"file": "a.rs", "problem": "p", "fix": "f"}]}));
    let mut e = h.engine_with(cfg, h.state());
    e.run().unwrap();
    e
}

fn session_of(h: &H, nth_run_of: (&str, usize)) -> String {
    let runs = h.script.runs.lock().unwrap();
    runs.iter().filter(|r| r.0 == nth_run_of.0).nth(nth_run_of.1).unwrap().2.clone()
}

#[test]
fn implement_continues_its_session_across_build_passes() {
    let h = H::new();
    let e = three_build_passes(&h);
    let first = session_of(&h, ("implement", 0));
    let second = session_of(&h, ("implement", 1));
    assert_eq!(h.resumed("implement"), vec![vec![], v(&["--resume", &first]), v(&["--resume", &second])]);
    assert!(h.prompt("implement").0.contains("This session did the previous run of this step"));
    // Only implement keeps a session: test and review start fresh every time.
    for key in ["triage", "test:area", "review:pass", "test:final", "review:final"] {
        assert!(h.resumed(key).iter().all(|a| a.is_empty()), "{key} resumed");
    }
    assert_eq!(e.st.sessions["implement"], Session { agent: "fake".into(), id: session_of(&h, ("implement", 2)) });
}

#[test]
fn an_agent_without_resume_always_starts_fresh() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"})).out("test:area", json!({"code_failures": ["t1 fails"]}));
    h.run();
    assert_eq!(h.resumed("implement"), vec![Vec::<String>::new(), vec![]]);
    assert!(!h.prompt("implement").0.contains("This session did the previous run"));
}

#[test]
fn a_lost_session_falls_back_to_a_fresh_one() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"})).out("test:area", json!({"code_failures": ["t1 fails"]}));
    *h.script.lose_session.lock().unwrap() = true;
    let mut e = h.engine_with(h.resuming_cfg(), h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    let first = session_of(&h, ("implement", 0));
    // Pass 2 tried the kept session, found it gone and ran fresh, without asking.
    assert_eq!(h.resumed("implement"), vec![vec![], v(&["--resume", &first]), vec![]]);
    assert!(h.script.warnings.lock().unwrap().iter().any(|w| w.contains("couldn't continue its earlier session")));
    assert_eq!(e.st.sessions["implement"].id, session_of(&h, ("implement", 2)));
}

/// `h`'s config with the built-in pi preset as its default agent (the
/// runner is faked, so pi itself never runs).
fn pi_cfg(h: &H) -> Config {
    let mut cfg = h.cfg();
    let pi = cfg.agents["pi"].clone();
    cfg.agents.insert("fake".into(), pi);
    cfg
}

#[test]
fn a_pi_step_continues_its_session_and_review_runs_read_only() {
    let h = H::new();
    let e = three_build_passes_with(&h, pi_cfg(&h));
    let first = session_of(&h, ("implement", 0));
    let second = session_of(&h, ("implement", 1));
    assert_eq!(h.resumed("implement"), vec![vec![], v(&["--session", &first]), v(&["--session", &second])]);
    assert_eq!(e.st.sessions["implement"].id, session_of(&h, ("implement", 2)));
    let ro = h.script.readonly.lock().unwrap().clone();
    assert_eq!((ro["implement"], ro["review:pass"]), (false, true), "review gets pi's readonly_args, implement its args");
}

#[test]
fn a_lost_pi_session_falls_back_to_a_fresh_one() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"})).out("test:area", json!({"code_failures": ["t1 fails"]}));
    *h.script.lose_session.lock().unwrap() = true;
    let mut e = h.engine_with(pi_cfg(&h), h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    let first = session_of(&h, ("implement", 0));
    assert_eq!(h.resumed("implement"), vec![vec![], v(&["--session", &first]), vec![]]);
    assert!(h.script.warnings.lock().unwrap().iter().any(|w| w.contains("couldn't continue its earlier session")));
}

#[test]
fn a_new_round_starts_implement_fresh() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"}));
    h.answer("Acceptance", 0).answer("Where should it go back to?", 0);
    let mut e = h.engine_with(h.resuming_cfg(), h.state());
    e.run().unwrap();
    assert_eq!(e.st.round, 2);
    assert_eq!(h.resumed("implement"), vec![Vec::<String>::new(), vec![]], "round 2's implement didn't resume round 1's");
}

// ---------------------------------------------------- Ctrl-C stops a run

#[test]
fn a_stopped_step_pauses_and_resume_runs_it_again() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"})).out("test:area", json!({"code_failures": ["t1 fails"]}));
    // Pass 2's implement, which resumes pass 1's session, is stopped.
    h.script.stop.lock().unwrap().push(("implement".into(), 1));
    let mut e = h.engine_with(h.resuming_cfg(), h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    assert_eq!(h.seq(), with_head(&["implement", "test:area", "implement"], vec![]), "no \"The agent failed\" dialog");
    assert!(e.st.log.iter().any(|l| l.ends_with("implement stopped by the user: paused")), "{:?}", e.st.log);
    assert!(!e.st.sessions.contains_key("implement"), "the stopped run's session is dropped");
    assert_eq!(e.st.at, Pos::Entry(0), "still at implement");
    assert_eq!(State::load(&e.st.dir()).unwrap().at, Pos::Entry(0), "saved there");
    // Resuming runs implement again, in a fresh session.
    let mut e = h.engine_with(h.resuming_cfg(), e.st.clone());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    assert_eq!(h.seq()[0], "implement");
    assert_eq!(h.resumed("implement").last(), Some(&vec![]));
}

#[test]
fn a_stopped_final_check_pauses_without_running_either_again() {
    for stopped in ["test:final", "review:final"] {
        let h = H::new();
        h.out("triage", json!({"workflow": "small"}));
        h.script.stop.lock().unwrap().push((stopped.into(), 0));
        let mut e = h.engine(h.state());
        assert!(matches!(e.run().unwrap(), Outcome::Paused), "{stopped}");
        assert_eq!(h.seq(), with_head(&["implement", "test:area", "review:pass", "final"], vec![]), "{stopped}");
        assert!(e.st.log.iter().any(|l| l.ends_with("final check stopped by the user: paused")), "{stopped}: {:?}", e.st.log);
        assert_eq!(e.st.at, Pos::Final, "{stopped}");
    }
}

// ---------------------------------------------------- the run index

/// `(row, round, pass, agent names)` of every recorded run, in order.
fn runs(e: &Engine) -> Vec<(String, u32, u32, Vec<String>)> {
    e.st.runs.iter().map(|r| (r.step.clone(), r.round, r.pass, r.agents.iter().map(|a| a.name.clone()).collect())).collect()
}

#[test]
fn every_agent_start_is_recorded_under_its_row() {
    let h = H::new();
    h.file(
        "workflows/revs.yaml",
        "description: d\nsteps:\n  - implement\n  - test:\n      on_fail: implement\n  - review:\n      id: look\n      on_fail: implement\n  - review:\n      id: second_look\n      agent: other\n",
    );
    // triage's first result can't be read: its retry is a run of its own.
    h.out("triage", json!("not a result")).out("triage", json!({"workflow": "revs"})).answer("Couldn't read", 0);
    let (_, e) = h.run();
    let got = runs(&e);
    let rows: Vec<&str> = got.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(rows, vec!["triage", "triage", "environment", "implement", "test", "look", "second_look", "final", "acceptance"]);
    // The two review entries run the same step and mode (the scripted
    // runner writes no reports, so no `-a2`); each has its own row.
    assert_eq!((&got[5].3, &got[6].3), (&v(&["r1p1-review-pass"]), &v(&["r1p1-review-pass"])));
    // Both final-check agents are one run.
    assert_eq!(got[7].3.len(), 2, "{:?}", got[7]);
    assert!(got[7].3.iter().all(|n| n.contains("-final")), "{:?}", got[7]);
    assert_eq!((got[4].1, got[4].2), (1, 1));
    assert_eq!(e.st.runs[6].agents[0].agent, "other");
    // Saved with the state, and read back.
    let loaded = State::load(&e.st.dir()).unwrap();
    assert_eq!(loaded.runs, e.st.runs);
}

#[test]
fn a_state_without_runs_still_loads() {
    let h = H::new();
    let st = h.state();
    let dir = st.dir();
    std::fs::create_dir_all(&dir).unwrap();
    let mut json: Value = serde_json::to_value(&st).unwrap();
    json.as_object_mut().unwrap().remove("runs");
    std::fs::write(dir.join("state.json"), json.to_string()).unwrap();
    assert!(State::load(&dir).unwrap().runs.is_empty());
}

// ---------------------------------------------------- the workflow thread

/// The work's ask round (rounds before it are triage's gate and the like).
fn asks_of(t: &Thread) -> &Round {
    t.rounds.iter().find(|r| r.kind == RoundKind::Asks).expect("an ask round")
}

fn two_asks() -> Value {
    json!({"asks": [
        {"question": "Link?", "options": ["Yes", "No"], "recommendation": "Yes"},
        {"question": "Column or table?", "options": ["Column", "Table"]}
    ]})
}

#[test]
fn asks_are_one_round_talked_through_with_the_chat_agent_and_settled() {
    let h = H::new();
    h.out("design", two_asks()).out(
        "design:discuss-1",
        json!({"proposals": [{"card": 2, "option": 1, "answer": "Table, kept apart"}, {"card": 9, "answer": "x"}, {"card": 1, "option": 7, "answer": "x"}]}),
    );
    // Before talking, the step's report is on disk, as a real run leaves it.
    h.event("design asks", Box::new(|t| {
        std::fs::write(t.open().unwrap().report.as_ref().unwrap(), "Design report: links keep working.").unwrap();
        ThreadEvent::Say { round: open_id(t), text: "what about links?".into() }
    }))
    .event("design asks", settle(1, Some(1), "No", How::Pick))
    .event("design asks", accept(2));
    let mut cfg = h.cfg();
    cfg.steps.insert("chat".into(), StepSetting::Agent("other".into()));
    let mut e = h.engine_with(cfg, h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    assert_eq!(h.seq(), with_head(&["design", "design:discuss-1", "design", "? Design: approve?"], tail()));

    let (p, agent) = h.prompt("design:discuss-1");
    assert_eq!(agent, "other", "the chat step's agent");
    assert!(h.script.readonly.lock().unwrap()["design:discuss-1"], "read-only, whatever the config says");
    for needle in ["Link?", "option 0: Yes (recommended)", "option 1: No", "Column or table?", "option 1: Table", "Design report: links keep working.", "what about links?"] {
        assert!(p.contains(needle), "missing {needle:?}:\n{p}");
    }
    let run = e.st.runs.iter().flat_map(|r| r.agents.iter()).any(|a| a.name.contains("discuss"));
    assert!(!run, "a discussion isn't a step run");

    let t = Thread::load(&e.st.dir()).0;
    let r = asks_of(&t);
    assert_eq!(r.closed, Some(Closed::Settled));
    assert_eq!(r.messages[1].who, Who::Agent("other".into()));
    assert_eq!(r.messages[1].text, "report", "the reply without its JSON block");
    assert_eq!(r.messages[1].proposals, vec![thread::Proposal { card: 2, option: Some(1), answer: "Table, kept apart".into() }]);
    assert_eq!(r.cards[1].settled.as_ref().unwrap().text, "Table, kept apart");

    assert!(e.st.decisions.contains(&"Link? → No".to_string()) && e.st.decisions.contains(&"Column or table? → Table, kept apart".to_string()), "{:?}", e.st.decisions);
    let p = h.prompt("design").0;
    for needle in ["- The user decided: Link? → No", "- The user decided: Column or table? → Table, kept apart", "- The user talked these questions through before deciding:\nyou: what about links?\nother: report"] {
        assert!(p.contains(needle), "missing {needle:?}:\n{p}");
    }
    assert!(!e.st.sessions.keys().any(|k| k.starts_with("discuss:")), "the round's session is dropped");
}

#[test]
fn without_discussion_the_feedback_is_as_before() {
    let h = H::new();
    h.out("design", two_asks());
    h.run();
    let p = h.prompt("design").0;
    assert!(p.contains("- The user decided: Link? → Yes\n- The user decided: Column or table? → Column\n"), "{p}");
    assert!(!p.contains("talked"), "{p}");
}

#[test]
fn ctrl_c_in_the_thread_pauses_and_resume_offers_the_round_before_the_step_runs() {
    let h = H::new();
    h.out("design", two_asks());
    h.event("design asks", settle(2, Some(1), "Table", How::Pick))
        .event("design asks", say("hm"))
        .event("design asks", Box::new(|_| ThreadEvent::Pause));
    let mut e = h.engine(h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    assert_eq!(h.seq(), with_head(&["design", "design:discuss-1"], vec![]));
    let t = Thread::load(&e.st.dir()).0;
    assert!(asks_of(&t).is_open(), "left open");
    assert_eq!(asks_of(&t).messages.len(), 2);

    h.event("design asks", settle(1, Some(0), "Yes", How::Pick));
    let mut e = h.engine(e.st.clone());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    assert_eq!(h.seq()[..2], v(&["design", "? Design: approve?"]), "design runs once, after the answers");
    let p = h.prompt("design").0;
    assert!(p.contains("The user decided: Link? → Yes") && p.contains("Column or table? → Table") && p.contains("you: hm"), "{p}");
    let t = Thread::load(&e.st.dir()).0;
    assert_eq!(asks_of(&t).closed, Some(Closed::Settled), "the same round, settled");
    assert_eq!(t.rounds.iter().filter(|r| r.kind == RoundKind::Asks).count(), 1);
}

#[test]
fn a_stopped_discussion_notes_it_and_the_round_stays_open() {
    let h = H::new();
    h.out("design", two_asks());
    h.script.stop.lock().unwrap().push(("design:discuss-1".into(), 0));
    h.event("design asks", say("hm"));
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Done), "the workflow didn't pause");
    let t = Thread::load(&e.st.dir()).0;
    assert_eq!(asks_of(&t).messages.last().map(|m| (m.who.clone(), m.text.as_str())), Some((Who::Note, "stopped")));
}

#[test]
fn a_gate_takes_the_discussion_as_its_feedback() {
    let h = H::new();
    h.event("Design: approve?", say("shorter please")).event("Design: approve?", settle(1, Some(1), "", How::Discussion));
    let (_, e) = h.run();
    assert_eq!(h.seq(), with_head(&["design", "design:discuss-1", "design", "? Design: approve?"], tail()));
    assert!(e.st.decisions.contains(&"Design feedback: shorter please".to_string()), "only the user's words: {:?}", e.st.decisions);
    let p = h.prompt("design").0;
    assert!(p.contains("The user's feedback on the design: The user talked it through before deciding:\nyou: shorter please\nfake: report"), "{p}");
}

#[test]
fn other_open_rounds_are_interrupted_and_a_broken_thread_is_set_aside() {
    let h = H::new();
    let st = h.state();
    let mut t = Thread::default();
    t.rounds.push(Round { id: "r1p0-triage-1".into(), step: "triage".into(), row: "triage".into(), round: 1, kind: RoundKind::Choice, ..Default::default() });
    t.save(&st.dir()).unwrap();
    let mut e = h.engine(st);
    e.run().unwrap();
    let t = Thread::load(&e.st.dir()).0;
    assert_eq!(t.rounds[0].closed, Some(Closed::Interrupted));
    assert_eq!(t.rounds[0].messages[0].text, "scarn stopped here; this is asked again");

    let h = H::new();
    let st = h.state();
    std::fs::create_dir_all(st.dir()).unwrap();
    std::fs::write(st.dir().join("thread.json"), "{oops").unwrap();
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Done));
    assert!(e.st.dir().join("thread.json.bad").exists());
    assert!(h.script.warnings.lock().unwrap().iter().any(|w| w.contains("thread.json.bad")));
    assert!(e.st.dir().join("state.json").exists());
}

#[test]
fn two_asks_open_one_round_with_two_cards_and_the_discussion_is_labelled_as_a_workflow_run() {
    let h = H::new();
    h.out("design", two_asks());
    h.event("design asks", Box::new(|t| {
        let r = t.open().unwrap();
        // Both questions are open together, before anything is answered.
        assert_eq!((r.kind, r.cards.len(), r.open_cards().count()), (RoundKind::Asks, 2, 2));
        ThreadEvent::Say { round: open_id(t), text: "hm".into() }
    }));
    h.run();
    assert_eq!(h.script.labels.lock().unwrap()["design:discuss-1"], "r1p0-design-discuss-1");
    assert_eq!(agent::kind("r1p0-design-discuss-1"), agent::Kind::Workflow, "Ctrl-C stops it as a workflow run");
}

#[test]
fn pause_on_a_gate_card_pauses_the_work() {
    let h = H::new();
    h.event("Design: approve?", settle(1, Some(2), "Pause", How::Pick));
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Paused));
    assert_eq!(h.seq(), with_head(&["design"], vec![]));
    let t = Thread::load(&e.st.dir()).0;
    let gate = t.rounds.iter().find(|r| r.step == "design").unwrap();
    assert_eq!(gate.closed, Some(Closed::Paused));
}

#[test]
fn a_gate_without_discussion_takes_the_typed_words() {
    let h = H::new();
    // The dashboard opened the input with the option's prompt; Enter settles.
    h.event("Design: approve?", settle(1, Some(1), "shorter", How::Own));
    let (_, e) = h.run();
    assert_eq!(h.seq(), with_head(&["design", "design", "? Design: approve?"], tail()));
    assert!(e.st.decisions.contains(&"Design feedback: shorter".to_string()), "{:?}", e.st.decisions);
    let p = h.prompt("design").0;
    assert!(p.contains("The user's feedback on the design: shorter") && !p.contains("talked"), "{p}");
}

#[test]
fn stale_or_impossible_events_are_dropped() {
    let h = H::new();
    h.out("design", two_asks());
    h.event("design asks", Box::new(|_| ThreadEvent::Settle { round: "r9p9-other-1".into(), card: 1, pick: Some(0), text: "x".into(), how: How::Pick }))
        .event("design asks", settle(7, Some(0), "x", How::Pick))
        .event("design asks", settle(1, Some(5), "x", How::Pick))
        .event("design asks", settle(1, Some(1), "No", How::Pick))
        // Card 1 is settled now: a second pick on it can't answer twice.
        .event("design asks", settle(1, Some(0), "Yes", How::Pick))
        .event("design asks", Box::new(|t| {
            assert_eq!(t.open().unwrap().card(1).unwrap().settled.as_ref().unwrap().text, "No");
            ThreadEvent::Settle { round: open_id(t), card: 2, pick: Some(0), text: "Column".into(), how: How::Pick }
        }));
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Done));
    assert!(e.st.decisions.contains(&"Link? → No".to_string()) && e.st.decisions.contains(&"Column or table? → Column".to_string()), "{:?}", e.st.decisions);
}

#[test]
fn the_profile_environment_and_agent_failure_dialogs_are_cards_too() {
    let h = H::new();
    std::fs::remove_file(h.root().join(".scarn/profile.md")).unwrap();
    std::fs::remove_file(project_dir(h.root()).join("env.json")).unwrap();
    h.out("environment", json!({"ok": false, "missing": [{"what": "db", "check": "pg_isready", "start_command": "docker start db"}]}));
    h.answer("isn't ready", 0).answer("The agent failed", 0);
    h.script.fail.lock().unwrap().push("implement".into());
    // Yes, generate it; the file appears as the profile agent would leave it.
    let profile = h.root().join(".scarn/profile.md");
    h.event("No project profile at", Box::new(move |t| {
        std::fs::write(&profile, "# profile\n").unwrap();
        ThreadEvent::Settle { round: open_id(t), card: 1, pick: Some(0), text: "Yes".into(), how: How::Pick }
    }));
    let (o, e) = h.run();
    assert!(matches!(o, Outcome::Done));
    let seq = h.seq();
    assert_eq!(seq[0], "profile:write", "generated: {seq:?}");
    for title in ["? Who gets the test environment", "? The test environment isn't ready", "? The agent failed"] {
        assert!(seq.iter().any(|s| s.starts_with(title)), "missing {title:?}: {seq:?}");
    }
    // Each one was a round of the thread (and `H`'s drop checks no dialog
    // came past it).
    let t = Thread::load(&e.st.dir()).0;
    for title in ["No project profile at", "Who gets the test environment", "The test environment isn't ready", "The agent failed"] {
        let r = t.rounds.iter().find(|r| r.cards[0].title.starts_with(title)).unwrap_or_else(|| panic!("no round for {title:?}"));
        assert_eq!((r.kind, r.closed), (RoundKind::Choice, Some(Closed::Settled)));
    }
}

#[test]
fn questions_the_final_check_left_open_are_settled_before_it_runs_again() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"}))
        .out("test:final", json!({"asks": [{"question": "Run the slow suite?", "options": ["Yes", "No"]}]}))
        .out("test:final", json!({"asks": [{"question": "Run the slow suite?", "options": ["Yes", "No"]}]}));
    h.event("test asks", Box::new(|_| ThreadEvent::Pause));
    let mut e = h.engine(h.state());
    assert!(matches!(e.run().unwrap(), Outcome::Paused));
    // The final pair, then test on its own for its questions (`seq` shows both as `final`).
    assert_eq!(h.seq(), with_head(&["implement", "test:area", "review:pass", "final", "final"], vec![]));
    assert_eq!(e.st.at, Pos::Final);
    assert!(asks_of(&Thread::load(&e.st.dir()).0).is_open());

    h.event("test asks", settle(1, Some(1), "No", How::Pick));
    let mut e = h.engine(e.st.clone());
    assert!(matches!(e.run().unwrap(), Outcome::Done));
    assert_eq!(h.seq(), v(&["final", ACCEPT, "profile:update"]), "settled first, then both run once");
    assert!(h.prompt("test:final").0.contains("The user decided: Run the slow suite? → No"));
    assert!(!h.prompt("review:final").0.contains("Run the slow suite?"), "only the step that asked gets the answers");
    let t = Thread::load(&e.st.dir()).0;
    assert!(t.open().is_none(), "no round left open");
    assert_eq!(asks_of(&t).closed, Some(Closed::Settled));
}

#[test]
fn a_steps_kb_setting_decides_whether_it_gets_the_retrieved_text() {
    let h = H::new();
    let agent = h.cfg().agents["fake"].clone();
    let mut st = h.state();
    st.context.push(crate::kb::Hit { label: "Cursor design".into(), text: "cursors are opaque".into(), ..Default::default() });

    let e = h.engine(st);
    assert!(e.common_vars(true, &agent, false).unwrap()["kb"].contains("cursors are opaque"));
    assert!(e.common_vars(false, &agent, false).unwrap()["kb"].is_empty());
}

#[test]
fn a_chat_started_workflow_reads_the_chats_config_before_every_step() {
    let h = H::new();
    h.out("triage", json!({"workflow": "small"}));
    let live = crate::config::Live::new(h.cfg());
    let mut e = h.engine_with(h.cfg(), h.state()).live(live.clone());
    // Changed after the engine was made, as `/agent` in the chat would.
    live.update(|c| c.use_agent("other"));
    e.run().unwrap();
    assert_eq!(h.prompt("implement").1, "other", "a step without an agent of its own follows /agent");
}
