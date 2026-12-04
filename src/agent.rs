//! Running one agent CLI for one step.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use crate::config::{AgentConfig, OutputFormat, PromptVia, UsageSource};
use crate::ui;

pub struct Invocation<'a> {
    pub agent_name: &'a str,
    pub agent: &'a AgentConfig,
    pub prompt: &'a str,
    pub prompt_file: &'a Path,
    pub out_file: &'a Path,
    pub cwd: &'a Path,
    pub readonly: bool,
    /// Names this run in the UI.
    pub label: &'a str,
    /// Put before the configured args (e.g. resuming a session).
    pub extra_args: &'a [String],
}

pub struct RunOutput {
    pub report: String,
    /// The agent's session, if it reports one (Claude's stream-json does).
    pub session_id: Option<String>,
    /// What this run cost, if the agent reports it (Claude's stream-json does).
    pub usage: Option<Usage>,
}

/// What one run spent: this run only, also when it resumed a session.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    /// USD, from agents that bill in dollars (Claude).
    pub cost: f64,
    /// AI credits, from agents that bill in them (Copilot).
    pub credits: f64,
    /// The credits figure is known to be incomplete.
    pub partial: bool,
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.prompt() + self.output
    }

    /// All input tokens the model read, cached or not.
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_write + self.cache_read
    }

    pub fn add(&mut self, o: &Usage) {
        self.cost += o.cost;
        self.credits += o.credits;
        self.partial |= o.partial;
        self.input += o.input;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
        self.output += o.output;
    }
}

/// The run failed before the agent started a session: with `--resume`,
/// the session it was asked to continue is gone.
#[derive(Debug)]
pub struct NoSession;

impl std::fmt::Display for NoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the agent didn't start a session")
    }
}

/// The run was stopped by the user (`stop`), whatever the agent did then.
/// Only scarn knows it asked: agents exit with all sorts of statuses on a
/// signal, so a stop can't be told apart from a failure afterwards.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("stopped by the user")
    }
}

impl std::error::Error for Stopped {}

/// Which side of scarn started a run: the chat (`chat-N`, `chat-N-compact`)
/// or the workflow (every other label). `Ctrl-C` stops one and leaves the
/// other running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Chat,
    Workflow,
}

pub fn kind(label: &str) -> Kind {
    if is_chat(label) { Kind::Chat } else { Kind::Workflow }
}

pub fn is_chat(label: &str) -> bool {
    label.starts_with("chat-")
}

/// Agent processes running now with their labels, so quitting or `Ctrl-C`
/// can stop them, and the ones asked to stop, so their run says `Stopped`.
struct Registry {
    running: Vec<(u32, String)>,
    stopped: Vec<u32>,
}

static CHILDREN: Mutex<Registry> = Mutex::new(Registry { running: Vec::new(), stopped: Vec::new() });

pub fn kill_all() {
    let pids: Vec<u32> = CHILDREN.lock().map(|r| r.running.iter().map(|(p, _)| *p).collect()).unwrap_or_default();
    for pid in pids {
        stop_tree(pid);
    }
}

/// Stops every running agent of one kind; their `run_full` returns
/// `Stopped`. Held under the registry's lock, so a run that already ended
/// (and left the registry) is never signalled.
pub fn stop(kind: Kind) {
    let Ok(mut r) = CHILDREN.lock() else { return };
    let pids: Vec<u32> = r.running.iter().filter(|(_, l)| self::kind(l) == kind).map(|(p, _)| *p).collect();
    for pid in pids {
        if !r.stopped.contains(&pid) {
            r.stopped.push(pid);
        }
        stop_tree(pid);
    }
}

/// Ends the agent and its children (Bash tools, `cargo test`): a child
/// left alive would hold the agent's stdout open, and `run_full` would wait
/// for it. Failures are ignored; the process may be gone already.
fn stop_tree(pid: u32) {
    let mut cmd = stop_command(pid, cfg!(windows));
    // `taskkill /T` ends the tree itself.
    if !cfg!(windows) {
        cmd.args(descendants(pid).iter().map(u32::to_string));
    }
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Every process under `pid` right now, children first found first.
fn descendants(pid: u32) -> Vec<u32> {
    let mut found = vec![];
    let mut next = vec![pid];
    while let Some(p) = next.pop() {
        let Ok(out) = Command::new("pgrep").args(["-P", &p.to_string()]).stderr(Stdio::null()).output() else { break };
        for c in String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
            if !found.contains(&c) {
                found.push(c);
                next.push(c);
            }
        }
    }
    found
}

