//! Everything the user sees or answers goes through a `Frontend`: the
//! plain line-by-line one (`simple`) or the full-screen `dashboard`. The
//! engine calls the free functions below and never prints on its own.

mod dashboard;
mod history;
mod simple;
pub mod theme;

use std::fmt;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};

use crate::agent::Usage;
use crate::config::{UiConfig, UiMode};
use crate::results::Ask;
use crate::state::State;
use crate::thread::{CardKind, How, Thread, ThreadEvent};

// The simple UI's colours: the soft tones of `theme` from the 256 colours,
// which every terminal has.
pub const DIM: &str = "\x1b[38;5;245m";
pub const BOLD: &str = "\x1b[1m";
pub const CYAN: &str = "\x1b[38;5;110m";
pub const YELLOW: &str = "\x1b[38;5;180m";
pub const GREEN: &str = "\x1b[38;5;108m";
pub const RED: &str = "\x1b[38;5;174m";
pub const RESET: &str = "\x1b[0m";

/// The user chose to stop here; `scarn resume` continues from the same step.
#[derive(Debug)]
pub struct Paused;

impl fmt::Display for Paused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("paused")
    }
}

impl std::error::Error for Paused {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// Line by line, in the normal terminal flow.
    Simple,
    /// Full screen: pipeline, live agent output, state tabs.
    Dashboard,
}

pub trait Frontend: Send + Sync {
    /// A step starts.
    fn step(&self, title: &str);
    fn info(&self, text: &str);
    fn warn(&self, text: &str);
    /// A block of information, nothing to answer.
    fn panel(&self, title: &str, body: &str);
    /// Pick one option; `body` is shown with it (may be empty).
    fn choose(&self, title: &str, body: &str, options: &[&str]) -> Result<usize>;
    fn confirm(&self, title: &str, body: &str) -> Result<bool>;
    fn input(&self, prompt: &str) -> Result<String>;
    fn multiline(&self, prompt: &str) -> Result<String>;
    /// An agent's question: returns the answer text (an option, the
    /// recommendation, or the user's own words).
    fn question(&self, step: &str, ask: &Ask) -> Result<String>;
    fn agent_started(&self, label: &str, agent: &str);
    fn agent_line(&self, label: &str, line: &str);
    fn agent_finished(&self, label: &str, secs: u64, ok: bool, usage: Option<Usage>);
    fn state(&self, st: &State);
    /// The run is over (done, paused or failed): last words, then the
    /// terminal is the user's again.
    fn finish(&self, outcome: &str, ok: bool);

    /// The next thing the user types in the chat; None when they've left.
    fn chat_read(&self) -> Option<String>;
    /// `role`: assistant | system.
    fn chat_message(&self, role: &str, who: &str, text: &str);
    fn chat_info(&self, agent: &str, kb_auto: bool, attached: usize, spent: &Usage);
    /// Empties the chat window.
    fn chat_clear(&self);
    /// A workflow starts or ends inside a chat session.
    fn workflow_active(&self, active: bool);
    /// Can the user chat while a workflow runs? (Not with one stdin.)
    fn side_chat(&self) -> bool;
    /// Leave without waiting for a key.
    fn close(&self, outcome: &str);

    /// The work's thread changed (`docs/workflow-thread.md`). Only the
    /// dashboard shows it.
    fn thread(&self, _: &Thread) {}
    /// Waits for the user to act on the thread's open round. By default the
    /// first open card is answered with the dialog it was before the thread
    /// (T2), so the simple UI makes the same calls in the same order.
    fn settle(&self, t: &Thread) -> Result<ThreadEvent> {
        settle_with_dialogs(self, t)
    }
}

