//! Line by line in the normal terminal flow: works in pipes and CI.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::Mutex;

use anyhow::{Result, bail};

use super::{BOLD, CYAN, DIM, Frontend, RESET, YELLOW, strip_ansi};
use crate::config::{AgentOutput, SimpleConfig};
use crate::results::Ask;
use crate::state::State;

pub struct Simple {
    cfg: SimpleConfig,
    color: bool,
    /// Agent lines held back for `agent_output = "tail"`.
    tails: Mutex<HashMap<String, Vec<String>>>,
}

impl Simple {
    pub fn new(cfg: SimpleConfig) -> Simple {
        let color = cfg.color && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        Simple { cfg, color, tails: Mutex::new(HashMap::new()) }
    }

    fn out(&self, s: &str) {
        if self.color {
            println!("{s}");
        } else {
            println!("{}", strip_ansi(s));
        }
    }

    fn prompt(&self, p: &str) -> Result<String> {
        let line = format!("{BOLD}› {p}{RESET} ");
        print!("{}", if self.color { line } else { strip_ansi(&line) });
        std::io::stdout().flush()?;
        Ok(read_line()?.trim().to_string())
    }
}

impl Default for Simple {
    fn default() -> Self {
        Simple::new(SimpleConfig::default())
    }
}

fn read_line() -> Result<String> {
    let mut s = String::new();
    let n = std::io::stdin().lock().read_line(&mut s)?;
    if n == 0 {
        bail!("stdin closed while waiting for an answer");
    }
    Ok(s.trim_end_matches(['\n', '\r']).to_string())
}

impl Frontend for Simple {
    fn step(&self, title: &str) {
        self.out(&format!("\n{BOLD}{CYAN}▶ {title}{RESET}"));
    }

    fn info(&self, text: &str) {
        self.out(&format!("{DIM}· {text}{RESET}"));
    }

    fn warn(&self, text: &str) {
        self.out(&format!("{YELLOW}! {text}{RESET}"));
    }

    fn panel(&self, title: &str, body: &str) {
        self.out(&format!("\n{BOLD}{title}{RESET}"));
        if !body.is_empty() {
            self.out(body.trim_end());
        }
    }

    fn choose(&self, title: &str, body: &str, options: &[&str]) -> Result<usize> {
        if !body.is_empty() {
            self.panel(title, body);
        }
        self.out(&format!("{BOLD}› {}{RESET}", if body.is_empty() { title } else { "Choose:" }));
        for (i, o) in options.iter().enumerate() {
            self.out(&format!("  {}) {}", i + 1, o));
        }
        loop {
            if let Ok(n) = self.prompt("choice:")?.parse::<usize>()
                && (1..=options.len()).contains(&n)
            {
                return Ok(n - 1);
            }
        }
    }

    fn confirm(&self, title: &str, body: &str) -> Result<bool> {
        if !body.is_empty() {
            self.panel(title, body);
        }
        loop {
            match self.prompt(&format!("{title} [y/n]"))?.to_lowercase().as_str() {
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => {}
            }
        }
    }

    fn input(&self, p: &str) -> Result<String> {
        self.prompt(p)
    }

    fn multiline(&self, p: &str) -> Result<String> {
        self.out(&format!("{BOLD}› {p}{RESET} {DIM}(empty line to finish){RESET}"));
        let mut out = Vec::new();
        loop {
            let l = read_line()?;
            if l.trim().is_empty() {
                break;
            }
            out.push(l);
        }
        Ok(out.join("\n"))
    }

    fn question(&self, step: &str, a: &Ask) -> Result<String> {
        self.out(&format!("\n{BOLD}{step} asks: {}{RESET}", a.question));
        for (i, o) in a.options.iter().enumerate() {
            self.out(&format!("  {}) {o}", i + 1));
        }
        if let Some(r) = &a.recommendation {
            self.out(&format!("  {YELLOW}recommended: {r}{RESET}"));
        }
        let hint = match (a.options.is_empty(), a.recommendation.is_some()) {
            (true, false) => "answer:",
            (_, true) => "number, your own answer, or empty for the recommendation:",
            (false, false) => "number or your own answer:",
        };
        let raw = self.prompt(hint)?;
        Ok(match raw.parse::<usize>() {
            Ok(n) if (1..=a.options.len()).contains(&n) => a.options[n - 1].clone(),
            _ if raw.is_empty() => a.recommendation.clone().unwrap_or_default(),
            _ => raw,
        })
    }

    fn agent_started(&self, _label: &str, _agent: &str) {}

    fn agent_line(&self, label: &str, line: &str) {
        if label.starts_with("chat-") {
            // The answer comes as a chat message; show only what it's doing.
            if line.starts_with('⚙') || line.starts_with('↳') {
                self.out(&format!("{DIM}  {line}{RESET}"));
            }
            return;
        }
        match self.cfg.agent_output {
            AgentOutput::Full => self.out(&format!("{DIM}  [{label}] {line}{RESET}")),
            AgentOutput::Tail => {
                let mut t = self.tails.lock().unwrap();
                let lines = t.entry(label.to_string()).or_default();
                lines.push(line.to_string());
                let keep = self.cfg.tail_lines;
                if lines.len() > keep {
                    lines.drain(..lines.len() - keep);
                }
            }
            AgentOutput::None => {}
        }
    }

    fn agent_finished(&self, label: &str, secs: u64, ok: bool, cost: Option<f64>) {
        if label.starts_with("chat-") {
            return;
        }
        if let Some(lines) = self.tails.lock().unwrap().remove(label) {
            for l in lines {
                self.out(&format!("{DIM}  [{label}] {l}{RESET}"));
            }
        }
        let cost = cost.map(|c| format!(", ${c:.2}")).unwrap_or_default();
        self.info(&format!("{label} {} in {secs}s{cost}", if ok { "finished" } else { "failed" }));
    }

    fn state(&self, _st: &State) {}

    fn finish(&self, outcome: &str, _ok: bool) {
        self.out(&format!("\n{outcome}"));
    }

    fn chat_read(&self) -> Option<String> {
        let mut lines = vec![];
        loop {
            let p = if lines.is_empty() { format!("\n{BOLD}{CYAN}you ›{RESET} ") } else { format!("{DIM}  …{RESET} ") };
            print!("{}", if self.color { p } else { strip_ansi(&p) });
            let _ = std::io::stdout().flush();
            let l = read_line().ok()?;
            // A trailing backslash continues the message on the next line.
            match l.strip_suffix('\\') {
                Some(head) => lines.push(head.to_string()),
                None => {
                    lines.push(l);
                    return Some(lines.join("\n"));
                }
            }
        }
    }

    fn chat_message(&self, role: &str, who: &str, text: &str) {
        match role {
            "assistant" => {
                self.out(&format!("\n{BOLD}{who} ›{RESET}"));
                self.out(text);
            }
            _ => {
                for l in text.lines() {
                    self.out(&format!("{DIM}· {l}{RESET}"));
                }
            }
        }
    }

    fn chat_info(&self, _agent: &str, _kb_auto: bool, _attached: usize, _cost: f64) {}

    fn chat_clear(&self) {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            // Screen and scrollback.
            print!("\x1b[2J\x1b[3J\x1b[H");
            let _ = std::io::stdout().flush();
        } else {
            self.out(&format!("{DIM}────────────────────────────────────────{RESET}"));
        }
    }

    fn workflow_active(&self, _active: bool) {}

    fn side_chat(&self) -> bool {
        false
    }

    fn close(&self, outcome: &str) {
        self.out(outcome);
    }
}
