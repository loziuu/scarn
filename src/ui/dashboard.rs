//! Full-screen dashboard: the pipeline, live agent output, and the work's
//! state in tabs. It runs on its own thread and owns the terminal; the
//! engine sends it messages, and blocks on a reply channel whenever it
//! needs the user.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use base64::Engine;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::DefaultTerminal;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};

use super::theme::{ACCENT, CHIP, ERR, INFO, INK, LINK, MUTED, OK, SOFT, WARN, c};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Tabs};
use ratatui::Frame;

use super::{Frontend, Paused, strip_ansi};
use crate::agent::Usage;
use crate::config::{DashboardConfig, ToolCalls};
use crate::results::Ask;
use crate::state::{Pos, State};
use crate::workflow::defs;

// ------------------------------------------------------------------ protocol

enum Request {
    Choose { title: String, body: String, options: Vec<String> },
    Confirm { title: String, body: String },
    Input { prompt: String },
    Multiline { prompt: String },
    Question { step: String, ask: Ask },
}

enum Reply {
    Index(usize),
    Text(String),
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Step,
    Info,
    Warn,
}

enum Msg {
    Log(Level, String),
    Panel(String, String),
    AgentStart { label: String, agent: String },
    AgentLine { label: String, line: String },
    AgentEnd { label: String, secs: u64, ok: bool, usage: Option<Usage> },
    State(Box<State>),
    Ask(Request, Sender<Reply>),
    Finish { outcome: String, ok: bool, done: Sender<()> },
    Chat { role: String, who: String, text: String },
    ChatInfo { agent: String, kb_auto: bool, attached: usize },
    ChatClear,
    Workflow(bool),
    Close(Sender<()>),
}

pub struct Dashboard {
    tx: Sender<Msg>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// What the user sends in the chat.
    inbox: Mutex<Receiver<String>>,
}

/// The terminal modes the dashboard sets after ratatui enters the
/// alternate screen, and clears before it leaves (the terminal keeps
/// separate keyboard flag stacks per screen).
///
/// Most terminals send the same bytes for Enter and Shift-Enter. Asking for
/// the kitty keyboard protocol's disambiguated codes lets the chat tell them
/// apart where the terminal supports it (kitty, WezTerm, foot, Ghostty);
/// others ignore the request. With `mouse`, the app also captures the mouse,
/// so a drag can be kept inside one pane (the terminal's own selection runs
/// across the whole screen). Turning the modes on also hooks panics, so a
/// crash doesn't leave the shell in kitty-keyboard or mouse mode. Errors are
/// ignored: a terminal that can't do it just keeps plain Enter.
fn terminal_modes(on: bool, mouse: bool) {
    if on {
        // Runs before ratatui's own hook (installed by try_init), which
        // leaves the alternate screen.
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = write_modes(&mut std::io::stdout(), false, mouse);
            next(info);
        }));
    }
    let _ = write_modes(&mut std::io::stdout(), on, mouse);
}

fn write_modes(out: &mut impl Write, on: bool, mouse: bool) -> std::io::Result<()> {
    use crossterm::event::{DisableMouseCapture, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
    if on {
        crossterm::queue!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        if mouse {
            crossterm::queue!(out, EnableMouseCapture)?;
        }
    } else {
        crossterm::queue!(out, PopKeyboardEnhancementFlags)?;
        if mouse {
            crossterm::queue!(out, DisableMouseCapture)?;
        }
    }
    out.flush()
}

impl Dashboard {
    pub fn start(cfg: DashboardConfig) -> Result<Dashboard> {
        let (tx, rx) = mpsc::channel();
        let (chat_tx, inbox) = mpsc::channel();
        // ratatui::init enters the alternate screen and raw mode, and
        // installs a panic hook that restores the terminal.
        let terminal = ratatui::try_init()?;
        let mouse = cfg.mouse;
        terminal_modes(true, mouse);
        let thread = std::thread::Builder::new().name("dashboard".into()).spawn(move || {
            let mut app = App::new(cfg, chat_tx);
            let r = app.run(terminal, rx);
            terminal_modes(false, mouse);
            ratatui::restore();
            if let Err(e) = r {
                eprintln!("dashboard: {e:#}");
            }
        });
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                terminal_modes(false, mouse);
                ratatui::restore();
                return Err(e.into());
            }
        };
        Ok(Dashboard { tx, thread: Mutex::new(Some(thread)), inbox: Mutex::new(inbox) })
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
    }

    fn request(&self, r: Request) -> Result<Reply> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::Ask(r, tx)).map_err(|_| anyhow!("the dashboard is gone"))?;
        match rx.recv().map_err(|_| anyhow!("the dashboard is gone"))? {
            Reply::Quit => Err(Paused.into()),
            r => Ok(r),
        }
    }
}

impl Frontend for Dashboard {
    fn step(&self, title: &str) {
        self.send(Msg::Log(Level::Step, title.into()))
    }
    fn info(&self, text: &str) {
        self.send(Msg::Log(Level::Info, text.into()))
    }
    fn warn(&self, text: &str) {
        self.send(Msg::Log(Level::Warn, text.into()))
    }
    fn panel(&self, title: &str, body: &str) {
        self.send(Msg::Panel(title.into(), body.into()))
    }
    fn choose(&self, title: &str, body: &str, options: &[&str]) -> Result<usize> {
        let r = Request::Choose { title: title.into(), body: body.into(), options: options.iter().map(|s| s.to_string()).collect() };
        match self.request(r)? {
            Reply::Index(i) => Ok(i),
            _ => Err(anyhow!("unexpected reply")),
        }
    }
    fn confirm(&self, title: &str, body: &str) -> Result<bool> {
        match self.request(Request::Confirm { title: title.into(), body: body.into() })? {
            Reply::Index(i) => Ok(i == 0),
            _ => Err(anyhow!("unexpected reply")),
        }
    }
    fn input(&self, prompt: &str) -> Result<String> {
        match self.request(Request::Input { prompt: prompt.into() })? {
            Reply::Text(t) => Ok(t),
            _ => Err(anyhow!("unexpected reply")),
        }
    }
    fn multiline(&self, prompt: &str) -> Result<String> {
        match self.request(Request::Multiline { prompt: prompt.into() })? {
            Reply::Text(t) => Ok(t),
            _ => Err(anyhow!("unexpected reply")),
        }
    }
    fn question(&self, step: &str, ask: &Ask) -> Result<String> {
        match self.request(Request::Question { step: step.into(), ask: ask.clone() })? {
            Reply::Text(t) => Ok(t),
            _ => Err(anyhow!("unexpected reply")),
        }
    }
    fn agent_started(&self, label: &str, agent: &str) {
        self.send(Msg::AgentStart { label: label.into(), agent: agent.into() })
    }
    fn agent_line(&self, label: &str, line: &str) {
        self.send(Msg::AgentLine { label: label.into(), line: line.into() })
    }
    fn agent_finished(&self, label: &str, secs: u64, ok: bool, usage: Option<Usage>) {
        self.send(Msg::AgentEnd { label: label.into(), secs, ok, usage })
    }
    fn state(&self, st: &State) {
        self.send(Msg::State(Box::new(st.clone())))
    }
    fn finish(&self, outcome: &str, ok: bool) {
        let (done, wait) = mpsc::channel();
        if self.tx.send(Msg::Finish { outcome: outcome.into(), ok, done }).is_ok() {
            let _ = wait.recv();
        }
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
        // Leave the outcome in the normal terminal too.
        println!("{outcome}");
    }
    fn chat_read(&self) -> Option<String> {
        self.inbox.lock().unwrap().recv().ok()
    }
    fn chat_message(&self, role: &str, who: &str, text: &str) {
        self.send(Msg::Chat { role: role.into(), who: who.into(), text: text.into() })
    }
    fn chat_info(&self, agent: &str, kb_auto: bool, attached: usize, _cost: f64) {
        self.send(Msg::ChatInfo { agent: agent.into(), kb_auto, attached })
    }
    fn chat_clear(&self) {
        self.send(Msg::ChatClear)
    }
    fn workflow_active(&self, active: bool) {
        self.send(Msg::Workflow(active))
    }
    fn side_chat(&self) -> bool {
        true
    }
    fn close(&self, outcome: &str) {
        let (done, wait) = mpsc::channel();
        if self.tx.send(Msg::Close(done)).is_ok() {
            let _ = wait.recv();
        }
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
        println!("{outcome}");
    }
}

// ----------------------------------------------------------------------- app

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TABS: [&str; 5] = ["Log", "Criteria & proof", "Decisions", "Knowledge", "State"];
const MAX_LINES: usize = 5000;

struct AgentPane {
    label: String,
    agent: String,
    lines: Vec<String>,
    started: Instant,
    ended: Option<(u64, bool)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Agent,
    Tabs,
}

/// A part of the screen a drag can select in. `draw` lists them for each
/// frame; everything else (sidebars, header, footer, borders, tab titles,
/// the Message box) can't be selected.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Region {
    /// Index among the agent panes shown.
    Agent(usize),
    Tabs,
    Chat,
    Dialog,
}

/// A drag, in screen cells, kept inside the region it started in.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Selection {
    region: Region,
    rect: Rect,
    anchor: Position,
    cursor: Position,
    /// Released and copied; it stays highlighted until the next input.
    done: bool,
}

/// Rows a wheel notch scrolls.
const WHEEL: usize = 3;
/// How long the footer shows a notice.
const NOTICE: Duration = Duration::from_secs(3);

struct Modal {
    req: Request,
    reply: Sender<Reply>,
    /// Option list as shown (for questions: the recommendation first and
    /// "type my own answer" last).
    options: Vec<String>,
    /// What each option answers (questions only).
    values: Vec<String>,
    sel: usize,
    /// Some while typing.
    input: Option<String>,
    body_scroll: u16,
    /// The furthest the body can scroll, from the last draw.
    body_max: Cell<u16>,
    /// Keys in the first moments are dropped: the user may have been
    /// typing in the chat when the dialog popped up.
    opened: Instant,
}

/// How long a new dialog ignores keys.
const GRACE: Duration = Duration::from_millis(400);

enum Overlay {
    None,
    Modal(Modal),
    QuitConfirm,
    Finished { outcome: String, ok: bool, done: Sender<()> },
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Workflow,
    Chat,
}

struct ChatEntry {
    /// user | assistant | system
    role: String,
    who: String,
    text: String,
    at: String,
}

struct App {
    cfg: DashboardConfig,
    chat_tx: Sender<String>,
    view: View,
    /// This session has a chat (scarn started without a workflow request).
    chat_mode: bool,
    /// The chat pane is open over the workflow view.
    chat_open: bool,
    workflow_active: bool,
    chat: Vec<ChatEntry>,
    input: String,
    chat_scroll: usize,
    chat_agent: String,
    kb_auto: bool,
    attached: usize,
    accent: Color,
    st: Option<State>,
    log: Vec<(Level, String, String)>,
    agents: Vec<AgentPane>,
    /// Everything the agents spent in this session of scarn.
    spent: Usage,
    started: Instant,
    tab: usize,
    focus: Focus,
    agent_scroll: usize,
    tab_scroll: usize,
    overlay: Overlay,
    quit: bool,
    /// `draw` drops it when its region moved or went away, so it's a Cell.
    selection: Cell<Option<Selection>>,
    /// The selectable regions of the last frame, filled by `draw`.
    regions: RefCell<Vec<(Region, Rect)>>,
    /// The last frame while there is a selection: a release copies from it,
    /// so what's copied is what was on screen.
    last: RefCell<Buffer>,
    /// How far a top-reading tab can scroll, from the last draw.
    tab_max: Cell<usize>,
    /// Text for the terminal's clipboard; `run` sends it.
    copied: Option<String>,
    /// A footer message and when it was set.
    notice: Option<(String, Instant)>,
}

impl App {
    fn new(cfg: DashboardConfig, chat_tx: Sender<String>) -> App {
        // Validated when the config was loaded.
        let accent = c(cfg.accent.parse().unwrap_or(ACCENT));
        let tab = cfg.default_tab.index();
        App {
            cfg,
            chat_tx,
            view: View::Workflow,
            chat_mode: false,
            chat_open: false,
            workflow_active: false,
            chat: vec![],
            input: String::new(),
            chat_scroll: 0,
            chat_agent: String::new(),
            kb_auto: false,
            attached: 0,
            accent,
            st: None,
            log: vec![],
            agents: vec![],
            spent: Usage::default(),
            started: Instant::now(),
            tab,
            focus: Focus::Agent,
            agent_scroll: 0,
            tab_scroll: 0,
            overlay: Overlay::None,
            quit: false,
            selection: Cell::new(None),
            regions: RefCell::new(vec![]),
            last: RefCell::new(Buffer::default()),
            tab_max: Cell::new(0),
            copied: None,
            notice: None,
        }
    }