/// The command that stops one agent. Windows has no `kill`: `taskkill /T`
/// also ends the agent's own children (a `.cmd` wrapper's real process).
/// The platform is a parameter so both commands are tested everywhere.
fn stop_command(pid: u32, windows: bool) -> Command {
    let mut cmd;
    if windows {
        cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
    } else {
        cmd = Command::new("kill");
        cmd.args(["-TERM", &pid.to_string()]);
    }
    cmd
}

/// Runs the agent, streams its output to the UI, saves the report to
/// `out_file` and returns it.
pub fn run_full(inv: &Invocation) -> Result<RunOutput> {
    std::fs::write(inv.prompt_file, inv.prompt)?;
    let base = match (&inv.agent.readonly_args, inv.readonly) {
        (Some(ro), true) => ro,
        _ => &inv.agent.args,
    };
    let prompt_file = inv.prompt_file.to_string_lossy();
    let cwd = inv.cwd.to_string_lossy();
    let cfg_dir = crate::config::config_dir();
    let cfg_dir = cfg_dir.to_string_lossy();
    let scarn_dir = crate::config::home().join(".scarn");
    let scarn_dir = scarn_dir.to_string_lossy();
    let copilot_usage = inv.agent.usage_source() == UsageSource::CopilotFile;
    let usage_path = inv.out_file.with_extension("usage.json");
    let usage_file = usage_path.to_string_lossy();
    let args: Vec<String> = inv
        .extra_args
        .iter()
        .chain(base.iter())
        .map(|a| {
            let a = if copilot_usage { a.replace("{usage_file}", &usage_file) } else { a.clone() };
            a.replace("{prompt_file}", &prompt_file)
                .replace("{cwd}", &cwd)
                .replace("{config_dir}", &cfg_dir)
                .replace("{scarn_dir}", &scarn_dir)
                .replace("{prompt}", inv.prompt)
        })
        .collect();

    let mut cmd = Command::new(&inv.agent.command);
    cmd.args(&args)
        .current_dir(inv.cwd)
        .envs(&inv.agent.env)
        .envs(inv.readonly.then_some((crate::tools::READONLY_ENV, "1")))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if inv.agent.prompt_via == PromptVia::Stdin { Stdio::piped() } else { Stdio::null() });
    let started = Instant::now();
    ui::agent_started(inv.label, inv.agent_name);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            ui::agent_finished(inv.label, 0, false, None);
            return Err(e).with_context(|| format!("starting agent `{}` ({})", inv.agent_name, inv.agent.command));
        }
    };
    let pid = child.id();
    CHILDREN.lock().unwrap().running.push((pid, inv.label.to_string()));

    let writer = child.stdin.take().map(|mut stdin| {
        let p = inv.prompt.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(p.as_bytes());
        })
    });

    let stderr = child.stderr.take().expect("piped");
    let label = inv.label.to_string();
    let err_reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            ui::agent_line(&label, &format!("stderr: {line}"));
            all.push_str(&line);
            all.push('\n');
        }
        all
    });

    let mut raw = String::new();
    let mut stream = StreamState::default();
    for line in BufReader::new(child.stdout.take().expect("piped")).lines().map_while(Result::ok) {
        raw.push_str(&line);
        raw.push('\n');
        match inv.agent.output {
            OutputFormat::Text => ui::agent_line(inv.label, &line),
            OutputFormat::ClaudeStreamJson => {
                for shown in stream.event(&line) {
                    ui::agent_line(inv.label, &shown);
                }
            }
        }
    }
    let status = child.wait()?;
    let stopped = {
        let mut r = CHILDREN.lock().unwrap();
        r.running.retain(|(p, _)| *p != pid);
        let was = r.stopped.contains(&pid);
        r.stopped.retain(|p| *p != pid);
        was
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let err = err_reader.join().unwrap_or_default();

    let report = match inv.agent.output {
        OutputFormat::Text => raw,
        OutputFormat::ClaudeStreamJson => {
            std::fs::write(inv.out_file.with_extension("stream.jsonl"), &raw)?;
            stream.report()
        }
    };
    std::fs::write(inv.out_file, &report)?;
    if !err.is_empty() {
        std::fs::write(inv.out_file.with_extension("stderr.log"), &err)?;
    }
    // A run that finished as the user pressed Ctrl-C still counts as
    // stopped: they asked, and both callers drop it safely.
    let ok = status.success() && !stream.is_error && !stopped;
    let usage = if copilot_usage { std::fs::read_to_string(&usage_path).ok().as_deref().and_then(copilot_spent) } else { stream.usage };
    ui::agent_finished(inv.label, started.elapsed().as_secs(), ok, usage);
    if stopped {
        return Err(Stopped.into());
    }
    if !ok {
        let tail: Vec<&str> = err.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
        let why = if stream.is_error { format!("the agent reported an error: {}", stream.errors()) } else { tail.join("\n") };
        let e = anyhow!("agent `{}` failed ({status})\n{why}", inv.agent_name);
        let never_started = inv.agent.output == OutputFormat::ClaudeStreamJson && !stream.started;
        return Err(if never_started { e.context(NoSession) } else { e });
    }
    Ok(RunOutput { report, session_id: stream.session_id, usage })
}

