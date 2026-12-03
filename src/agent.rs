//! Running one agent CLI for one step.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use crate::config::{AgentConfig, OutputFormat, PromptVia};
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
    pub cost: f64,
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

/// Agent processes running now, so quitting can stop them.
static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn kill_all() {
    for pid in CHILDREN.lock().map(|v| v.clone()).unwrap_or_default() {
        let _ = stop_command(pid, cfg!(windows)).status();
    }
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
    let args: Vec<String> = inv
        .extra_args
        .iter()
        .chain(base.iter())
        .map(|a| {
            a.replace("{prompt_file}", &prompt_file)
                .replace("{cwd}", &cwd)
                .replace("{config_dir}", &cfg_dir)
                .replace("{prompt}", inv.prompt)
        })
        .collect();

    let mut cmd = Command::new(&inv.agent.command);
    cmd.args(&args)
        .current_dir(inv.cwd)
        .envs(&inv.agent.env)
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
    CHILDREN.lock().unwrap().push(pid);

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
    CHILDREN.lock().unwrap().retain(|p| *p != pid);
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
    let ok = status.success() && !stream.is_error;
    ui::agent_finished(inv.label, started.elapsed().as_secs(), ok, stream.usage);
    if !ok {
        let tail: Vec<&str> = err.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
        let why = if stream.is_error { format!("the agent reported an error: {}", stream.errors()) } else { tail.join("\n") };
        let e = anyhow!("agent `{}` failed ({status})\n{why}", inv.agent_name);
        let never_started = inv.agent.output == OutputFormat::ClaudeStreamJson && !stream.started;
        return Err(if never_started { e.context(NoSession) } else { e });
    }
    Ok(RunOutput { report, session_id: stream.session_id, usage: stream.usage })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn words(cmd: &Command) -> Vec<String> {
        std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn stops_agents_with_the_platform_command() {
        assert_eq!(words(&stop_command(42, false)), ["kill", "-TERM", "42"]);
        assert_eq!(words(&stop_command(42, true)), ["taskkill", "/PID", "42", "/T", "/F"]);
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