    fn run(&mut self, mut term: DefaultTerminal, rx: Receiver<Msg>) -> Result<()> {
        loop {
            term.draw(|f| self.draw(f))?;
            if self.quit {
                return Ok(());
            }
            // Input first, then whatever the engine sent; redraw at least
            // every 80 ms for the spinners and clocks.
            if event::poll(Duration::from_millis(0))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => self.key(k),
                    Event::Mouse(m) => self.mouse(m),
                    _ => {}
                }
                if let Some(text) = self.copied.take() {
                    let mut out = std::io::stdout();
                    let _ = out.write_all(osc52(&text).as_bytes()).and_then(|_| out.flush());
                }
                continue;
            }
            match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(m) => {
                    self.msg(m);
                    while let Ok(m) = rx.try_recv() {
                        self.msg(m);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    fn push_log(&mut self, level: Level, text: String) {
        let t = chrono::Local::now().format("%H:%M:%S").to_string();
        for (i, l) in text.lines().enumerate() {
            self.log.push((level, if i == 0 { t.clone() } else { String::new() }, l.to_string()));
        }
    }

    fn msg(&mut self, m: Msg) {
        match m {
            Msg::Log(level, text) => self.push_log(level, text),
            Msg::Panel(title, body) => {
                self.push_log(Level::Step, title);
                self.push_log(Level::Info, body);
            }
            Msg::AgentStart { label, agent } => {
                self.agents.push(AgentPane { label, agent, lines: vec![], started: Instant::now(), ended: None });
                self.agent_scroll = 0;
            }
            Msg::AgentLine { label, line } => {
                let shown = match self.cfg.tool_calls {
                    ToolCalls::All => true,
                    ToolCalls::Errors => !line.starts_with('⚙'),
                    ToolCalls::None => !line.starts_with('⚙') && !line.starts_with('↳'),
                };
                if !shown {
                    return;
                }
                if let Some(a) = self.agents.iter_mut().rev().find(|a| a.label == label) {
                    a.lines.push(strip_ansi(&line));
                    if a.lines.len() > MAX_LINES {
                        a.lines.drain(..a.lines.len() - MAX_LINES);
                    }
                }
            }
            Msg::AgentEnd { label, secs, ok, usage } => {
                if let Some(a) = self.agents.iter_mut().rev().find(|a| a.label == label) {
                    a.ended = Some((secs, ok));
                }
                if let Some(u) = &usage {
                    self.spent.add(u);
                }
                if is_chat(&label) {
                    return;
                }
                let spend = if self.cfg.show_cost { super::spend(usage) } else { String::new() };
                self.push_log(if ok { Level::Info } else { Level::Warn }, format!("{label} {} in {secs}s{spend}", if ok { "finished" } else { "failed" }));
            }
            Msg::State(st) => self.st = Some(*st),
            Msg::Ask(req, reply) => {
                // Questions from the workflow show it; the chat asks only
                // when no workflow runs (leaving).
                if self.workflow_active || !self.chat_mode {
                    self.view = View::Workflow;
                }
                self.overlay = Overlay::Modal(Modal::new(req, reply));
            }
            Msg::Finish { outcome, ok, done } => self.overlay = Overlay::Finished { outcome, ok, done },
            Msg::Chat { role, who, text } => {
                let at = chrono::Local::now().format("%H:%M").to_string();
                self.chat.push(ChatEntry { role, who, text, at });
                self.chat_scroll = 0;
            }
            Msg::ChatInfo { agent, kb_auto, attached } => {
                if !self.chat_mode && !self.workflow_active {
                    self.view = View::Chat;
                }
                self.chat_mode = true;
                self.chat_agent = agent;
                self.kb_auto = kb_auto;
                self.attached = attached;
            }
            Msg::ChatClear => {
                self.chat.clear();
                self.chat_scroll = 0;
                // Old answers' live panes go too.
                self.agents.retain(|a| !is_chat(&a.label) || a.ended.is_none());
            }
            Msg::Workflow(active) => {
                self.workflow_active = active;
                if active {
                    self.view = View::Workflow;
                    self.agent_scroll = 0;
                    self.log.clear();
                } else {
                    self.view = View::Chat;
                    self.chat_open = false;
                }
            }
            Msg::Close(done) => {
                let _ = done.send(());
                self.quit = true;
            }
        }
    }

    /// Leaving an idle chat goes through the chat (save, discard or
    /// stay); anything else stops at once and asks here.
    fn ask_quit(&mut self) {
        if self.chat_mode && !self.workflow_active && self.chat_busy().is_none() {
            let _ = self.chat_tx.send("/quit".into());
        } else {
            self.overlay = Overlay::QuitConfirm;
        }
    }

    fn chat_busy(&self) -> Option<&AgentPane> {
        self.agents.iter().rev().find(|a| is_chat(&a.label) && a.ended.is_none())
    }

    // ------------------------------------------------------------------ keys

    fn key(&mut self, k: KeyEvent) {
        self.selection.set(None);
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::Finished { outcome, ok, done } => {
                let _ = done.send(());
                self.quit = true;
                let _ = (outcome, ok);
            }
            Overlay::QuitConfirm => match k.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    crate::agent::kill_all();
                    terminal_modes(false, self.cfg.mouse);
                    ratatui::restore();
                    if self.workflow_active || !self.chat_mode {
                        eprintln!("Stopped. The interrupted step runs again on `scarn resume`.");
                        std::process::exit(130);
                    }
                    eprintln!("Bye. The conversation is saved under ~/.scarn/work/.");
                    std::process::exit(0);
                }
                _ => {}
            },
            Overlay::Modal(mut m) => {
                if ctrl_c {
                    let _ = m.reply.send(Reply::Quit);
                    return;
                }
                if m.opened.elapsed() < GRACE {
                    self.overlay = Overlay::Modal(m);
                    return;
                }
                if let Some(reply) = m.key(k) {
                    let _ = m.reply.send(reply);
                } else {
                    self.overlay = Overlay::Modal(m);
                }
            }
            Overlay::None => {
                if ctrl_c {
                    self.ask_quit();
                    return;
                }
                if self.view == View::Chat || self.chat_open {
                    self.chat_key(k);
                    return;
                }
                let ctrl_w = k.code == KeyCode::Char('w') && k.modifiers.contains(KeyModifiers::CONTROL);
                match k.code {
                    KeyCode::Char('q') => self.ask_quit(),
                    KeyCode::Char('c') if self.chat_mode => self.chat_open = true,
                    _ if ctrl_w && self.chat_mode => self.view = View::Chat,
                    _ => self.browse_key(k),
                }
            }
        }
    }

    fn chat_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('w') if ctrl => {
                if self.chat_open {
                    self.chat_open = false;
                } else if self.st.is_some() {
                    self.view = View::Workflow;
                }
            }
            KeyCode::Esc if self.chat_open => self.chat_open = false,
            KeyCode::Enter if k.modifiers.contains(KeyModifiers::SHIFT) => self.input.push('\n'),
            KeyCode::Enter => {
                let text = self.input.trim().to_string();
                if text.is_empty() {
                    return;
                }
                if let Some(a) = self.chat_busy()
                    && !text.starts_with('/')
                {
                    let note = format!("{} is still answering; send this when it's done.", a.agent);
                    self.msg(Msg::Chat { role: "system".into(), who: "scarn".into(), text: note });
                    return;
                }
                let _ = self.chat_tx.send(text.clone());
                self.msg(Msg::Chat { role: "user".into(), who: "you".into(), text });
                self.input.clear();
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) if !ctrl => self.input.push(c),
            KeyCode::Up => self.chat_scroll += 1,
            KeyCode::Down => self.chat_scroll = self.chat_scroll.saturating_sub(1),
            KeyCode::PageUp => self.chat_scroll += 15,
            KeyCode::PageDown => self.chat_scroll = self.chat_scroll.saturating_sub(15),
            KeyCode::End => self.chat_scroll = 0,
            _ => {}
        }
    }

    fn browse_key(&mut self, k: KeyEvent) {
        let scroll = match self.focus {
            Focus::Agent => &mut self.agent_scroll,
            Focus::Tabs => &mut self.tab_scroll,
        };
        match k.code {
            KeyCode::Tab | KeyCode::Right => {
                self.tab = (self.tab + 1) % TABS.len();
                self.tab_scroll = 0;
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.tab = (self.tab + TABS.len() - 1) % TABS.len();
                self.tab_scroll = 0;
            }
            KeyCode::Char(c @ '1'..='5') => {
                self.tab = c as usize - '1' as usize;
                self.tab_scroll = 0;
            }
            KeyCode::Char('f') => {
                self.focus = if self.focus == Focus::Agent { Focus::Tabs } else { Focus::Agent };
            }
            KeyCode::Up | KeyCode::Char('k') => *scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageUp => *scroll += 15,
            KeyCode::PageDown => *scroll = scroll.saturating_sub(15),
            KeyCode::End | KeyCode::Char('G') => *scroll = 0,
            _ => {}
        }
    }

    // ----------------------------------------------------------------- mouse

    fn mouse(&mut self, m: MouseEvent) {
        // The quit confirmation and the finished box take keys only, so a
        // stray click can't close them.
        if !self.cfg.mouse || !matches!(self.overlay, Overlay::None | Overlay::Modal(_)) {
            return;
        }
        let at = Position::new(m.column, m.row);
        let hit = self.regions.borrow().iter().copied().find(|(_, r)| r.contains(at));
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection.set(hit.map(|(region, rect)| Selection { region, rect, anchor: at, cursor: at, done: false }));
                match hit {
                    Some((Region::Agent(_), _)) => self.focus = Focus::Agent,
                    Some((Region::Tabs, _)) => self.focus = Focus::Tabs,
                    _ => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(s) = self.selection.get()
                    && !s.done
                {
                    self.selection.set(Some(Selection { cursor: clamp(at, s.rect), ..s }));
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(s) = self.selection.get().filter(|s| !s.done) else { return };
                let s = Selection { cursor: clamp(at, s.rect), done: true, ..s };
                if s.cursor == s.anchor {
                    // A click, not a drag.
                    self.selection.set(None);
                    return;
                }
                self.selection.set(Some(s));
                let rows = selection_rows(s.rect, s.anchor, s.cursor);
                self.copied = Some(selection_text(&self.last.borrow(), &rows));
                let n = rows.len();
                self.notice = Some((format!("copied {n} line{}", if n == 1 { "" } else { "s" }), Instant::now()));
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.selection.set(None);
                if let Some((region, _)) = hit {
                    self.wheel(region, m.kind == MouseEventKind::ScrollUp);
                }
            }
            _ => {}
        }
    }

    /// Up shows earlier content in the region, down later.
    fn wheel(&mut self, region: Region, up: bool) {
        // Panes that follow their end count rows back from it.
        let back = |v: &mut usize| if up { *v += WHEEL } else { *v = v.saturating_sub(WHEEL) };
        match region {
            Region::Agent(_) => back(&mut self.agent_scroll),
            Region::Chat => back(&mut self.chat_scroll),
            Region::Tabs if self.tab == 0 => back(&mut self.tab_scroll),
            Region::Tabs => self.tab_scroll = if up { self.tab_scroll.saturating_sub(WHEEL) } else { (self.tab_scroll + WHEEL).min(self.tab_max.get()) },
            Region::Dialog => {
                if let Overlay::Modal(m) = &mut self.overlay {
                    m.body_scroll = if up { m.body_scroll.saturating_sub(WHEEL as u16) } else { (m.body_scroll + WHEEL as u16).min(m.body_max.get()) };
                }
            }
        }
    }

    // ------------------------------------------------------------------ draw

    fn region(&self, region: Region, rect: Rect) {
        if !rect.is_empty() {
            self.regions.borrow_mut().push((region, rect));
        }
    }

    /// A dialog takes the mouse: only its body can be selected.
    fn modal_regions(&self, body: Option<Rect>) {
        self.regions.borrow_mut().clear();
        if let Some(r) = body {
            self.region(Region::Dialog, r);
        }
    }

    /// Drops a selection whose region moved or went away (resize, chat
    /// pane, dialog, split panes), and highlights the rest.
    fn paint_selection(&self, f: &mut Frame) {
        let Some(s) = self.selection.get() else { return };
        if !self.regions.borrow().contains(&(s.region, s.rect)) {
            self.selection.set(None);
            return;
        }
        let buf = f.buffer_mut();
        *self.last.borrow_mut() = buf.clone();
        for (y, x0, x1) in selection_rows(s.rect, s.anchor, s.cursor) {
            for x in x0..=x1 {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
    }

    fn draw(&self, f: &mut Frame) {
        self.regions.borrow_mut().clear();
        let full = f.area();
        if full.width < 60 || full.height < 15 {
            // Too small for the panes: say so, but keep any dialog answerable.
            f.render_widget(Paragraph::new("scarn: enlarge the terminal (60×15)".fg(c(MUTED))), full);
            if let Overlay::Modal(m) = &self.overlay {
                self.modal_regions(m.draw(f, full));
            }
            self.paint_selection(f);
            return;
        }
        let [header, body, footer] = Layout::vertical([Constraint::Length(2), Constraint::Min(8), Constraint::Length(1)]).areas(f.area());
        self.draw_header(f, header);
        let [side, main] = Layout::horizontal([Constraint::Length(self.cfg.sidebar_width), Constraint::Min(30)]).areas(body);
        if self.view == View::Chat {
            self.draw_session(f, side);
            self.draw_chat(f, main, false);
        } else {
            self.draw_pipeline(f, side);
            let pct = self.cfg.agent_pane;
            let [agent, tabs] = Layout::vertical([Constraint::Percentage(pct), Constraint::Percentage(100 - pct)]).areas(main);
            self.draw_agents(f, agent);
            if self.chat_open {
                self.draw_chat(f, tabs, true);
            } else {
                self.draw_tabs(f, tabs);
            }
        }
        self.draw_footer(f, footer);
        match &self.overlay {
            Overlay::None => {}
            Overlay::Modal(m) => self.modal_regions(m.draw(f, main)),
            Overlay::QuitConfirm if self.chat_mode && !self.workflow_active => draw_box(
                f,
                " Leave the chat? ",
                c(ERR),
                vec![
                    Line::from("The agent's answer is stopped. The conversation so far is saved"),
                    Line::from("under ~/.scarn/work/<project>/chats/."),
                    Line::from(""),
                    Line::from(vec![Span::from(" y ").fg(c(INK)).bg(c(ERR)), Span::from(" leave    "), Span::from(" any other key ").fg(c(SOFT)).bg(c(CHIP)), Span::from(" stay")]),
                ],
            ),
            Overlay::QuitConfirm => draw_box(
                f,
                " Quit? ",
                c(ERR),
                vec![
                    Line::from("The running agent is stopped. Everything up to the last finished step is saved;"),
                    Line::from("`scarn resume` runs the interrupted step again."),
                    Line::from(""),
                    Line::from(vec![Span::from(" y ").fg(c(INK)).bg(c(ERR)), Span::from(" quit    "), Span::from(" any other key ").fg(c(SOFT)).bg(c(CHIP)), Span::from(" stay")]),
                ],
            ),
            Overlay::Finished { outcome, ok, .. } => {
                let mut lines: Vec<Line> = outcome.lines().map(|l| Line::from(l.to_string())).collect();
                lines.push(Line::from(""));
                lines.push(Line::from(" press any key to leave ".fg(c(SOFT)).bg(c(CHIP))));
                draw_box(f, if *ok { " Finished " } else { " Stopped " }, if *ok { c(OK) } else { c(WARN) }, lines);
            }
        }
        if matches!(self.overlay, Overlay::QuitConfirm | Overlay::Finished { .. }) {
            self.regions.borrow_mut().clear();
        }
        self.paint_selection(f);
    }

    fn spinner(&self) -> &'static str {
        SPINNER[(self.started.elapsed().as_millis() / 80) as usize % SPINNER.len()]
    }

    fn waiting(&self) -> bool {
        matches!(self.overlay, Overlay::Modal(_))
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let el = self.started.elapsed().as_secs();
        let chat_header = self.view == View::Chat || (self.chat_mode && self.st.is_none());
        let (req, meta) = match &self.st {
            _ if chat_header => (
                format!("chat · {}", self.chat_agent),
                match &self.st {
                    Some(st) if self.workflow_active => vec![
                        Span::from("workflow running: ").fg(c(WARN)),
                        Span::from(st.slug.clone()).bold(),
                        Span::from("  Ctrl-W to watch").fg(c(MUTED)),
                    ],
                    Some(st) => vec![Span::from(format!("last workflow: {} ({})", st.slug, st.position())).fg(c(MUTED))],
                    None => vec![Span::from(format!("knowledge base {}", if self.kb_auto { "on every message" } else { "on /kb" })).fg(c(MUTED))],
                },
            ),
            Some(st) => (
                st.request.clone(),
                vec![
                    Span::from(st.workflow.as_ref().map(|w| w.name.clone()).unwrap_or_else(|| "triage pending".into())).fg(self.accent),
                    Span::from(format!("  round {}  pass {}  ", st.round, st.build_pass)),
                    Span::from(st.slug.clone()).fg(c(MUTED)),
                ],
            ),
            None => ("starting…".into(), vec![]),
        };
        let cost = if self.cfg.show_cost { format!("${:.2} · {} tok  ", self.spent.cost, super::tokens(self.spent.tokens())) } else { String::new() };
        let right = format!("{cost}{:02}:{:02}:{:02} ", el / 3600, el / 60 % 60, el % 60);
        let mut top = vec![Span::from(" scarn ").bold().fg(c(INK)).bg(self.accent), Span::from(" "), Span::from(req).bold()];
        let used: usize = top.iter().map(|s| s.width()).sum();
        let pad = (area.width as usize).saturating_sub(used + right.chars().count());
        top.push(Span::from(" ".repeat(pad)));
        top.push(Span::from(right).fg(c(MUTED)));
        let mut second = vec![Span::from(" ")];
        second.extend(meta);
        f.render_widget(Paragraph::new(vec![Line::from(top), Line::from(second)]), area);
    }

    fn draw_pipeline(&self, f: &mut Frame, area: Rect) {
        let mut lines = vec![Line::from("")];
        for (label, status, indent) in pipeline(self.st.as_ref()) {
            let (icon, style) = match status {
                Status::Done => ("✓".to_string(), Style::new().fg(c(OK))),
                Status::Active if self.waiting() => ("⏸".to_string(), Style::new().fg(c(WARN)).bold()),
                Status::Active => (self.spinner().to_string(), Style::new().fg(c(INFO)).bold()),
                Status::Pending => ("○".to_string(), Style::new().fg(c(MUTED))),
            };
            let label_style = match status {
                Status::Pending => Style::new().fg(c(MUTED)),
                Status::Active => Style::new().bold(),
                Status::Done => Style::new(),
            };
            lines.push(Line::from(vec![
                Span::from(format!(" {}", "  ".repeat(indent))),
                Span::styled(icon, style),
                Span::from(" "),
                Span::styled(label, label_style),
            ]));
        }
        if self.waiting() {
            lines.push(Line::from(""));
            lines.push(Line::from(" ⏸ waiting for you".fg(c(WARN)).bold()));
        }
        let block = Block::bordered().border_type(BorderType::Rounded).title(" Pipeline ").border_style(Style::new().fg(c(MUTED)));
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw_agents(&self, f: &mut Frame, area: Rect) {
        let steps: Vec<&AgentPane> = self.agents.iter().filter(|a| !is_chat(&a.label)).collect();
        let running: Vec<&AgentPane> = steps.iter().copied().filter(|a| a.ended.is_none()).collect();
        let shown: Vec<&AgentPane> = if running.is_empty() { steps.last().copied().into_iter().collect() } else { running };
        if shown.is_empty() {
            let block = pane_block(" Agent ", self.focus == Focus::Agent, self.accent);
            self.region(Region::Agent(0), block.inner(area));
            f.render_widget(Paragraph::new("\n  No agent has run yet.".fg(c(MUTED))).block(block), area);
            return;
        }
        let areas = Layout::horizontal(vec![Constraint::Ratio(1, shown.len() as u32); shown.len()]).split(area);
        for (i, (a, r)) in shown.iter().zip(areas.iter()).enumerate() {
            let status = match a.ended {
                None => Span::from(format!(" {} {}s ", self.spinner(), a.started.elapsed().as_secs())).fg(c(INFO)),
                Some((s, true)) => Span::from(format!(" ✓ {s}s ")).fg(c(OK)),
                Some((s, false)) => Span::from(format!(" ✗ {s}s ")).fg(c(ERR)),
            };
            let title = Line::from(vec![Span::from(format!(" {} ", a.label)).bold(), Span::from("→ "), Span::from(a.agent.clone()).fg(self.accent), status]);
            let block = pane_block("", self.focus == Focus::Agent, self.accent).title(title);
            let inner = block.inner(*r);
            self.region(Region::Agent(i), inner);
            let wrapped: Vec<(String, Style)> = a
                .lines
                .iter()
                .flat_map(|l| {
                    let style = line_style(l);
                    wrap(l, inner.width as usize).into_iter().map(move |w| (w, style))
                })
                .collect();
            let lines: Vec<Line> = tail(&wrapped, inner.height as usize, self.agent_scroll)
                .iter()
                .map(|(t, s)| Line::styled(t.clone(), *s))
                .collect();
            f.render_widget(Paragraph::new(lines).block(block), *r);
        }
    }

    fn tab_lines(&self) -> Vec<(String, Style)> {
        let dim = Style::new().fg(c(MUTED));
        let plain = Style::new();
        let mut v: Vec<(String, Style)> = vec![];
        match self.tab {
            0 => {
                for (level, t, l) in &self.log {
                    let style = match level {
                        Level::Step => Style::new().fg(c(INFO)).bold(),
                        Level::Warn => Style::new().fg(c(WARN)),
                        Level::Info => plain,
                    };
                    let prefix = match level {
                        Level::Step if !t.is_empty() => "▶ ",
                        Level::Warn if !t.is_empty() => "! ",
                        _ => "  ",
                    };
                    v.push((format!("{:>8} {prefix}{l}", t), style));
                }
            }
            1 => {
                if let Some(st) = &self.st {
                    v.push(("Criteria".into(), Style::new().bold()));
                    for (i, c) in st.criteria.iter().enumerate() {
                        v.push((format!("{:>3}. {c}", i + 1), plain));
                    }
                    v.push((String::new(), plain));
                    v.push(("Proof".into(), Style::new().bold()));
                    if st.proof.is_empty() {
                        v.push(("  none yet".into(), dim));
                    }
                    for p in &st.proof {
                        let (icon, color) = match p.kind.as_str() {
                            "code-read" => ("🔎", c(LINK)),
                            "manual" if p.checked.starts_with('✅') => ("✅", c(OK)),
                            "manual" if p.checked.starts_with('❌') => ("❌", c(ERR)),
                            "manual" => ("👀", c(WARN)),
                            _ => ("✅", c(OK)),
                        };
                        v.push((format!(" {icon} {}", p.criterion), Style::new().fg(color)));
                        v.push((format!("     {} [{}]  before: {}", p.evidence, p.kind, p.before), dim));
                        if !p.data.is_empty() {
                            v.push((format!("     data: {}", p.data), dim));
                        }
                    }
                    if !st.pending.is_empty() {
                        v.push((String::new(), plain));
                        v.push(("To address next".into(), Style::new().bold().fg(c(WARN))));
                        for p in &st.pending {
                            v.push((format!("  - {p}"), plain));
                        }
                    }
                }
            }
            2 => {
                if let Some(st) = &self.st {
                    if st.decisions.is_empty() {
                        v.push(("No decisions yet.".into(), dim));
                    }
                    for d in &st.decisions {
                        v.push((format!("• {d}"), plain));
                    }
                    if !st.drops.is_empty() {
                        v.push((String::new(), plain));
                        v.push(("Review findings dropped".into(), Style::new().bold()));
                        for d in &st.drops {
                            v.push((format!("  - {d}"), dim));
                        }
                    }
                }
            }
            3 => {
                if let Some(st) = &self.st {
                    if st.context.is_empty() {
                        v.push(("Nothing retrieved yet.".into(), dim));
                    }
                    for h in &st.context {
                        v.push((format!("{:.2}  {}", h.score, h.label), Style::new().bold()));
                        v.push((format!("      {}", h.url), Style::new().fg(c(LINK))));
                        v.push((format!("      query: {}", h.query), dim));
                    }
                }
            }
            _ => {
                if let Some(st) = &self.st {
                    for l in st.render().lines() {
                        let style = if l.starts_with('#') { Style::new().bold() } else { plain };
                        v.push((l.to_string(), style));
                    }
                }
            }
        }
        v
    }

    fn draw_tabs(&self, f: &mut Frame, area: Rect) {
        let block = pane_block("", self.focus == Focus::Tabs, self.accent);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let [bar, content] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
        self.region(Region::Tabs, content);
        let counts = self.st.as_ref().map(|st| [self.log.len(), st.proof.len(), st.decisions.len(), st.context.len(), 0]).unwrap_or([self.log.len(), 0, 0, 0, 0]);
        let titles: Vec<Line> = TABS
            .iter()
            .zip(counts)
            .enumerate()
            .map(|(i, (t, n))| {
                if n > 0 && i > 0 && i < 4 { Line::from(format!("{} {t} ({n})", i + 1)) } else { Line::from(format!("{} {t}", i + 1)) }
            })
            .collect();
        f.render_widget(
            Tabs::new(titles).select(self.tab).highlight_style(Style::new().fg(c(INK)).bg(self.accent).bold()).divider("│"),
            bar,
        );
        let wrapped: Vec<(String, Style)> =
            self.tab_lines().into_iter().flat_map(|(l, s)| wrap(&l, content.width as usize).into_iter().map(move |w| (w, s))).collect();
        // The log follows its end; the other tabs read from the top.
        self.tab_max.set(wrapped.len().saturating_sub(content.height as usize));
        let lines: Vec<(String, Style)> = if self.tab == 0 {
            tail(&wrapped, content.height as usize, self.tab_scroll).to_vec()
        } else {
            let start = self.tab_scroll.min(wrapped.len().saturating_sub(1));
            wrapped.into_iter().skip(start).take(content.height as usize).collect()
        };
        f.render_widget(Paragraph::new(lines.into_iter().map(|(t, s)| Line::styled(t, s)).collect::<Vec<_>>()), content);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let keys: &[(&str, &str)] = match &self.overlay {
            Overlay::Modal(m) if m.input.is_some() => match m.req {
                Request::Multiline { .. } => &[("type", ""), ("Enter", "new line"), ("Ctrl-S", "submit"), ("Esc", "back")],
                _ => &[("type", ""), ("Enter", "submit"), ("Esc", "back")],
            },
            Overlay::Modal(_) => &[("↑↓", "select"), ("1-9", "pick"), ("Enter", "confirm"), ("PgUp/PgDn", "scroll text"), ("Ctrl-C", "pause")],
            _ if self.view == View::Chat && self.st.is_some() => {
                &[("Enter", "send"), ("Shift-Enter", "new line"), ("↑↓ PgUp PgDn", "scroll"), ("Ctrl-W", "workflow"), ("Ctrl-C", "quit")]
            }
            _ if self.view == View::Chat => &[("Enter", "send"), ("Shift-Enter", "new line"), ("↑↓ PgUp PgDn", "scroll"), ("/help", "commands"), ("Ctrl-C", "quit")],
            _ if self.chat_open => &[("Enter", "send"), ("Esc", "close chat"), ("Ctrl-W", "chat view"), ("↑↓ PgUp PgDn", "scroll")],
            _ if self.chat_mode => {
                &[("Tab/←→", "tabs"), ("f", "focus"), ("↑↓ PgUp PgDn", "scroll"), ("c", "chat"), ("Ctrl-W", "chat view"), ("q", "quit")]
            }
            _ => &[("Tab/←→", "tabs"), ("f", "focus"), ("↑↓ PgUp PgDn", "scroll"), ("End", "follow"), ("q", "quit")],
        };
        let mut spans = vec![Span::from(" ")];
        for (k, d) in keys {
            spans.push(Span::from(format!(" {k} ")).fg(c(SOFT)).bg(c(CHIP)));
            spans.push(Span::from(format!(" {d}  ")).fg(c(MUTED)));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        if let Some((text, at)) = &self.notice
            && at.elapsed() < NOTICE
        {
            let text = format!(" {text} ");
            let w = (text.chars().count() as u16).min(area.width);
            f.render_widget(Paragraph::new(text.fg(c(OK))), Rect { x: area.right() - w, width: w, ..area });
        }
    }

    // ------------------------------------------------------------------ chat

    fn draw_session(&self, f: &mut Frame, area: Rect) {
        let dim = Style::new().fg(c(MUTED));
        let mut lines = vec![
            Line::from(""),
            Line::from(vec![Span::from(" agent  ").fg(c(MUTED)), Span::from(self.chat_agent.clone()).fg(self.accent).bold()]),
            Line::from(vec![
                Span::from(" kb     ").fg(c(MUTED)),
                if self.kb_auto { Span::from("every message").fg(c(OK)) } else { Span::from("on /kb") },
            ]),
        ];
        if self.attached > 0 {
            lines.push(Line::from(vec![Span::from(" next   ").fg(c(MUTED)), Span::from(format!("+{} sources", self.attached)).fg(c(INFO))]));
        }
        if self.cfg.show_cost {
            lines.push(Line::from(vec![Span::from(" cost   ").fg(c(MUTED)), Span::from(format!("${:.2}", self.spent.cost))]));
            lines.push(Line::from(vec![Span::from(" tokens ").fg(c(MUTED)), Span::from(super::tokens(self.spent.tokens()))]));
            lines.push(Line::from(vec![Span::from("  in    ").fg(c(MUTED)), Span::from(super::tokens(self.spent.prompt()))]));
            lines.push(Line::from(vec![Span::from("  out   ").fg(c(MUTED)), Span::from(super::tokens(self.spent.output))]));
        }
        lines.push(Line::from(""));
        match &self.st {
            Some(st) if self.workflow_active => {
                lines.push(Line::from(" workflow running".fg(c(WARN)).bold()));
                lines.push(Line::from(format!(" {}", st.slug)));
                lines.push(Line::styled(format!(" {} · pass {}", st.position(), st.build_pass), dim));
                lines.push(Line::styled(" Ctrl-W to watch", dim));
            }
            Some(st) => {
                lines.push(Line::styled(" last workflow", dim));
                lines.push(Line::from(format!(" {}", st.slug)));
                lines.push(Line::styled(format!(" {}", st.position()), dim));
            }
            None => lines.push(Line::styled(" no workflow yet", dim)),
        }
        lines.push(Line::from(""));
        for c in ["/run <request>", "/resume [slug]", "/agent [name]", "/kb <q> | on | off", "/compact [focus]", "/clear", "/help", "/quit"] {
            lines.push(Line::styled(format!(" {c}"), dim));
        }
        let block = Block::bordered().border_type(BorderType::Rounded).title(" Session ").border_style(dim);
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// The conversation and the input box; `pane` when it sits over the
    /// workflow view.
    fn draw_chat(&self, f: &mut Frame, area: Rect, pane: bool) {
        let busy = self.chat_busy();
        let input_w = area.width.saturating_sub(6) as usize;
        let mut input_lines: Vec<String> = format!("{}▏", self.input).split('\n').flat_map(|l| wrap(l, input_w)).collect();
        let max_input = if pane { 3 } else { 6 };
        if input_lines.len() > max_input {
            input_lines.drain(..input_lines.len() - max_input);
        }
        let [conv, input] = Layout::vertical([Constraint::Min(3), Constraint::Length(input_lines.len() as u16 + 2)]).areas(area);

        let title = if pane { format!(" Chat · {} (read-only while the workflow runs) ", self.chat_agent) } else { " Chat ".to_string() };
        let block = pane_block(&title, true, self.accent);
        let inner = block.inner(conv).inner(Margin { horizontal: 2, vertical: 1 });
        self.region(Region::Chat, inner);
        f.render_widget(block, conv);
        let width = (inner.width as usize).min(CHAT_MAX_WIDTH);
        let muted = Style::new().fg(c(MUTED));
        let header = |who: &str, at: &str, color: Color| {
            Line::from(vec![Span::styled("▍ ", Style::new().fg(color)), Span::styled(who.to_string(), Style::new().fg(color).bold()), Span::styled(format!(" · {at}"), muted)])
        };
        let mut rows: Vec<Line<'static>> = vec![];
        for e in &self.chat {
            let notice = !matches!(e.role.as_str(), "user" | "assistant");
            if !rows.is_empty() {
                rows.extend(std::iter::repeat_n(Line::default(), if notice { 1 } else { 2 }));
            }
            match e.role.as_str() {
                "user" => {
                    rows.push(header("you", &e.at, self.accent));
                    for l in e.text.lines() {
                        rows.extend(wrap(l, width.saturating_sub(2)).into_iter().map(|w| Line::from(format!("  {w}"))));
                    }
                }
                "assistant" => {
                    rows.push(header(&e.who, &e.at, c(INFO)));
                    rows.extend(markdown_rows(&e.text, width.saturating_sub(2)));
                }
                _ => {
                    for l in e.text.lines() {
                        rows.extend(wrap(l, width.saturating_sub(2)).into_iter().map(|w| Line::styled(format!("· {w}"), Style::new().fg(c(SOFT)))));
                    }
                }
            }
        }
        if let Some(a) = busy {
            if !rows.is_empty() {
                rows.extend([Line::default(), Line::default()]);
            }
            rows.push(Line::styled(format!("{} {} is working · {}s", self.spinner(), a.agent, a.started.elapsed().as_secs()), Style::new().fg(c(INFO))));
            for l in a.lines.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
                rows.extend(wrap(l, width.saturating_sub(4)).into_iter().map(|w| Line::from(vec![Span::styled("  │ ", muted), Span::styled(w, muted)])));
            }
        }
        let shown = tail(&rows, inner.height as usize, self.chat_scroll).to_vec();
        f.render_widget(Paragraph::new(shown), inner);

        let hint = match busy {
            Some(a) => format!(" {} is answering… ", a.agent),
            None => " Enter send · Shift-Enter new line · /help ".to_string(),
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(if busy.is_some() { c(MUTED) } else { self.accent }))
            .title(" Message ")
            .title(Line::from(hint).right_aligned().fg(c(MUTED)))
            .padding(Padding::horizontal(1));
        f.render_widget(Paragraph::new(input_lines.join("\n")).block(block), input);
    }
}

/// Chat lines wrap at this many columns so prose stays readable on wide terminals.
const CHAT_MAX_WIDTH: usize = 100;

fn is_chat(label: &str) -> bool {
    label.starts_with("chat-")
}

/// Light markdown for answers: headings, bullet and numbered lists with
/// hanging indents, quotes, `**bold**`, `` `code` `` and fenced code blocks.
/// Each row is at most `width + 2` columns, its indent included.
fn markdown_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    let muted = Style::new().fg(c(MUTED));
    let mut rows = vec![];
    let mut fence = false;
    for l in text.lines() {
        if l.trim_start().starts_with("```") {
            fence = !fence;
            rows.push(Line::styled(format!("  {}", if fence { "┌──" } else { "└──" }), muted));
            continue;
        }
        if fence {
            for w in wrap(l, width.saturating_sub(2).max(1)) {
                rows.push(Line::from(vec![Span::styled("  │ ", muted), Span::styled(w, Style::new().fg(c(WARN)))]));
            }
            continue;
        }
        let indent = l.len() - l.trim_start().len();
        let t = l.trim_start();
        let numbered = t.split_once(". ").filter(|(n, _)| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
        let (lead, lead_style, body, base) = if t.starts_with('#') {
            ("  ".to_string(), Style::new(), t.trim_start_matches('#').trim_start(), Style::new().bold())
        } else if let Some(b) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("+ ")) {
            (format!("  {}• ", " ".repeat(indent)), Style::new().fg(c(INFO)), b, Style::new())
        } else if let Some((n, b)) = numbered {
            (format!("  {}{n}. ", " ".repeat(indent)), Style::new().fg(c(INFO)), b, Style::new())
        } else if let Some(b) = t.strip_prefix("> ").or_else(|| t.strip_prefix('>')) {
            ("  ▎ ".to_string(), muted, b, Style::new().fg(c(SOFT)).italic())
        } else {
            ("  ".to_string(), Style::new(), l, Style::new())
        };
        let lead_w = lead.chars().count();
        let hang = if lead.contains('▎') { lead.clone() } else { " ".repeat(lead_w) };
        for (i, cells) in wrap_styled(&inline_md(body, base), (width + 2).saturating_sub(lead_w).max(1)).into_iter().enumerate() {
            let prefix = if i == 0 { Span::styled(lead.clone(), lead_style) } else { Span::styled(hang.clone(), lead_style) };
            rows.push(styled_line(vec![prefix], &cells));
        }
    }
    rows
}

/// `**bold**` and `` `code` `` within a line; markers without a partner stay
/// as typed.
fn inline_md(s: &str, base: Style) -> Vec<(char, Style)> {
    let mut out = vec![];
    let mut rest = s;
    while let Some(ch) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix('`')
            && let Some(end) = r.find('`')
        {
            out.extend(r[..end].chars().map(|ch| (ch, base.fg(c(WARN)))));
            rest = &r[end + 1..];
        } else if let Some(r) = rest.strip_prefix("**")
            && let Some(end) = r.find("**").filter(|&e| e > 0)
        {
            out.extend(inline_md(&r[..end], base.bold()));
            rest = &r[end + 2..];
        } else {
            out.push((ch, base));
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Styled cells as one line, after `spans`, one span per run of a style.
fn styled_line(mut spans: Vec<Span<'static>>, cells: &[(char, Style)]) -> Line<'static> {
    for run in cells.chunk_by(|a, b| a.1 == b.1) {
        spans.push(Span::styled(run.iter().map(|c| c.0).collect::<String>(), run[0].1));
    }
    Line::from(spans)
}

// -------------------------------------------------------------------- modals

impl Modal {
    fn new(req: Request, reply: Sender<Reply>) -> Modal {
        let (options, values, sel, input) = match &req {
            Request::Choose { options, .. } => (options.clone(), vec![], 0, None),
            Request::Confirm { .. } => (vec!["Yes".into(), "No".into()], vec![], 0, None),
            Request::Input { .. } | Request::Multiline { .. } => (vec![], vec![], 0, Some(String::new())),
            Request::Question { ask, .. } => {
                let mut opts = vec![];
                let mut vals = vec![];
                let mut sel = 0;
                if let Some(r) = &ask.recommendation
                    && !ask.options.iter().any(|o| o == r)
                {
                    opts.push(format!("★ {r}"));
                    vals.push(r.clone());
                }
                for o in &ask.options {
                    if ask.recommendation.as_ref() == Some(o) {
                        sel = opts.len();
                        opts.push(format!("★ {o}"));
                    } else {
                        opts.push(o.clone());
                    }
                    vals.push(o.clone());
                }
                let typing = if opts.is_empty() { Some(String::new()) } else { None };
                opts.push("✎ Type my own answer…".into());
                (opts, vals, sel, typing)
            }
        };
        Modal { req, reply, options, values, sel, input, body_scroll: 0, body_max: Cell::new(0), opened: Instant::now() }
    }

    /// Some(reply) when the user has answered.
    fn key(&mut self, k: KeyEvent) -> Option<Reply> {
        let multiline = matches!(self.req, Request::Multiline { .. });
        if let Some(buf) = &mut self.input {
            match k.code {
                KeyCode::Char('s') if k.modifiers.contains(KeyModifiers::CONTROL) => return Some(Reply::Text(buf.trim().to_string())),
                KeyCode::Char(c) => buf.push(c),
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Enter if multiline && !k.modifiers.contains(KeyModifiers::ALT) => buf.push('\n'),
                KeyCode::Enter => return Some(Reply::Text(buf.trim().to_string())),
                KeyCode::Esc if !self.options.is_empty() => self.input = None,
                _ => {}
            }
            return None;
        }
        let n = self.options.len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.sel = (self.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1) % n,
            KeyCode::PageUp => self.body_scroll = self.body_scroll.saturating_sub(10),
            KeyCode::PageDown => self.body_scroll += 10,
            KeyCode::Char('y') if matches!(self.req, Request::Confirm { .. }) => return Some(Reply::Index(0)),
            KeyCode::Char('n') if matches!(self.req, Request::Confirm { .. }) => return Some(Reply::Index(1)),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.sel = i;
                    return self.submit();
                }
            }
            KeyCode::Enter => return self.submit(),
            _ => {}
        }
        None
    }

    fn submit(&mut self) -> Option<Reply> {
        match &self.req {
            Request::Question { .. } => {
                if self.sel == self.options.len() - 1 {
                    self.input = Some(String::new());
                    None
                } else {
                    Some(Reply::Text(self.values[self.sel].clone()))
                }
            }
            _ => Some(Reply::Index(self.sel)),
        }
    }

    /// Drawn over `area` (the main panes), so the pipeline stays visible.
    /// Returns where the body text is, the part a drag can select.
    fn draw(&self, f: &mut Frame, area: Rect) -> Option<Rect> {
        let (title, body, color) = match &self.req {
            Request::Choose { title, body, .. } => (title.clone(), body.clone(), c(INFO)),
            Request::Confirm { title, body } => (title.clone(), body.clone(), c(INFO)),
            Request::Input { prompt } => (prompt.clone(), String::new(), c(INFO)),
            Request::Multiline { prompt } => (prompt.clone(), String::new(), c(INFO)),
            Request::Question { step, ask } => (format!("{step} asks"), ask.question.clone(), c(WARN)),
        };
        let width = area.width.saturating_sub(4).clamp(20, 110).min(area.width);
        let inner_w = width.saturating_sub(4) as usize;
        let body_lines: Vec<String> = if body.is_empty() { vec![] } else { body.lines().flat_map(|l| wrap(l, inner_w)).collect() };
        let input_lines: Vec<String> = match &self.input {
            Some(buf) => {
                let mut v: Vec<String> = format!("{buf}▏").split('\n').flat_map(|l| wrap(l, inner_w.saturating_sub(2))).collect();
                if matches!(self.req, Request::Multiline { .. }) && v.len() < 4 {
                    v.resize(4, String::new());
                }
                v
            }
            None => vec![],
        };
        let list_h = if self.input.is_some() { 0 } else { self.options.len() };
        let fixed = 2 + list_h + input_lines.len() + if body_lines.is_empty() { 0 } else { 1 } + if self.input.is_some() { 2 } else { 0 };
        let max_h = area.height.saturating_sub(2) as usize;
        let body_h = body_lines.len().min(max_h.saturating_sub(fixed).max(3));
        let height = (fixed + body_h).min(max_h) as u16;
        let rect = centered(area, width, height);
        f.render_widget(Clear, rect);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(color))
            .title(Line::from(format!(" {title} ")).bold().fg(color));
        let inner = block.inner(rect).inner(ratatui::layout::Margin { horizontal: 1, vertical: 0 });
        f.render_widget(block, rect);

        let mut constraints = vec![];
        if !body_lines.is_empty() {
            constraints.push(Constraint::Length(body_h as u16));
            constraints.push(Constraint::Length(1));
        }
        if self.input.is_some() {
            constraints.push(Constraint::Length(input_lines.len() as u16 + 2));
        } else {
            constraints.push(Constraint::Length(list_h as u16));
        }
        let parts = Layout::vertical(constraints).split(inner);
        let mut i = 0;
        let mut body = None;
        if !body_lines.is_empty() {
            let max_scroll = body_lines.len().saturating_sub(body_h) as u16;
            self.body_max.set(max_scroll);
            body = Some(parts[0]);
            let scroll = self.body_scroll.min(max_scroll);
            let text: Vec<Line> = body_lines.iter().map(|l| Line::from(style_body(l))).collect();
            f.render_widget(Paragraph::new(text).scroll((scroll, 0)), parts[0]);
            if max_scroll > 0 {
                let hint = format!(" {}/{} PgUp/PgDn ", (scroll + body_h as u16).min(body_lines.len() as u16), body_lines.len());
                let r = Rect {
                    x: rect.x + rect.width.saturating_sub(hint.chars().count() as u16 + 2),
                    y: (rect.y + rect.height).saturating_sub(1),
                    width: hint.chars().count() as u16,
                    height: 1,
                }
                .intersection(rect);
                f.render_widget(Paragraph::new(hint.fg(c(MUTED))), r);
            }
            i = 2;
        }
        match &self.input {
            Some(_) => {
                let b = Block::new().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::new().fg(c(MUTED)));
                f.render_widget(Paragraph::new(input_lines.join("\n")).block(b), parts[i]);
            }
            None => {
                let lines: Vec<Line> = self
                    .options
                    .iter()
                    .enumerate()
                    .map(|(n, o)| {
                        if n == self.sel {
                            Line::from(vec![Span::from(" ❯ ").fg(color).bold(), Span::from(format!("{}  {o}", n + 1)).bold().fg(color)])
                        } else {
                            Line::from(format!("   {}  {o}", n + 1))
                        }
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), parts[i]);
            }
        }
        body
    }
}