/// What a Copilot `--usage-output-file` spent: `totalNanoAiu` as AI credits
/// and the top-level `tokenDetails` (the per-model `inputTokens` include
/// cache, so they'd count twice). None when it isn't a usage file.
pub fn copilot_spent(json: &str) -> Option<Usage> {
    let v: Value = serde_json::from_str(json).ok()?;
    let details = &v["tokenDetails"];
    if v["totalNanoAiu"].is_null() && !details.is_object() {
        return None;
    }
    let tokens = |k: &str| details[k]["tokenCount"].as_u64().unwrap_or(0);
    Some(Usage {
        credits: v["totalNanoAiu"].as_f64().filter(|n| *n > 0.0).unwrap_or(0.0) / 1e9,
        partial: v["aiCreditsStatus"].as_str().is_some_and(|s| s != "complete"),
        input: tokens("input"),
        cache_read: tokens("cache_read"),
        cache_write: tokens("cache_write"),
        output: tokens("output"),
        ..Default::default()
    })
}

/// The lines a saved Claude stream showed live: each event through the same
/// parser `run_full` used, so the dashboard's history matches what streamed.
pub fn replay(jsonl: &str) -> Vec<String> {
    let mut stream = StreamState::default();
    jsonl.lines().flat_map(|l| stream.event(l)).collect()
}

/// What a saved Claude stream spent: its `result` events, added up. None
/// when it has none (a text agent's output, a run that died early).
pub fn spent(jsonl: &str) -> Option<Usage> {
    jsonl
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "result")
        .map(|v| usage(&v))
        .reduce(|mut a, b| {
            a.add(&b);
            a
        })
}

/// Claude Code's `--output-format stream-json`: one JSON event per line.
/// Tool calls and text are shown as they happen; the final `result`
/// event carries the report and the cost.
#[derive(Default)]
struct StreamState {
    texts: Vec<String>,
    result: Option<String>,
    /// The `result` event's `errors`, when it failed.
    result_errors: Vec<String>,
    usage: Option<Usage>,
    is_error: bool,
    session_id: Option<String>,
    /// Saw the `init` event: the session ran.
    started: bool,
}