/// `Frontend::settle`'s default: one dialog for the first open card, then
/// the text prompt if the option picked needs the user's words.
pub fn settle_with_dialogs<F: Frontend + ?Sized>(fe: &F, t: &Thread) -> Result<ThreadEvent> {
    let r = t.open().ok_or_else(|| anyhow!("no open round to settle"))?;
    let c = r.open_cards().next().ok_or_else(|| anyhow!("round {} has nothing open", r.id))?;
    let settle = |pick: Option<usize>, text: String, how: How| ThreadEvent::Settle { round: r.id.clone(), card: c.n, pick, text, how };
    let i = match &c.kind {
        CardKind::Ask(ask) => {
            let text = fe.question(&r.step, ask)?;
            let pick = c.options.iter().position(|o| o.value == text);
            return Ok(settle(pick, text, if pick.is_some() { How::Pick } else { How::Own }));
        }
        CardKind::Choose => {
            let labels: Vec<&str> = c.options.iter().map(|o| o.label.as_str()).collect();
            fe.choose(&c.title, &c.body, &labels)?
        }
        CardKind::Confirm => {
            if fe.confirm(&c.title, &c.body)? {
                0
            } else {
                1
            }
        }
    };
    let o = c.options.get(i).ok_or_else(|| anyhow!("{}: no option {i}", c.title))?;
    Ok(match &o.words {
        Some(prompt) => settle(Some(i), fe.multiline(prompt)?, How::Own),
        None => settle(Some(i), o.value.clone(), How::Pick),
    })
}

static FRONTEND: OnceLock<Box<dyn Frontend>> = OnceLock::new();

fn fe() -> &'static dyn Frontend {
    #[cfg(test)]
    if let Some(f) = TEST_FRONTEND.with(|c| c.get()) {
        return f;
    }
    FRONTEND.get_or_init(|| Box::new(simple::Simple::default())).as_ref()
}

// Engine tests answer the dialogs from a script; each test thread has its own.
#[cfg(test)]
thread_local! {
    static TEST_FRONTEND: std::cell::Cell<Option<&'static dyn Frontend>> = const { std::cell::Cell::new(None) };
}

/// This thread's frontend from now on (tests only).
#[cfg(test)]
pub fn set_test_frontend(f: &'static dyn Frontend) {
    TEST_FRONTEND.with(|c| c.set(Some(f)));
}

/// Picks the frontend for this process. Call once, before anything is shown.
pub fn init(mode: Mode, cfg: &UiConfig) -> Result<()> {
    let f: Box<dyn Frontend> = match mode {
        Mode::Simple => Box::new(simple::Simple::new(cfg.simple.clone())),
        Mode::Dashboard => Box::new(dashboard::Dashboard::start(cfg.dashboard.clone())?),
    };
    FRONTEND.set(f).map_err(|_| anyhow!("the frontend is already set"))
}

/// The flag or SCARN_UI wins, then `ui.mode` from the config, then auto.
pub fn resolve_mode(flag: Option<Mode>, cfg: &UiConfig) -> Mode {
    match (flag, cfg.mode) {
        (Some(m), _) => m,
        (None, UiMode::Dashboard) => Mode::Dashboard,
        (None, UiMode::Simple) => Mode::Simple,
        (None, UiMode::Auto) => default_mode(),
    }
}

/// Dashboard on an interactive terminal, simple otherwise (pipes, CI).
pub fn default_mode() -> Mode {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() { Mode::Dashboard } else { Mode::Simple }
}

pub fn step(s: &str) {
    fe().step(s)
}
pub fn info(s: &str) {
    fe().info(s)
}
pub fn warn(s: &str) {
    fe().warn(s)
}
pub fn panel(title: &str, body: &str) {
    fe().panel(title, body)
}
pub fn choose(prompt: &str, options: &[&str]) -> Result<usize> {
    fe().choose(prompt, "", options)
}
pub fn choose_in(title: &str, body: &str, options: &[&str]) -> Result<usize> {
    fe().choose(title, body, options)
}
pub fn confirm(prompt: &str) -> Result<bool> {
    fe().confirm(prompt, "")
}
pub fn confirm_in(title: &str, body: &str) -> Result<bool> {
    fe().confirm(title, body)
}
pub fn ask(prompt: &str) -> Result<String> {
    fe().input(prompt)
}
pub fn agent_started(label: &str, agent: &str) {
    fe().agent_started(label, agent)
}
pub fn agent_line(label: &str, line: &str) {
    fe().agent_line(label, line)
}
pub fn agent_finished(label: &str, secs: u64, ok: bool, usage: Option<Usage>) {
    fe().agent_finished(label, secs, ok, usage)
}