// ------------------------------------------------------------------- helpers

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Done,
    Active,
    Pending,
}

/// The route as rows: (label, status, indent), built from the frozen
/// workflow. Entries an `on_fail` jumps back over (up to the final check)
/// are indented under a "build loop" row.
fn pipeline(st: Option<&State>) -> Vec<(String, Status, usize)> {
    let at = st.map(|s| s.at).unwrap_or_default();
    let pass = st.map(|s| s.build_pass).unwrap_or(0);
    // (label, position, indent); the build loop row has no position.
    let mut rows: Vec<(String, Option<Pos>, usize)> = vec![("profile".into(), Some(Pos::Profile), 0), ("triage ✋".into(), Some(Pos::Triage), 0)];
    if let Some(w) = st.and_then(|s| s.workflow.as_ref()) {
        if w.needs_environment() {
            rows.push(("environment".into(), Some(Pos::Environment), 0));
        }
        let fin = w.final_after();
        let span = defs::back_edges(w)
            .into_iter()
            .filter(|(from, _)| fin.is_none_or(|f| *from <= f))
            .fold(None, |acc: Option<(usize, usize)>, (from, to)| Some(acc.map_or((to, from), |(lo, hi)| (lo.min(to), hi.max(from)))));
        for (i, e) in w.entries.iter().enumerate() {
            if span.is_some_and(|(lo, _)| lo == i) {
                rows.push((if pass > 0 { format!("build loop · pass {pass}") } else { "build loop".into() }, None, 0));
            }
            let inside = span.is_some_and(|(lo, hi)| (lo..=hi).contains(&i));
            rows.push((format!("{}{}", e.id, if e.gate { " ✋" } else { "" }), Some(Pos::Entry(i)), inside as usize));
            if fin == Some(i) {
                rows.push(("final check".into(), Some(Pos::Final), 0));
            }
        }
    }
    rows.push(("acceptance ✋".into(), Some(Pos::Acceptance), 0));
    let cur = rows.iter().position(|r| r.1 == Some(at)).unwrap_or(if at == Pos::Done { rows.len() } else { 0 });
    let status = |i: usize| match i.cmp(&cur) {
        std::cmp::Ordering::Less => Status::Done,
        std::cmp::Ordering::Equal => Status::Active,
        std::cmp::Ordering::Greater => Status::Pending,
    };
    // The loop row covers its indented entries.
    let loop_rows: Vec<usize> = rows.iter().enumerate().filter(|(_, r)| r.2 == 1).map(|(i, _)| i).collect();
    rows.iter()
        .enumerate()
        .map(|(i, (label, pos, indent))| {
            let s = match (pos, loop_rows.first(), loop_rows.last()) {
                (None, Some(&lo), Some(&hi)) if (lo..=hi).contains(&cur) => Status::Active,
                (None, Some(&lo), _) => status(lo),
                _ => status(i),
            };
            (label.clone(), s, *indent)
        })
        .collect()
}