impl StreamState {
    fn event(&mut self, line: &str) -> Vec<String> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return if line.trim().is_empty() { vec![] } else { vec![line.to_string()] };
        };
        if let Some(id) = v["session_id"].as_str() {
            self.session_id = Some(id.to_string());
        }
        let content = |v: &Value| v["message"]["content"].as_array().cloned().unwrap_or_default();
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => {
                self.started = true;
                vec![format!("↳ session started ({})", v["model"].as_str().unwrap_or("model ?"))]
            }
            Some("assistant") => {
                let mut out = vec![];
                for c in content(&v) {
                    match c["type"].as_str() {
                        Some("text") => {
                            let t = c["text"].as_str().unwrap_or("");
                            self.texts.push(t.to_string());
                            out.extend(t.lines().map(String::from));
                        }
                        Some("tool_use") => out.push(format!("⚙ {} {}", c["name"].as_str().unwrap_or("?"), tool_summary(&c["input"]))),
                        _ => {}
                    }
                }
                out
            }
            Some("user") => content(&v)
                .iter()
                .filter(|c| c["type"] == "tool_result" && c["is_error"] == true)
                .map(|c| {
                    let text = match &c["content"] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    format!("↳ error: {}", first_line(&text, 160))
                })
                .collect(),
            Some("result") => {
                self.result = v["result"].as_str().map(String::from);
                self.usage = Some(usage(&v));
                self.is_error = v["is_error"].as_bool().unwrap_or(false);
                self.result_errors = v["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(String::from)).collect();
                vec![format!(
                    "■ {} after {} turns",
                    if self.is_error { "failed" } else { "done" },
                    v["num_turns"].as_u64().unwrap_or(0)
                )]
            }
            _ => vec![],
        }
    }

    fn errors(&self) -> String {
        match (&self.result, self.result_errors.is_empty()) {
            (Some(r), _) if !r.is_empty() => r.clone(),
            (_, false) => self.result_errors.join("; "),
            _ => String::new(),
        }
    }

    /// The final message, or everything said if there was no result event.
    fn report(&self) -> String {
        self.result.clone().unwrap_or_else(|| self.texts.join("\n\n"))
    }
}

/// A `result` event's spend. `total_cost_usd`, `modelUsage` and `usage` add
/// up the whole session, earlier `--resume`d runs included, so this run's
/// share is `model_usage_since_last_result` when Claude sends it.
fn usage(v: &Value) -> Usage {
    let per_model = [&v["model_usage_since_last_result"], &v["modelUsage"]].into_iter().find_map(|m| m.as_object().filter(|m| !m.is_empty()));
    if let Some(models) = per_model {
        let n = |m: &Value, k: &str| m[k].as_u64().unwrap_or(0);
        return models.values().fold(Usage::default(), |mut u, m| {
            u.add(&Usage {
                cost: m["costUSD"].as_f64().unwrap_or(0.0),
                input: n(m, "inputTokens"),
                cache_write: n(m, "cacheCreationInputTokens"),
                cache_read: n(m, "cacheReadInputTokens"),
                output: n(m, "outputTokens"),
                ..Default::default()
            });
            u
        });
    }
    let u = &v["usage"];
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    Usage {
        cost: v["total_cost_usd"].as_f64().unwrap_or(0.0),
        input: n("input_tokens"),
        cache_write: n("cache_creation_input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        output: n("output_tokens"),
        ..Default::default()
    }
}

fn first_line(s: &str, max: usize) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if l.chars().count() > max { format!("{}…", l.chars().take(max).collect::<String>()) } else { l.to_string() }
}

fn tool_summary(input: &Value) -> String {
    for k in ["command", "file_path", "pattern", "path", "url", "query", "description", "prompt"] {
        if let Some(s) = input[k].as_str() {
            return first_line(s, 140);
        }
    }
    String::new()
}

