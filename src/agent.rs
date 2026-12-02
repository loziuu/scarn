//! Running one agent CLI for one step.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, bail};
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
    pub cost: Option<f64>,
}

/// Agent processes running now, so quitting can stop them.
static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn kill_all() {
    for pid in CHILDREN.lock().map(|v| v.clone()).unwrap_or_default() {
        let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
    }
}

/// Runs the agent, streams its output to the UI, saves the report to
/// `out_file` and returns it.
pub fn run(inv: &Invocation) -> Result<String> {
    run_full(inv).map(|o| o.report)
}

pub fn run_full(inv: &Invocation) -> Result<RunOutput> {
    std::fs::write(inv.prompt_file, inv.prompt)?;
    let base = match (&inv.agent.readonly_args, inv.readonly) {
        (Some(ro), true) => ro,
        _ => &inv.agent.args,
    };
    let prompt_file = inv.prompt_file.to_string_lossy();
    let args: Vec<String> = inv
        .extra_args
        .iter()
        .chain(base.iter())
        .map(|a| a.replace("{prompt_file}", &prompt_file).replace("{prompt}", inv.prompt))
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
    ui::agent_finished(inv.label, started.elapsed().as_secs(), ok, stream.cost);
    if !ok {
        let tail: Vec<&str> = err.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
        let why = if stream.is_error { format!("the agent reported an error: {}", stream.result.clone().unwrap_or_default()) } else { tail.join("\n") };
        bail!("agent `{}` failed ({status})\n{why}", inv.agent_name);
    }
    Ok(RunOutput { report, session_id: stream.session_id, cost: stream.cost })
}

/// Claude Code's `--output-format stream-json`: one JSON event per line.
/// Tool calls and text are shown as they happen; the final `result`
/// event carries the report and the cost.
#[derive(Default)]
struct StreamState {
    texts: Vec<String>,
    result: Option<String>,
    cost: Option<f64>,
    is_error: bool,
    session_id: Option<String>,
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
                self.cost = v["total_cost_usd"].as_f64();
                self.is_error = v["is_error"].as_bool().unwrap_or(false);
                vec![format!(
                    "■ {} after {} turns",
                    if self.is_error { "failed" } else { "done" },
                    v["num_turns"].as_u64().unwrap_or(0)
                )]
            }
            _ => vec![],
        }
    }

    /// The final message, or everything said if there was no result event.
    fn report(&self) -> String {
        self.result.clone().unwrap_or_else(|| self.texts.join("\n\n"))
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
        assert_eq!(s.cost, Some(0.12));
        assert!(!s.is_error);
        assert_eq!(s.session_id, None);
        s.event(r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#);
        assert_eq!(s.session_id.as_deref(), Some("abc-123"));
    }

    #[test]
    fn report_falls_back_to_the_text_said() {
        let mut s = StreamState::default();
        s.event(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#);
        assert_eq!(s.report(), "partial");
    }
}