fn pane_block(title: &str, focused: bool, accent: Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(if focused { Style::new().fg(accent) } else { Style::new().fg(c(MUTED)) })
        .title(title.to_string())
}

fn line_style(l: &str) -> Style {
    if l.starts_with('⚙') {
        Style::new().fg(c(INFO))
    } else if l.starts_with('↳') || l.starts_with("stderr") {
        Style::new().fg(c(MUTED))
    } else if l.starts_with('■') {
        Style::new().fg(c(OK))
    } else if l.starts_with('#') {
        Style::new().bold()
    } else {
        Style::new()
    }
}

/// Bold for "Label:" prefixes and headings in gate bodies.
fn style_body(l: &str) -> Vec<Span<'static>> {
    if l.starts_with('#') || (l.ends_with(':') && !l.starts_with(' ')) {
        return vec![Span::from(l.to_string()).bold()];
    }
    if let Some((k, v)) = l.split_once(": ")
        && !k.starts_with(' ')
        && k.len() < 24
        && !k.contains(' ') | (k.split(' ').count() <= 3)
    {
        return vec![Span::from(format!("{k}: ")).bold(), Span::from(v.to_string())];
    }
    vec![Span::from(l.to_string())]
}

fn draw_box(f: &mut Frame, title: &str, color: Color, lines: Vec<Line>) {
    let w = lines.iter().map(|l| l.width()).max().unwrap_or(20).clamp(30, f.area().width.saturating_sub(4) as usize) as u16 + 4;
    let h = lines.len() as u16 + 2;
    let rect = centered(f.area(), w, h);
    f.render_widget(Clear, rect);
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color)).title(title.to_string().bold().fg(color));
    f.render_widget(Paragraph::new(Text::from(lines)).block(block).centered(), rect);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }.intersection(area)
}