/// Is the agent's command on PATH?
pub fn available(agent: &AgentConfig) -> bool {
    let cmd = Path::new(&agent.command);
    if cmd.components().count() > 1 {
        return cmd.exists();
    }
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

/// `stop` reaches every run of a kind in the process, so tests that start
/// real agents and stop them take turns.
#[cfg(test)]
pub static TEST_AGENTS: Mutex<()> = Mutex::new(());

/// A shell command as an agent (tests only).
#[cfg(all(test, unix))]
pub fn sh_agent(script: &str) -> AgentConfig {
    AgentConfig {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        readonly_args: None,
        prompt_via: PromptVia::Arg,
        output: OutputFormat::Text,
        usage: None,
        resume: None,
        chat_args: vec![],
        capabilities: vec![],
        env: Default::default(),
    }
}

/// The pid of the running agent labelled `label`, once it has started.
#[cfg(test)]
pub fn wait_running(label: &str) -> u32 {
    let until = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some((p, _)) = CHILDREN.lock().unwrap().running.iter().find(|(_, l)| l == label) {
            return *p;
        }
        assert!(Instant::now() < until, "{label} never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(all(test, unix))]
mod stop_tests {
    use super::*;
    use std::time::Duration;

    /// Runs `script` as the agent `label` on its own thread.
    fn start(dir: &Path, label: &str, script: &str) -> std::thread::JoinHandle<Result<RunOutput>> {
        let (dir, label, agent) = (dir.to_path_buf(), label.to_string(), sh_agent(script));
        std::thread::spawn(move || {
            run_full(&Invocation {
                agent_name: "sh",
                agent: &agent,
                prompt: "hi",
                prompt_file: &dir.join(format!("{label}.prompt.md")),
                out_file: &dir.join(format!("{label}.md")),
                cwd: &dir,
                readonly: false,
                label: &label,
                extra_args: &[],
            })
        })
    }

    fn alive(pid: u32) -> bool {
        Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// Waits for the run, failing the test if it takes longer than `secs`.
    fn ended(h: std::thread::JoinHandle<Result<RunOutput>>, secs: u64) -> Result<RunOutput> {
        let until = Instant::now() + Duration::from_secs(secs);
        while !h.is_finished() {
            assert!(Instant::now() < until, "the stopped run didn't end within {secs}s");
            std::thread::sleep(Duration::from_millis(20));
        }
        h.join().unwrap()
    }

    #[test]
    fn a_copilot_run_reports_credits_from_its_usage_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = sh_agent("");
        agent.args = vec!["-c".into(), r#"echo '{"totalNanoAiu":2064920000,"tokenDetails":{"input":{"tokenCount":4}}}' > {usage_file}; echo report"#.into()];
        agent.usage = Some(UsageSource::CopilotFile);
        let out = run_full(&Invocation {
            agent_name: "sh",
            agent: &agent,
            prompt: "hi",
            prompt_file: &dir.path().join("r1p0-test.prompt.md"),
            out_file: &dir.path().join("r1p0-test.md"),
            cwd: dir.path(),
            readonly: false,
            label: "r1p0-test",
            extra_args: &[],
        })
        .unwrap();
        assert_eq!(out.report.trim(), "report");
        assert!(dir.path().join("r1p0-test.usage.json").exists());
        let u = out.usage.unwrap();
        assert!((u.credits - 2.06492).abs() < 1e-9 && u.input == 4, "{u:?}");
    }

    #[test]
    fn only_read_only_runs_get_scarn_readonly() {
        let _turn = TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let agent = sh_agent("echo \"ro=${SCARN_READONLY:-unset}\"");
        let said = |readonly: bool| {
            let label = format!("r1p0-ro-{readonly}");
            run_full(&Invocation {
                agent_name: "sh",
                agent: &agent,
                prompt: "hi",
                prompt_file: &dir.path().join(format!("{label}.prompt.md")),
                out_file: &dir.path().join(format!("{label}.md")),
                cwd: dir.path(),
                readonly,
                label: &label,
                extra_args: &[],
            })
            .unwrap()
            .report
            .trim()
            .to_string()
        };
        assert_eq!(said(true), "ro=1");
        // Other runs inherit scarn's environment unchanged.
        let inherited = std::env::var(crate::tools::READONLY_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "unset".into());
        assert_eq!(said(false), format!("ro={inherited}"));
    }

    #[test]
    fn a_stopped_run_ends_with_stopped() {
        let _turn = TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // Exits 0 on SIGTERM: still a stop, not an answer.
        let h = start(dir.path(), "chat-1", "trap 'exit 0' TERM; echo partial; sleep 30 & wait");
        wait_running("chat-1");
        stop(Kind::Chat);
        let e = ended(h, 5).err().expect("a stopped run is an error");
        assert!(e.is::<Stopped>(), "{e:#}");
        assert_eq!(e.to_string(), "stopped by the user");
        assert!(CHILDREN.lock().unwrap().stopped.is_empty(), "the stop mark is cleared with the run");
    }

    #[test]
    fn stopping_one_kind_leaves_the_other_running() {
        let _turn = TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let chat = start(dir.path(), "chat-2", "sleep 30");
        let step = start(dir.path(), "r1p0-implement", "sleep 30");
        wait_running("chat-2");
        let pid = wait_running("r1p0-implement");
        stop(Kind::Chat);
        assert!(ended(chat, 5).err().is_some_and(|e| e.is::<Stopped>()));
        assert_eq!(wait_running("r1p0-implement"), pid, "the workflow's run is still registered");
        assert!(alive(pid), "the workflow's agent is still running");
        stop(Kind::Workflow);
        assert!(ended(step, 5).err().is_some_and(|e| e.is::<Stopped>()));
    }

    #[test]
    fn stopping_ends_the_agents_children_too() {
        let _turn = TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // The background sleep holds stdout: with only `sh` killed, the run
        // would wait the full minute for it.
        let h = start(dir.path(), "r1p0-test", "sleep 60 & sleep 60");
        let pid = wait_running("r1p0-test");
        let until = Instant::now() + Duration::from_secs(5);
        while descendants(pid).is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop(Kind::Workflow);
        assert!(ended(h, 5).err().is_some_and(|e| e.is::<Stopped>()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_tell_chat_runs_from_workflow_runs() {
        assert_eq!(kind("chat-3"), Kind::Chat);
        assert_eq!(kind("chat-3-compact"), Kind::Chat);
        for l in ["r1p0-profile", "r1p0-triage", "r1p2-review-final", "r1p2-test-final"] {
            assert_eq!(kind(l), Kind::Workflow, "{l}");
        }
    }

    fn words(cmd: &Command) -> Vec<String> {
        std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn stops_agents_with_the_platform_command() {
        assert_eq!(words(&stop_command(42, false)), ["kill", "-TERM", "42"]);
        assert_eq!(words(&stop_command(42, true)), ["taskkill", "/PID", "42", "/T", "/F"]);
    }

    #[test]
    fn a_copilot_run_without_a_readable_usage_file_still_succeeds() {
        let (command, args): (&str, Vec<&str>) = if cfg!(windows) {
            ("powershell", vec!["-NoProfile", "-Command", "BODY; 'report'"])
        } else {
            ("sh", vec!["-c", "BODY; echo report"])
        };
        let bodies = if cfg!(windows) {
            [("missing", "$null"), ("empty", "'' | Set-Content '{usage_file}'"), ("malformed", "'{oops' | Set-Content '{usage_file}'")]
        } else {
            [("missing", ":"), ("empty", ": > {usage_file}"), ("malformed", "echo '{oops' > {usage_file}")]
        };
        for (label, body) in bodies {
            let dir = tempfile::tempdir().unwrap();
            let agent = AgentConfig {
                command: command.into(),
                args: args.iter().map(|a| a.replace("BODY", body)).collect(),
                readonly_args: None,
                prompt_via: PromptVia::Arg,
                output: OutputFormat::Text,
                usage: Some(UsageSource::CopilotFile),
                resume: None,
                chat_args: vec![],
                capabilities: vec![],
                env: Default::default(),
            };
            let out = run_full(&Invocation {
                agent_name: "fake",
                agent: &agent,
                prompt: "hi",
                prompt_file: &dir.path().join("r1p0-test.prompt.md"),
                out_file: &dir.path().join("r1p0-test.md"),
                cwd: dir.path(),
                readonly: false,
                label: "r1p0-test",
                extra_args: &[],
            })
            .unwrap();
            assert_eq!(out.report.trim(), "report", "{label}");
            assert!(out.usage.is_none(), "{label}: {:?}", out.usage);
        }
    }

    #[test]
    fn reads_a_copilot_usage_file() {
        let json = r#"{"totalNanoAiu":2064920000,"aiCreditsStatus":"complete","tokenDetails":{"input":{"tokenCount":4},"cache_read":{"tokenCount":19487},"cache_write":{"tokenCount":7461},"output":{"tokenCount":4}},"modelMetrics":{"m":{"usage":{"inputTokens":26952}}}}"#;
        let u = copilot_spent(json).unwrap();
        assert!((u.credits - 2.06492).abs() < 1e-9);
        assert_eq!((u.cost, u.input, u.cache_read, u.cache_write, u.output, u.partial), (0.0, 4, 19487, 7461, 4, false));
        assert!(copilot_spent(&json.replace("complete", "partial")).unwrap().partial);
        for bad in ["", "not json", "{}", "[]"] {
            assert_eq!(copilot_spent(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn usage_add_keeps_dollars_and_credits_apart() {
        let mut t = Usage { cost: 0.5, output: 1, ..Default::default() };
        t.add(&Usage { credits: 2.0, partial: true, output: 2, ..Default::default() });
        assert_eq!((t.cost, t.credits, t.partial, t.output), (0.5, 2.0, true, 3));
    }

    #[test]
    fn parses_claude_stream_events() {
        let mut s = StreamState::default();
        let shown = s.event(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test\nmore"}}]}}"#);
        assert_eq!(shown, vec!["⚙ Bash cargo test"]);
        let shown = s.event(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"line one\nline two"}]}}"#);
        assert_eq!(shown, vec!["line one", "line two"]);
        assert!(s.event(r#"{"type":"rate_limit_event"}"#).is_empty());
        s.event(r#"{"type":"result","subtype":"success","is_error":false,"num_turns":3,"result":"the report","total_cost_usd":0.12}"#);
        assert_eq!(s.report(), "the report");
        assert_eq!(s.usage.map(|u| u.cost), Some(0.12));
        assert!(!s.is_error);
        assert_eq!(s.session_id, None);
        s.event(r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#);
        assert_eq!(s.session_id.as_deref(), Some("abc-123"));
        assert!(s.started);
    }

    #[test]
    fn a_resumed_run_counts_only_its_own_spend() {
        // Claude's result after a --resume: the totals cover the whole session.
        let mut s = StreamState::default();
        s.event(r#"{"type":"result","is_error":false,"num_turns":1,"result":"r","total_cost_usd":0.66,
            "usage":{"input_tokens":2,"cache_creation_input_tokens":1261,"cache_read_input_tokens":60966,"output_tokens":2224},
            "modelUsage":{"opus":{"inputTokens":22,"outputTokens":8651,"cacheReadInputTokens":481734,"cacheCreationInputTokens":49283,"costUSD":0.66}},
            "model_usage_since_last_result":{"opus":{"inputTokens":2,"outputTokens":2224,"cacheReadInputTokens":60966,"cacheCreationInputTokens":1261,"costUSD":0.06},
                "haiku":{"inputTokens":100,"outputTokens":10,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":0.01}}}"#);
        let u = s.usage.unwrap();
        assert!((u.cost - 0.07).abs() < 1e-9, "{u:?}");
        assert_eq!((u.input, u.cache_write, u.cache_read, u.output), (102, 1261, 60966, 2234));
        assert_eq!(u.tokens(), 102 + 1261 + 60966 + 2234);
        assert_eq!(u.prompt(), 102 + 1261 + 60966);
    }

    #[test]
    fn a_session_that_never_started() {
        // What `claude --resume <unknown id>` prints: a result, no init.
        let mut s = StreamState::default();
        s.event(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"0000","total_cost_usd":0,"modelUsage":{},"errors":["No conversation found with session ID: 0000"]}"#);
        assert!(s.is_error && !s.started);
        assert_eq!(s.errors(), "No conversation found with session ID: 0000");
        assert_eq!(s.usage.map(|u| u.tokens()), Some(0));
    }

    #[test]
    fn report_falls_back_to_the_text_said() {
        let mut s = StreamState::default();
        s.event(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#);
        assert_eq!(s.report(), "partial");
    }
}