/// A token count, short: `980`, `34.5k`, `1.23M`.
pub fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// What was spent, in the unit each agent bills in: `$0.42`, `12.4 AIC`
/// (AI credits; `12.4+ AIC` when incomplete), or `$0.42 + 12.4 AIC`.
/// Nothing spent is `$0.00`.
pub fn money(u: &Usage) -> String {
    let credits = format!("{:.1}{} AIC", u.credits, if u.partial { "+" } else { "" });
    match (u.cost > 0.0, u.credits > 0.0) {
        (true, true) => format!("${:.2} + {credits}", u.cost),
        (false, true) => credits,
        _ => format!("${:.2}", u.cost),
    }
}

/// `$0.42 · 1.2M tok`.
pub fn spent_line(u: &Usage) -> String {
    format!("{} · {} tok", money(u), tokens(u.tokens()))
}

/// A finished run's spend for its log line:
/// `, $0.12, 340.2k tokens (14 in, 11.1k cache write, 257.0k cache read, 4.1k out)`.
/// `in` is uncached input only; cache reads are the context re-read each turn.
fn spend(usage: Option<Usage>) -> String {
    usage
        .map(|u| {
            format!(
                ", {}, {} tokens ({} in, {} cache write, {} cache read, {} out)",
                money(&u),
                tokens(u.tokens()),
                tokens(u.input),
                tokens(u.cache_write),
                tokens(u.cache_read),
                tokens(u.output)
            )
        })
        .unwrap_or_default()
}
pub fn state(st: &State) {
    fe().state(st)
}
pub fn finish(outcome: &str, ok: bool) {
    fe().finish(outcome, ok)
}
pub fn chat_read() -> Option<String> {
    fe().chat_read()
}
pub fn chat_message(role: &str, who: &str, text: &str) {
    fe().chat_message(role, who, text)
}
pub fn chat_info(agent: &str, kb_auto: bool, attached: usize, spent: &Usage) {
    fe().chat_info(agent, kb_auto, attached, spent)
}
pub fn chat_clear() {
    fe().chat_clear()
}
pub fn workflow_active(active: bool) {
    fe().workflow_active(active)
}
pub fn side_chat() -> bool {
    fe().side_chat()
}
pub fn close(outcome: &str) {
    fe().close(outcome)
}
pub fn thread(t: &Thread) {
    fe().thread(t)
}
pub fn settle(t: &Thread) -> Result<ThreadEvent> {
    fe().settle(t)
}

/// Drops ANSI escape sequences (agents' colored output).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' || (c.is_control() && c != '\t' && c != '\n') {
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod spend_tests {
    use super::*;

    #[test]
    fn strip_ansi_keeps_line_breaks() {
        assert_eq!(strip_ansi("\x1b[1mHow:\x1b[0m\r\n- a\n- b\x07"), "How:\n- a\n- b");
    }

    #[test]
    fn a_finished_run_line_shows_the_units_its_agent_bills_in() {
        let copilot = Usage { credits: 2.06492, input: 4, cache_read: 19487, cache_write: 7461, output: 4, ..Default::default() };
        let line = spend(Some(copilot));
        assert!(line.starts_with(", 2.1 AIC, ") && !line.contains('$'), "{line}");
        let claude = Usage { cost: 0.12, output: 5, ..Default::default() };
        assert!(spend(Some(claude)).starts_with(", $0.12, "));
        assert_eq!(spend(None), "");
    }
}