/// Greedy word wrap by characters; words longer than the width are split.
fn wrap(s: &str, width: usize) -> Vec<String> {
    let cells: Vec<(char, Style)> = s.chars().map(|ch| (ch, Style::new())).collect();
    wrap_styled(&cells, width).into_iter().map(|l| l.into_iter().map(|c| c.0).collect()).collect()
}

/// `wrap` for characters that carry a style.
fn wrap_styled(s: &[(char, Style)], width: usize) -> Vec<Vec<(char, Style)>> {
    if width == 0 {
        return vec![];
    }
    let mut out = vec![];
    let mut cur: Vec<(char, Style)> = vec![];
    for word in s.split(|c| c.0 == ' ') {
        if !cur.is_empty() && cur.len() + 1 + word.len() > width {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push((' ', Style::new()));
        }
        if word.len() > width {
            for &c in word {
                if cur.len() == width {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push(c);
            }
        } else {
            cur.extend_from_slice(word);
        }
    }
    out.push(cur);
    out
}

/// The selected cells, as (row, first column, last column) in reading
/// order: the anchor's row to the region's right edge, whole rows, then the
/// cursor's row from the left edge. Anchor and cursor are ordered first, so a
/// drag up or left selects the same as the drag the other way.
fn selection_rows(rect: Rect, a: Position, b: Position) -> Vec<(u16, u16, u16)> {
    let (start, end) = if (a.y, a.x) <= (b.y, b.x) { (a, b) } else { (b, a) };
    let right = rect.right().saturating_sub(1);
    (start.y..=end.y).map(|y| (y, if y == start.y { start.x } else { rect.x }, if y == end.y { end.x } else { right })).collect()
}

/// The text in the selected cells: one line per row, trailing spaces
/// trimmed. A wide character fills two cells; its second cell is skipped so
/// it isn't copied as an extra space.
fn selection_text(buf: &Buffer, rows: &[(u16, u16, u16)]) -> String {
    let mut lines = vec![];
    for &(y, x0, x1) in rows {
        let mut line = String::new();
        let mut x = x0 as u32;
        while x <= x1 as u32 {
            let Some(cell) = buf.cell((x as u16, y)) else { break };
            line.push_str(cell.symbol());
            x += Span::raw(cell.symbol()).width().max(1) as u32;
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

/// The OSC 52 escape that asks the terminal to put `text` on the clipboard.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text))
}

fn clamp(p: Position, r: Rect) -> Position {
    Position::new(p.x.clamp(r.x, r.right().saturating_sub(1)), p.y.clamp(r.y, r.bottom().saturating_sub(1)))
}

/// The last `height` items, `back` items up from the end.
fn tail<T>(v: &[T], height: usize, back: usize) -> &[T] {
    let end = v.len().saturating_sub(back.min(v.len().saturating_sub(height.min(v.len()))));
    let start = end.saturating_sub(height);
    &v[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_words_and_long_tokens() {
        assert_eq!(wrap("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap("", 5), vec![""]);
    }

    fn markdown_text(text: &str, width: usize) -> Vec<String> {
        markdown_rows(text, width).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn markdown_bullets_wrap_under_their_text() {
        assert_eq!(markdown_text("- one two three four", 10), ["  • one two", "    three", "    four"]);
        assert_eq!(markdown_text("12. alpha beta", 10), ["  12. alpha", "      beta"]);
    }

    #[test]
    fn markdown_inline_markers_are_styled_and_hidden() {
        let rows = markdown_rows("a **bold** and `code`", 40);
        let spans: Vec<(&str, bool)> = rows[0].spans.iter().map(|s| (s.content.as_ref(), s.style.add_modifier.contains(Modifier::BOLD))).collect();
        assert_eq!(spans, [("  ", false), ("a ", false), ("bold", true), (" and ", false), ("code", false)]);
        assert_eq!(rows[0].spans[4].style.fg, Some(c(WARN)));
    }

    #[test]
    fn markdown_unpaired_markers_stay_literal() {
        assert_eq!(markdown_text("2 ** 3 and a ` tick", 40), ["  2 ** 3 and a ` tick"]);
    }

    #[test]
    fn markdown_rows_fit_the_width() {
        let text = "# Heading that is long\n> quoted words that wrap\n- **bold words** here\n```\nlet x = 1;\n```";
        for row in markdown_text(text, 12) {
            assert!(row.chars().count() <= 14, "{row:?}");
        }
    }

    #[test]
    fn tail_scrolls_back_but_not_past_the_top() {
        let v: Vec<i32> = (0..10).collect();
        assert_eq!(tail(&v, 3, 0), &[7, 8, 9]);
        assert_eq!(tail(&v, 3, 2), &[5, 6, 7]);
        assert_eq!(tail(&v, 3, 100), &[0, 1, 2]);
        assert_eq!(tail(&v, 20, 5), &v[..]);
    }

    pub(super) fn shipped(name: &str) -> defs::Workflow {
        defs::load(&defs::Layers::default(), &crate::config::Config::load(None).unwrap(), name).unwrap()
    }

    #[test]
    fn pipeline_marks_the_build_loop() {
        let w = shipped("small");
        let review = w.index("review").unwrap();
        let st = State { at: Pos::Entry(review), workflow: Some(w), build_pass: 2, ..Default::default() };
        let rows = pipeline(Some(&st));
        assert!(!rows.iter().any(|r| r.0.contains("design")));
        let lp = rows.iter().find(|r| r.0.starts_with("build loop")).unwrap();
        assert_eq!((lp.0.as_str(), lp.1), ("build loop · pass 2", Status::Active));
        assert_eq!(rows.iter().find(|r| r.0 == "test").unwrap().1, Status::Done);
        assert_eq!(rows.iter().find(|r| r.0 == "review").unwrap().1, Status::Active);
        // Today's sidebar: the loop is implement, test and review; the final
        // check and firedrill come after it, not in it.
        let labels: Vec<(&str, usize)> = rows.iter().map(|r| (r.0.as_str(), r.2)).collect();
        assert_eq!(
            labels,
            vec![("profile", 0), ("triage ✋", 0), ("environment", 0), ("build loop · pass 2", 0), ("implement", 1), ("test", 1), ("review", 1),
                ("final check", 0), ("firedrill", 0), ("acceptance ✋", 0)]
        );
    }

    #[test]
    fn pipeline_before_triage_and_for_refactor() {
        let rows: Vec<String> = pipeline(None).into_iter().map(|r| r.0).collect();
        assert_eq!(rows, vec!["profile", "triage ✋", "acceptance ✋"]);
        let w = shipped("refactor");
        let st = State { at: Pos::Entry(0), workflow: Some(w), ..Default::default() };
        let rows: Vec<(String, Status, usize)> = pipeline(Some(&st));
        // pin's self-loop doesn't make a build loop of its own.
        assert_eq!(rows[3], ("pin".to_string(), Status::Active, 0));
        assert_eq!(rows[4].0, "build loop");
        let w = shipped("feature");
        let st = State { at: Pos::Entry(0), workflow: Some(w), ..Default::default() };
        assert!(pipeline(Some(&st)).iter().any(|r| r.0 == "design ✋" && r.1 == Status::Active));
    }

    #[test]
    fn question_puts_the_recommendation_first_when_it_is_not_an_option() {
        let (tx, _rx) = mpsc::channel();
        let ask = Ask { question: "q".into(), options: vec!["a".into(), "b".into()], recommendation: Some("c".into()) };
        let m = Modal::new(Request::Question { step: "s".into(), ask }, tx);
        assert_eq!(m.options, vec!["★ c", "a", "b", "✎ Type my own answer…"]);
        assert_eq!(m.values, vec!["c", "a", "b"]);
    }

    #[test]
    fn selection_is_linear_and_the_same_both_ways() {
        let r = Rect::new(10, 5, 20, 6);
        let rows = selection_rows(r, Position::new(15, 6), Position::new(12, 8));
        assert_eq!(rows, vec![(6, 15, 29), (7, 10, 29), (8, 10, 12)]);
        assert_eq!(selection_rows(r, Position::new(12, 8), Position::new(15, 6)), rows);
        // One row, dragged leftward.
        assert_eq!(selection_rows(r, Position::new(20, 7), Position::new(14, 7)), vec![(7, 14, 20)]);
    }

    #[test]
    fn selected_text_trims_rows_and_copies_wide_characters_once() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 2));
        buf.set_string(0, 0, "│✅ done   │", Style::new());
        buf.set_string(0, 1, "│next line │", Style::new());
        assert_eq!(selection_text(&buf, &[(0, 1, 10), (1, 1, 5)]), "✅ done\nnext");
    }

    #[test]
    fn osc52_carries_standard_base64_of_the_utf8() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(osc52("zażółć ✅"), "\x1b]52;c;emHFvMOzxYLEhyDinIU=\x07");
    }

    #[test]
    fn mouse_capture_follows_the_config() {
        let bytes = |on, mouse| {
            let mut v = vec![];
            write_modes(&mut v, on, mouse).unwrap();
            String::from_utf8(v).unwrap()
        };
        let on = bytes(true, true);
        assert!(on.contains("\x1b[>1u") && on.contains("\x1b[?1000h") && on.contains("\x1b[?1006h"), "{on:?}");
        let off = bytes(false, true);
        assert!(off.contains("\x1b[<1u") && off.contains("\x1b[?1000l") && off.contains("\x1b[?1006l"), "{off:?}");
        assert_eq!(bytes(true, false), "\x1b[>1u");
        assert_eq!(bytes(false, false), "\x1b[<1u");
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::kb::Hit;
    use crate::state::ProofLine;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn populated() -> App {
        let mut app = App::new(DashboardConfig::default(), mpsc::channel().0);
        let st = State {
            slug: "archive-items".into(),
            request: "Archived items should leave the default list".into(),
            workflow: Some(super::tests::shipped("feature")),
            round: 1,
            build_pass: 2,
            at: Pos::Entry(3),
            criteria: vec!["an owner can archive an item".into(), "archived items leave the default list".into()],
            proof: vec![ProofLine {
                criterion: "an owner can archive an item".into(),
                kind: "test".into(),
                evidence: "test_archive_by_owner in tests/items.rs".into(),
                data: "item created through the API by its owner".into(),
                before: "fails before".into(),
                checked: String::new(),
            }],
            decisions: vec!["Soft delete or flag? → flag (archived_at)".into()],
            context: vec![Hit { label: "ITEMS > Lifecycle § Archiving".into(), url: "https://wiki/x".into(), score: 0.71, query: "archive".into(), ..Default::default() }],
            ..Default::default()
        };
        app.msg(Msg::State(Box::new(st)));
        app.msg(Msg::Log(Level::Step, "review (pass) → codex".into()));
        app.msg(Msg::Log(Level::Info, "build pass 2: fixed; src/items/api.rs".into()));
        app.msg(Msg::AgentStart { label: "r1p2-review-pass".into(), agent: "codex".into() });
        for l in ["⚙ Bash git diff 3f2a9c1 8be01d2 -- .", "⚙ Read src/items/api.rs", "Checking the access check on PUT /items/{id}…", "↳ error: no such file"] {
            app.msg(Msg::AgentLine { label: "r1p2-review-pass".into(), line: l.into() });
        }
        app.spent = Usage { cost: 0.42, input: 120, cache_write: 18_000, cache_read: 1_210_000, output: 9_400 };
        app
    }

    fn screen(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_the_main_screen() {
        let s = screen(&populated(), 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["scarn", "Archived items should leave", "build loop · pass 2", "r1p2-review-pass", "codex", "⚙ Read src/items/api.rs", "1 Log", "$0.42 · 1.24M tok"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
    }

    #[test]
    fn renders_a_question_modal() {
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        let ask = Ask {
            question: "Should archived items still be reachable by direct link?".into(),
            options: vec!["Yes, read-only".into(), "No, 404".into()],
            recommendation: Some("Yes, read-only".into()),
        };
        app.msg(Msg::Ask(Request::Question { step: "design".into(), ask }, tx));
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["design asks", "reachable by direct link", "★ Yes, read-only", "Type my own answer", "waiting for you"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
    }

    #[test]
    fn tiny_terminals_dont_panic() {
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Choose { title: "t".into(), body: "a long body ".repeat(50), options: vec!["a".into(), "b".into()] }, tx));
        for w in [1, 5, 10, 25, 30, 40, 59, 60, 61, 80, 120, 300] {
            for h in [1, 3, 5, 8, 12, 14, 15, 16, 24, 80] {
                screen(&app, w, h);
                screen(&populated(), w, h);
            }
        }
    }

    #[test]
    fn modal_keys_answer_questions() {
        let (tx, _rx) = mpsc::channel();
        let ask = Ask { question: "q".into(), options: vec!["a".into(), "b".into()], recommendation: None };
        let mut m = Modal::new(Request::Question { step: "s".into(), ask }, tx);
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        assert!(m.key(key(KeyCode::Down)).is_none());
        assert!(matches!(m.key(key(KeyCode::Enter)), Some(Reply::Text(t)) if t == "b"));
        // The last entry switches to typing.
        m.sel = 2;
        assert!(m.key(key(KeyCode::Enter)).is_none());
        for c in "own".chars() {
            m.key(key(KeyCode::Char(c)));
        }
        assert!(matches!(m.key(key(KeyCode::Enter)), Some(Reply::Text(t)) if t == "own"));
    }

    #[test]
    fn config_shapes_the_screen() {
        let cfg = DashboardConfig {
            sidebar_width: 40,
            show_cost: false,
            default_tab: crate::config::TabName::Decisions,
            tool_calls: ToolCalls::Errors,
            accent: "#ff8800".into(),
            ..Default::default()
        };
        let mut app = App::new(cfg, mpsc::channel().0);
        let base = populated();
        app.msg(Msg::State(Box::new(base.st.clone().unwrap())));
        app.msg(Msg::AgentStart { label: "r1p1-test-area".into(), agent: "claude".into() });
        for l in ["⚙ Bash cargo test", "↳ error: exit 101", "3 tests failed"] {
            app.msg(Msg::AgentLine { label: "r1p1-test-area".into(), line: l.into() });
        }
        app.spent.cost = 1.5;
        app.spent.cache_read = 2_000_000;
        let s = screen(&app, 120, 30);
        assert!(!s.contains("$1.50") && !s.contains("2.00M"), "cost hidden");
        assert!(!s.contains("⚙ Bash cargo test"), "tool calls hidden");
        assert!(s.contains("↳ error: exit 101") && s.contains("3 tests failed"));
        assert!(s.contains("Soft delete or flag?"), "opens on the Decisions tab");
        // The pipeline column is 40 wide: the agent pane's border starts at x = 40.
        let agent_row = s.lines().nth(2).unwrap();
        assert_eq!(agent_row.chars().nth(40), Some('╭'), "{agent_row}");
        assert_eq!(app.accent, c(Color::Rgb(0xff, 0x88, 0x00)));
    }

    fn chatting() -> App {
        let mut app = App::new(DashboardConfig::default(), mpsc::channel().0);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_auto: false, attached: 2 });
        app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: "how is pagination done in the items API?".into() });
        app.msg(Msg::Chat {
            role: "assistant".into(),
            who: "claude".into(),
            text: "## Offset pagination\nIt's offset/limit in `src/items/api.rs`:\n```rust\nlet page = q.offset.unwrap_or(0);\n```\nCursors would need:\n- an **index** on `created_at`, which costs a migration and some write overhead on every insert\n- a stable sort key\n> worth it past ~1M rows".into(),
        });
        app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: "and what would cursors cost us?".into() });
        app.msg(Msg::AgentStart { label: "chat-2".into(), agent: "claude".into() });
        app.msg(Msg::AgentLine { label: "chat-2".into(), line: "⚙ Read migrations/0007_items.sql".into() });
        app
    }

    #[test]
    fn renders_the_chat_view() {
        let app = chatting();
        assert_eq!(app.view, View::Chat);
        let s = screen(&app, 120, 40);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["chat · claude", "Session", "+2 sources", "/run <request>", "▍ you · ", "how is pagination done", "Offset pagination",
            "│ let page = q.offset.unwrap_or(0);", "claude is working", "⚙ Read migrations/0007_items.sql", "claude is answering", "Enter  send"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        assert!(!s.contains("## Offset"), "headings render without their #");
    }

    #[test]
    fn chat_pane_over_a_running_workflow() {
        let mut app = chatting();
        app.msg(Msg::AgentEnd { label: "chat-2".into(), secs: 3, ok: true, usage: Some(Usage { cost: 0.05, ..Default::default() }) });
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        app.msg(Msg::AgentStart { label: "r1p2-review-pass".into(), agent: "codex".into() });
        app.msg(Msg::AgentLine { label: "r1p2-review-pass".into(), line: "⚙ Bash git diff".into() });
        assert_eq!(app.view, View::Workflow);
        // `c` opens the chat pane; typing goes to it, not to the tab keys.
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.key(key(KeyCode::Char('c')));
        for ch in "why 2?".chars() {
            app.key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.input, "why 2?");
        assert_eq!(app.tab, 0, "the 2 was typed, not a tab switch");
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["build loop · pass 2", "r1p2-review-pass", "⚙ Bash git diff", "read-only while the workflow runs", "why 2?", "Esc  close chat"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        assert!(!s.contains("chat-2"), "chat agents stay out of the step pane");
        // The workflow ends: back to the chat view.
        app.msg(Msg::Workflow(false));
        assert_eq!((app.view, app.chat_open), (View::Chat, false));
    }

    #[test]
    fn a_new_dialog_ignores_keys_typed_for_the_chat() {
        let mut app = chatting();
        let (tx, rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Confirm { title: "Is the work done correctly?".into(), body: String::new() }, tx));
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(rx.try_recv().is_err(), "an `n` typed as the dialog opened must not answer it");
        if let Overlay::Modal(m) = &mut app.overlay {
            m.opened -= GRACE;
        }
        app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(rx.try_recv(), Ok(Reply::Index(0))));
    }

    #[test]
    fn sending_echoes_and_holds_messages_while_the_agent_answers() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(DashboardConfig::default(), tx);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_auto: false, attached: 0 });
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        for ch in "hi".chars() {
            app.key(key(KeyCode::Char(ch)));
        }
        app.key(key(KeyCode::Enter));
        assert_eq!(rx.try_recv().unwrap(), "hi");
        assert_eq!(app.chat.last().unwrap().role, "user");
        app.msg(Msg::AgentStart { label: "chat-1".into(), agent: "claude".into() });
        for ch in "more".chars() {
            app.key(key(KeyCode::Char(ch)));
        }
        app.key(key(KeyCode::Enter));
        assert!(rx.try_recv().is_err(), "held while claude answers");
        assert_eq!(app.input, "more", "kept for later");
        // Commands still go through.
        app.input = "/kb on".into();
        app.key(key(KeyCode::Enter));
        assert_eq!(rx.try_recv().unwrap(), "/kb on");
    }

    /// A chat-only session, idle, with its sent messages readable from `rx`.
    fn idle_chat() -> (App, Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(DashboardConfig::default(), tx);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_auto: false, attached: 0 });
        (app, rx)
    }

    fn type_in(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    #[test]
    fn shift_enter_starts_a_new_line_and_sends_nothing() {
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        // The chat view.
        let (mut app, rx) = idle_chat();
        assert_eq!(app.view, View::Chat);
        type_in(&mut app, "first");
        app.key(shift_enter);
        type_in(&mut app, "second");
        assert_eq!(app.input, "first\nsecond");
        assert!(rx.try_recv().is_err(), "Shift-Enter sent the message");
        assert!(app.chat.is_empty(), "nothing echoed");
        // Enter then sends both lines as one message.
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), "first\nsecond");
        assert_eq!(app.input, "");

        // The chat pane opened over a running workflow.
        let (mut app, rx) = idle_chat();
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(app.chat_open);
        type_in(&mut app, "why");
        app.key(shift_enter);
        assert_eq!(app.input, "why\n");
        assert!(rx.try_recv().is_err(), "Shift-Enter sent the message from the chat pane");
        assert!(app.chat_open, "the pane stays open");
    }

    #[test]
    fn alt_enter_sends_like_enter() {
        let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        let (mut app, rx) = idle_chat();
        type_in(&mut app, "hi");
        app.key(alt_enter);
        assert_eq!(rx.try_recv().unwrap(), "hi");
        assert_eq!(app.input, "", "sent and cleared, no new line");
        assert_eq!(app.chat.last().map(|e| (e.role.as_str(), e.text.as_str())), Some(("user", "hi")));
        // Empty input: nothing to send, and no new line either.
        app.key(alt_enter);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.input, "");
    }

    #[test]
    fn plain_enter_sends_ignores_empty_and_holds_while_answering() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let (mut app, rx) = idle_chat();
        // Empty and blank input is ignored.
        app.key(enter);
        type_in(&mut app, "  ");
        app.key(enter);
        assert!(rx.try_recv().is_err(), "blank input was sent");
        assert!(app.chat.is_empty());
        app.input.clear();
        type_in(&mut app, "hi");
        app.key(enter);
        assert_eq!(rx.try_recv().unwrap(), "hi");
        assert_eq!(app.input, "");
        // While the chat agent answers: held, with a note.
        app.msg(Msg::AgentStart { label: "chat-1".into(), agent: "claude".into() });
        type_in(&mut app, "more");
        app.key(enter);
        assert!(rx.try_recv().is_err(), "held while claude answers");
        assert_eq!(app.input, "more");
        let last = app.chat.last().unwrap();
        assert_eq!((last.role.as_str(), last.text.as_str()), ("system", "claude is still answering; send this when it's done."));
    }

    #[test]
    fn the_chat_shows_shift_enter_not_alt_enter() {
        // Chat only: the input box's title and the footer.
        // The old key is spelled split, so a grep for it over src only finds real UI text.
        let (app, _rx) = idle_chat();
        let s = screen(&app, 140, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        assert!(s.contains("Enter send · Shift-Enter new line · /help"), "input hint\n{s}");
        assert!(s.contains("Shift-Enter  new line"), "footer hint\n{s}");
        assert!(!s.contains(concat!("Alt", "-Enter")), "{s}");
        // The chat view while a workflow has state (the Ctrl-W footer).
        let (mut app, _rx) = idle_chat();
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        assert_eq!(app.view, View::Chat);
        let s = screen(&app, 140, 30);
        assert!(s.contains("Shift-Enter  new line") && s.contains("Ctrl-W  workflow"), "{s}");
        assert!(!s.contains(concat!("Alt", "-Enter")), "{s}");
    }

    #[test]
    fn multiline_dialog_keys_are_unchanged() {
        let (tx, _rx) = mpsc::channel();
        let mut m = Modal::new(Request::Multiline { prompt: "Describe the work".into() }, tx);
        let key = |c, mods| KeyEvent::new(c, mods);
        for ch in "one".chars() {
            assert!(m.key(key(KeyCode::Char(ch), KeyModifiers::NONE)).is_none());
        }
        assert!(m.key(key(KeyCode::Enter, KeyModifiers::NONE)).is_none(), "Enter doesn't submit");
        assert!(m.key(key(KeyCode::Char('2'), KeyModifiers::NONE)).is_none());
        assert!(m.key(key(KeyCode::Enter, KeyModifiers::SHIFT)).is_none(), "Shift-Enter doesn't submit");
        assert!(m.key(key(KeyCode::Char('3'), KeyModifiers::NONE)).is_none());
        assert_eq!(m.input.as_deref(), Some("one\n2\n3"));
        assert!(matches!(m.key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)), Some(Reply::Text(t)) if t == "one\n2\n3"));
    }

    // ------------------------------------------------------------- mouse

    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    fn frame(app: &App, w: u16, h: u16) -> Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        term.backend().buffer().clone()
    }

    fn reversed(buf: &Buffer) -> Vec<Position> {
        buf.area.positions().filter(|p| buf[*p].modifier.contains(Modifier::REVERSED)).collect()
    }

    fn rect_of(app: &App, region: Region) -> Rect {
        app.regions.borrow().iter().find(|(r, _)| *r == region).unwrap().1
    }

    fn mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) {
        app.mouse(MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE });
    }

    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        frame(app, 120, 30);
        mouse(app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
        frame(app, 120, 30);
        mouse(app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
    }

    #[test]
    fn a_drag_selects_and_copies_only_agent_pane_text() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x + 2, r.y), (r.x + 5, r.y + 1));
        let buf = frame(&app, 120, 30);
        let lit = reversed(&buf);
        assert!(!lit.is_empty());
        assert!(lit.iter().all(|p| r.contains(*p)), "{lit:?} outside {r:?}");
        assert_eq!(app.copied.as_deref(), Some("Bash git diff 3f2a9c1 8be01d2 -- .\n⚙ Read"));
        let s = screen(&app, 120, 30);
        assert!(s.lines().last().unwrap().contains("copied 2 lines"), "{s}");
    }

    #[test]
    fn a_drag_stops_at_the_edge_of_the_pane_it_started_in() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        // Down over the tabs, then left over the sidebar.
        drag(&mut app, (r.x, r.y + 2), (0, 25));
        let buf = frame(&app, 120, 30);
        assert!(reversed(&buf).iter().all(|p| r.contains(*p)));
        let text = app.copied.clone().unwrap();
        assert!(text.starts_with("Checking the access check") && !text.contains('│') && !text.contains("Log"), "{text:?}");
    }

    #[test]
    fn presses_outside_the_panes_and_clicks_select_nothing() {
        let mut app = populated();
        frame(&app, 120, 30);
        let tabs = rect_of(&app, Region::Tabs);
        // Header, sidebar, footer, the tab titles and a pane border.
        for (x, y) in [(5, 0), (3, 6), (50, 29), (tabs.x + 1, tabs.y - 1), (26, 6)] {
            drag(&mut app, (x, y), (x + 10, y + 3));
            assert_eq!((app.selection.get(), app.copied.as_deref()), (None, None), "at {x},{y}");
            assert!(reversed(&frame(&app, 120, 30)).is_empty());
        }
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 4, r.y));
        assert!(app.selection.get().is_some());
        app.copied = None;
        drag(&mut app, (r.x + 1, r.y + 1), (r.x + 1, r.y + 1));
        assert_eq!((app.selection.get(), app.copied.as_deref()), (None, None), "a click clears and copies nothing");
    }

    #[test]
    fn clicks_focus_and_the_wheel_scrolls_the_pane_under_it() {
        let mut app = populated();
        frame(&app, 120, 30);
        let (agent, tabs) = (rect_of(&app, Region::Agent(0)), rect_of(&app, Region::Tabs));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), tabs.x, tabs.y);
        assert!(app.focus == Focus::Tabs);
        let s = frame(&app, 120, 30);
        assert_eq!(s[(tabs.x - 1, tabs.y - 2)].fg, app.accent, "the tabs get the accent border");
        mouse(&mut app, MouseEventKind::ScrollUp, agent.x, agent.y);
        assert!(app.focus == Focus::Tabs, "the wheel doesn't focus");
        assert_eq!(app.agent_scroll, 3);
        mouse(&mut app, MouseEventKind::ScrollDown, agent.x, agent.y);
        mouse(&mut app, MouseEventKind::ScrollDown, agent.x, agent.y);
        assert_eq!(app.agent_scroll, 0, "never past the end");
        mouse(&mut app, MouseEventKind::ScrollUp, 3, 6);
        assert_eq!((app.agent_scroll, app.tab_scroll), (0, 0), "the sidebar doesn't scroll");
        // A top-reading tab: down shows later rows, up earlier.
        app.tab = 4;
        frame(&app, 120, 30);
        mouse(&mut app, MouseEventKind::ScrollDown, tabs.x, tabs.y);
        assert_eq!(app.tab_scroll, 3.min(app.tab_max.get()));
        mouse(&mut app, MouseEventKind::ScrollUp, tabs.x, tabs.y);
        assert_eq!(app.tab_scroll, 0);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), agent.x, agent.y);
        assert!(app.focus == Focus::Agent);
    }

    #[test]
    fn a_dialog_takes_the_mouse() {
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        let ask = Ask { question: "Which way?\nThe long one or the short one.".into(), options: vec!["long".into(), "short".into()], recommendation: None };
        app.msg(Msg::Ask(Request::Question { step: "design".into(), ask }, tx));
        frame(&app, 120, 30);
        let regions: Vec<Region> = app.regions.borrow().iter().map(|r| r.0).collect();
        assert_eq!(regions, vec![Region::Dialog]);
        let body = rect_of(&app, Region::Dialog);
        drag(&mut app, (body.x, body.y), (body.x + 200, body.y));
        assert_eq!(app.copied.as_deref(), Some("Which way?"));
        assert!(reversed(&frame(&app, 120, 30)).iter().all(|p| body.contains(*p)));
        // Under the dialog, the tabs don't take focus.
        app.copied = None;
        drag(&mut app, (100, 28), (110, 28));
        assert!(app.focus == Focus::Agent && app.copied.is_none());

        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        app.overlay = Overlay::QuitConfirm;
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        assert!(matches!(app.overlay, Overlay::QuitConfirm) && app.copied.is_none());
    }

    #[test]
    fn keys_wheel_and_layout_changes_clear_the_selection() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        app.key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(app.selection.get().is_none() && reversed(&frame(&app, 120, 30)).is_empty());
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        mouse(&mut app, MouseEventKind::ScrollDown, 3, 6);
        assert!(app.selection.get().is_none());
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        assert!(reversed(&frame(&app, 100, 30)).is_empty(), "a resize moves the pane");
        assert!(app.selection.get().is_none());
    }

    #[test]
    fn mouse_off_ignores_the_mouse() {
        let mut app = App::new(DashboardConfig { mouse: false, ..Default::default() }, mpsc::channel().0);
        app.msg(Msg::AgentStart { label: "a".into(), agent: "claude".into() });
        app.msg(Msg::AgentLine { label: "a".into(), line: "some output".into() });
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        mouse(&mut app, MouseEventKind::ScrollUp, r.x, r.y);
        assert!(app.selection.get().is_none() && app.copied.is_none() && app.agent_scroll == 0);
    }

    #[test]
    fn a_wide_character_in_the_proof_tab_is_copied_once() {
        let mut app = populated();
        app.tab = 1;
        let buf = frame(&app, 120, 30);
        let tabs = rect_of(&app, Region::Tabs);
        let y = (tabs.y..tabs.bottom()).find(|&y| buf[(tabs.x, y)].symbol() == "✅").unwrap();
        drag(&mut app, (tabs.x, y), (tabs.right() + 10, y));
        assert_eq!(app.copied.as_deref(), Some("✅ an owner can archive an item"));
    }

    #[test]
    fn the_wheel_scrolls_the_log_chat_dialog_and_reading_tabs_within_their_ends() {
        let mut app = populated();
        frame(&app, 120, 30);
        let tabs = rect_of(&app, Region::Tabs);
        // The log follows its end.
        mouse(&mut app, MouseEventKind::ScrollUp, tabs.x, tabs.y);
        assert_eq!(app.tab_scroll, 3);
        for _ in 0..3 {
            mouse(&mut app, MouseEventKind::ScrollDown, tabs.x, tabs.y);
        }
        assert_eq!(app.tab_scroll, 0);
        // A top-reading tab stops at its last row.
        app.tab = 1;
        frame(&app, 120, 16);
        let tabs = rect_of(&app, Region::Tabs);
        let max = app.tab_max.get();
        assert!(max > 3, "the proof tab must overflow a short screen: {max}");
        mouse(&mut app, MouseEventKind::ScrollDown, tabs.x, tabs.y);
        assert_eq!(app.tab_scroll, 3);
        for _ in 0..20 {
            mouse(&mut app, MouseEventKind::ScrollDown, tabs.x, tabs.y);
        }
        assert_eq!(app.tab_scroll, max);
        mouse(&mut app, MouseEventKind::ScrollUp, tabs.x, tabs.y);
        assert_eq!(app.tab_scroll, max - 3);

        let mut app = chatting();
        frame(&app, 120, 30);
        let chat = rect_of(&app, Region::Chat);
        mouse(&mut app, MouseEventKind::ScrollUp, chat.x, chat.y);
        assert_eq!(app.chat_scroll, 3);
        mouse(&mut app, MouseEventKind::ScrollDown, chat.x, chat.y);
        mouse(&mut app, MouseEventKind::ScrollDown, chat.x, chat.y);
        assert_eq!(app.chat_scroll, 0);

        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        let body = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        app.msg(Msg::Ask(Request::Choose { title: "t".into(), body, options: vec!["a".into(), "b".into()] }, tx));
        frame(&app, 120, 30);
        let d = rect_of(&app, Region::Dialog);
        let scroll = |app: &App| if let Overlay::Modal(m) = &app.overlay { (m.body_scroll, m.body_max.get()) } else { unreachable!() };
        mouse(&mut app, MouseEventKind::ScrollDown, d.x, d.y);
        assert_eq!(scroll(&app).0, 3);
        let buf = frame(&app, 120, 30);
        assert_eq!(selection_text(&buf, &[(d.y, d.x, d.right() - 1)]), "line 4", "later content at the top");
        for _ in 0..20 {
            mouse(&mut app, MouseEventKind::ScrollDown, d.x, d.y);
        }
        let (s, max) = scroll(&app);
        assert!(max > 3 && s == max, "{s} {max}");
        mouse(&mut app, MouseEventKind::ScrollUp, d.x, d.y);
        assert_eq!(scroll(&app).0, max - 3);
    }

    #[test]
    fn the_finished_box_ignores_the_mouse() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        let (tx, _rx) = mpsc::channel();
        app.msg(Msg::Finish { outcome: "done".into(), ok: true, done: tx });
        frame(&app, 120, 30);
        assert!(app.regions.borrow().is_empty());
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        mouse(&mut app, MouseEventKind::ScrollUp, r.x, r.y);
        assert!(matches!(app.overlay, Overlay::Finished { .. }));
        assert!(app.copied.is_none() && app.selection.get().is_none() && app.agent_scroll == 0);
        assert!(reversed(&frame(&app, 120, 30)).is_empty());
    }

    #[test]
    fn a_press_or_a_new_dialog_clears_the_selection() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        assert!(!reversed(&frame(&app, 120, 30)).is_empty());
        // A press on the sidebar.
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 3, 6);
        assert!(app.selection.get().is_none() && reversed(&frame(&app, 120, 30)).is_empty());
        // A dialog opening takes the agent pane's region away.
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        let (tx, _rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Confirm { title: "ok?".into(), body: String::new() }, tx));
        assert!(reversed(&frame(&app, 120, 30)).is_empty());
        assert!(app.selection.get().is_none());
    }

    #[test]
    fn a_click_in_the_agent_pane_moves_the_accent_border_there() {
        let mut app = populated();
        app.focus = Focus::Tabs;
        frame(&app, 120, 30);
        let (agent, tabs) = (rect_of(&app, Region::Agent(0)), rect_of(&app, Region::Tabs));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), agent.x + 3, agent.y + 1);
        assert!(app.focus == Focus::Agent);
        let s = frame(&app, 120, 30);
        assert_eq!(s[(agent.x - 1, agent.y - 1)].fg, app.accent);
        assert_ne!(s[(tabs.x - 1, tabs.y - 2)].fg, app.accent);
    }
}
