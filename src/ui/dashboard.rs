//! Full-screen dashboard: the pipeline, live agent output, and the work's
//! state in tabs. It runs on its own thread and owns the terminal; the
//! engine sends it messages, and blocks on a reply channel whenever it
//! needs the user.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

use super::theme::{self, ACCENT, CHIP, ERR, INFO, INK, LINK, MUTED, OK, SOFT, WARN, c};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Tabs};
use ratatui::Frame;

use super::{Frontend, Paused, history, strip_ansi};
use crate::agent::{Kind, Usage, is_chat, kind};
use crate::config::{DashboardConfig, RecordKey, SpeechConfig, ToolCalls};
use crate::results::Ask;
use crate::speech;
use crate::state::{Pos, State};
use crate::thread::{CardKind, How, Round, RoundKind, Thread, ThreadEvent, Who};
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
    Chat { role: String, who: String, text: String },
    ChatInfo { agent: String, kb_on: bool, attached: usize },
    ChatClear,
    Workflow(bool),
    Close(Sender<()>),
    /// The work's thread, whole, after every change (T9).
    Thread(Box<Thread>),
    /// A terminal event (key, mouse, resize), from [`forward_input`].
    Input(std::io::Result<Event>),
    /// What speech run `run` did; a run that is no longer `App::speech`'s
    /// is dropped (S22).
    Speech { run: u64, event: speech::Event },
}

pub struct Dashboard {
    tx: Sender<Msg>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// What the user sends in the chat.
    inbox: Mutex<Receiver<String>>,
    /// What the user does in the workflow thread.
    thread_inbox: Mutex<Receiver<ThreadEvent>>,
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
/// across the whole screen). Bracketed paste (not on Windows) makes a paste arrive as one
/// `Event::Paste` instead of keystrokes, so a newline in it doesn't send the
/// message halfway through. Turning the modes on also hooks panics, so a
/// crash doesn't leave the shell in kitty-keyboard or mouse mode. Errors are
/// ignored: a terminal that can't do it just keeps plain Enter.
fn terminal_modes(on: bool, mouse: bool) {
    let windows = cfg!(windows);
    if on {
        // Runs before ratatui's own hook (installed by try_init), which
        // leaves the alternate screen.
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = write_modes(&mut std::io::stdout(), false, mouse, windows);
            next(info);
        }));
    }
    let _ = write_modes(&mut std::io::stdout(), on, mouse, windows);
}

fn write_modes(out: &mut impl Write, on: bool, mouse: bool, windows: bool) -> std::io::Result<()> {
    use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
    // Each mode is set on its own: on Windows the keyboard flags are
    // unsupported (an error), and that must not skip the mouse capture.
    // Without it the wheel reaches the prompt as arrow keys.
    //
    // Bracketed paste is never turned on on Windows: crossterm's Windows
    // event reader can't deliver `Event::Paste`, and a console with VT
    // support would honour the mode anyway, so the paste markers would
    // arrive as keys (`Esc` closing the chat pane, `[200~` typed in the box).
    if on {
        let _ = crossterm::queue!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
        if mouse {
            let _ = crossterm::queue!(out, EnableMouseCapture);
        }
        if !windows {
            let _ = crossterm::queue!(out, EnableBracketedPaste);
        }
    } else {
        let _ = crossterm::queue!(out, PopKeyboardEnhancementFlags);
        if mouse {
            let _ = crossterm::queue!(out, DisableMouseCapture);
        }
        if !windows {
            let _ = crossterm::queue!(out, DisableBracketedPaste);
        }
    }
    out.flush()
}

/// Input that comes in bursts and only moves something (a scroll, a drag
/// extending a selection, the pointer): a batch of it draws as one frame.
fn is_streaming(e: &Event) -> bool {
    matches!(e, Event::Mouse(m) if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::Drag(_) | MouseEventKind::Moved))
        || matches!(e, Event::Resize(..))
}

/// The Message boxes' cursor: a full block, easy to spot.
const CURSOR: &str = "█";

/// Reads terminal events on their own thread and sends them down the app's
/// channel, so a keypress wakes the loop as soon as it arrives instead of
/// waiting out the redraw timeout. Stops within one poll once `stop` is set,
/// after the first read error (which it forwards), or when the app is gone.
fn forward_input(tx: Sender<Msg>, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("dashboard-input".into()).spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let e = match event::poll(Duration::from_millis(50)) {
                Ok(false) => continue,
                Ok(true) => event::read(),
                Err(e) => Err(e),
            };
            let failed = e.is_err();
            if tx.send(Msg::Input(e)).is_err() || failed {
                return;
            }
        }
    })
}

impl Dashboard {
    pub fn start(cfg: DashboardConfig, speech: Option<SpeechConfig>) -> Result<Dashboard> {
        let (tx, rx) = mpsc::channel();
        let (chat_tx, inbox) = mpsc::channel();
        let (thread_tx, thread_inbox) = mpsc::channel();
        // ratatui::init enters the alternate screen and raw mode, and
        // installs a panic hook that restores the terminal.
        let terminal = ratatui::try_init()?;
        let mouse = cfg.mouse;
        terminal_modes(true, mouse);
        let input_tx = tx.clone();
        let app_tx = tx.clone();
        let thread = std::thread::Builder::new().name("dashboard".into()).spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            let r = forward_input(input_tx, stop.clone()).map_err(anyhow::Error::from).and_then(|reader| {
                let mut app = App::new(cfg, chat_tx);
                app.thread_tx = thread_tx;
                app.tx = app_tx;
                app.set_speech(speech.as_ref());
                let r = app.run(terminal, rx);
                // The reader must be done before the terminal goes back to
                // the shell, or it would swallow the shell's keystrokes.
                stop.store(true, Ordering::Relaxed);
                let _ = reader.join();
                r
            });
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
        Ok(Dashboard { tx, thread: Mutex::new(Some(thread)), inbox: Mutex::new(inbox), thread_inbox: Mutex::new(thread_inbox) })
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
    fn chat_read(&self) -> Option<String> {
        self.inbox.lock().unwrap().recv().ok()
    }
    fn chat_message(&self, role: &str, who: &str, text: &str) {
        self.send(Msg::Chat { role: role.into(), who: who.into(), text: text.into() })
    }
    fn chat_info(&self, agent: &str, kb_on: bool, attached: usize, _spent: &Usage) {
        self.send(Msg::ChatInfo { agent: agent.into(), kb_on, attached })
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
    fn thread(&self, t: &Thread) {
        self.send(Msg::Thread(Box::new(t.clone())))
    }
    /// Shows the round and waits for what the user does with it; no dialog
    /// opens and nothing takes the focus. A closed dashboard pauses.
    fn settle(&self, t: &Thread) -> Result<ThreadEvent> {
        self.thread(t);
        self.thread_inbox.lock().unwrap().recv().map_err(|_| Paused.into())
    }
}

// ----------------------------------------------------------------------- app

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TABS: [&str; 4] = ["Criteria & proof", "Decisions", "Knowledge", "State"];
/// Lines an agent pane keeps; a history loaded from disk keeps as many.
pub(super) const MAX_LINES: usize = 5000;

/// Whether an agent line shows with the `tool_calls` setting. The live pane
/// and the history replay both filter through it, so they show the same.
pub(super) fn shown(tool_calls: ToolCalls, line: &str) -> bool {
    match tool_calls {
        ToolCalls::All => true,
        ToolCalls::Errors => !line.starts_with('⚙'),
        ToolCalls::None => !line.starts_with('⚙') && !line.starts_with('↳'),
    }
}

struct AgentPane {
    label: String,
    agent: String,
    lines: Vec<String>,
    started: Instant,
    ended: Option<(u64, bool)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus {
    Agent,
    Tabs,
    Pipeline,
    /// The workflow thread, in the bottom pane (`Ctrl-T`).
    Thread,
}

/// The thread's input box answers a card instead of talking: `Alt-E`, or
/// an option that needs the user's words.
struct Edit {
    card: usize,
    pick: Option<usize>,
    /// The box's title: `Answer for card 2`, `What should change?`.
    title: String,
}

/// The agent area pinned to one run of one pipeline row, instead of
/// following the live agents.
#[derive(Clone, PartialEq, Debug)]
struct Pinned {
    /// The row's key (`State::row_key`).
    row: String,
    /// Index into the state's runs; None when the row hasn't run.
    run: Option<usize>,
}

/// Where a history pane's lines come from.
enum Source<'a> {
    Lines(&'a [String]),
    Missing(String),
}

/// A part of the screen a drag can select in. `draw` lists them for each
/// frame; everything else (sidebars, header, footer, borders, tab titles,
/// the Message box) can't be selected.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Region {
    /// Index among the agent panes shown.
    Agent(usize),
    Tabs,
    /// Takes clicks to pick a row, but isn't selectable.
    Pipeline,
    Chat,
    Dialog,
    Thread,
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
    Modal(Box<Modal>),
    QuitConfirm,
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

#[derive(Default)]
struct ChatRows {
    width: usize,
    entries: Vec<Vec<Line<'static>>>,
}

struct App {
    cfg: DashboardConfig,
    chat_tx: Sender<String>,
    view: View,
    /// This session has a chat (scarn started without a workflow request).
    chat_mode: bool,
    /// The chat pane is open over the workflow view.
    chat_open: bool,
    /// The chat view shows the Session pane on the left (`Ctrl-S` hides it
    /// and the chat takes the whole width).
    session_pane: bool,
    workflow_active: bool,
    chat: Vec<ChatEntry>,
    /// `chat` formatted for the last drawn width, one row list per entry.
    /// Entries never change once pushed, so `draw_chat` only formats new
    /// ones; a new width or `/clear` starts it over.
    chat_rows: RefCell<ChatRows>,
    input: String,
    /// Where the Message box's cursor is, in `char`s of `input` (not bytes,
    /// so `ż` is one step; docs/chat-input.md CI2). Set with `input` through
    /// `set_input`; keys clamp it before use.
    cursor: usize,
    /// The column a run of `↑`/`↓` started at, so passing a short row
    /// doesn't lose it (CI4). Any other key clears it.
    goal: Option<usize>,
    /// The Message box's first shown row: it moves only as far as needed to
    /// keep the cursor's row in view (CI9). Set by `draw_chat`.
    input_top: Cell<usize>,
    /// The width the Message box's text was last wrapped at, so `↑`/`↓`
    /// walk the rows drawn (CI3). 0 before the first draw: no wrapping.
    input_w: Cell<usize>,
    /// Prompts sent from the Message box this session, oldest first: `↑`/`↓`
    /// walk them. Kept here, not derived from `chat`, so `/clear` keeps them.
    sent: Vec<String>,
    /// While walking `sent`: the index shown, and the draft typed before the
    /// first `↑` with its cursor. Any edit ends the walk.
    recall: Option<(usize, String, usize)>,
    chat_scroll: usize,
    chat_agent: String,
    kb_on: bool,
    attached: usize,
    accent: Color,
    st: Option<State>,
    /// What the engine logged (step titles, info, warnings, gate panels):
    /// level, time, text. The State tab shows them, newest first.
    messages: Vec<(Level, String, String)>,
    agents: Vec<AgentPane>,
    /// Some while the agent area shows a picked run (history).
    history: Option<Pinned>,
    /// The history panes show the runs' prompts instead of their output.
    prompt: bool,
    /// Lines read from the work dir, by `<dir>/<name>` and whether it's the
    /// prompt; None when the files are missing. Read when a run is picked,
    /// kept for the session: a finished run's files don't change.
    disk: HashMap<(PathBuf, bool), Option<Vec<String>>>,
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
    /// A footer message, its colour and when it was set.
    notice: Option<(String, Color, Instant)>,
    /// Stops the running agents of one kind: `agent::stop`, or a recorder
    /// in the key tests.
    stop: Box<dyn Fn(Kind)>,
    /// Runs Ctrl-C asked to stop, until their `AgentEnd`: they no longer
    /// count as running, so the next Ctrl-C goes on down the list.
    stopping: Vec<String>,
    /// The engine's latest thread; the dashboard keeps only view state of
    /// its own (T9).
    thread: Thread,
    /// Where the thread's keys go: the engine's `settle`.
    thread_tx: Sender<ThreadEvent>,
    /// A round is open and the user hasn't gone back to the tabs since it
    /// opened: the bottom pane shows the thread (T6).
    thread_shown: bool,
    /// The open round the last snapshot had, to spot a new one.
    thread_seen: Option<String>,
    /// The selected card's number in the open round.
    thread_sel: usize,
    thread_scroll: usize,
    thread_draft: String,
    thread_edit: Option<Edit>,
    /// Cards answered and not yet settled in a snapshot: (round, card).
    settling: Vec<(String, usize)>,
    /// A message was sent and its reply hasn't come yet.
    said: bool,
    /// What the record key runs; None when speech input is off.
    speech_spec: Option<speech::Spec>,
    /// `[speech] key`, else the default, so the key can say speech is off.
    record_key: RecordKey,
    /// The speech run in progress (docs/speech-input.md).
    speech: Option<Speaking>,
    /// The last speech run's number.
    speech_runs: u64,
    /// The app's own channel: speech runs send their events here.
    tx: Sender<Msg>,
}

/// Where a speech run is, for the Message box's title and keys.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    /// The recorder, or a one-command transcriber: the record key stops it.
    Recording,
    /// A batch transcriber: only `Esc` stops it.
    Transcribing,
}

struct Speaking {
    run: u64,
    phase: Phase,
    handle: speech::Run,
}

/// The dashboard ending any other way than the quit confirmation (which
/// exits the process and cancels first) drops the app, and must not leave a
/// recorder running or a WAV behind (S23). Cancelling a finished run does
/// nothing.
impl Drop for Speaking {
    fn drop(&mut self) {
        self.handle.cancel();
    }
}

impl App {
    fn new(cfg: DashboardConfig, chat_tx: Sender<String>) -> App {
        theme::set(cfg.theme);
        // Validated when the config was loaded.
        let accent = cfg.accent.as_deref().and_then(|a| a.parse::<Color>().ok()).map_or(c(ACCENT), c);
        let tab = cfg.default_tab.index();
        App {
            cfg,
            chat_tx,
            view: View::Workflow,
            chat_mode: false,
            chat_open: false,
            session_pane: true,
            workflow_active: false,
            chat: vec![],
            chat_rows: RefCell::default(),
            input: String::new(),
            cursor: 0,
            goal: None,
            input_top: Cell::new(0),
            input_w: Cell::new(0),
            sent: vec![],
            recall: None,
            chat_scroll: 0,
            chat_agent: String::new(),
            kb_on: false,
            attached: 0,
            accent,
            st: None,
            messages: vec![],
            agents: vec![],
            history: None,
            prompt: false,
            disk: HashMap::new(),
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
            stop: Box::new(crate::agent::stop),
            stopping: vec![],
            thread: Thread::default(),
            // `Dashboard::start` connects it to the engine.
            thread_tx: mpsc::channel().0,
            thread_shown: false,
            thread_seen: None,
            thread_sel: 0,
            thread_scroll: 0,
            thread_draft: String::new(),
            thread_edit: None,
            settling: vec![],
            said: false,
            speech_spec: None,
            record_key: RecordKey::default(),
            speech: None,
            speech_runs: 0,
            // `Dashboard::start` connects it to the app's loop.
            tx: mpsc::channel().0,
        }
    }

    /// Turns speech input on with `[speech]` (checked when it loaded).
    fn set_speech(&mut self, cfg: Option<&SpeechConfig>) {
        self.speech_spec = cfg.map(speech::Spec::new);
        self.record_key = cfg.and_then(|s| s.record_key().ok()).unwrap_or_default();
    }

    fn run(&mut self, mut term: DefaultTerminal, rx: Receiver<Msg>) -> Result<()> {
        // A message taken off the channel that has to wait for a fresh frame.
        let mut held: Option<Msg> = None;
        loop {
            // One synchronized update per frame: terminals that support it
            // paint the whole frame at once, so nothing tears mid-redraw.
            let mut out = std::io::stdout();
            let _ = crossterm::queue!(out, crossterm::terminal::BeginSynchronizedUpdate);
            let drawn = term.draw(|f| self.draw(f));
            let _ = crossterm::execute!(out, crossterm::terminal::EndSynchronizedUpdate);
            drawn?;
            if self.quit {
                return Ok(());
            }
            // Input and the engine share one channel, so either wakes the
            // loop at once; with neither, redraw every 80 ms for the spinners
            // and clocks. Engine messages and streaming input (wheel, drag,
            // moves) drain in a batch, so a trackpad flick is one frame, not
            // hundreds. A click or key acts on a fresh frame: it ends the
            // batch, and one that arrives mid-batch waits for the next.
            let mut m = match held.take() {
                Some(m) => m,
                None => match rx.recv_timeout(Duration::from_millis(80)) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                },
            };
            let mut handled_input = false;
            loop {
                match m {
                    Msg::Input(e) => {
                        let e = e?;
                        let streaming = is_streaming(&e);
                        if !streaming && handled_input {
                            held = Some(Msg::Input(Ok(e)));
                            break;
                        }
                        handled_input = true;
                        self.input(e);
                        if !streaming || self.quit {
                            break;
                        }
                    }
                    m => self.msg(m),
                }
                match rx.try_recv() {
                    Ok(next) => m = next,
                    Err(_) => break,
                }
            }
        }
    }

    fn input(&mut self, e: Event) {
        match e {
            Event::Key(k) if k.kind == KeyEventKind::Press => self.key(k),
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(text) => self.paste(&text),
            _ => {}
        }
        if let Some(text) = self.copied.take() {
            let mut out = std::io::stdout();
            let _ = out.write_all(osc52(&text).as_bytes()).and_then(|_| out.flush());
        }
    }

    fn push_message(&mut self, level: Level, text: String) {
        let t = chrono::Local::now().format("%H:%M:%S").to_string();
        self.messages.push((level, t, text));
    }

    fn msg(&mut self, m: Msg) {
        match m {
            Msg::Log(level, text) => {
                // Step titles and warnings flash in the footer too.
                let color = match level {
                    Level::Step => Some(c(INFO)),
                    Level::Warn => Some(c(WARN)),
                    Level::Info => None,
                };
                if let (Some(color), Some(first)) = (color, text.lines().next()) {
                    self.notice = Some((first.to_string(), color, Instant::now()));
                }
                self.push_message(level, text);
            }
            // One message, so newest-first keeps the body under its title.
            Msg::Panel(title, body) => self.push_message(Level::Step, format!("{title}\n{body}")),
            Msg::AgentStart { label, agent } => {
                // A new run under a reused name isn't being stopped.
                self.stopping.retain(|l| *l != label);
                self.agents.push(AgentPane { label, agent, lines: vec![], started: Instant::now(), ended: None });
                // History stays where it is; the bottom border says what runs.
                if self.history.is_none() {
                    self.agent_scroll = 0;
                }
            }
            Msg::AgentLine { label, line } => {
                if !shown(self.cfg.tool_calls, &line) {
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
                self.stopping.retain(|l| *l != label);
                if let Some(a) = self.agents.iter_mut().rev().find(|a| a.label == label) {
                    a.ended = Some((secs, ok));
                }
                // The pipeline and the history pane show how it ended.
                if let Some(u) = &usage {
                    self.spent.add(u);
                }
            }
            Msg::State(st) => self.st = Some(*st),
            Msg::Ask(req, reply) => {
                // Questions from the workflow show it; the chat asks only
                // when no workflow runs (leaving).
                if self.workflow_active || !self.chat_mode {
                    self.view = View::Workflow;
                }
                self.overlay = Overlay::Modal(Box::new(Modal::new(req, reply)));
            }
            Msg::Chat { role, who, text } => {
                let at = chrono::Local::now().format("%H:%M").to_string();
                self.chat.push(ChatEntry { role, who, text, at });
                self.chat_scroll = 0;
            }
            Msg::ChatInfo { agent, kb_on, attached } => {
                if !self.chat_mode && !self.workflow_active {
                    self.view = View::Chat;
                }
                self.chat_mode = true;
                self.chat_agent = agent;
                self.kb_on = kb_on;
                self.attached = attached;
            }
            Msg::ChatClear => {
                self.chat.clear();
                self.chat_rows.take();
                self.chat_scroll = 0;
                // Old answers' live panes go too.
                self.agents.retain(|a| !is_chat(&a.label) || a.ended.is_none());
            }
            Msg::Workflow(active) => {
                self.workflow_active = active;
                if active {
                    self.view = View::Workflow;
                    self.agent_scroll = 0;
                    self.messages.clear();
                    self.reset_thread();
                    // A new work reuses run names (`r1p0-triage`): the old
                    // work's panes must not answer for them.
                    self.agents.retain(|a| is_chat(&a.label) || a.ended.is_none());
                    self.history = None;
                    self.prompt = false;
                    self.disk.clear();
                } else {
                    self.view = View::Chat;
                    self.chat_open = false;
                    // A paused work leaves its round open in thread.json, but
                    // nothing waits on it here any more: `/resume` shows it again.
                    self.reset_thread();
                }
            }
            Msg::Close(done) => {
                let _ = done.send(());
                self.quit = true;
            }
            // Nothing pops up and the focus stays where it is (T6); a new
            // round only shows the thread in the bottom pane again.
            Msg::Thread(t) => {
                let open = t.open().map(|r| r.id.clone());
                if open != self.thread_seen {
                    if open.is_some() {
                        self.thread_shown = true;
                        self.thread_scroll = 0;
                    }
                    self.thread_edit = None;
                    self.thread_seen = open;
                }
                self.settling.retain(|(r, n)| t.open().is_some_and(|o| o.id == *r && o.card(*n).is_some_and(|c| c.is_open())));
                // The reply (or a note) came.
                self.said &= t.open().and_then(|r| r.messages.last()).is_some_and(|m| m.who == Who::You);
                self.thread = *t;
                self.fix_sel();
            }
            // `run` handles input itself, read errors included.
            Msg::Input(e) => {
                if let Ok(e) = e {
                    self.input(e)
                }
            }
            Msg::Speech { run, event } => self.speech_event(run, event),
        }
    }

    /// A system line in the conversation, where the user is looking.
    fn chat_note(&mut self, text: impl Into<String>) {
        self.msg(Msg::Chat { role: "system".into(), who: "scarn".into(), text: text.into() });
    }

    // ---------------------------------------------------------------- speech

    /// The record key in the chat: start a run, or stop the recording and
    /// keep its text (S12). During batch transcription it does nothing.
    fn record(&mut self) {
        if let Some(s) = &self.speech {
            if s.phase == Phase::Recording {
                s.handle.stop();
            }
            return;
        }
        let Some(spec) = self.speech_spec.clone() else {
            return self.chat_note("Speech input is off. Add a [speech] section with a transcribe command to your config (examples in scarn.example.toml).");
        };
        // What the user typed goes to the history (S14, S26): during a walk
        // that's the draft `recall` saved, not the recalled prompt.
        let draft = match self.recall.take() {
            Some((_, draft, _)) => draft,
            None => std::mem::take(&mut self.input),
        };
        if !draft.trim().is_empty() && self.sent.last() != Some(&draft) {
            self.sent.push(draft);
        }
        self.set_input(String::new(), 0);
        self.speech_runs += 1;
        let run = self.speech_runs;
        let tx = self.tx.clone();
        let handle = speech::Run::start(spec, run, move |event| {
            let _ = tx.send(Msg::Speech { run, event });
        });
        self.speech = Some(Speaking { run, phase: Phase::Recording, handle });
    }

    /// `Esc` while speech runs: kill it and leave the box empty (S15).
    fn cancel_speech(&mut self) {
        // Dropping the run cancels it.
        if self.speech.take().is_some() {
            self.set_input(String::new(), 0);
        }
    }

    fn speech_event(&mut self, run: u64, event: speech::Event) {
        let Some(s) = self.speech.as_mut().filter(|s| s.run == run) else { return };
        match event {
            speech::Event::Transcribing => s.phase = Phase::Transcribing,
            speech::Event::Text(text) => {
                let end = text.chars().count();
                self.set_input(text, end);
            }
            speech::Event::Done(result) => {
                self.speech = None;
                match result {
                    Ok(text) if !text.is_empty() => {
                        let end = text.chars().count();
                        self.set_input(text, end);
                    }
                    Ok(_) => {
                        self.set_input(String::new(), 0);
                        self.chat_note("Nothing was heard.");
                    }
                    Err(warning) => {
                        self.set_input(String::new(), 0);
                        self.chat_note(warning);
                    }
                }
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

    /// Ctrl-C with no dialog open: stop the kind in view if it runs, else
    /// the other kind, else leave as before.
    fn ctrl_c(&mut self) {
        let order = if self.view == View::Chat || self.chat_open { [Kind::Chat, Kind::Workflow] } else { [Kind::Workflow, Kind::Chat] };
        if order.into_iter().any(|k| self.stop_kind(k)) {
            return;
        }
        // Cards open and nothing running: pause, as Ctrl-C in a dialog did (T7).
        // Only while a workflow runs (in a chat session, `workflow_active`),
        // or a Pause would wait in the inbox for the next work.
        if self.thread.open().is_some() && (self.workflow_active || !self.chat_mode) {
            let _ = self.thread_tx.send(ThreadEvent::Pause);
            self.notice = Some(("Pausing the work…".into(), c(WARN), Instant::now()));
        } else {
            self.ask_quit();
        }
    }

    /// Asks the running agents of one kind to stop; false if none runs
    /// (runs already asked don't count).
    fn stop_kind(&mut self, k: Kind) -> bool {
        let running: Vec<(String, String)> = self
            .agents
            .iter()
            .filter(|a| a.ended.is_none() && kind(&a.label) == k && !self.stopping.contains(&a.label))
            .map(|a| (a.label.clone(), a.agent.clone()))
            .collect();
        if running.is_empty() {
            return false;
        }
        (self.stop)(k);
        // The chat names the agent answering, the workflow its runs.
        let names: Vec<&str> = running.iter().map(|(label, agent)| if k == Kind::Chat { agent.as_str() } else { label.as_str() }).collect();
        let text = format!("Stopping {}… Ctrl-C again to quit.", names.join(", "));
        match k {
            Kind::Chat => self.msg(Msg::Chat { role: "system".into(), who: "scarn".into(), text }),
            Kind::Workflow => self.msg(Msg::Log(Level::Warn, text)),
        }
        self.stopping.extend(running.into_iter().map(|r| r.0));
        true
    }

    // ------------------------------------------------------------------ keys

    fn key(&mut self, k: KeyEvent) {
        self.selection.set(None);
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::QuitConfirm => match k.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.cancel_speech();
                    crate::agent::kill_all();
                    terminal_modes(false, self.cfg.mouse);
                    ratatui::restore();
                    if self.workflow_active || !self.chat_mode {
                        eprintln!("Stopped. `/resume` in the chat runs the interrupted step again.");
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
                    self.ctrl_c();
                    return;
                }
                if k.code == KeyCode::Char('t') && k.modifiers.contains(KeyModifiers::CONTROL) {
                    return self.toggle_thread();
                }
                let workflow = self.view == View::Workflow && !self.chat_open;
                // Only the chat's Message box has speech input (S13).
                if self.record_key.matches(&k) {
                    if !workflow {
                        self.record();
                    }
                    return;
                }
                if workflow && self.focus == Focus::Thread {
                    return self.thread_key(k);
                }
                if workflow && self.card_key(k) {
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

    /// A bracketed paste goes, as one edit with its newlines kept, to the
    /// text input that has the focus, the same one `key` would type into: a
    /// dialog's answer, the thread draft or the Message box. It never sends
    /// or submits; that waits for the user's own `Enter`. With no text input
    /// focused it is dropped, so pasted letters can't act as commands.
    fn paste(&mut self, text: &str) {
        let text = paste_text(text);
        match &mut self.overlay {
            Overlay::QuitConfirm => {}
            Overlay::Modal(m) => {
                if m.opened.elapsed() >= GRACE
                    && let Some(buf) = &mut m.input
                {
                    buf.push_str(&text);
                }
            }
            Overlay::None => {
                let workflow = self.view == View::Workflow && !self.chat_open;
                if workflow && self.focus == Focus::Thread {
                    self.thread_draft.push_str(&text);
                } else if (self.view == View::Chat || self.chat_open) && self.speech.is_none() {
                    self.recall = None;
                    self.cursor = self.cursor.min(self.input.chars().count());
                    self.input.insert_str(char_byte(&self.input, self.cursor), &text);
                    self.cursor += text.chars().count();
                    self.goal = None;
                }
            }
        }
    }

    fn chat_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // While speech runs the box is read-only (S26): Esc cancels, and
        // only switching and scrolling still work.
        if self.speech.is_some() {
            match k.code {
                KeyCode::Esc => return self.cancel_speech(),
                KeyCode::Char('w' | 's') if ctrl => {}
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::End => {}
                _ => return,
            }
        }
        // A stale cursor never points past the end.
        self.cursor = self.cursor.min(self.input.chars().count());
        if !matches!(k.code, KeyCode::Up | KeyCode::Down) {
            self.goal = None;
        }
        match k.code {
            KeyCode::Char('w') if ctrl => {
                if self.chat_open {
                    self.chat_open = false;
                } else if self.st.is_some() {
                    self.view = View::Workflow;
                }
            }
            KeyCode::Esc if self.chat_open => self.chat_open = false,
            KeyCode::Char('s') if ctrl && self.view == View::Chat && !self.chat_open => self.session_pane = !self.session_pane,
            KeyCode::Enter if k.modifiers.contains(KeyModifiers::SHIFT) => self.insert('\n'),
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
                // Like `HISTCONTROL=ignoredups`: a repeat isn't stepped through twice.
                if self.sent.last() != Some(&text) {
                    self.sent.push(text.clone());
                }
                self.recall = None;
                self.msg(Msg::Chat { role: "user".into(), who: "you".into(), text });
                self.set_input(String::new(), 0);
            }
            _ if is_word_backspace(&k) => self.delete(word_left(&self.input, self.cursor), self.cursor),
            KeyCode::Backspace => self.delete(self.cursor.saturating_sub(1), self.cursor),
            KeyCode::Delete => self.delete(self.cursor, self.cursor + 1),
            KeyCode::Char(c) if !ctrl => self.insert(c),
            KeyCode::Left if ctrl => self.cursor = word_left(&self.input, self.cursor),
            KeyCode::Right if ctrl => self.cursor = word_right(&self.input, self.cursor),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Up => self.line(true),
            KeyCode::Down => self.line(false),
            KeyCode::PageUp => self.chat_scroll += 15,
            KeyCode::PageDown => self.chat_scroll = self.chat_scroll.saturating_sub(15),
            KeyCode::End => self.chat_scroll = 0,
            _ => {}
        }
    }

    /// `↑`/`↓` in the Message box, the way a shell does: `↑` saves what was
    /// typed as the draft and steps back through the sent prompts, `↓` steps
    /// forward and, past the newest, gives the draft back.
    ///
    /// The cursor lands where the same key can go on walking (CI6): after `↑`
    /// at the end of the prompt's first row, after `↓` at the end of the
    /// text, and the draft comes back with the cursor it had.
    fn walk(&mut self, up: bool) {
        let (i, draft, at) = match (self.recall.take(), up) {
            (None, true) if self.sent.is_empty() => return,
            (None, true) => (self.sent.len() - 1, std::mem::take(&mut self.input), self.cursor),
            (Some((i, draft, at)), true) => (i.saturating_sub(1), draft, at),
            (Some((i, draft, at)), false) if i + 1 < self.sent.len() => (i + 1, draft, at),
            (Some((_, draft, at)), false) => return self.set_input(draft, at),
            (None, false) => return,
        };
        let text = self.sent[i].clone();
        let cursor = if up {
            let rows = input_rows(&text, self.input_w.get());
            rows.get(1).map_or(text.chars().count(), |r| r.start - 1)
        } else {
            text.chars().count()
        };
        self.set_input(text, cursor);
        self.recall = Some((i, draft, at));
    }

    /// Puts `text` in the Message box with the cursor at `cursor` (clamped
    /// to the text). Leaves `recall` to the caller.
    fn set_input(&mut self, text: impl Into<String>, cursor: usize) {
        self.input = text.into();
        self.cursor = cursor.min(self.input.chars().count());
        self.goal = None;
    }

    /// Types `c` at the cursor. An edit ends a history walk.
    fn insert(&mut self, c: char) {
        self.recall = None;
        self.input.insert(char_byte(&self.input, self.cursor), c);
        self.cursor += 1;
    }

    /// Deletes the chars `from..to` (clamped to the text) and leaves the
    /// cursor at `from`. An edit ends a history walk, even one that deletes
    /// nothing, as Backspace on an empty box always did.
    fn delete(&mut self, from: usize, to: usize) {
        self.recall = None;
        let to = to.min(self.input.chars().count());
        if from < to {
            let (a, b) = (char_byte(&self.input, from), char_byte(&self.input, to));
            self.input.replace_range(a..b, "");
            self.cursor = from;
        }
    }

    /// `↑`/`↓`: one drawn row up or down at the same column (kept across a
    /// run of them), or on the first / last row, a step through the sent
    /// prompts (CI3–CI5).
    fn line(&mut self, up: bool) {
        let rows = input_rows(&self.input, self.input_w.get());
        let n = self.input.chars().count();
        let r = row_of(&rows, self.cursor);
        if (up && r == 0) || (!up && r + 1 == rows.len()) {
            self.goal = None;
            return self.walk(up);
        }
        let col = *self.goal.get_or_insert(self.cursor - rows[r].start);
        let t = if up { r - 1 } else { r + 1 };
        let last = rows.get(t + 1).map_or(n, |next| next.start - 1);
        self.cursor = (rows[t].start + col).min(last);
    }

    fn browse_key(&mut self, k: KeyEvent) {
        let pipeline = self.focus == Focus::Pipeline;
        match k.code {
            KeyCode::Char('[') => return self.step_run(true),
            KeyCode::Char(']') => return self.step_run(false),
            KeyCode::Char('i') => return self.toggle_prompt(),
            KeyCode::Esc | KeyCode::End | KeyCode::Char('G') if self.history.is_some() => return self.live(),
            KeyCode::Esc if pipeline => return self.focus = Focus::Agent,
            KeyCode::Up | KeyCode::Char('k') if pipeline => return self.move_cursor(false),
            KeyCode::Down | KeyCode::Char('j') if pipeline => return self.move_cursor(true),
            _ => {}
        }
        if self.thread_in_pane() {
            match k.code {
                // The pane shows the thread: the tab keys bring the tabs back.
                KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left => return self.thread_shown = false,
                KeyCode::Char('1'..='4') | KeyCode::Char('f') => self.thread_shown = false,
                _ => {}
            }
        }
        // With the pipeline focused, PgUp/PgDn still scroll the agent area.
        let scroll = match self.focus {
            Focus::Agent | Focus::Pipeline => &mut self.agent_scroll,
            Focus::Tabs => &mut self.tab_scroll,
            Focus::Thread => &mut self.thread_scroll,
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
            KeyCode::Char(c @ '1'..='4') => {
                self.tab = c as usize - '1' as usize;
                self.tab_scroll = 0;
            }
            KeyCode::Char('f') => {
                self.focus = match self.focus {
                    Focus::Agent => Focus::Tabs,
                    Focus::Tabs => Focus::Pipeline,
                    Focus::Pipeline | Focus::Thread => Focus::Agent,
                };
            }
            KeyCode::Up | KeyCode::Char('k') => *scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageUp => *scroll += 15,
            KeyCode::PageDown => *scroll = scroll.saturating_sub(15),
            KeyCode::End | KeyCode::Char('G') => *scroll = 0,
            _ => {}
        }
    }

    // ---------------------------------------------------------------- thread

    /// Forgets the thread and its view state: a work starts or ends.
    fn reset_thread(&mut self) {
        self.thread = Thread::default();
        self.thread_seen = None;
        self.thread_shown = false;
        self.thread_draft.clear();
        self.thread_edit = None;
        self.settling.clear();
        self.said = false;
        if self.focus == Focus::Thread {
            self.focus = Focus::Agent;
        }
    }

    /// The bottom pane shows the thread: it has the focus, or a round is
    /// open and the user hasn't gone back to the tabs (T6).
    fn thread_in_pane(&self) -> bool {
        !self.chat_open && (self.focus == Focus::Thread || (self.thread_shown && self.thread.open().is_some()))
    }

    /// `Ctrl-T`: to the thread from anywhere; again, back to the output.
    fn toggle_thread(&mut self) {
        if self.view == View::Workflow && !self.chat_open && self.focus == Focus::Thread {
            self.focus = Focus::Agent;
            return;
        }
        if self.st.is_none() && self.thread.rounds.is_empty() {
            self.notice = Some(("No workflow thread yet.".into(), c(MUTED), Instant::now()));
            return;
        }
        self.chat_open = false;
        self.view = View::Workflow;
        self.focus = Focus::Thread;
        self.fix_sel();
    }

    /// Keeps the selection on an open card that isn't being settled.
    fn fix_sel(&mut self) {
        let ok = |n: usize| self.thread.open().and_then(|r| r.card(n)).is_some_and(|c| c.is_open()) && !self.is_settling(n);
        if !ok(self.thread_sel) {
            self.thread_sel = self.thread.open().and_then(|r| r.open_cards().map(|c| c.n).find(|n| !self.is_settling(*n))).unwrap_or(0);
        }
    }

    fn is_settling(&self, n: usize) -> bool {
        self.thread.open().is_some_and(|r| self.settling.iter().any(|(id, c)| *id == r.id && *c == n))
    }

    /// `Tab`/`Shift-Tab`: the next or previous open card.
    fn next_card(&mut self, forward: bool) {
        let Some(r) = self.thread.open() else { return };
        let open: Vec<usize> = r.open_cards().map(|c| c.n).filter(|n| !self.is_settling(*n)).collect();
        if open.is_empty() {
            return;
        }
        let at = open.iter().position(|n| *n == self.thread_sel);
        let i = match (at, forward) {
            (Some(i), true) => (i + 1) % open.len(),
            (Some(i), false) => (i + open.len() - 1) % open.len(),
            (None, _) => 0,
        };
        self.thread_sel = open[i];
    }

    /// The discussion agent running now.
    fn discussing(&self) -> Option<&AgentPane> {
        self.agents.iter().rev().find(|a| a.ended.is_none() && a.label.contains("-discuss-") && !self.stopping.contains(&a.label))
    }

    fn answering(&self) -> bool {
        self.said || self.discussing().is_some()
    }

    fn thread_note(&mut self, text: String) {
        self.notice = Some((text, c(WARN), Instant::now()));
    }

    fn thread_key(&mut self, k: KeyEvent) {
        if self.card_key(k) {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc if self.thread_edit.is_some() => {
                self.thread_edit = None;
                self.thread_draft.clear();
            }
            KeyCode::Esc => self.focus = Focus::Agent,
            KeyCode::Enter if k.modifiers.contains(KeyModifiers::SHIFT) => self.thread_draft.push('\n'),
            KeyCode::Enter => self.thread_enter(),
            KeyCode::Tab => self.next_card(true),
            KeyCode::BackTab => self.next_card(false),
            _ if is_word_backspace(&k) => pop_word(&mut self.thread_draft),
            KeyCode::Backspace => {
                self.thread_draft.pop();
            }
            KeyCode::Char(ch) if !ctrl => self.thread_draft.push(ch),
            KeyCode::Up => self.thread_scroll += 1,
            KeyCode::Down => self.thread_scroll = self.thread_scroll.saturating_sub(1),
            KeyCode::PageUp => self.thread_scroll += 15,
            KeyCode::PageDown => self.thread_scroll = self.thread_scroll.saturating_sub(15),
            KeyCode::End => self.thread_scroll = 0,
            _ => {}
        }
    }

    /// `Enter` in the thread: settle the card being answered, or say it to
    /// the discussion agent.
    fn thread_enter(&mut self) {
        let text = self.thread_draft.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(id) = self.thread.open().map(|r| r.id.clone()) else {
            return self.thread_note("Nothing waits on you.".into());
        };
        if let Some(e) = self.thread_edit.take() {
            self.thread_draft.clear();
            return self.send_settle(id, e.card, e.pick, text, How::Own);
        }
        if self.answering() {
            let agent = self.discussing().map(|a| a.agent.clone()).unwrap_or_else(|| "The agent".into());
            return self.thread_note(format!("{agent} is still answering; send this when it's done."));
        }
        let _ = self.thread_tx.send(ThreadEvent::Say { round: id, text });
        self.said = true;
        self.thread_draft.clear();
        self.thread_scroll = 0;
    }

    fn send_settle(&mut self, round: String, card: usize, pick: Option<usize>, text: String, how: How) {
        let _ = self.thread_tx.send(ThreadEvent::Settle { round: round.clone(), card, pick, text, how });
        self.settling.push((round, card));
        self.fix_sel();
    }

    /// The selected open card, with its round.
    fn sel_card(&self) -> Option<(&Round, usize)> {
        let r = self.thread.open()?;
        let c = r.card(self.thread_sel).filter(|c| c.is_open())?;
        (!self.is_settling(c.n)).then_some((r, c.n))
    }

    /// `Alt-1..9`, `Alt-Y`, `Alt-E` on the selected card; false for any
    /// other key.
    fn card_key(&mut self, k: KeyEvent) -> bool {
        if !k.modifiers.contains(KeyModifiers::ALT) {
            return false;
        }
        match k.code {
            KeyCode::Char(ch @ '1'..='9') => self.answer_card(ch as usize - '1' as usize),
            KeyCode::Char('y' | 'Y') => self.accept_proposal(),
            KeyCode::Char('e' | 'E') => self.own_answer(),
            _ => return false,
        }
        true
    }

    /// `Alt-N`: option N. An option that needs words takes the discussion
    /// when there is one, else opens the input with its prompt (T5).
    fn answer_card(&mut self, i: usize) {
        let Some((r, n)) = self.sel_card() else { return self.thread_note("Nothing waits on you.".into()) };
        let c = r.card(n).unwrap();
        let Some(o) = c.options.get(i) else {
            return self.thread_note(format!("Card {n} has no option {}.", i + 1));
        };
        let (id, value, words, discussed, user) = (r.id.clone(), o.value.clone(), o.words.clone(), r.discussed(), r.user_words());
        match words {
            Some(_) if discussed => self.send_settle(id, n, Some(i), user, How::Discussion),
            Some(prompt) => {
                self.thread_edit = Some(Edit { card: n, pick: Some(i), title: prompt });
                self.thread_draft.clear();
                self.focus = Focus::Thread;
            }
            None => self.send_settle(id, n, Some(i), value, How::Pick),
        }
    }

    /// `Alt-Y`: the discussion agent's latest proposal for the card.
    fn accept_proposal(&mut self) {
        let Some((r, n)) = self.sel_card() else { return self.thread_note("Nothing waits on you.".into()) };
        let Some(p) = r.proposal(n).cloned() else { return self.thread_note(format!("No proposal for card {n} yet.")) };
        let id = r.id.clone();
        self.send_settle(id, n, p.option, p.answer, How::Proposal);
    }

    /// `Alt-E`: the user's own answer to a question, pre-filled with the
    /// proposal if there is one.
    fn own_answer(&mut self) {
        let Some((r, n)) = self.sel_card() else { return self.thread_note("Nothing waits on you.".into()) };
        if !matches!(r.card(n).unwrap().kind, CardKind::Ask(_)) {
            return self.thread_note(format!("Card {n} takes one of its options: Alt-1..9."));
        }
        self.thread_draft = r.proposal(n).map(|p| p.answer.clone()).unwrap_or_default();
        self.thread_edit = Some(Edit { card: n, pick: None, title: format!("Answer for card {n}") });
        self.focus = Focus::Thread;
    }

    /// The header badge while a round is open.
    fn waiting_badge(&self) -> Option<String> {
        let r = self.thread.open()?;
        Some(match r.kind {
            RoundKind::Asks => format!("⏸ waiting on you · {} asks {}", r.step, r.open_cards().count()),
            RoundKind::Choice => format!("⏸ waiting on you · {}", r.cards.first().map(|c| c.title.as_str()).unwrap_or("")),
        })
    }

    /// The footer's right side while a round is open.
    fn waiting_footer(&self) -> Option<String> {
        let r = self.thread.open()?;
        let approval = r.cards.iter().any(|c| c.title.ends_with("approve?"));
        Some(match r.kind {
            RoundKind::Asks => format!("◆ {} waits on {} answers", r.step, r.open_cards().count()),
            RoundKind::Choice if approval => format!("◆ {} waits for approval", r.step),
            RoundKind::Choice => format!("◆ {} waits on you", r.step),
        })
    }

    // --------------------------------------------------------------- history

    /// The panes the live view shows: the running workflow agents, or the
    /// last one when none runs.
    fn live_panes(&self) -> Vec<&AgentPane> {
        let steps: Vec<&AgentPane> = self.agents.iter().filter(|a| !is_chat(&a.label)).collect();
        let running: Vec<&AgentPane> = steps.iter().copied().filter(|a| a.ended.is_none()).collect();
        if running.is_empty() { steps.last().copied().into_iter().collect() } else { running }
    }

    /// The newest workflow pane with this label: the run agent's live lines.
    fn pane(&self, name: &str) -> Option<&AgentPane> {
        self.agents.iter().rev().find(|a| !is_chat(&a.label) && a.label == name)
    }

    fn run_running(&self, run: usize) -> bool {
        let Some(r) = self.st.as_ref().and_then(|st| st.runs.get(run)) else { return false };
        r.agents.iter().any(|a| self.pane(&a.name).is_some_and(|p| p.ended.is_none()))
    }

    /// The run the live panes show.
    fn live_run(&self) -> Option<usize> {
        let st = self.st.as_ref()?;
        self.live_panes().last().and_then(|a| history::run_of(st, &a.label))
    }

    /// The row the pipeline cursor is on: the row shown in history, else
    /// the row the work is at.
    fn cursor(&self) -> String {
        match (&self.history, &self.st) {
            (Some(p), _) => p.row.clone(),
            (None, Some(st)) => st.row_key(st.at),
            (None, None) => "profile".into(),
        }
    }

    /// The rows with an agent running, by their run's row (the label when
    /// the run isn't recorded).
    fn running_rows(&self) -> Vec<String> {
        let mut rows: Vec<String> = vec![];
        for a in self.agents.iter().filter(|a| !is_chat(&a.label) && a.ended.is_none()) {
            let row = self.st.as_ref().and_then(|st| history::run_of(st, &a.label).map(|r| st.runs[r].step.clone())).unwrap_or_else(|| a.label.clone());
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
        rows
    }

    /// Shows a row's newest run.
    fn pick(&mut self, row: String) {
        let run = self.st.as_ref().and_then(|st| history::newest(st, &row));
        self.show(row, run);
    }

    /// Pins the agent area to a run; a run still running is the live view,
    /// unless its prompt is wanted.
    fn show(&mut self, row: String, run: Option<usize>) {
        self.agent_scroll = 0;
        if run.is_some_and(|r| self.run_running(r)) && !self.prompt {
            self.history = None;
            return;
        }
        self.history = Some(Pinned { row, run });
        self.load();
    }

    fn move_cursor(&mut self, down: bool) {
        let keys: Vec<String> = pipeline(self.st.as_ref()).into_iter().filter_map(|r| r.3).collect();
        let next = match keys.iter().position(|k| *k == self.cursor()) {
            Some(i) if down => i + 1,
            Some(i) => match i.checked_sub(1) {
                Some(i) => i,
                None => return,
            },
            None => 0,
        };
        if let Some(row) = keys.get(next) {
            self.pick(row.clone());
        }
    }

    /// `[` and `]`: the older or newer run of the row shown. In live, only
    /// older: the run before the live one.
    fn step_run(&mut self, older: bool) {
        let from = match &self.history {
            Some(p) => p.run,
            None if older => self.live_run(),
            None => None,
        };
        let Some((st, from)) = self.st.as_ref().zip(from) else { return };
        if let Some(to) = history::step(st, from, older) {
            let row = st.runs[to].step.clone();
            self.show(row, Some(to));
        }
    }

    /// `i`: output or prompt. In live it pins the live run, so the panes
    /// stay on it when the next agent starts.
    fn toggle_prompt(&mut self) {
        if self.history.is_some() {
            self.prompt = !self.prompt;
        } else {
            let Some((st, run)) = self.st.as_ref().zip(self.live_run()) else { return };
            self.history = Some(Pinned { row: st.runs[run].step.clone(), run: Some(run) });
            self.prompt = true;
        }
        self.agent_scroll = 0;
        self.load();
    }

    /// `Esc` and `End`: back to following the live agents.
    fn live(&mut self) {
        self.history = None;
        self.prompt = false;
        self.agent_scroll = 0;
        self.focus = Focus::Agent;
    }

    /// Reads what the pinned run needs from disk: its prompts, or the output
    /// of agents that aren't in memory.
    fn load(&mut self) {
        let Some(Pinned { run: Some(run), .. }) = &self.history else { return };
        let Some(st) = &self.st else { return };
        let Some(r) = st.runs.get(*run) else { return };
        let dir = st.dir();
        let wanted: Vec<String> = r.agents.iter().filter(|a| self.prompt || self.pane(&a.name).is_none()).map(|a| a.name.clone()).collect();
        for name in wanted {
            let tool_calls = self.cfg.tool_calls;
            let prompt = self.prompt;
            self.disk
                .entry((dir.join(&name), prompt))
                .or_insert_with(|| if prompt { history::prompt(&dir, &name) } else { history::output(&dir, &name, tool_calls) });
        }
    }

    /// The lines of a run agent in the history pane.
    fn source(&self, dir: &Path, name: &str) -> Source<'_> {
        let cached = |prompt| self.disk.get(&(dir.join(name), prompt)).and_then(|l| l.as_deref());
        if self.prompt {
            return cached(true).map(Source::Lines).unwrap_or_else(|| Source::Missing(format!("files missing: prompts/{name}.md")));
        }
        match self.pane(name) {
            Some(p) => Source::Lines(&p.lines),
            None => cached(false).map(Source::Lines).unwrap_or_else(|| Source::Missing(format!("files missing: reports/{name}.md"))),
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
                // The pipeline takes clicks, but nothing in it is selectable.
                let selectable = hit.filter(|(region, _)| *region != Region::Pipeline);
                self.selection.set(selectable.map(|(region, rect)| Selection { region, rect, anchor: at, cursor: at, done: false }));
                match hit {
                    Some((Region::Agent(_), _)) => self.focus = Focus::Agent,
                    Some((Region::Tabs, _)) => self.focus = Focus::Tabs,
                    Some((Region::Thread, _)) => self.focus = Focus::Thread,
                    Some((Region::Pipeline, rect)) => self.click_pipeline(rect, at.y),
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
                self.notice = Some((format!("copied {n} line{}", if n == 1 { "" } else { "s" }), c(OK), Instant::now()));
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

    /// Picks the row drawn at `y` (a blank line opens the list). The build
    /// loop row and anything below the rows change nothing.
    fn click_pipeline(&mut self, rect: Rect, y: u16) {
        let Some(i) = (y - rect.y).checked_sub(1) else { return };
        if let Some((_, _, _, Some(row))) = pipeline(self.st.as_ref()).into_iter().nth(i as usize) {
            self.focus = Focus::Pipeline;
            self.pick(row);
        }
    }

    /// Up shows earlier content in the region, down later.
    fn wheel(&mut self, region: Region, up: bool) {
        // Panes that follow their end count rows back from it.
        let back = |v: &mut usize| if up { *v += WHEEL } else { *v = v.saturating_sub(WHEEL) };
        match region {
            Region::Agent(_) => back(&mut self.agent_scroll),
            Region::Chat => back(&mut self.chat_scroll),
            Region::Thread => back(&mut self.thread_scroll),
            Region::Pipeline => {}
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
        f.buffer_mut().set_style(full, theme::base());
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
        if self.view == View::Chat && !self.session_pane {
            self.draw_chat(f, body, false);
        } else if self.view == View::Chat {
            self.draw_session(f, side);
            self.draw_chat(f, main, false);
        } else {
            self.draw_pipeline(f, side);
            if !self.chat_open && self.thread_in_pane() {
                // Reports run long: the thread takes the whole right side,
                // the sidebar stays. `Ctrl-T` brings the agent panes back.
                self.draw_thread(f, main);
            } else {
                let pct = self.cfg.agent_pane;
                let [agent, tabs] = Layout::vertical([Constraint::Percentage(pct), Constraint::Percentage(100 - pct)]).areas(main);
                self.draw_agents(f, agent);
                if self.chat_open {
                    self.draw_chat(f, tabs, true);
                } else {
                    self.draw_tabs(f, tabs);
                }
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
                    Line::from("`/resume` in the chat runs the interrupted step again."),
                    Line::from(""),
                    Line::from(vec![Span::from(" y ").fg(c(INK)).bg(c(ERR)), Span::from(" quit    "), Span::from(" any other key ").fg(c(SOFT)).bg(c(CHIP)), Span::from(" stay")]),
                ],
            ),
        }
        if matches!(self.overlay, Overlay::QuitConfirm) {
            self.regions.borrow_mut().clear();
        }
        self.paint_selection(f);
    }

    /// The "agent is working" tail under a conversation (chat or workflow
    /// thread): a spinner and the agent's last few output lines.
    fn working_rows(&self, a: &AgentPane, gap: bool, width: usize) -> Vec<Line<'static>> {
        let muted = Style::new().fg(c(MUTED));
        let mut rows = vec![];
        if gap {
            rows.extend([Line::default(), Line::default()]);
        }
        rows.push(Line::styled(format!("{} {} is working · {}s", self.spinner(), a.agent, a.started.elapsed().as_secs()), Style::new().fg(c(INFO))));
        for l in a.lines.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
            rows.extend(wrap(l, width.saturating_sub(4)).into_iter().map(|w| Line::from(vec![Span::styled("  │ ", muted), Span::styled(w, muted)])));
        }
        rows
    }

    fn spinner(&self) -> &'static str {
        SPINNER[(self.started.elapsed().as_millis() / 80) as usize % SPINNER.len()]
    }

    fn waiting(&self) -> bool {
        matches!(self.overlay, Overlay::Modal(_)) || self.thread.open().is_some()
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
                    None => vec![Span::from(format!("knowledge base {}", if self.kb_on { "on" } else { "off" })).fg(c(MUTED))],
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
        let cost = if self.cfg.show_cost { format!("{}  ", super::spent_line(&self.spent)) } else { String::new() };
        let right = format!("{cost}{:02}:{:02}:{:02} ", el / 3600, el / 60 % 60, el % 60);
        let mut top = vec![Span::from(" scarn ").bold().fg(c(INK)).bg(self.accent), Span::from(" "), Span::from(req).bold()];
        let used: usize = top.iter().map(|s| s.width()).sum();
        let pad = (area.width as usize).saturating_sub(used + right.chars().count());
        top.push(Span::from(" ".repeat(pad)));
        top.push(Span::from(right).fg(c(MUTED)));
        let mut second = vec![Span::from(" ")];
        second.extend(meta);
        if let Some(badge) = self.waiting_badge() {
            second.push(Span::from("  "));
            second.push(Span::from(format!(" {badge} ")).fg(c(INK)).bg(c(WARN)).bold());
        }
        f.render_widget(Paragraph::new(vec![Line::from(top), Line::from(second)]), area);
    }

    fn draw_pipeline(&self, f: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Pipeline;
        // The cursor shows while browsing: in history, or with the focus here.
        let cursor = (self.history.is_some() || focused).then(|| self.cursor());
        let block = pane_block(" Pipeline ", focused, self.accent);
        let inner = block.inner(area);
        self.region(Region::Pipeline, inner);
        let mut lines = vec![Line::from("")];
        let open = self.thread.open();
        for (label, status, indent, key) in pipeline(self.st.as_ref()) {
            let picked = key.is_some() && key == cursor;
            // The row a round waits on turns sand (T6 UI).
            let asking = open.filter(|r| key.as_deref() == Some(r.row.as_str()));
            let label = match asking {
                Some(r) if r.kind == RoundKind::Asks => format!("{label} · {} asks", r.open_cards().count()),
                Some(r) if r.cards.iter().any(|c| c.title.ends_with("approve?")) => format!("{label} · approve?"),
                Some(_) => format!("{label} · waiting"),
                None => label,
            };
            let (icon, style) = match status {
                _ if asking.is_some() => ("◆".to_string(), Style::new().fg(c(WARN)).bold()),
                Status::Done => ("✓".to_string(), Style::new().fg(c(OK))),
                Status::Active if self.waiting() => ("⏸".to_string(), Style::new().fg(c(WARN)).bold()),
                Status::Active => (self.spinner().to_string(), Style::new().fg(c(INFO)).bold()),
                Status::Pending => ("○".to_string(), Style::new().fg(c(MUTED))),
            };
            let label_style = match status {
                _ if asking.is_some() => Style::new().fg(c(WARN)).bold(),
                Status::Pending => Style::new().fg(c(MUTED)),
                Status::Active => Style::new().bold(),
                Status::Done => Style::new(),
            };
            let mut lead = format!(" {}", "  ".repeat(indent));
            if picked {
                // The marker takes the column just before the icon.
                let at = lead.len().saturating_sub(2);
                lead.replace_range(at..at + 1, "▸");
            }
            let mut spans = vec![Span::from(lead), Span::styled(icon, style), Span::from(" "), Span::styled(label, label_style)];
            if picked && let Some(k) = key.as_deref().and_then(|k| self.run_count(k)) {
                spans.push(Span::from(format!("  {k}")).fg(c(MUTED)));
            }
            let mut line = Line::from(spans);
            if picked && focused {
                let pad = (inner.width as usize).saturating_sub(line.width());
                line.spans.push(Span::from(" ".repeat(pad)));
                line = line.patch_style(Modifier::REVERSED);
            }
            lines.push(line);
        }
        if matches!(self.overlay, Overlay::Modal(_)) {
            lines.push(Line::from(""));
            lines.push(Line::from(" ⏸ waiting for you".fg(c(WARN)).bold()));
        }
        if self.st.is_some() || !self.thread.rounds.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(" thread".fg(c(MUTED))));
            match open {
                Some(r) => lines.push(Line::from(format!(" ● {} open", r.open_cards().count()).fg(c(WARN)).bold())),
                None => lines.push(Line::from(" no open questions".fg(c(MUTED)))),
            }
            let said = open.map(|r| r.messages.iter().filter(|m| m.who != Who::Note).count()).unwrap_or(0);
            if said > 0 {
                lines.push(Line::from(format!(" {said} message{}", if said == 1 { "" } else { "s" }).fg(c(MUTED))));
            }
        }
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// `k/n` for the picked row when it has more than one run: which of
    /// them shows (in live, the live one when it's this row's, else the
    /// newest).
    fn run_count(&self, row: &str) -> Option<String> {
        let st = self.st.as_ref()?;
        let shown = match &self.history {
            Some(p) => p.run?,
            None => self.live_run().filter(|r| st.runs[*r].step == row).or_else(|| history::newest(st, row))?,
        };
        let (k, n) = history::position(st, shown)?;
        (n > 1).then(|| format!("{k}/{n}"))
    }

    fn draw_agents(&self, f: &mut Frame, area: Rect) {
        if let Some(p) = &self.history {
            return self.draw_history(f, area, p);
        }
        let shown = self.live_panes();
        if shown.is_empty() {
            let block = pane_block(" Agent ", self.focus == Focus::Agent, self.accent);
            self.region(Region::Agent(0), block.inner(area));
            f.render_widget(Paragraph::new("\n  No agent has run yet.".fg(c(MUTED))).block(block), area);
            return;
        }
        let areas = Layout::horizontal(vec![Constraint::Ratio(1, shown.len() as u32); shown.len()]).split(area);
        for (i, (a, r)) in shown.iter().zip(areas.iter()).enumerate() {
            let title = Line::from(vec![Span::from(format!(" {} ", a.label)).bold(), Span::from("→ "), Span::from(a.agent.clone()).fg(self.accent), self.status(a)]);
            let block = pane_block("", self.focus == Focus::Agent, self.accent).title(title);
            self.draw_lines(f, *r, block, i, &a.lines, true);
        }
    }

    /// How a pane's agent is doing: running for how long, or how it ended.
    fn status(&self, a: &AgentPane) -> Span<'static> {
        match a.ended {
            None => Span::from(format!(" {} {}s ", self.spinner(), a.started.elapsed().as_secs())).fg(c(INFO)),
            Some((s, true)) => Span::from(format!(" ✓ {s}s ")).fg(c(OK)),
            Some((s, false)) => Span::from(format!(" ✗ {s}s ")).fg(c(ERR)),
        }
    }

    /// An agent pane's text, wrapped and following its end like the live
    /// pane; the inner area is `Region::Agent(i)`.
    fn draw_lines(&self, f: &mut Frame, area: Rect, block: Block, i: usize, text: &[String], markdown: bool) {
        let inner = block.inner(area);
        self.region(Region::Agent(i), inner);
        let rows = agent_rows(text, inner.width as usize, markdown);
        let height = inner.height as usize;
        let lines: Vec<Line> = tail(&rows, height, self.agent_scroll).to_vec();
        f.render_widget(Paragraph::new(lines).block(block), area);
        let focused = self.focus == Focus::Agent;
        let top = rows.len().saturating_sub(height).saturating_sub(self.agent_scroll);
        scrollbar(f, border_column(area, inner), rows.len(), top, if focused { self.accent } else { c(MUTED) }, focused);
    }

    /// The pinned run: one column per run agent, titled with the row, the
    /// pass and the agent. The last column says how to get back to live,
    /// and what runs meanwhile.
    fn draw_history(&self, f: &mut Frame, area: Rect, p: &Pinned) {
        let focused = self.focus == Focus::Agent;
        let row = row_label(self.st.as_ref(), &p.row);
        let back = Line::from(" viewing history · Esc → live ".fg(c(MUTED))).right_aligned();
        let running = self.running_rows();
        let marker = match running.as_slice() {
            [] => None,
            [one] => Some(format!(" ● {} is running ", row_label(self.st.as_ref(), one))),
            many => Some(format!(" ● {} running ", many.iter().map(|r| row_label(self.st.as_ref(), r)).collect::<Vec<_>>().join(", "))),
        };
        let edge = |block: Block<'static>| match &marker {
            Some(m) => block.title(back.clone()).title_bottom(Line::from(m.clone().fg(c(INFO))).right_aligned()),
            None => block.title(back.clone()),
        };
        let (Some(st), Some(run)) = (&self.st, p.run.and_then(|r| self.st.as_ref()?.runs.get(r))) else {
            let block = edge(pane_block("", focused, self.accent).title(Line::from(format!(" {row} ")).bold()));
            self.region(Region::Agent(0), block.inner(area));
            f.render_widget(Paragraph::new(format!("\n  No output yet: {row} hasn't run.").fg(c(MUTED))).block(block), area);
            return;
        };
        let dir = st.dir();
        let round = if run.round == 1 { String::new() } else { format!("round {} · ", run.round) };
        let n = run.agents.len().max(1);
        let areas = Layout::horizontal(vec![Constraint::Ratio(1, n as u32); n]).split(area);
        for (i, (a, r)) in run.agents.iter().zip(areas.iter()).enumerate() {
            let status = match self.pane(&a.name) {
                Some(pane) => self.status(pane),
                None => Span::from(" from disk ").fg(c(MUTED)),
            };
            let mut title = vec![Span::from(format!(" {row} · {round}pass {} · ", run.pass)).bold(), Span::from(a.agent.clone()).fg(self.accent), status];
            if self.prompt {
                title.push(Span::from("· prompt "));
            }
            let mut block = pane_block("", focused, self.accent).title(Line::from(title));
            if i + 1 == n {
                block = edge(block);
            }
            match self.source(&dir, &a.name) {
                Source::Lines(lines) => self.draw_lines(f, *r, block, i, lines, !self.prompt),
                Source::Missing(why) => {
                    self.region(Region::Agent(i), block.inner(*r));
                    f.render_widget(Paragraph::new(format!("\n  {why}").fg(c(MUTED))).block(block), *r);
                }
            }
        }
    }

    fn tab_lines(&self) -> Vec<(String, Style)> {
        let dim = Style::new().fg(c(MUTED));
        let plain = Style::new();
        let mut v: Vec<(String, Style)> = vec![];
        match self.tab {
            0 => {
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
            1 => {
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
            2 => {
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
                // What the engine logged, newest first, then the state file.
                if !self.messages.is_empty() {
                    v.push(("Messages".into(), Style::new().bold()));
                    for (level, t, text) in self.messages.iter().rev() {
                        let style = match level {
                            Level::Step => Style::new().fg(c(INFO)).bold(),
                            Level::Warn => Style::new().fg(c(WARN)),
                            Level::Info => plain,
                        };
                        let mark = match level {
                            Level::Step => "▶ ",
                            Level::Warn => "! ",
                            Level::Info => "  ",
                        };
                        // A step's title is marked; the lines under it (a panel's
                        // body) read as plain text.
                        for (i, l) in text.lines().enumerate() {
                            let (t, mark, style) = if i == 0 { (t.as_str(), mark, style) } else { ("", "  ", if *level == Level::Step { plain } else { style }) };
                            v.push((format!("{t:>8} {mark}{l}"), style));
                        }
                    }
                    v.push((String::new(), plain));
                }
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
        let counts = self.st.as_ref().map(|st| [st.proof.len(), st.decisions.len(), st.context.len(), 0]).unwrap_or_default();
        let titles: Vec<Line> = TABS
            .iter()
            .zip(counts)
            .enumerate()
            .map(|(i, (t, n))| {
                if n > 0 { Line::from(format!("{} {t} ({n})", i + 1)) } else { Line::from(format!("{} {t}", i + 1)) }
            })
            .collect();
        f.render_widget(
            Tabs::new(titles).select(self.tab).highlight_style(Style::new().fg(c(INK)).bg(self.accent).bold()).divider("│"),
            bar,
        );
        let wrapped: Vec<(String, Style)> =
            self.tab_lines().into_iter().flat_map(|(l, s)| wrap(&l, content.width as usize).into_iter().map(move |w| (w, s))).collect();
        self.tab_max.set(wrapped.len().saturating_sub(content.height as usize));
        let start = self.tab_scroll.min(wrapped.len().saturating_sub(1));
        let total = wrapped.len();
        let lines: Vec<(String, Style)> = wrapped.into_iter().skip(start).take(content.height as usize).collect();
        f.render_widget(Paragraph::new(lines.into_iter().map(|(t, s)| Line::styled(t, s)).collect::<Vec<_>>()), content);
        let focused = self.focus == Focus::Tabs;
        scrollbar(f, border_column(area, content), total, self.tab_scroll.min(self.tab_max.get()), if focused { self.accent } else { c(MUTED) }, focused);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let open = self.thread.open().is_some();
        let keys: &[(&str, &str)] = match &self.overlay {
            Overlay::None if self.view == View::Workflow && !self.chat_open && self.focus == Focus::Thread => match &self.thread_edit {
                Some(_) => &[("Enter", "settle"), ("Shift-Enter", "new line"), ("Esc", "cancel"), ("Ctrl-C", "pause")],
                None if open => &[
                    ("Enter", "send"),
                    ("Shift-Enter", "new line"),
                    ("Alt-1..9", "answer"),
                    ("Tab", "next card"),
                    ("Alt-Y", "accept"),
                    ("Alt-E", "own answer"),
                    ("Esc", "output"),
                    ("Ctrl-C", "pause"),
                ],
                None => &[("↑↓ PgUp PgDn", "scroll"), ("Esc", "output"), ("Ctrl-T", "back"), ("Ctrl-C", "stop/quit")],
            },
            Overlay::Modal(m) if m.input.is_some() => match m.req {
                Request::Multiline { .. } => &[("type", ""), ("Enter", "new line"), ("Ctrl-S", "submit"), ("Esc", "back")],
                _ => &[("type", ""), ("Enter", "submit"), ("Esc", "back")],
            },
            Overlay::Modal(_) => &[("↑↓", "select"), ("1-9", "pick"), ("Enter", "confirm"), ("PgUp/PgDn", "scroll text"), ("Ctrl-C", "pause")],
            _ if self.view == View::Chat && self.st.is_some() => {
                &[("Enter", "send"), ("Shift-Enter", "new line"), ("↑↓", "history"), ("PgUp PgDn", "scroll"), ("Ctrl-S", "session pane"), ("Ctrl-W", "workflow"), ("Ctrl-C", "stop/quit")]
            }
            _ if self.view == View::Chat => {
                &[("Enter", "send"), ("Shift-Enter", "new line"), ("↑↓", "history"), ("PgUp PgDn", "scroll"), ("Ctrl-S", "session pane"), ("/help", "commands"), ("Ctrl-C", "stop/quit")]
            }
            _ if self.chat_open => &[("Enter", "send"), ("Esc", "close chat"), ("Ctrl-W", "chat view"), ("↑↓", "history"), ("PgUp PgDn", "scroll")],
            _ if self.chat_mode => {
                &[("Tab/←→", "tabs"), ("f", "focus"), ("↑↓ PgUp PgDn", "scroll"), ("c", "chat"), ("Ctrl-W", "chat view"), ("Ctrl-C", "stop/quit"), ("q", "quit")]
            }
            _ if self.history.is_some() && self.focus == Focus::Pipeline => &[
                ("↑↓", "step"),
                ("[ ]", "older/newer run"),
                ("i", if self.prompt { "output" } else { "prompt" }),
                ("Esc", "live"),
                ("PgUp PgDn", "scroll"),
                ("f", "focus"),
                ("Ctrl-C", "stop/quit"),
                ("q", "quit"),
            ],
            _ if self.history.is_some() => &[
                ("[ ]", "older/newer run"),
                ("i", if self.prompt { "output" } else { "prompt" }),
                ("Esc", "live"),
                ("PgUp PgDn", "scroll"),
                ("f", "focus"),
                ("Ctrl-C", "stop/quit"),
                ("q", "quit"),
            ],
            _ if self.focus == Focus::Pipeline => &[("↑↓", "step"), ("Tab/←→", "tabs"), ("f", "focus"), ("PgUp PgDn", "scroll"), ("Esc", "agent"), ("Ctrl-C", "stop/quit"), ("q", "quit")],
            _ => &[("Tab/←→", "tabs"), ("f", "focus"), ("↑↓ PgUp PgDn", "scroll"), ("End", "follow"), ("Ctrl-C", "stop/quit"), ("q", "quit")],
        };
        let mut keys = keys.to_vec();
        // A round is open: say where it is, wherever the user is.
        if open && matches!(self.overlay, Overlay::None) && self.focus != Focus::Thread {
            keys.insert(0, ("Ctrl-T", "thread"));
        }
        let mut spans = vec![Span::from(" ")];
        for (k, d) in keys {
            spans.push(Span::from(format!(" {k} ")).fg(c(SOFT)).bg(c(CHIP)));
            spans.push(Span::from(format!(" {d}  ")).fg(c(MUTED)));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        let right = match &self.notice {
            Some((text, color, at)) if at.elapsed() < NOTICE => Some((text.clone(), *color)),
            _ => self.waiting_footer().map(|t| (t, c(WARN))),
        };
        if let Some((text, color)) = right {
            let text = format!(" {text} ");
            let w = (text.chars().count() as u16).min(area.width);
            f.render_widget(Paragraph::new(text.fg(color)), Rect { x: area.right() - w, width: w, ..area });
        }
    }

    /// The workflow thread in the bottom pane: every round's cards and
    /// messages, and the input box while a round is open.
    fn draw_thread(&self, f: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Thread;
        let open = self.thread.open();
        let n_open = open.map(|r| r.open_cards().count()).unwrap_or(0);
        let slug = self.st.as_ref().map(|s| s.slug.as_str()).unwrap_or("");
        let border = if focused {
            self.accent
        } else if open.is_some() {
            c(WARN)
        } else {
            c(MUTED)
        };
        let input_w = area.width.saturating_sub(6) as usize;
        let mut input_lines: Vec<String> = if self.thread_draft.is_empty() && self.thread_edit.is_none() {
            vec![format!("{}Ask about it, or pick an answer…", if focused { CURSOR } else { "" })]
        } else {
            format!("{}{}", self.thread_draft, if focused { CURSOR } else { "" }).split('\n').flat_map(|l| wrap(l, input_w)).collect()
        };
        if input_lines.len() > 3 {
            input_lines.drain(..input_lines.len() - 3);
        }
        let input_h = if open.is_some() { input_lines.len() as u16 + 2 } else { 0 };
        let [conv, input] = Layout::vertical([Constraint::Min(3), Constraint::Length(input_h)]).areas(area);

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(border))
            .title(Line::from(format!(" Workflow thread · {slug} · {n_open} open ")).fg(border).bold());
        let inner = block.inner(conv).inner(Margin { horizontal: 2, vertical: 1 });
        self.region(Region::Thread, inner);
        f.render_widget(block, conv);
        let width = (inner.width as usize).min(CHAT_MAX_WIDTH);
        let rows = self.thread_rows(width);
        let height = inner.height as usize;
        f.render_widget(Paragraph::new(tail(&rows, height, self.thread_scroll).to_vec()), inner);
        let top = rows.len().saturating_sub(height).saturating_sub(self.thread_scroll);
        scrollbar(f, border_column(conv, inner), rows.len(), top, border, focused);

        if open.is_none() {
            return;
        }
        let title = match &self.thread_edit {
            Some(e) => format!(" {} ", e.title),
            None => " Message ".to_string(),
        };
        let hint = match self.discussing() {
            Some(a) => format!(" {} is answering… ", a.agent),
            None if self.said => " sent… ".to_string(),
            None => " Enter send · Alt-1..9 answer ".to_string(),
        };
        let placeholder = self.thread_draft.is_empty() && self.thread_edit.is_none();
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(if focused { self.accent } else { c(MUTED) }))
            .title(title)
            .title(Line::from(hint).right_aligned().fg(c(MUTED)))
            .padding(Padding::horizontal(1));
        let text = Paragraph::new(input_lines.join("\n")).block(block);
        f.render_widget(if placeholder { text.fg(c(MUTED)) } else { text }, input);
    }

    /// The thread as rows `width` columns wide.
    fn thread_rows(&self, width: usize) -> Vec<Line<'static>> {
        let muted = Style::new().fg(c(MUTED));
        let w = width.saturating_sub(2).max(1);
        let mut rows: Vec<Line<'static>> = vec![];
        let clock = |at: &str| at.get(at.len().saturating_sub(5)..).unwrap_or("").to_string();
        for r in &self.thread.rounds {
            if !rows.is_empty() {
                rows.push(Line::default());
            }
            rows.push(Line::styled(format!("── {} · r{}p{} ──", r.step, r.round, r.pass), muted));
            let total = r.cards.len();
            for card in &r.cards {
                let k = card.n;
                match &card.settled {
                    Some(s) => {
                        let bar = Span::styled("▍", Style::new().fg(c(OK)));
                        rows.push(Line::from(vec![bar.clone(), Span::styled(format!("✓ settled · {} · {k} of {total}", card.title), Style::new().fg(c(OK)))]));
                        rows.extend(barred(&bar, &s.text, w));
                    }
                    None => {
                        let bar = Span::styled("▍", Style::new().fg(c(WARN)));
                        let selected = r.is_open() && k == self.thread_sel;
                        let mut head = format!("◆ {} · {k} of {total} · {}", card.title, clock(&r.opened));
                        if self.settling.iter().any(|(id, n)| *id == r.id && *n == k) {
                            head.push_str(" · settling…");
                        }
                        if !r.is_open() {
                            head.push_str(" · not settled");
                        }
                        let style = if selected { Style::new().fg(c(WARN)).bg(c(CHIP)).bold() } else { Style::new().fg(c(WARN)).bold() };
                        rows.push(Line::from(vec![bar.clone(), Span::styled(head, style)]));
                        if !r.is_open() {
                            continue;
                        }
                        rows.extend(barred(&bar, &card.body, w));
                        for (i, o) in card.options.iter().enumerate() {
                            let rec = card.recommended == Some(i);
                            let chip = if rec { Style::new().fg(c(INK)).bg(c(WARN)) } else { Style::new().fg(c(SOFT)).bg(c(CHIP)) };
                            let mut spans = vec![bar.clone(), Span::styled(format!(" {} ", i + 1), chip), Span::from(format!(" {}", o.label))];
                            if rec {
                                spans.push(Span::styled("  recommended", Style::new().fg(c(WARN))));
                            }
                            if o.words.is_some() {
                                spans.push(Span::styled("  (your words)", muted));
                            }
                            rows.push(Line::from(spans));
                        }
                    }
                }
            }
            for m in &r.messages {
                let (role, who) = match &m.who {
                    Who::You => ("user", ""),
                    Who::Agent(a) => ("assistant", a.as_str()),
                    Who::Note => ("note", ""),
                };
                rows.extend(message_rows(role, who, &strip_ansi(&m.text), &clock(&m.at), false, width, self.accent));
                if let Who::Agent(_) = &m.who {
                    if !m.proposals.is_empty() {
                        rows.push(Line::default());
                    }
                    for p in &m.proposals {
                        let live = r.is_open() && r.card(p.card).is_some_and(|c| c.is_open());
                        let style = if live { Style::new().fg(c(WARN)) } else { muted };
                        let mut spans = vec![Span::styled(format!("  Settle {} on: {}", p.card, p.answer.replace('\n', " ")), style)];
                        if live {
                            spans.push(Span::styled("   Alt-Y accept  Alt-E edit", muted));
                        }
                        rows.push(Line::from(spans));
                    }
                }
            }
        }
        if let Some(a) = self.discussing() {
            rows.extend(self.working_rows(a, !rows.is_empty(), width));
        }
        if self.thread.open().is_none() {
            if !rows.is_empty() {
                rows.push(Line::default());
            }
            rows.push(Line::styled("Nothing waits on you.", muted));
        }
        rows
    }

    // ------------------------------------------------------------------ chat

    fn draw_session(&self, f: &mut Frame, area: Rect) {
        let dim = Style::new().fg(c(MUTED));
        let mut lines = vec![
            Line::from(""),
            Line::from(vec![Span::from(" agent  ").fg(c(MUTED)), Span::from(self.chat_agent.clone()).fg(self.accent).bold()]),
            Line::from(vec![
                Span::from(" kb     ").fg(c(MUTED)),
                if self.kb_on { Span::from("on").fg(c(OK)) } else { Span::from("off") },
            ]),
        ];
        if self.attached > 0 {
            lines.push(Line::from(vec![Span::from(" next   ").fg(c(MUTED)), Span::from(format!("+{} sources", self.attached)).fg(c(INFO))]));
        }
        if self.cfg.show_cost {
            lines.push(Line::from(vec![Span::from(" cost   ").fg(c(MUTED)), Span::from(super::money(&self.spent))]));
            lines.push(Line::from(vec![Span::from(" tokens ").fg(c(MUTED)), Span::from(super::tokens(self.spent.tokens()))]));
            lines.push(Line::from(vec![Span::from("  in    ").fg(c(MUTED)), Span::from(super::tokens(self.spent.input))]));
            lines.push(Line::from(vec![Span::from("  c.wr  ").fg(c(MUTED)), Span::from(super::tokens(self.spent.cache_write))]));
            lines.push(Line::from(vec![Span::from("  c.rd  ").fg(c(MUTED)), Span::from(super::tokens(self.spent.cache_read))]));
            lines.push(Line::from(vec![Span::from("  out   ").fg(c(MUTED)), Span::from(super::tokens(self.spent.output))]));
        }
        lines.push(Line::from(""));
        match &self.st {
            Some(st) if self.workflow_active => {
                lines.push(Line::from(" workflow running".fg(c(WARN)).bold()));
                lines.push(Line::from(format!(" {}", st.slug)));
                lines.push(Line::styled(format!(" {} · pass {}", st.position(), st.build_pass), dim));
                lines.push(Line::styled(" Ctrl-W to watch", dim));
                if self.thread.open().is_some() {
                    lines.push(Line::from(" ◆ waiting on you · Ctrl-T".fg(c(WARN)).bold()));
                }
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
        // One column less than the text could use, so the `█` after a full
        // row still fits (CI8).
        let input_w = (area.width.saturating_sub(6) as usize).saturating_sub(1).max(1);
        self.input_w.set(input_w);
        let input_lines = self.input_lines(input_w, if pane { 3 } else { 6 });
        let [conv, input] = Layout::vertical([Constraint::Min(3), Constraint::Length(input_lines.len() as u16 + 2)]).areas(area);

        let title = if pane { format!(" Chat · {} (read-only while the workflow runs) ", self.chat_agent) } else { " Chat ".to_string() };
        let block = pane_block(&title, true, self.accent);
        let inner = block.inner(conv).inner(Margin { horizontal: 2, vertical: 1 });
        self.region(Region::Chat, inner);
        f.render_widget(block, conv);
        let width = (inner.width as usize).min(CHAT_MAX_WIDTH);
        let mut cache = self.chat_rows.borrow_mut();
        if cache.width != width {
            *cache = ChatRows { width, entries: vec![] };
        }
        for (i, e) in self.chat.iter().enumerate().skip(cache.entries.len()) {
            cache.entries.push(chat_entry_rows(e, i == 0, width, self.accent));
        }
        let cached: usize = cache.entries.iter().map(Vec::len).sum();
        // The live answer changes every frame, so it's never cached.
        let live = busy.map(|a| self.working_rows(a, cached > 0, width)).unwrap_or_default();
        let total = cached + live.len();
        let height = inner.height as usize;
        let shown = tail_range(total, height, self.chat_scroll);
        let top = shown.start;
        let rows = cache.entries.iter().flatten().chain(&live).skip(shown.start).take(shown.len()).cloned().collect::<Vec<_>>();
        // A short conversation sits on the input box, not under the title.
        let pad = height.saturating_sub(rows.len()) as u16;
        f.render_widget(Paragraph::new(rows), Rect { y: inner.y + pad, height: inner.height - pad, ..inner });
        scrollbar(f, border_column(conv, inner), total, top, self.accent, true);

        let key = &self.record_key.label;
        let (title, hint) = match (self.speech.as_ref().map(|s| s.phase), busy) {
            (Some(Phase::Recording), _) => (" Message · ● recording ", format!(" {key} stop · Esc cancel ")),
            (Some(Phase::Transcribing), _) => (" Message · … transcribing ", " Esc cancel ".to_string()),
            (None, Some(a)) => (" Message ", format!(" {} is answering… ", a.agent)),
            (None, None) if self.speech_spec.is_some() => (" Message ", format!(" Enter send · Shift-Enter new line · /help · {key} speak ")),
            (None, None) => (" Message ", " Enter send · Shift-Enter new line · /help ".to_string()),
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(if busy.is_some() { c(MUTED) } else { self.accent }))
            .title(title)
            .title(Line::from(hint).right_aligned().fg(c(MUTED)))
            .padding(Padding::horizontal(1));
        f.render_widget(Paragraph::new(input_lines).block(block), input);
    }

    /// The Message box's shown rows at `width`, at most `max`: the cursor's
    /// char drawn reversed, or a `█` after the row's text when the cursor is
    /// at its end, so with the cursor at the end it looks as it always did.
    /// The shown rows follow the cursor (CI9).
    fn input_lines(&self, width: usize, max: usize) -> Vec<Line<'static>> {
        let chars: Vec<char> = self.input.chars().collect();
        let cursor = self.cursor.min(chars.len());
        let rows = input_rows(&self.input, width);
        let at = row_of(&rows, cursor);
        let mut top = self.input_top.get().min(rows.len().saturating_sub(max));
        if at < top {
            top = at;
        } else if at >= top + max {
            top = at + 1 - max;
        }
        self.input_top.set(top);
        let text = |r: Range<usize>| chars[r].iter().collect::<String>();
        rows.iter()
            .enumerate()
            .skip(top)
            .take(max)
            .map(|(i, r)| {
                if i != at {
                    return Line::from(text(r.clone()));
                }
                if cursor < r.end {
                    let under = Span::from(chars[cursor].to_string()).reversed();
                    return Line::from(vec![Span::from(text(r.start..cursor)), under, Span::from(text(cursor + 1..r.end))]);
                }
                // At the end of the row: past the text, before a `\n` or on
                // the space the row breaks at.
                let end = match chars.get(cursor) {
                    Some(&c) if c != '\n' => Span::from(c.to_string()).reversed(),
                    _ => Span::from(CURSOR),
                };
                Line::from(vec![Span::from(text(r.clone())), end])
            })
            .collect()
    }
}

/// Chat lines wrap at this many columns so prose stays readable on wide terminals.
const CHAT_MAX_WIDTH: usize = 100;

/// One chat entry's rows at `width`, led by the gap that parts it from the
/// entry above unless it's the first. The workflow thread renders its
/// messages with this too, so both read the same.
fn chat_entry_rows(e: &ChatEntry, first: bool, width: usize, accent: Color) -> Vec<Line<'static>> {
    message_rows(&e.role, &e.who, &e.text, &e.at, first, width, accent)
}

/// A message's rows: `role` is user | assistant | anything else (a notice).
fn message_rows(role: &str, who: &str, text: &str, at: &str, first: bool, width: usize, accent: Color) -> Vec<Line<'static>> {
    let muted = Style::new().fg(c(MUTED));
    let header = |who: &str, color: Color| {
        Line::from(vec![Span::styled("▍ ", Style::new().fg(color)), Span::styled(who.to_string(), Style::new().fg(color).bold()), Span::styled(format!(" · {at}"), muted)])
    };
    let notice = !matches!(role, "user" | "assistant");
    let mut rows = vec![];
    if !first {
        rows.extend(std::iter::repeat_n(Line::default(), if notice { 1 } else { 2 }));
    }
    match role {
        "user" => {
            rows.push(header("you", accent));
            for l in text.lines() {
                rows.extend(wrap(l, width.saturating_sub(2)).into_iter().map(|w| Line::from(format!("  {w}"))));
            }
        }
        "assistant" => {
            rows.push(header(who, c(INFO)));
            rows.extend(markdown_rows_spaced(text, width.saturating_sub(2)));
        }
        _ => {
            for l in text.lines() {
                rows.extend(wrap(l, width.saturating_sub(2)).into_iter().map(|w| Line::styled(format!("· {w}"), Style::new().fg(c(SOFT)))));
            }
        }
    }
    rows
}

/// Light markdown for answers: headings, bullet and numbered lists with
/// hanging indents, quotes, `**bold**`, `` `code` ``, fenced code blocks and
/// GFM tables. Each row is at most `width + 2` columns, its indent included.
fn markdown_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    markdown_rows_with(text, width, false)
}

/// [`markdown_rows`] with a blank row between blocks (paragraphs, list
/// items, headings, quotes, code and tables), so long answers breathe. The
/// lines of one soft-wrapped paragraph stay together.
fn markdown_rows_spaced(text: &str, width: usize) -> Vec<Line<'static>> {
    markdown_rows_with(text, width, true)
}

fn markdown_rows_with(text: &str, width: usize, spaced: bool) -> Vec<Line<'static>> {
    let muted = Style::new().fg(c(MUTED));
    let lines: Vec<&str> = text.lines().collect();
    let mut rows = vec![];
    let mut fence = false;
    let mut next = 0;
    // A block starts on this line: not a plain line continuing a paragraph.
    let block = |l: &str| {
        let t = l.trim_start();
        let numbered = t.split_once(". ").is_some_and(|(n, _)| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
        t.starts_with('#') || t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") || t.starts_with('>') || t.starts_with("```") || t.starts_with('|') || numbered
    };
    // After the source lines up to `next`: a gap, unless the next line is
    // blank (the text's own gap) or carries the same paragraph on.
    let gap = |rows: &mut Vec<Line<'static>>, prev: &str, next: usize| {
        if let Some(n) = lines.get(next)
            && spaced
            && !n.trim().is_empty()
            && (block(prev) || block(n))
        {
            rows.push(Line::default());
        }
    };
    while let Some(&l) = lines.get(next) {
        next += 1;
        if !fence
            && let Some((cells, aligns, len)) = parse_table(&lines[next - 1..])
            && let Some(table) = table_rows(&cells, &aligns, width)
        {
            rows.extend(table);
            next += len - 1;
            gap(&mut rows, "|", next);
            continue;
        }
        if let Some(lang) = l.trim_start().strip_prefix("```") {
            fence = !fence;
            let edge = if fence { format!("  ┌── {}", lang.trim()) } else { "  └──".into() };
            rows.push(Line::styled(edge.trim_end().to_string(), muted));
            if !fence {
                gap(&mut rows, l, next);
            }
            continue;
        }
        if fence {
            // Continuation rows get a dashed gutter, so a wrapped line reads as one.
            for (i, w) in code_rows(l, width.saturating_sub(2).max(1)).into_iter().enumerate() {
                let gutter = if i == 0 { "  │ " } else { "  ┆ " };
                rows.push(Line::from(vec![Span::styled(gutter, muted), Span::styled(w, Style::new().fg(c(WARN)))]));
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
        for (i, cells) in wrap_display(&inline_md(body, base), (width + 2).saturating_sub(lead_w).max(1)).into_iter().enumerate() {
            let prefix = if i == 0 { Span::styled(lead.clone(), lead_style) } else { Span::styled(hang.clone(), lead_style) };
            rows.push(styled_line(vec![prefix], &cells));
        }
        if !t.is_empty() {
            gap(&mut rows, l, next);
        }
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// The GFM table that starts at `lines[0]`: its rows of cell text (header
/// first, every row as many cells as the header), its column alignments and
/// how many lines it takes. None unless the second line is a separator row
/// with as many cells as the header, so stray `|` lines stay text.
fn parse_table(lines: &[&str]) -> Option<(Vec<Vec<String>>, Vec<Align>, usize)> {
    let (head, sep) = (lines.first()?, lines.get(1)?);
    if !head.contains('|') || !sep.contains('|') {
        return None;
    }
    let header = table_cells(head);
    let aligns = table_cells(sep)
        .iter()
        .map(|s| {
            let dashes = s.strip_prefix(':').unwrap_or(s);
            let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
            (!dashes.is_empty() && dashes.bytes().all(|b| b == b'-')).then(|| match (s.starts_with(':'), s.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if aligns.len() != header.len() {
        return None;
    }
    let len = 2 + lines[2..].iter().take_while(|l| l.contains('|') && !l.trim_start().starts_with("```")).count();
    let mut rows = vec![header];
    for l in &lines[2..len] {
        let mut cells = table_cells(l);
        cells.resize(aligns.len(), String::new());
        rows.push(cells);
    }
    Some((rows, aligns, len))
}

/// A table row's cells: outer pipes are optional, `\|` is a literal pipe.
fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = if t.ends_with('|') && !t.ends_with("\\|") { &t[..t.len() - 1] } else { t };
    let mut cells = vec![String::new()];
    let mut chars = t.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cells.last_mut().unwrap().push('|');
            }
            '|' => cells.push(String::new()),
            _ => cells.last_mut().unwrap().push(ch),
        }
    }
    cells.iter().map(|c| c.trim().to_string()).collect()
}

/// A table as a muted box-drawing grid with a bold header. Widths are display
/// widths (emoji take two columns), so borders line up on screen. When the
/// table is too wide, the widest columns shrink and their text wraps inside
/// the cell, so no row passes `width + 2`. None when even two columns per
/// cell don't fit; the lines then show as text.
fn table_rows(rows: &[Vec<String>], aligns: &[Align], width: usize) -> Option<Vec<Line<'static>>> {
    let muted = Style::new().fg(c(MUTED));
    let cells: Vec<Vec<Vec<(char, Style)>>> =
        rows.iter().enumerate().map(|(r, row)| row.iter().map(|t| inline_md(t, if r == 0 { Style::new().bold() } else { Style::new() })).collect()).collect();
    let mut widths: Vec<usize> = (0..aligns.len()).map(|col| cells.iter().map(|row| cells_width(&row[col])).max().unwrap_or(0).max(1)).collect();
    let room = width.checked_sub(3 * aligns.len() + 1)?;
    if widths.iter().map(|&w| w.min(2)).sum::<usize>() > room {
        return None;
    }
    while widths.iter().sum::<usize>() > room {
        let widest = (0..widths.len()).max_by_key(|&i| widths[i]).unwrap();
        widths[widest] -= 1;
    }
    let border = |l: &str, m: &str, r: &str| {
        let segs: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        Line::styled(format!("  {l}{}{r}", segs.join(m)), muted)
    };
    let mut out = vec![border("┌", "┬", "┐")];
    for (r, row) in cells.iter().enumerate() {
        let wrapped: Vec<Vec<Vec<(char, Style)>>> = row.iter().zip(&widths).map(|(cell, &w)| wrap_display(cell, w)).collect();
        for k in 0..wrapped.iter().map(Vec::len).max().unwrap_or(1) {
            let mut spans = vec![Span::raw("  ")];
            for (col, lines) in wrapped.iter().enumerate() {
                let text = lines.get(k).map(Vec::as_slice).unwrap_or(&[]);
                let pad = widths[col].saturating_sub(cells_width(text));
                let (left, right) = match aligns[col] {
                    Align::Left => (0, pad),
                    Align::Right => (pad, 0),
                    Align::Center => (pad / 2, pad - pad / 2),
                };
                spans.push(Span::styled("│", muted));
                spans.push(Span::raw(" ".repeat(left + 1)));
                spans.extend(styled_line(vec![], text).spans);
                spans.push(Span::raw(" ".repeat(right + 1)));
            }
            spans.push(Span::styled("│", muted));
            out.push(Line::from(spans));
        }
        if r == 0 {
            out.push(border("├", "┼", "┤"));
        }
    }
    out.push(border("└", "┴", "┘"));
    Some(out)
}

/// Display width of styled characters, as the terminal lays them out.
fn cells_width(s: &[(char, Style)]) -> usize {
    Span::raw(s.iter().map(|c| c.0).collect::<String>()).width()
}

/// `wrap_styled` by display width rather than characters, for answers, where
/// emoji take two columns and a table cell drifting by one breaks the
/// borders. A character wider than the whole line (an emoji at width 1)
/// shows as `…`, so no line passes the width.
fn wrap_display(s: &[(char, Style)], width: usize) -> Vec<Vec<(char, Style)>> {
    let mut out = vec![];
    let mut cur: Vec<(char, Style)> = vec![];
    for word in s.split(|c| c.0 == ' ') {
        if !cur.is_empty() && cells_width(&cur) + 1 + cells_width(word) > width {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push((' ', Style::new()));
        }
        for &c in word {
            cur.push(c);
            if cur.len() > 1 && cells_width(&cur) > width {
                let last = cur.pop().unwrap();
                out.push(std::mem::replace(&mut cur, vec![last]));
            }
            if cur.len() == 1 && cells_width(&cur) > width {
                cur[0].0 = '…';
            }
        }
    }
    out.push(cur);
    out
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

/// A key that deletes the word before the cursor. Ctrl-Backspace arrives as
/// Backspace+Ctrl only where the terminal speaks the kitty keyboard
/// protocol; macOS Terminal and iTerm2 send it as `^H`, which reads as
/// Ctrl-H. Option-Delete (`ESC DEL`, Alt-Backspace) is the macOS habit.
fn is_word_backspace(k: &KeyEvent) -> bool {
    match k.code {
        KeyCode::Backspace => k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
        KeyCode::Char('h') => k.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

/// `Ctrl-Backspace`: drops the whitespace at the end, then the word before
/// it, like a shell's Ctrl-W. A newline counts as whitespace, so
/// "one\ntwo" goes to "one\n", then "".
fn pop_word(s: &mut String) {
    let word = s.trim_end().trim_end_matches(|c: char| !c.is_whitespace()).len();
    s.truncate(word);
}

/// Pasted text with its line endings as `\n`: terminals send a pasted line
/// break as `\r` (and Windows text carries `\r\n`), and the inputs only
/// know `\n`.
fn paste_text(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// The byte offset of char `i` of `s`, or its length past the end. Through
/// `char_indices`, so a slice never lands inside `ż`.
fn char_byte(s: &str, i: usize) -> usize {
    s.char_indices().nth(i).map_or(s.len(), |(b, _)| b)
}

/// `Ctrl-←` from char `at`: back over whitespace, then over the word, with
/// `pop_word`'s rule. With `at` at the end, `pop_word` keeps exactly this.
fn word_left(s: &str, at: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = at.min(chars.len());
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

/// `Ctrl-→` from char `at`: over the rest of the word, then the whitespace
/// after it: the start of the next word, or the end of the text.
fn word_right(s: &str, at: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = at.min(chars.len());
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// The Message box's rows at `width` columns, each the range of chars it
/// shows (docs/chat-input.md CI8). Drawing and `↑`/`↓` both use it, so the
/// arrows walk what you see. The chars between one row's end and the next
/// row's start (the space a row breaks at, a `\n`) aren't drawn and belong
/// to the upper row, so every position, the end of the text too, is on
/// exactly one row. Words wrap as in `wrap`, except that spaces at the
/// start of a line are shown (`wrap` drops them, and the cursor must be
/// able to sit on them). `width == 0`: no wrapping, only `\n` ends a row.
fn input_rows(text: &str, width: usize) -> Vec<Range<usize>> {
    let chars: Vec<char> = text.chars().collect();
    let mut rows = vec![];
    let mut line_start = 0;
    loop {
        let line_end = chars[line_start..].iter().position(|&c| c == '\n').map_or(chars.len(), |p| line_start + p);
        if width == 0 {
            rows.push(line_start..line_end);
        } else {
            wrap_rows(&chars[line_start..line_end], line_start, width, &mut rows);
        }
        if line_end == chars.len() {
            return rows;
        }
        line_start = line_end + 1;
    }
}

/// `wrap_styled`'s greedy wrap of one line, as ranges of char indices
/// offset by `base`; see `input_rows`.
fn wrap_rows(line: &[char], base: usize, width: usize, rows: &mut Vec<Range<usize>>) {
    // The row being filled: its first char and how many it shows. `fresh`
    // until the line's first break: leading spaces are shown there.
    let (mut start, mut len, mut fresh) = (base, 0, true);
    let mut at = 0;
    for (k, word) in line.split(|&c| c == ' ').enumerate() {
        let w_start = base + at;
        at += word.len() + 1;
        if len > 0 && len + 1 + word.len() > width {
            rows.push(start..start + len);
            (len, fresh) = (0, false);
        } else if k > 0 && (len > 0 || fresh) {
            // The space before the word; contiguous with the row.
            len += 1;
        }
        if len == 0 {
            start = w_start;
        }
        if word.len() > width {
            for i in 0..word.len() {
                if len == width {
                    rows.push(start..start + len);
                    (start, len, fresh) = (w_start + i, 0, false);
                }
                len += 1;
            }
        } else {
            len += word.len();
        }
    }
    rows.push(start..start + len);
}

/// The row of `rows` that char position `at` is on: the last one starting
/// at or before it.
fn row_of(rows: &[Range<usize>], at: usize) -> usize {
    rows.iter().rposition(|r| r.start <= at).unwrap_or(0)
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
                _ if is_word_backspace(&k) => pop_word(buf),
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
                let mut v: Vec<String> = format!("{buf}{CURSOR}").split('\n').flat_map(|l| wrap(l, inner_w.saturating_sub(2))).collect();
                if matches!(self.req, Request::Multiline { .. }) && v.len() < 4 {
                    v.resize(4, String::new());
                }
                v
            }
            None => vec![],
        };
        let max_h = area.height.saturating_sub(2) as usize;
        // A long list (the workflows page) scrolls, keeping a few body rows.
        let list_room = max_h.saturating_sub(2 + if body_lines.is_empty() { 0 } else { 4 }).max(1);
        let list_h = if self.input.is_some() { 0 } else { self.options.len().min(list_room) };
        let fixed = 2 + list_h + input_lines.len() + if body_lines.is_empty() { 0 } else { 1 } + if self.input.is_some() { 2 } else { 0 };
        let body_h = body_lines.len().min(max_h.saturating_sub(fixed).max(3));
        let height = (fixed + body_h).min(max_h) as u16;
        let rect = centered(area, width, height);
        f.render_widget(Clear, rect);
        f.buffer_mut().set_style(rect, theme::surface());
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
            scrollbar(f, border_column(rect, parts[0]), body_lines.len(), scroll as usize, color, true);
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
                let top = (self.sel + 1).saturating_sub(list_h);
                let lines: Vec<Line> = self
                    .options
                    .iter()
                    .enumerate()
                    .skip(top)
                    .take(list_h)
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

/// How a row key shows: its pipeline label (an entry's step name), or the
/// key itself for a row the workflow doesn't have.
fn row_label(st: Option<&State>, key: &str) -> String {
    pipeline(st).into_iter().find(|r| r.3.as_deref() == Some(key)).map(|r| r.0.trim_end_matches(" ✋").to_string()).unwrap_or_else(|| key.to_string())
}

/// The route as rows: (label, status, indent, row key), built from the
/// frozen workflow. Entries an `on_fail` jumps back over (up to the final
/// check) are indented under a "build loop" row, which has no key: it has
/// no runs of its own, so it can't be picked.
fn pipeline(st: Option<&State>) -> Vec<(String, Status, usize, Option<String>)> {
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
            let key = pos.map(|p| st.map(|st| st.row_key(p)).unwrap_or_else(|| State::default().row_key(p)));
            (label.clone(), s, *indent, key)
        })
        .collect()
}

fn pane_block(title: &str, focused: bool, accent: Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(if focused { Style::new().fg(accent) } else { Style::new().fg(c(MUTED)) })
        .title(title.to_string())
}

/// The one-cell strip of `pane`'s right border beside `rows`: where a
/// scrollbar goes, outside the selectable inner rect, so it costs no width.
fn border_column(pane: Rect, rows: Rect) -> Rect {
    Rect { x: pane.right().saturating_sub(1), y: rows.y, width: 1, height: rows.height }
}

/// A scrollbar over `column` for `total` rows whose first visible row is
/// `top`; nothing when they all fit. The track keeps the border glyph and
/// colour, the thumb is `┃`, accented when the pane has focus.
fn scrollbar(f: &mut Frame, column: Rect, total: usize, top: usize, border: Color, focused: bool) {
    let height = column.height as usize;
    if total <= height || column.width == 0 {
        return;
    }
    // ratatui puts the thumb at the bottom when `position == content_length - 1`,
    // so the content length counts the top positions, not the rows.
    let mut state = ScrollbarState::new(total - height + 1).position(top).viewport_content_length(height);
    let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("│"))
        .track_style(Style::new().fg(border))
        .thumb_symbol("┃")
        .thumb_style(Style::new().fg(if focused { border } else { c(MUTED) }));
    f.render_stateful_widget(bar, column, &mut state);
}

/// `text` as markdown rows `width` wide, each led by a card's `bar`.
fn barred(bar: &Span<'static>, text: &str, width: usize) -> Vec<Line<'static>> {
    markdown_rows(&strip_ansi(text), width.saturating_sub(1))
        .into_iter()
        .map(unindent)
        .map(|l| {
            let mut spans = vec![bar.clone(), Span::from(" ")];
            spans.extend(l.spans);
            Line::from(spans)
        })
        .collect()
}

/// Drops the two-column margin `markdown_rows` gives chat answers.
fn unindent(mut line: Line<'static>) -> Line<'static> {
    if let Some(first) = line.spans.first_mut()
        && let Some(rest) = first.content.strip_prefix("  ")
    {
        first.content = rest.to_string().into();
    }
    line
}

/// An agent pane's lines as rows: tool and status lines keep their colors,
/// the agent's own text is rendered as markdown.
fn agent_rows(text: &[String], width: usize, markdown: bool) -> Vec<Line<'static>> {
    let special = |l: &str| !markdown || l.starts_with(['⚙', '↳', '■']) || l.starts_with("stderr");
    let mut rows = vec![];
    let mut i = 0;
    while i < text.len() {
        if special(&text[i]) {
            let style = line_style(&text[i]);
            rows.extend(wrap(&text[i], width).into_iter().map(|w| Line::styled(w, style)));
            i += 1;
            continue;
        }
        let end = text[i..].iter().position(|l| special(l)).map_or(text.len(), |p| i + p);
        let block = &text[i..end];
        let joined = block.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n");
        rows.extend(markdown_rows(&joined, width).into_iter().map(unindent));
        // `str::lines` drops trailing blank lines.
        rows.extend(block.iter().rev().take_while(|l| l.trim().is_empty()).map(|_| Line::from("")));
        i = end;
    }
    rows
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
    f.buffer_mut().set_style(rect, theme::surface());
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color)).title(title.to_string().bold().fg(color));
    f.render_widget(Paragraph::new(Text::from(lines)).block(block).centered(), rect);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }.intersection(area)
}

/// Greedy word wrap by characters; words longer than the width are split.
/// Splits a code line into rows of at most `width` columns, keeping every
/// space where it was (indentation, alignment in diagrams) and breaking
/// mid-word rather than at spaces. Tabs become four spaces.
fn code_rows(s: &str, width: usize) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut used = 0;
    for ch in s.replace('\t', "    ").chars() {
        let w = Span::raw(ch.to_string()).width();
        if used + w > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(ch);
        used += w;
    }
    out.push(cur);
    out
}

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
    &v[tail_range(v.len(), height, back)]
}

/// The rows [`tail`] shows out of `len`.
fn tail_range(len: usize, height: usize, back: usize) -> std::ops::Range<usize> {
    let end = len.saturating_sub(back.min(len.saturating_sub(height.min(len))));
    end.saturating_sub(height)..end
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text each row of `input_rows` shows.
    fn shown(text: &str, width: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        input_rows(text, width).into_iter().map(|r| chars[r].iter().collect()).collect()
    }

    #[test]
    fn input_rows_wrap_like_wrap_and_cover_every_position() {
        assert_eq!(input_rows("one two\nthree", 0), vec![0..7, 8..13], "width 0: only \\n ends a row");
        assert_eq!(input_rows("aaaa bbbb cc", 6), vec![0..4, 5..9, 10..12], "the break spaces aren't shown");
        assert_eq!(input_rows("", 6), vec![0..0]);
        assert_eq!(input_rows("a\n", 6), vec![0..1, 2..2]);
        assert_eq!(shown("  indented", 20), vec!["  indented"], "leading spaces are shown, unlike wrap");
        let texts = ["aa bb cc", "abcdefgh", "a  b   c    d", "zażółć gęślą jaźń", "fix the bug in foo.bar", "x abcdefghijkl y", "trailing  ", "one\ntwo three\n\nfour", ""];
        for text in texts {
            let n = text.chars().count();
            for width in 1..14 {
                let want: Vec<String> = text.split('\n').flat_map(|l| wrap(l, width)).collect();
                assert_eq!(shown(text, width), want, "{text:?} at {width}");
                let rows = input_rows(text, width);
                assert_eq!(rows[0].start, 0, "{text:?} at {width}");
                assert!(rows.windows(2).all(|p| p[0].end <= p[1].start && p[0].start < p[1].start), "{text:?} at {width}: {rows:?}");
                assert!(rows.last().unwrap().end <= n);
                for at in 0..=n {
                    let r = row_of(&rows, at);
                    assert!(rows[r].start <= at && rows.get(r + 1).is_none_or(|next| at < next.start), "{text:?} at {width}: {at} on row {r}");
                }
            }
        }
    }

    #[test]
    fn word_jumps_split_on_whitespace_like_pop_word() {
        let s = "one two\nthree";
        assert_eq!([13, 8, 4, 0].map(|at| word_left(s, at)), [8, 4, 0, 0]);
        assert_eq!([0, 4, 8, 13].map(|at| word_right(s, at)), [4, 8, 13, 13]);
        assert_eq!(word_left("foo.bar  baz", 9), 0, "foo.bar is one word");
        assert_eq!(word_left("in the mid", 5), 3, "from inside a word: its start");
        for text in ["fix the bug", "fix the  ", "one\ntwo", "zażółć gęślą", ""] {
            let mut popped = text.to_string();
            pop_word(&mut popped);
            let n = text.chars().count();
            assert_eq!(text.chars().take(word_left(text, n)).collect::<String>(), popped, "{text:?}");
        }
        assert_eq!(char_byte("zażółć", 3), 4);
        assert_eq!(char_byte("zażółć", 6), "zażółć".len());
        assert_eq!(char_byte("zażółć", 60), "zażółć".len());
    }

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
    fn spaced_markdown_gaps_blocks_but_keeps_paragraph_lines_together() {
        let text = "## Findings\nfirst line\nsame paragraph\n- one\n- two\n\nafter\n```\ncode\n```\nend";
        let rows: Vec<String> = markdown_rows_spaced(text, 40).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(
            rows,
            ["  Findings", "", "  first line", "  same paragraph", "", "  • one", "", "  • two", "  ", "  after", "", "  ┌──", "  │ code", "  └──", "", "  end"]
        );
        // The plain variant is unchanged.
        assert_eq!(markdown_text("- one\n- two", 40), ["  • one", "  • two"]);
    }

    #[test]
    fn code_blocks_keep_whitespace_name_the_language_and_break_mid_word() {
        let text = "```rust\nfn main() {\n    let  x = 1;\n\tgo();\n}\n```";
        assert_eq!(markdown_text(text, 40), ["  ┌── rust", "  │ fn main() {", "  │     let  x = 1;", "  │     go();", "  │ }", "  └──"]);
        // A diagram wider than the pane: cut at the edge, no reflow at spaces.
        assert_eq!(markdown_text("```\n├─ yes → handle\n```", 10), ["  ┌──", "  │ ├─ yes →", "  ┆  handle", "  └──"]);
        // Wide characters count as two columns.
        assert_eq!(code_rows("日本語", 4), ["日本", "語"]);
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
    fn agent_panes_render_markdown_but_keep_tool_lines() {
        let text: Vec<String> = ["## Plan", "- **one**", "```json", "{\"a\": 1}", "```", "⚙ Bash ls"].map(String::from).to_vec();
        let rows: Vec<String> = agent_rows(&text, 40, true).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(rows, ["Plan", "• one", "┌── json", "│ {\"a\": 1}", "└──", "⚙ Bash ls"]);
        let raw: Vec<String> = agent_rows(&text, 40, false).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(raw[0], "## Plan");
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

    pub(super) const PLANETS: &str = "| Planet       | Distance from Star (AU) | Moons | Surface Temp (°C) | Habitable? |
|--------------|------------------------:|------:|------------------:|:----------:|
| Veltara      | 0.42                    | 0     | 412               | ❌         |
| Orrin Prime  | 1.08                    | 2     | 18                | ✅         |
| Kesh-9       | 2.75                    | 14    | -87               | ❌         |
| Mirelle      | 0.96                    | 1     | 26                | ✅         |
| Tharsk       | 5.31                    | 63    | -152              | ❌         |
| Ylune        | 1.44                    | 3     | -4                | ⚠️ Marginal |";

    fn display_width(s: &str) -> usize {
        Span::raw(s).width()
    }

    /// Display columns of the `│ ┼ ┬ ┴ ├ ┤ ┌ ┐ └ ┘` borders in a row.
    fn borders(row: &str) -> Vec<usize> {
        row.char_indices().filter(|(_, ch)| "│┼┬┴├┤┌┐└┘".contains(*ch)).map(|(i, _)| display_width(&row[..i])).collect()
    }

    #[test]
    fn markdown_tables_render_as_aligned_grids() {
        let rows = markdown_text(PLANETS, 98);
        assert_eq!(rows.len(), 6 + 4, "{rows:#?}");
        assert!(rows[0].starts_with("  ┌─") && rows[2].starts_with("  ├─") && rows[9].starts_with("  └─"), "{rows:#?}");
        for row in &rows {
            assert!(!row.contains('|') && !row.contains("---"), "{row:?}");
            assert_eq!(display_width(row), display_width(&rows[0]), "{rows:#?}");
            assert_eq!(borders(row), borders(&rows[0]), "{rows:#?}");
            assert!(display_width(row) <= 100);
        }
        assert!(rows[1].contains("│ Planet      │") && rows[3].contains("│ Veltara     │"), "{rows:#?}");
        assert!(rows[9].starts_with("  └") && rows[9].ends_with('┘'));
        let muted = markdown_rows(PLANETS, 98);
        assert_eq!(muted[0].style.fg, Some(c(MUTED)), "rules are muted");
        assert_eq!(muted[3].spans[1].style.fg, Some(c(MUTED)), "cell borders are muted");
    }

    #[test]
    fn markdown_table_alignment_markers() {
        let rows = markdown_text("| l | c | r | n |\n|:--|:-:|--:|---|\n| a | b | c | d |\n| xxxx | yyyy | zzzz | wwww |", 60);
        assert_eq!(rows[3], "  │ a    │  b   │    c │ d    │");
        assert_eq!(rows[4], "  │ xxxx │ yyyy │ zzzz │ wwww │");
    }

    #[test]
    fn markdown_table_header_is_bold_and_cells_take_inline_markdown() {
        let rows = markdown_rows("| Name | Note |\n|---|---|\n| **x** | `y` |", 40);
        let header: Vec<(&str, bool)> = rows[1].spans.iter().filter(|s| !s.content.trim().is_empty() && s.content != "│").map(|s| (s.content.as_ref(), s.style.add_modifier.contains(Modifier::BOLD))).collect();
        assert_eq!(header, [("Name", true), ("Note", true)]);
        let text: String = rows[3].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  │ x    │ y    │", "padding counts the visible text, not the markers");
        let x = rows[3].spans.iter().find(|s| s.content == "x").unwrap();
        assert!(x.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[3].spans.iter().find(|s| s.content == "y").unwrap().style.fg, Some(c(WARN)));
    }

    #[test]
    fn markdown_tables_measure_wide_characters() {
        let rows = markdown_text("| ok | mark |\n|---|:-:|\n| yes | ✅ |\n| no | ❌ |\n| maybe | ⚠️ |", 30);
        for row in &rows {
            assert_eq!(display_width(row), display_width(&rows[0]), "{rows:#?}");
            assert_eq!(borders(row), borders(&rows[0]), "{rows:#?}");
            assert!(display_width(row) <= 32);
        }
    }

    #[test]
    fn markdown_wide_tables_wrap_inside_their_cells() {
        for width in 14..=100 {
            let rows = markdown_text(PLANETS, width);
            for row in &rows {
                assert!(display_width(row) <= width + 2, "{width}: {row:?}");
                assert_eq!(borders(row), borders(&rows[0]), "{width}: {rows:#?}");
            }
        }
        let rows = markdown_text("| a | b |\n|---|---|\n| one two three four five | x |", 20);
        assert_eq!(rows, [
            "  ┌──────────────┬───┐",
            "  │ a            │ b │",
            "  ├──────────────┼───┤",
            "  │ one two      │ x │",
            "  │ three four   │   │",
            "  │ five         │   │",
            "  └──────────────┴───┘",
        ]);
    }

    #[test]
    fn markdown_tables_stay_within_the_width_however_narrow() {
        // Below the narrowest grid the table falls back to text, which must
        // still measure emoji by display width.
        let checks = "| ok | mark |\n|---|:-:|\n| yes | ✅ |\n| no | ❌ |\n| maybe | ⚠️ |";
        for table in [PLANETS, checks] {
            for width in 1..=100 {
                for row in markdown_text(table, width) {
                    assert!(display_width(&row) <= width + 2, "{width}: {row:?}");
                }
            }
        }
    }

    #[test]
    fn markdown_table_gfm_edge_cases() {
        let rows = markdown_text("a | b\n--- | ---\n1 \\| 2 | 3 | dropped\nonly |", 40);
        assert_eq!(rows[1], "  │ a     │ b │");
        assert_eq!(rows[3], "  │ 1 | 2 │ 3 │");
        assert_eq!(rows[4], "  │ only  │   │");
        assert_eq!(rows.len(), 6);
        // No separator row as the second line: text, as before.
        assert_eq!(markdown_text("a | b\nc | d", 40), ["  a | b", "  c | d"]);
        assert_eq!(markdown_text("a | b\n--- | --- | ---", 40), ["  a | b", "  --- | --- | ---"]);
    }

    #[test]
    fn markdown_tables_leave_code_and_surrounding_text_alone() {
        assert_eq!(markdown_text("```\n| a | b |\n|---|---|\n```", 40), ["  ┌──", "  │ | a | b |", "  │ |---|---|", "  └──"]);
        let rows = markdown_text("# Title\nIntro text\n| a |\n|---|\n| 1 |\n- after\nend", 40);
        assert_eq!(rows, ["  Title", "  Intro text", "  ┌───┐", "  │ a │", "  ├───┤", "  │ 1 │", "  └───┘", "  • after", "  end"]);
    }

    #[test]
    fn markdown_text_with_stray_pipes_renders_as_before() {
        let text = "## Pipes | in prose\nUse `a | b` or **x | y** here\n> quote | pipe\n1. one | two\n|---|\n- item | more\n```\n| x | y |\n|---|---|\n```\nend | done";
        assert_eq!(markdown_text(text, 40), [
            "  Pipes | in prose",
            "  Use a | b or x | y here",
            "  ▎ quote | pipe",
            "  1. one | two",
            "  |---|",
            "  • item | more",
            "  ┌──",
            "  │ | x | y |",
            "  │ |---|---|",
            "  └──",
            "  end | done",
        ]);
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
        let rows = pipeline(Some(&st));
        // pin's self-loop doesn't make a build loop of its own.
        assert_eq!(rows[3], ("pin".to_string(), Status::Active, 0, Some("pin".to_string())));
        assert_eq!((rows[4].0.as_str(), rows[4].3.as_deref()), ("build loop", None), "the build loop row can't be picked");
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
        let bytes = |on, mouse, windows| {
            let mut v = vec![];
            write_modes(&mut v, on, mouse, windows).unwrap();
            String::from_utf8(v).unwrap()
        };
        let on = bytes(true, true, false);
        assert!(on.contains("\x1b[>1u") && on.contains("\x1b[?1000h") && on.contains("\x1b[?1006h"), "{on:?}");
        let off = bytes(false, true, false);
        assert!(off.contains("\x1b[<1u") && off.contains("\x1b[?1000l") && off.contains("\x1b[?1006l"), "{off:?}");
        assert_eq!(bytes(true, false, false), "\x1b[>1u\x1b[?2004h");
        assert_eq!(bytes(false, false, false), "\x1b[<1u\x1b[?2004l");
        assert!(on.ends_with("\x1b[?2004h") && off.ends_with("\x1b[?2004l"), "bracketed paste with the mouse on too");
    }

    #[test]
    fn bracketed_paste_is_never_turned_on_on_windows() {
        for (on, mouse) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut v = vec![];
            write_modes(&mut v, on, mouse, true).unwrap();
            let s = String::from_utf8(v).unwrap();
            assert!(!s.contains("?2004"), "{s:?}");
            assert!(s.starts_with(if on { "\x1b[>1u" } else { "\x1b[<1u" }), "the other modes stay: {s:?}");
            assert_eq!(s.contains("?1000"), mouse, "{s:?}");
        }
    }

    #[test]
    fn pasted_line_endings_become_newlines() {
        assert_eq!(paste_text("one\r\ntwo\rthree\nfour"), "one\ntwo\nthree\nfour");
        assert_eq!(paste_text("\r\r\n"), "\n\n");
        assert_eq!(paste_text("zażółć"), "zażółć");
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
        app.spent = Usage { cost: 0.42, input: 120, cache_write: 18_000, cache_read: 1_210_000, output: 9_400, ..Default::default() };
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
        for needle in ["scarn", "Archived items should leave", "build loop · pass 2", "r1p2-review-pass", "codex", "⚙ Read src/items/api.rs", "1 Criteria & proof", "$0.42 · 1.24M tok"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
    }

    // ------------------------------------------------- the workflow thread

    use crate::thread::{Card, Message, Proposal, Settled};

    /// Design's two questions, open, as the engine sends them.
    fn asks_round() -> Thread {
        let ask = |q: &str, o: &[&str], rec: &str| Ask { question: q.into(), options: o.iter().map(|s| s.to_string()).collect(), recommendation: Some(rec.into()) };
        let mut cards = vec![
            Card::ask("design", &ask("Should archived items still be reachable by direct link?", &["Yes, read-only", "No, return 404"], "Yes, read-only")),
            Card::ask("design", &ask("Soft-delete column or separate archive table?", &["Column archived_at", "Table items_archive"], "Column archived_at")),
        ];
        for (i, c) in cards.iter_mut().enumerate() {
            c.n = i + 1;
        }
        let round = Round { id: "r1p0-design-1".into(), step: "design".into(), row: "design".into(), round: 1, kind: RoundKind::Asks, opened: "2026-12-03 14:02".into(), cards, ..Default::default() };
        Thread { rounds: vec![round], ..Default::default() }
    }

    /// The populated screen with design's questions open; what the thread's
    /// keys send is readable from the receiver.
    fn thread_app() -> (App, Receiver<ThreadEvent>) {
        let mut app = populated();
        // The step title's notice would take the footer's right side.
        app.notice = None;
        let (tx, rx) = mpsc::channel();
        app.thread_tx = tx;
        app.msg(Msg::Thread(Box::new(asks_round())));
        (app, rx)
    }

    fn alt(app: &mut App, ch: char) {
        app.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT));
    }

    #[test]
    fn questions_arrive_as_cards_without_a_dialog_or_a_focus_change() {
        let mut app = populated();
        app.notice = None;
        app.tab = 1;
        let before = (app.view, app.focus, app.tab);
        app.msg(Msg::Thread(Box::new(asks_round())));
        assert!(matches!(app.overlay, Overlay::None), "no dialog");
        assert_eq!((app.view, app.focus, app.tab), before);
        let s = screen(&app, 140, 40);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in [
            "Workflow thread · archive-items · 2 open",
            "reachable by direct link?",
            "Soft-delete column or separate archive table?",
            "⏸ waiting on you · design asks 2",
            "◆ design ✋  · 2 asks",
            "● 2 open",
            "◆ design waits on 2 answers",
            "Ctrl-T  thread",
            "Ask about it, or pick an answer…",
        ] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        // Settled: everything that said it waits goes away.
        let mut t = asks_round();
        for c in &mut t.rounds[0].cards {
            c.settled = Some(Settled { pick: Some(0), text: c.options[0].value.clone(), ..Default::default() });
        }
        t.rounds[0].closed = Some(crate::thread::Closed::Settled);
        app.msg(Msg::Thread(Box::new(t)));
        let s = screen(&app, 140, 40);
        for gone in ["waiting on you", "2 asks", "waits on", "● 2 open", "Ctrl-T  thread"] {
            assert!(!s.contains(gone), "still shows {gone:?}\n{s}");
        }
        assert!(s.contains("no open questions"), "{s}");
    }

    #[test]
    fn ctrl_t_tab_and_alt_n_answer_the_selected_card() {
        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!((app.view, app.focus), (View::Workflow, Focus::Thread));
        assert_eq!(app.thread_sel, 1);
        let s = screen(&app, 200, 40);
        for hint in ["Enter  send", "Alt-1..9  answer", "Tab  next card", "Alt-Y  accept", "Alt-E  own answer", "Esc  output", "Ctrl-C  pause"] {
            assert!(s.contains(hint), "footer misses {hint:?}\n{s}");
        }
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.thread_sel, 2);
        alt(&mut app, '2');
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev, ThreadEvent::Settle { round: "r1p0-design-1".into(), card: 2, pick: Some(1), text: "Table items_archive".into(), how: How::Pick });
        assert_eq!(app.thread_sel, 1, "the next open card is selected");
        // No such option: nothing is sent, a notice says so.
        alt(&mut app, '9');
        assert!(rx.try_recv().is_err());
        assert!(app.notice.as_ref().is_some_and(|n| n.0.contains("no option 9")), "{:?}", app.notice);
        // Ctrl-T again: back to the output. From the chat view too.
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Agent);
        app.chat_mode = true;
        app.view = View::Chat;
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!((app.view, app.focus), (View::Workflow, Focus::Thread));
    }

    #[test]
    fn enter_talks_alt_y_accepts_and_alt_e_writes_an_own_answer() {
        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "what about shared links?");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Say { round: "r1p0-design-1".into(), text: "what about shared links?".into() });
        // While it answers, Enter holds the text with a note.
        start(&mut app, "r1p0-design-discuss-1", "claude");
        type_in(&mut app, "and banners?");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(rx.try_recv().is_err());
        assert_eq!(app.thread_draft, "and banners?");
        assert!(app.notice.as_ref().is_some_and(|n| n.0 == "claude is still answering; send this when it's done."));
        end(&mut app, "r1p0-design-discuss-1");
        app.thread_draft.clear();
        // The reply proposes an answer for card 1.
        let mut t = asks_round();
        t.rounds[0].messages = vec![
            Message { who: Who::You, text: "what about shared links?".into(), ..Default::default() },
            Message { who: Who::Agent("claude".into()), text: "They keep working.".into(), proposals: vec![Proposal { card: 1, option: Some(0), answer: "Yes, read-only, with a banner".into() }], ..Default::default() },
        ];
        app.msg(Msg::Thread(Box::new(t)));
        assert!(screen(&app, 140, 40).contains("Settle 1 on: Yes, read-only, with a banner"));
        // Alt-E: pre-filled, Esc cancels without settling.
        alt(&mut app, 'e');
        assert_eq!(app.thread_draft, "Yes, read-only, with a banner");
        assert!(screen(&app, 140, 40).contains("Answer for card 1"));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.thread_edit.is_none() && rx.try_recv().is_err());
        // Alt-Y takes the proposal's answer.
        alt(&mut app, 'y');
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-1".into(), card: 1, pick: Some(0), text: "Yes, read-only, with a banner".into(), how: How::Proposal });
        // Alt-E on card 2, typed, Enter settles with the text.
        alt(&mut app, 'e');
        type_in(&mut app, "a column");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-1".into(), card: 2, pick: None, text: "a column".into(), how: How::Own });
    }

    #[test]
    fn a_gate_option_that_needs_words_takes_the_discussion_or_opens_the_input() {
        let gate = |messages: Vec<Message>| {
            let mut c = Card::choose("Design: approve?", "Doc: docs/x.md", &["Approve", "Give feedback and revise", "Pause"], &[(1, "What should change?")]);
            c.n = 1;
            Thread { rounds: vec![Round { id: "r1p0-design-2".into(), step: "design".into(), row: "design".into(), kind: RoundKind::Choice, cards: vec![c], messages, ..Default::default() }], ..Default::default() }
        };
        let (mut app, rx) = thread_app();
        app.msg(Msg::Thread(Box::new(gate(vec![]))));
        let s = screen(&app, 140, 40);
        assert!(s.contains("⏸ waiting on you · Design: approve?") && s.contains("◆ design ✋  · approve?") && s.contains("◆ design waits for approval"), "{s}");
        alt(&mut app, '2');
        assert!(rx.try_recv().is_err(), "nothing said yet: the input opens");
        assert_eq!(app.thread_edit.as_ref().map(|e| e.title.as_str()), Some("What should change?"));
        type_in(&mut app, "shorter");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-2".into(), card: 1, pick: Some(1), text: "shorter".into(), how: How::Own });

        let (mut app, rx) = thread_app();
        let said = vec![Message { who: Who::You, text: "drop the table".into(), ..Default::default() }];
        app.msg(Msg::Thread(Box::new(gate(said))));
        alt(&mut app, '2');
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-2".into(), card: 1, pick: Some(1), text: "drop the table".into(), how: How::Discussion });
    }

    #[test]
    fn tab_and_shift_tab_skip_settled_cards_which_show_their_full_answer() {
        let (mut app, rx) = thread_app();
        // Three questions; the middle one is already settled with a proposal.
        let mut t = asks_round();
        let mut third = Card::ask("design", &Ask { question: "Keep a banner on archived pages?".into(), options: vec!["Yes".into(), "No".into()], recommendation: None });
        third.n = 3;
        t.rounds[0].cards.push(third);
        t.rounds[0].cards[1].settled = Some(Settled { pick: Some(1), text: "Table items_archive, kept apart from items".into(), how: How::Proposal, ..Default::default() });
        app.msg(Msg::Thread(Box::new(t)));
        // From the chat pane, Ctrl-T closes it and focuses the thread.
        app.chat_mode = true;
        app.chat_open = true;
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!((app.view, app.focus, app.chat_open), (View::Workflow, Focus::Thread, false));
        assert_eq!(app.thread_sel, 1);
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.thread_sel, 3, "card 2 is settled: skipped");
        app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.thread_sel, 1);
        app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.thread_sel, 3, "wraps round, still skipping card 2");
        let s = screen(&app, 140, 50);
        assert!(s.contains("✓ settled · design asks · 2 of 3"), "{s}");
        assert!(s.contains("▍ Table items_archive, kept apart from items"), "the full answer, not its number\n{s}");
        assert!(s.contains("Workflow thread · archive-items · 2 open"), "{s}");
        // Alt-N on card 3 sends that option's text.
        alt(&mut app, '1');
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-1".into(), card: 3, pick: Some(0), text: "Yes".into(), how: How::Pick });
    }

    #[test]
    fn alt_n_on_a_gate_card_sends_the_option() {
        let mut c = Card::choose("Design: approve?", "Doc: docs/x.md", &["Approve", "Give feedback and revise", "Pause"], &[(1, "What should change?")]);
        c.n = 1;
        let t = Thread { rounds: vec![Round { id: "r1p0-design-2".into(), step: "design".into(), row: "design".into(), kind: RoundKind::Choice, cards: vec![c], ..Default::default() }], ..Default::default() };
        let (mut app, rx) = thread_app();
        app.msg(Msg::Thread(Box::new(t)));
        assert!(matches!(app.overlay, Overlay::None), "a gate is no dialog");
        alt(&mut app, '3');
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Settle { round: "r1p0-design-2".into(), card: 1, pick: Some(2), text: "Pause".into(), how: How::Pick });
    }

    #[test]
    fn ctrl_c_with_cards_open_stops_a_discussion_first_then_pauses() {
        let (mut app, rx) = thread_app();
        let stops = record_stops(&mut app);
        // The review step in `populated` has ended; a discussion runs.
        end(&mut app, "r1p2-review-pass");
        start(&mut app, "r1p0-design-discuss-1", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow]);
        assert!(rx.try_recv().is_err(), "only the discussion stops");
        end(&mut app, "r1p0-design-discuss-1");
        ctrl_c(&mut app);
        assert_eq!(rx.try_recv().unwrap(), ThreadEvent::Pause);
        assert!(matches!(app.overlay, Overlay::None), "no quit dialog");
    }

    #[test]
    fn a_paused_works_round_doesnt_outlive_the_workflow_in_the_chat() {
        let (mut app, chat_rx) = chat_and_workflow();
        let (tx, rx) = mpsc::channel();
        app.thread_tx = tx;
        app.msg(Msg::Thread(Box::new(asks_round())));
        let stops = record_stops(&mut app);
        // The user paused; the round stays open in thread.json, the workflow ends.
        app.msg(Msg::Workflow(false));
        app.notice = None;
        let s = screen(&app, 160, 30);
        for gone in ["waiting on you", "waits on", "Ctrl-T  thread"] {
            assert!(!s.contains(gone), "still shows {gone:?}\n{s}");
        }
        ctrl_c(&mut app);
        assert!(rx.try_recv().is_err(), "no stray Pause for the next work");
        assert!(stops.borrow().is_empty());
        assert_eq!(chat_rx.try_recv().unwrap(), "/quit", "Ctrl-C leaves the idle chat");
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
    fn a_long_option_list_scrolls_to_the_selection() {
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        let options: Vec<String> = (1..=60).map(|i| format!("work-{i:02}")).collect();
        app.msg(Msg::Ask(Request::Choose { title: "Workflows".into(), body: "60 workflows".into(), options }, tx));
        let s = screen(&app, 100, 30);
        assert!(s.contains("work-01") && !s.contains("work-60"), "{s}");
        let Overlay::Modal(m) = &mut app.overlay else { panic!("no dialog") };
        m.opened -= GRACE;
        for _ in 0..59 {
            m.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let s = screen(&app, 100, 30);
        assert!(s.contains("❯ 60  work-60") && !s.contains("work-01"), "{s}");
        assert!(s.contains("60 workflows"), "the body stays: {s}");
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
            accent: Some("#ff8800".into()),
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
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_on: false, attached: 2 });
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
    fn the_chat_shows_new_messages_rewraps_on_resize_and_forgets_on_clear() {
        let mut app = App::new(DashboardConfig::default(), mpsc::channel().0);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_on: false, attached: 0 });
        let long = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa";
        app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: long.into() });
        let wide = screen(&app, 160, 30);
        assert!(wide.contains(long), "{wide}");
        app.msg(Msg::Chat { role: "assistant".into(), who: "claude".into(), text: "first answer".into() });
        assert!(screen(&app, 160, 30).contains("first answer"));
        // Narrower than the line: it wraps at the new width.
        let narrow = screen(&app, 70, 30);
        assert!(!narrow.contains(long) && narrow.contains("lima mike november oscar papa") && narrow.contains("first answer"), "{narrow}");
        // Same count of entries after the clear, different text.
        app.msg(Msg::ChatClear);
        app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: "fresh question".into() });
        app.msg(Msg::Chat { role: "assistant".into(), who: "claude".into(), text: "fresh answer".into() });
        let s = screen(&app, 70, 30);
        assert!(s.contains("fresh question") && s.contains("fresh answer") && !s.contains("first answer") && !s.contains("alpha"), "{s}");
    }

    #[test]
    fn renders_a_table_in_the_chat_view() {
        let mut app = App::new(DashboardConfig::default(), mpsc::channel().0);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_on: false, attached: 0 });
        app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: "print a table".into() });
        app.msg(Msg::Chat { role: "assistant".into(), who: "claude".into(), text: format!("Here's a table:\n\n{}\n\nDone.", super::tests::PLANETS) });
        let s = screen(&app, 120, 40);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        assert!(s.contains("Here's a table:") && s.contains("Done.") && s.contains("Ylune"), "{s}");
        assert!(!s.contains("|---") && !s.contains("| Planet"), "{s}");
        // Screen columns of the table's borders, row by row, from the cells
        // drawn (a wide emoji takes two cells), between its ┌ and ┘ corners.
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer();
        let row_text = |y: u16| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let top = (0..40).find(|&y| row_text(y).contains('┌') && row_text(y).contains('┬')).expect(&s);
        let bottom = (top..40).find(|&y| row_text(y).contains('┘')).expect(&s);
        let left = (0..120).find(|&x| buf[(x, top)].symbol() == "┌").unwrap();
        let right = (0..120).find(|&x| buf[(x, top)].symbol() == "┐").unwrap();
        let cols = |y: u16| (left..=right).filter(|&x| ["│", "┼", "┬", "┴", "├", "┤", "┌", "┐", "└", "┘"].contains(&buf[(x, y)].symbol())).collect::<Vec<_>>();
        assert_eq!(bottom - top + 1, 10, "{s}");
        for y in top..=bottom {
            assert_eq!(cols(y), cols(top), "row {y}\n{s}");
        }
        assert_eq!(cols(top).len(), 6, "{s}");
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
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_on: false, attached: 0 });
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
        app.set_input("/kb on", 6);
        app.key(key(KeyCode::Enter));
        assert_eq!(rx.try_recv().unwrap(), "/kb on");
    }

    /// A chat-only session, idle, with its sent messages readable from `rx`.
    fn idle_chat() -> (App, Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(DashboardConfig::default(), tx);
        app.msg(Msg::ChatInfo { agent: "claude".into(), kb_on: false, attached: 0 });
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
    fn a_paste_lands_in_the_message_box_at_the_cursor_without_sending() {
        let (mut app, rx) = idle_chat();
        app.sent.push("old prompt".into());
        type_in(&mut app, "ab");
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(app.recall.is_some(), "walking the history");
        app.set_input("[]", 1);
        app.input(Event::Paste("fix the parser\r\nand add a test".into()));
        assert_eq!(app.input, "[fix the parser\nand add a test]");
        assert_eq!(app.cursor, 1 + "fix the parser\nand add a test".chars().count(), "after the pasted text");
        assert!(app.recall.is_none(), "a paste ends the walk");
        assert!(rx.try_recv().is_err(), "nothing sent");
        assert!(app.chat.is_empty());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), "[fix the parser\nand add a test]");
        assert!(rx.try_recv().is_err(), "sent once");
        assert_eq!(app.sent, ["old prompt", "[fix the parser\nand add a test]"]);
    }

    #[test]
    fn a_paste_into_the_chat_pane_over_the_workflow_keeps_its_newline() {
        // The chat pane opened with `c` while a workflow is on screen.
        let (mut app, rx) = idle_chat();
        app.view = View::Workflow;
        app.chat_open = true;
        app.input(Event::Paste("fix the parser\nand add a test".into()));
        assert_eq!(app.input, "fix the parser\nand add a test");
        assert_eq!(app.cursor, app.input.chars().count(), "after the pasted text");
        assert!(rx.try_recv().is_err(), "nothing sent");
    }

    #[test]
    fn a_paste_goes_to_the_focused_dialog_answer_or_thread_draft() {
        for req in [Request::Multiline { prompt: "Describe the work".into() }, Request::Input { prompt: "Branch".into() }] {
            let (mut app, _) = idle_chat();
            let (tx, rx) = mpsc::channel();
            app.msg(Msg::Ask(req, tx));
            app.input(Event::Paste("too early".into()));
            if let Overlay::Modal(m) = &mut app.overlay {
                assert_eq!(m.input.as_deref(), Some(""), "a new dialog ignores the paste");
                m.opened -= GRACE;
            }
            app.input(Event::Paste("one\rtwo".into()));
            assert!(rx.try_recv().is_err(), "a paste doesn't submit");
            let Overlay::Modal(m) = &app.overlay else { panic!("the dialog closed") };
            assert_eq!(m.input.as_deref(), Some("one\ntwo"));
            assert_eq!(app.input, "", "nothing reached the Message box");
        }

        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "see ");
        app.input(Event::Paste("a\r\nb".into()));
        assert_eq!(app.thread_draft, "see a\nb");
        assert!(rx.try_recv().is_err(), "nothing said");
    }

    #[test]
    fn a_paste_with_no_text_input_focused_does_nothing() {
        // Browsing the workflow panes: a pasted `q` doesn't ask to quit.
        let mut app = populated();
        app.input(Event::Paste("q".into()));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.input, "");

        // Choosing a dialog option: a pasted `y` doesn't answer it.
        let (tx, rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Confirm { title: "Is the work done correctly?".into(), body: String::new() }, tx));
        if let Overlay::Modal(m) = &mut app.overlay {
            m.opened -= GRACE;
        }
        app.input(Event::Paste("y\n".into()));
        assert!(rx.try_recv().is_err());
        let Overlay::Modal(m) = &app.overlay else { panic!("the dialog closed") };
        assert!(m.input.is_none());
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
        app.set_input("", 0);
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

    // ------------------------------------------------ Ctrl-C stops first

    /// Records the kinds `app` asks to stop instead of stopping agents.
    fn record_stops(app: &mut App) -> std::rc::Rc<RefCell<Vec<Kind>>> {
        let stops = std::rc::Rc::new(RefCell::new(vec![]));
        let s = stops.clone();
        app.stop = Box::new(move |k| s.borrow_mut().push(k));
        stops
    }

    fn ctrl_c(app: &mut App) {
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    }

    fn last_chat(app: &App) -> (String, String) {
        app.chat.last().map(|e| (e.role.clone(), e.text.clone())).unwrap_or_default()
    }

    fn last_message(app: &App) -> (bool, String) {
        app.messages.last().map(|(l, _, t)| (*l == Level::Warn, t.clone())).unwrap_or_default()
    }

    fn start(app: &mut App, label: &str, agent: &str) {
        app.msg(Msg::AgentStart { label: label.into(), agent: agent.into() });
    }

    fn end(app: &mut App, label: &str) {
        app.msg(Msg::AgentEnd { label: label.into(), secs: 1, ok: false, usage: None });
    }

    /// A chat session with a workflow running, shown in the workflow view.
    fn chat_and_workflow() -> (App, Receiver<String>) {
        let (mut app, rx) = idle_chat();
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        (app, rx)
    }

    #[test]
    fn ctrl_c_stops_a_chat_answer_then_goes_on_to_leaving() {
        let (mut app, rx) = idle_chat();
        let stops = record_stops(&mut app);
        start(&mut app, "chat-1", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat]);
        assert!(rx.try_recv().is_err(), "no /quit");
        assert!(matches!(app.overlay, Overlay::None), "no quit dialog");
        assert_eq!(last_chat(&app), ("system".into(), "Stopping claude… Ctrl-C again to quit.".into()));
        // Again before it ended: not asked twice, on to the quit dialog.
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat]);
        assert!(matches!(app.overlay, Overlay::QuitConfirm));
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        // Once it ended, an idle chat leaves through /quit, as before.
        end(&mut app, "chat-1");
        ctrl_c(&mut app);
        assert_eq!(rx.try_recv().unwrap(), "/quit");
        assert_eq!(*stops.borrow(), [Kind::Chat]);
    }

    #[test]
    fn ctrl_c_stops_a_workflow_step_with_and_without_a_chat() {
        // `scarn run`: no chat.
        // Its review step is running.
        let mut app = populated();
        let stops = record_stops(&mut app);
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow]);
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(last_message(&app), (true, "Stopping r1p2-review-pass… Ctrl-C again to quit.".into()));
        assert!(app.notice.as_ref().is_some_and(|n| n.0.starts_with("Stopping r1p2-review-pass")), "the footer flashes it");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow], "not asked twice");
        assert!(matches!(app.overlay, Overlay::QuitConfirm));

        // A workflow started from the chat, shown in the workflow view.
        let (mut app, rx) = chat_and_workflow();
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow]);
        assert_eq!(last_message(&app), (true, "Stopping r1p2-implement… Ctrl-C again to quit.".into()));
        assert!(matches!(app.overlay, Overlay::None) && rx.try_recv().is_err());
    }

    #[test]
    fn with_both_running_ctrl_c_stops_the_one_in_view_first() {
        // The chat view.
        let (mut app, _rx) = chat_and_workflow();
        app.view = View::Chat;
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        start(&mut app, "chat-1", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat]);
        // Pressed again while the chat stops: the workflow next, then leaving.
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat, Kind::Workflow]);
        assert!(matches!(app.overlay, Overlay::None));
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat, Kind::Workflow]);
        assert!(matches!(app.overlay, Overlay::QuitConfirm));

        // The workflow view.
        let (mut app, _rx) = chat_and_workflow();
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        start(&mut app, "chat-1", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow]);

        // The chat pane open under the workflow.
        let (mut app, _rx) = chat_and_workflow();
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        start(&mut app, "chat-1", "claude");
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(app.chat_open);
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat]);
    }

    #[test]
    fn ctrl_c_stops_the_other_kind_when_the_one_in_view_is_idle() {
        // The chat view, idle; the workflow runs.
        let (mut app, rx) = chat_and_workflow();
        app.view = View::Chat;
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Workflow]);
        assert!(matches!(app.overlay, Overlay::None) && rx.try_recv().is_err());
        assert_eq!(last_message(&app), (true, "Stopping r1p2-implement… Ctrl-C again to quit.".into()));

        // The workflow view, its step ended; the chat answers.
        let (mut app, rx) = chat_and_workflow();
        let stops = record_stops(&mut app);
        start(&mut app, "r1p2-implement", "claude");
        end(&mut app, "r1p2-implement");
        start(&mut app, "chat-1", "claude");
        ctrl_c(&mut app);
        assert_eq!(*stops.borrow(), [Kind::Chat]);
        assert!(matches!(app.overlay, Overlay::None) && rx.try_recv().is_err());
        assert_eq!(last_chat(&app), ("system".into(), "Stopping claude… Ctrl-C again to quit.".into()));
    }

    #[test]
    fn ctrl_c_with_nothing_running_leaves() {
        let (mut app, rx) = idle_chat();
        let stops = record_stops(&mut app);
        ctrl_c(&mut app);
        assert_eq!(rx.try_recv().unwrap(), "/quit");
        assert!(stops.borrow().is_empty());

        let (mut app, rx) = chat_and_workflow();
        let stops = record_stops(&mut app);
        ctrl_c(&mut app);
        assert!(matches!(app.overlay, Overlay::QuitConfirm));
        assert!(stops.borrow().is_empty() && rx.try_recv().is_err());

        // `q` still opens the quit dialog, even with a step running.
        // Its review step is running.
        let mut app = populated();
        let stops = record_stops(&mut app);
        app.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::QuitConfirm));
        assert!(stops.borrow().is_empty());
    }

    #[test]
    fn ctrl_c_in_a_dialog_still_pauses() {
        // Its review step is running.
        let mut app = populated();
        let stops = record_stops(&mut app);
        let (tx, rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Confirm { title: "Design: approve?".into(), body: String::new() }, tx));
        ctrl_c(&mut app);
        assert!(matches!(rx.try_recv(), Ok(Reply::Quit)));
        assert!(stops.borrow().is_empty());
    }

    #[test]
    fn footers_and_help_say_ctrl_c_stops() {
        let (app, _rx) = idle_chat();
        assert!(screen(&app, 160, 30).contains("Ctrl-C  stop/quit"), "chat footer\n{}", screen(&app, 160, 30));
        let app = populated();
        let s = screen(&app, 200, 30);
        assert!(s.contains("Ctrl-C  stop/quit") && s.contains("q  quit"), "workflow footer\n{s}");
        let (app, _rx) = chat_and_workflow();
        let s = screen(&app, 200, 30);
        assert!(s.contains("Ctrl-C  stop/quit"), "workflow footer in a chat session\n{s}");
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

    const CTRL_S: KeyEvent = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);

    /// The column the ` Chat ` block's top-left corner is drawn at.
    fn chat_left(app: &App, w: u16, h: u16) -> usize {
        let s = screen(app, w, h);
        let row: Vec<char> = s.lines().find(|l| l.contains(" Chat ")).unwrap_or_else(|| panic!("no Chat block\n{s}")).chars().collect();
        let title = (0..row.len()).find(|&i| row[i..].starts_with(&[' ', 'C', 'h', 'a', 't', ' '])).unwrap();
        row[..title].iter().rposition(|&c| c == '╭').unwrap()
    }

    #[test]
    fn ctrl_s_hides_and_shows_the_session_pane() {
        let (mut app, rx) = idle_chat();
        let start = screen(&app, 140, 30);
        assert!(start.contains(" Session "), "the pane shows by default\n{start}");
        app.set_input("draft", 2);
        app.key(CTRL_S);
        let s = screen(&app, 140, 30);
        assert!(!s.contains(" Session "), "hidden\n{s}");
        assert_eq!(chat_left(&app, 140, 30), 0, "the chat starts at the left edge\n{s}");
        assert_eq!((app.input.as_str(), app.cursor), ("draft", 2), "nothing typed");
        assert!(rx.try_recv().is_err(), "nothing sent");
        app.set_input("", 0);
        app.key(CTRL_S);
        assert_eq!(screen(&app, 140, 30), start, "shown again as at start");
    }

    #[test]
    fn a_hidden_session_pane_gives_the_chat_the_whole_width() {
        let (mut app, rx) = idle_chat();
        screen(&app, 100, 30);
        let with_pane = app.input_w.get();
        app.key(CTRL_S);
        screen(&app, 100, 30);
        // The body spans the whole terminal: `draw_chat`'s width rule over 100 columns.
        assert_eq!(app.input_w.get(), (100 - 6) - 1);
        assert!(app.input_w.get() > with_pane);
        let text = "word ".repeat(60);
        type_in(&mut app, &text);
        assert_eq!(app.input, text);
        let s = screen(&app, 100, 30);
        let rows = input_rows(&app.input, app.input_w.get());
        assert!(rows.len() >= 3, "wraps at {}: {rows:?}", app.input_w.get());
        assert!(rows.iter().all(|r| r.end - r.start <= app.input_w.get()), "{rows:?}");
        assert!(s.contains("word word"), "{s}");
        assert!(rx.try_recv().is_err(), "nothing sent");
    }

    #[test]
    fn ctrl_s_in_a_multiline_dialog_submits_and_keeps_the_pane() {
        let (mut app, _rx) = idle_chat();
        let (tx, rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Multiline { prompt: "Describe the work".into() }, tx));
        let Overlay::Modal(m) = &mut app.overlay else { panic!("no dialog") };
        m.opened -= GRACE;
        type_in(&mut app, "one");
        app.key(CTRL_S);
        assert!(matches!(rx.try_recv(), Ok(Reply::Text(t)) if t == "one"));
        assert!(app.session_pane, "not toggled");
        assert!(screen(&app, 140, 30).contains(" Session "));
    }

    #[test]
    fn ctrl_s_leaves_the_workflow_view_alone() {
        let (mut app, rx) = chat_and_workflow();
        assert_eq!(app.view, View::Workflow);
        let before = screen(&app, 200, 30);
        app.key(CTRL_S);
        let s = screen(&app, 200, 30);
        assert!(s.contains(" Pipeline "), "{s}");
        assert_eq!(s, before);
        // The chat pane over it.
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(app.chat_open);
        let before = screen(&app, 200, 30);
        app.key(CTRL_S);
        let s = screen(&app, 200, 30);
        assert!(s.contains(" Pipeline "), "{s}");
        assert_eq!(s, before);
        assert!(app.input.is_empty() && rx.try_recv().is_err(), "nothing typed or sent");
    }

    #[test]
    fn the_chat_footer_names_ctrl_s() {
        let (app, _rx) = idle_chat();
        let s = screen(&app, 160, 30);
        assert!(s.contains("Ctrl-S  session pane"), "{s}");
        let (mut app, _rx) = idle_chat();
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        assert_eq!(app.view, View::Chat);
        let s = screen(&app, 160, 30);
        assert!(s.contains("Ctrl-S  session pane") && s.contains("Ctrl-W  workflow"), "{s}");
    }

    #[test]
    fn ctrl_s_hides_the_pane_in_the_chat_view_of_a_workflow_and_the_workflow_view_keeps_its_sidebar() {
        // The chat view while a workflow has state (the Ctrl-W footer).
        let (mut app, rx) = idle_chat();
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        assert_eq!(app.view, View::Chat);
        assert!(screen(&app, 140, 30).contains(" Session "));
        app.key(CTRL_S);
        let s = screen(&app, 140, 30);
        assert!(!s.contains(" Session "), "hidden\n{s}");
        assert_eq!(chat_left(&app, 140, 30), 0, "{s}");
        // Hidden in the chat view doesn't leak into the workflow view.
        app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.view, View::Workflow);
        let s = screen(&app, 200, 30);
        assert!(s.contains(" Pipeline "), "{s}");
        assert!(app.input.is_empty() && rx.try_recv().is_err(), "nothing typed or sent");
    }

    #[test]
    fn ctrl_s_in_a_multiline_dialog_keeps_a_hidden_pane_hidden() {
        let (mut app, _rx) = idle_chat();
        app.key(CTRL_S);
        assert!(!app.session_pane);
        let (tx, rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Multiline { prompt: "Describe the work".into() }, tx));
        let Overlay::Modal(m) = &mut app.overlay else { panic!("no dialog") };
        m.opened -= GRACE;
        type_in(&mut app, "one");
        app.key(CTRL_S);
        assert!(matches!(rx.try_recv(), Ok(Reply::Text(t)) if t == "one"));
        assert!(!app.session_pane, "not toggled");
        let s = screen(&app, 140, 30);
        assert!(!s.contains(" Session "), "{s}");
        assert!(app.input.is_empty(), "the dialog's text didn't reach the Message box");
    }

    #[test]
    fn ctrl_s_during_a_history_walk_keeps_the_walk() {
        let (mut app, rx) = idle_chat();
        send(&mut app, "old prompt");
        assert_eq!(rx.try_recv().ok().as_deref(), Some("old prompt"));
        app.set_input("draft", 5);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "old prompt");
        let at = app.cursor;
        app.key(CTRL_S);
        assert_eq!((app.input.as_str(), app.cursor), ("old prompt", at), "nothing typed");
        assert!(rx.try_recv().is_err(), "nothing sent");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), ("draft", 5), "the walk still returns to the draft");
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

    const CTRL_BACKSPACE: KeyEvent = KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL);

    #[test]
    fn ctrl_backspace_deletes_words_in_the_chat() {
        let (mut app, rx) = idle_chat();
        let steps = |app: &mut App, text: &str, want: &[&str]| {
            app.set_input(text, text.chars().count());
            for w in want {
                app.key(CTRL_BACKSPACE);
                assert_eq!(app.input, *w, "from {text:?}");
            }
        };
        steps(&mut app, "fix the bug", &["fix the ", "fix ", "", ""]);
        steps(&mut app, "fix the  ", &["fix ", ""]);
        steps(&mut app, "one\ntwo", &["one\n", ""]);
        steps(&mut app, "zażółć gęślą", &["zażółć ", ""]);
        assert!(rx.try_recv().is_err(), "nothing sent");
        // Plain Backspace still deletes one character.
        app.set_input("zażółć", 6);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input, "zażół");
    }

    #[test]
    fn macos_word_delete_keys_delete_words_everywhere() {
        // Terminal.app and iTerm2 send Ctrl-Backspace as ^H (Ctrl-H) and
        // Option-Delete as ESC DEL (Alt-Backspace).
        for k in [KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT)] {
            let (mut app, rx) = idle_chat();
            app.set_input("fix the bug", 11);
            app.key(k);
            assert_eq!(app.input, "fix the ", "{k:?}");
            assert!(rx.try_recv().is_err(), "nothing sent");
            let (mut app, _rx) = thread_app();
            app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
            type_in(&mut app, "what about links");
            app.key(k);
            assert_eq!(app.thread_draft, "what about ", "{k:?}");
            let (tx, _rx) = mpsc::channel();
            let mut m = Modal::new(Request::Multiline { prompt: "p".into() }, tx);
            for ch in "two three".chars() {
                m.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            assert!(m.key(k).is_none());
            assert_eq!(m.input.as_deref(), Some("two "), "{k:?}");
        }
    }

    #[test]
    fn ctrl_backspace_ends_a_history_walk() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "A prompt");
        type_in(&mut app, "draft");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "A prompt");
        app.key(CTRL_BACKSPACE);
        assert_eq!(app.input, "A ");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "A ", "the old draft doesn't come back over the edit");
    }

    #[test]
    fn ctrl_backspace_deletes_a_word_of_the_thread_draft() {
        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "what about shared links");
        app.key(CTRL_BACKSPACE);
        assert_eq!(app.thread_draft, "what about shared ");
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.thread_draft, "what about shared");
        assert!(rx.try_recv().is_err(), "nothing sent to the thread");
    }

    #[test]
    fn ctrl_backspace_deletes_a_word_in_dialog_inputs() {
        let (tx, _rx) = mpsc::channel();
        let mut m = Modal::new(Request::Multiline { prompt: "Describe the work".into() }, tx);
        for ch in "one\ntwo three".chars() {
            assert!(m.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)).is_none());
        }
        assert!(m.key(CTRL_BACKSPACE).is_none(), "doesn't submit");
        assert_eq!(m.input.as_deref(), Some("one\ntwo "));
        assert!(m.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)).is_none());
        assert_eq!(m.input.as_deref(), Some("one\ntwo"));
        // "Type my own answer" on a question.
        let (tx, _rx) = mpsc::channel();
        let ask = Ask { question: "Which?".into(), options: vec!["a".into()], recommendation: None };
        let mut m = Modal::new(Request::Question { step: "s".into(), ask }, tx);
        assert!(m.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).is_none());
        assert!(m.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).is_none());
        for ch in "keep it simple".chars() {
            assert!(m.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)).is_none());
        }
        assert!(m.key(CTRL_BACKSPACE).is_none(), "doesn't submit");
        assert_eq!(m.input.as_deref(), Some("keep it "));
        assert!(m.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)).is_none());
        assert_eq!(m.input.as_deref(), Some("keep it"));
    }

    #[test]
    fn shift_backspace_deletes_one_character_like_backspace() {
        let shift_backspace = KeyEvent::new(KeyCode::Backspace, KeyModifiers::SHIFT);
        let (mut app, rx) = idle_chat();
        app.set_input("fix the bug", 7);
        app.key(shift_backspace);
        assert_eq!((app.input.as_str(), app.cursor), ("fix th bug", 6), "the character before the cursor");
        assert!(rx.try_recv().is_err(), "nothing sent");
        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "shared links");
        app.key(shift_backspace);
        assert_eq!(app.thread_draft, "shared link");
        assert!(rx.try_recv().is_err(), "nothing sent to the thread");
        let (tx, _rx) = mpsc::channel();
        let mut m = Modal::new(Request::Multiline { prompt: "Describe the work".into() }, tx);
        for ch in "two words".chars() {
            assert!(m.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)).is_none());
        }
        assert!(m.key(shift_backspace).is_none(), "doesn't submit");
        assert_eq!(m.input.as_deref(), Some("two word"));
    }

    #[test]
    fn plain_backspace_still_deletes_one_character_everywhere() {
        let (mut app, rx) = idle_chat();
        type_in(&mut app, "fix the bug");
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input, "fix the bu");
        app.set_input("one\n", 4);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input, "one");
        app.set_input("", 0);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input, "");
        assert!(rx.try_recv().is_err(), "nothing sent");
        let (mut app, rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "gęślą");
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.thread_draft, "gęśl");
        assert!(rx.try_recv().is_err(), "nothing sent to the thread");
        let (tx, _rx) = mpsc::channel();
        let mut m = Modal::new(Request::Multiline { prompt: "Describe the work".into() }, tx);
        for ch in "two words".chars() {
            assert!(m.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)).is_none());
        }
        assert!(m.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)).is_none());
        assert_eq!(m.input.as_deref(), Some("two word"));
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
        // Header, the pipeline's border, footer, the tab titles and a pane border.
        for (x, y) in [(5, 0), (0, 6), (50, 29), (tabs.x + 1, tabs.y - 1), (26, 6)] {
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
        app.tab = 3;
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
        app.tab = 0;
        let buf = frame(&app, 120, 30);
        let tabs = rect_of(&app, Region::Tabs);
        let y = (tabs.y..tabs.bottom()).find(|&y| buf[(tabs.x, y)].symbol() == "✅").unwrap();
        drag(&mut app, (tabs.x, y), (tabs.right() + 10, y));
        assert_eq!(app.copied.as_deref(), Some("✅ an owner can archive an item"));
    }

    #[test]
    fn the_wheel_scrolls_the_chat_dialog_and_reading_tabs_within_their_ends() {
        let mut app = populated();
        // A top-reading tab stops at its last row.
        app.tab = 0;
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
    fn a_press_or_a_new_dialog_clears_the_selection() {
        let mut app = populated();
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 5, r.y));
        assert!(!reversed(&frame(&app, 120, 30)).is_empty());
        // A press on the pipeline's border.
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 0, 6);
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

    // ------------------------------------------------------------ history

    use crate::state::{RunAgent, StepRun};

    fn step_run(step: &str, pass: u32, agents: &[(&str, &str)]) -> StepRun {
        StepRun { step: step.into(), round: 1, pass, agents: agents.iter().map(|(n, a)| RunAgent { name: n.to_string(), agent: a.to_string() }).collect() }
    }

    fn ran(app: &mut App, label: &str, agent: &str, lines: &[&str], ok: bool) {
        app.msg(Msg::AgentStart { label: label.into(), agent: agent.into() });
        for l in lines {
            app.msg(Msg::AgentLine { label: label.into(), line: l.to_string() });
        }
        app.msg(Msg::AgentEnd { label: label.into(), secs: 7, ok, usage: None });
    }

    /// The feature workflow at review, pass 2: triage, test (two passes)
    /// and review pass 1 ran in this session; design is recorded but only
    /// on disk (under the work dir of `slug`, in the test home); review pass
    /// 2 is running. Tool calls show only when they fail.
    fn history_app(slug: &str) -> App {
        let mut app = App::new(DashboardConfig { tool_calls: ToolCalls::Errors, ..Default::default() }, mpsc::channel().0);
        let mut st = populated().st.unwrap();
        st.slug = slug.into();
        st.project = PathBuf::from("/tmp/scarn-history-tests");
        st.runs = vec![
            step_run("triage", 0, &[("r1p0-triage", "claude")]),
            step_run("design", 0, &[("r1p0-design", "claude")]),
            step_run("test", 1, &[("r1p1-test-area", "claude")]),
            step_run("review", 1, &[("r1p1-review-pass", "codex")]),
            step_run("test", 2, &[("r1p2-test-area", "claude")]),
            step_run("review", 2, &[("r1p2-review-pass", "codex")]),
        ];
        app.msg(Msg::State(Box::new(st)));
        ran(&mut app, "r1p0-triage", "claude", &["triage looked around"], true);
        ran(&mut app, "r1p1-test-area", "claude", &["⚙ Bash cargo test", "↳ error: exit 101", "pass one failed"], false);
        ran(&mut app, "r1p1-review-pass", "codex", &["review pass one notes"], true);
        ran(&mut app, "r1p2-test-area", "claude", &["pass two ok"], true);
        app.msg(Msg::AgentStart { label: "r1p2-review-pass".into(), agent: "codex".into() });
        app.msg(Msg::AgentLine { label: "r1p2-review-pass".into(), line: "review pass two streaming".into() });
        app
    }

    fn key(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// The screen row the pipeline shows `label` on.
    fn row_y(s: &str, label: &str) -> u16 {
        s.lines().position(|l| l.chars().take(26).collect::<String>().split_whitespace().any(|w| w == label)).unwrap_or_else(|| panic!("no row {label}\n{s}")) as u16
    }

    fn pinned(app: &App) -> Option<(String, Option<usize>)> {
        app.history.as_ref().map(|p| (p.row.clone(), p.run))
    }

    #[test]
    fn f_cycles_focus_and_the_pipeline_cursor_picks_rows() {
        let mut app = history_app("h-cursor");
        for want in [Focus::Tabs, Focus::Pipeline, Focus::Agent, Focus::Tabs, Focus::Pipeline] {
            key(&mut app, KeyCode::Char('f'));
            assert!(app.focus == want);
        }
        // The cursor starts on the row the work is at (live): review.
        key(&mut app, KeyCode::Up);
        assert_eq!(pinned(&app), Some(("test".into(), Some(4))), "test's newest run");
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(pinned(&app), Some(("implement".into(), None)));
        key(&mut app, KeyCode::Up);
        assert_eq!(pinned(&app).unwrap().0, "design", "the build loop row is skipped");
        for _ in 0..10 {
            key(&mut app, KeyCode::Up);
        }
        assert_eq!(pinned(&app).unwrap().0, "profile", "stops at the first row");
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(pinned(&app).unwrap().0, "triage");
        for _ in 0..20 {
            key(&mut app, KeyCode::Down);
        }
        assert_eq!(pinned(&app).unwrap().0, "acceptance", "stops at the last row");
        key(&mut app, KeyCode::Up);
        assert_eq!(pinned(&app).unwrap().0, "firedrill");
        key(&mut app, KeyCode::Up);
        assert_eq!(pinned(&app).unwrap().0, "final");
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        assert_eq!(pinned(&app), Some(("test".into(), Some(4))));

        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        let y = row_y(&s, "test");
        let marks: Vec<usize> = s.lines().enumerate().filter(|(_, l)| l.chars().take(26).any(|c| c == '▸')).map(|(i, _)| i).collect();
        assert_eq!(marks, vec![y as usize], "one ▸, on test\n{s}");
        let lit = reversed(&frame(&app, 120, 30));
        assert!(!lit.is_empty() && lit.iter().all(|p| p.y == y && p.x < 26), "{lit:?}");
        assert!(s.lines().nth(y as usize).unwrap().contains("2/2"), "{s}");
        assert!(s.contains("↑↓  step"), "{s}");
    }

    #[test]
    fn a_picked_row_shows_its_newest_finished_run() {
        let mut app = history_app("h-pick");
        app.pick("triage".into());
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["triage · pass 0 · claude", "✓ 7s", "triage looked around", "viewing history · Esc → live", "● review is running"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        assert!(!s.contains("review pass two streaming"), "the live pane is replaced\n{s}");
        app.pick("test".into());
        let s = screen(&app, 120, 30);
        for needle in ["test · pass 2 · claude", "pass two ok", "viewing history"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        assert!(!s.contains("triage looked around"));
        // A row whose newest run is still running is the live view.
        app.pick("review".into());
        assert_eq!(app.history, None);
    }

    #[test]
    fn brackets_step_through_a_rows_runs_within_its_ends() {
        let mut app = history_app("h-brackets");
        // In live, `[` opens the run before the live one, of its row.
        key(&mut app, KeyCode::Char('['));
        assert_eq!(pinned(&app), Some(("review".into(), Some(3))));
        let s = screen(&app, 120, 30);
        assert!(s.contains("review pass one notes") && s.contains("review · pass 1 · codex"), "{s}");
        assert!(s.lines().nth(row_y(&s, "review") as usize).unwrap().contains("1/2"), "{s}");
        key(&mut app, KeyCode::Char('['));
        assert_eq!(pinned(&app), Some(("review".into(), Some(3))), "no further than the first");
        // `]` onto the running run is live.
        key(&mut app, KeyCode::Char(']'));
        assert_eq!(app.history, None);
        assert!(screen(&app, 120, 30).contains("review pass two streaming"));

        app.pick("test".into());
        key(&mut app, KeyCode::Char('['));
        assert_eq!(pinned(&app), Some(("test".into(), Some(2))));
        let s = screen(&app, 120, 30);
        assert!(s.contains("pass one failed") && s.contains("1/2"), "{s}");
        key(&mut app, KeyCode::Char(']'));
        key(&mut app, KeyCode::Char(']'));
        assert_eq!(pinned(&app), Some(("test".into(), Some(4))), "no further than the last");
        // In live, `]` does nothing.
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char(']'));
        assert_eq!(app.history, None);
    }

    #[test]
    fn i_shows_the_prompt_in_history_and_pins_the_live_run() {
        let mut app = history_app("h-prompt");
        let dir = app.st.as_ref().unwrap().dir();
        std::fs::create_dir_all(dir.join("prompts")).unwrap();
        std::fs::write(dir.join("prompts/r1p2-test-area.md"), "# Test step\nRun the tests on realistic data.\n").unwrap();
        std::fs::write(dir.join("prompts/r1p2-review-pass.md"), "# Review step\nRead the diff.\n").unwrap();
        app.pick("test".into());
        key(&mut app, KeyCode::Char('i'));
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["test · pass 2 · claude", "· prompt", "# Test step", "Run the tests on realistic data.", "i  output"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
        assert!(!s.contains("pass two ok"));
        // The prompt mode stays while moving between runs.
        key(&mut app, KeyCode::Char('['));
        assert!(screen(&app, 120, 30).contains("files missing: prompts/r1p1-test-area.md"));
        key(&mut app, KeyCode::Char('i'));
        let s = screen(&app, 120, 30);
        assert!(s.contains("pass one failed") && !s.contains("· prompt"), "{s}");

        // In live, `i` pins the live run in prompt mode.
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('i'));
        assert_eq!(pinned(&app), Some(("review".into(), Some(5))));
        let s = screen(&app, 120, 30);
        assert!(s.contains("Read the diff.") && s.contains("review · pass 2 · codex"), "{s}");
        // The next agent doesn't pull the pane away.
        app.msg(Msg::AgentEnd { label: "r1p2-review-pass".into(), secs: 9, ok: true, usage: None });
        app.msg(Msg::AgentStart { label: "r1p2-firedrill".into(), agent: "claude".into() });
        assert!(screen(&app, 120, 30).contains("Read the diff."));
        key(&mut app, KeyCode::Char('i'));
        let s = screen(&app, 120, 30);
        assert!(s.contains("review pass two streaming") && s.contains("✓ 9s"), "{s}");
    }

    #[test]
    fn a_new_agent_leaves_history_alone_and_esc_or_end_go_live() {
        for back in [KeyCode::Esc, KeyCode::End] {
            let mut app = history_app("h-live");
            app.msg(Msg::AgentEnd { label: "r1p2-review-pass".into(), secs: 9, ok: true, usage: None });
            app.focus = Focus::Pipeline;
            app.pick("test".into());
            key(&mut app, KeyCode::Char('i'));
            key(&mut app, KeyCode::PageUp);
            let before = (pinned(&app), app.agent_scroll);
            let mut st = app.st.clone().unwrap();
            st.runs.push(step_run("firedrill", 2, &[("r1p2-firedrill", "claude")]));
            app.msg(Msg::State(Box::new(st)));
            app.msg(Msg::AgentStart { label: "r1p2-firedrill".into(), agent: "claude".into() });
            app.msg(Msg::AgentLine { label: "r1p2-firedrill".into(), line: "clicking around".into() });
            assert_eq!((pinned(&app), app.agent_scroll), before);
            let s = screen(&app, 120, 30);
            if std::env::var_os("SCARN_SHOW").is_some() {
                println!("{s}");
            }
            assert!(s.contains("● firedrill is running") && !s.contains("clicking around"), "{s}");
            key(&mut app, back);
            assert!(app.history.is_none() && !app.prompt && app.agent_scroll == 0 && app.focus == Focus::Agent);
            let s = screen(&app, 120, 30);
            assert!(s.contains("r1p2-firedrill") && s.contains("clicking around") && !s.contains("viewing history"), "{s}");
        }
    }

    #[test]
    fn a_run_from_memory_shows_what_its_live_pane_showed() {
        let mut app = history_app("h-memory");
        let lines = ["⚙ Bash cargo test", "↳ error: exit 101", "⚙ Read src/lib.rs", "all good"];
        let mut st = app.st.clone().unwrap();
        st.runs.push(step_run("firedrill", 2, &[("r1p2-firedrill", "claude")]));
        app.msg(Msg::State(Box::new(st)));
        app.msg(Msg::AgentStart { label: "r1p2-firedrill".into(), agent: "claude".into() });
        for l in lines {
            app.msg(Msg::AgentLine { label: "r1p2-firedrill".into(), line: l.into() });
        }
        let live = app.pane("r1p2-firedrill").unwrap().lines.clone();
        assert_eq!(live, vec!["↳ error: exit 101", "all good"], "tool calls filtered by `errors`");
        app.msg(Msg::AgentEnd { label: "r1p2-firedrill".into(), secs: 3, ok: true, usage: None });
        app.msg(Msg::AgentStart { label: "r1p2-final".into(), agent: "claude".into() });
        app.pick("firedrill".into());
        let dir = app.st.as_ref().unwrap().dir();
        match app.source(&dir, "r1p2-firedrill") {
            Source::Lines(l) => assert_eq!(l, live.as_slice()),
            Source::Missing(m) => panic!("{m}"),
        }
        assert!(screen(&app, 120, 30).contains("all good"));
    }

    #[test]
    fn a_run_from_disk_its_missing_files_and_a_row_that_never_ran() {
        let mut app = history_app("h-disk");
        let dir = app.st.as_ref().unwrap().dir();
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        std::fs::write(dir.join("reports/r1p0-design.md"), "## Design\nthe design doc is in docs/x.md\n").unwrap();
        std::fs::write(dir.join("reports/r1p0-design.stderr.log"), "slow network\n").unwrap();
        app.pick("design".into());
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        for needle in ["design · pass 0 · claude", "from disk", "the design doc is in docs/x.md", "stderr: slow network"] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }

        let mut app = history_app("h-gone");
        app.pick("design".into());
        assert!(screen(&app, 120, 30).contains("files missing: reports/r1p0-design.md"));
        let mut never = history_app("h-gone");
        never.pick("implement".into());
        let s = screen(&never, 120, 30);
        assert!(s.contains("No output yet: implement hasn't run.") && s.contains("viewing history"), "{s}");
        for w in [1, 30, 59, 60, 61, 80, 300] {
            for h in [1, 8, 14, 15, 16, 24, 80] {
                screen(&app, w, h);
                screen(&never, w, h);
            }
        }
    }

    #[test]
    fn a_parallel_run_shows_side_by_side() {
        let mut app = history_app("h-final");
        let mut st = app.st.clone().unwrap();
        st.runs.push(step_run("final", 2, &[("r1p2-test-final", "claude"), ("r1p2-review-final", "codex")]));
        app.msg(Msg::State(Box::new(st)));
        app.msg(Msg::AgentEnd { label: "r1p2-review-pass".into(), secs: 9, ok: true, usage: None });
        ran(&mut app, "r1p2-test-final", "claude", &["final tests pass"], true);
        ran(&mut app, "r1p2-review-final", "codex", &["final review clean"], false);
        app.pick("final".into());
        let s = screen(&app, 120, 30);
        if std::env::var_os("SCARN_SHOW").is_some() {
            println!("{s}");
        }
        let title = s.lines().nth(2).unwrap();
        assert!(title.contains("final check · pass 2 · claude") && title.contains("final check · pass 2 · codex"), "{s}");
        let (left, right) = (rect_of(&app, Region::Agent(0)), rect_of(&app, Region::Agent(1)));
        assert!(left.right() < right.x && left.y == right.y, "{left:?} {right:?}");
        let buf = frame(&app, 120, 30);
        assert_eq!(selection_text(&buf, &[(right.y, right.x, right.right() - 1)]), "final review clean");
        assert_eq!(selection_text(&buf, &[(left.y, left.x, left.right() - 1)]), "final tests pass");
    }

    #[test]
    fn the_state_tab_lists_messages_newest_first_and_the_footer_flashes_titles() {
        let mut app = populated();
        app.msg(Msg::Panel("Acceptance".into(), "is it done?\nsecond line".into()));
        app.msg(Msg::Log(Level::Warn, "knowledge base unavailable".into()));
        let s = screen(&app, 120, 30);
        assert!(s.lines().last().unwrap().contains("knowledge base unavailable"), "{s}");
        assert!(s.contains("1 Criteria & proof") && s.contains("4 State") && !s.contains("Log"), "{s}");
        key(&mut app, KeyCode::Char('4'));
        assert_eq!(app.tab, 3);
        let text = app.tab_lines().into_iter().map(|l| l.0).collect::<Vec<_>>();
        let at = |needle: &str| text.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no {needle:?} in {text:#?}"));
        assert_eq!(text[0], "Messages");
        assert!(at("! knowledge base unavailable") < at("▶ Acceptance") && at("▶ Acceptance") < at("is it done?"), "{text:#?}");
        assert!(at("second line") < at("▶ review (pass) → codex") && at("build pass 2: fixed") < at("▶ review (pass)"));
        assert!(at("▶ review (pass)") < at("# "), "the state file follows");
        key(&mut app, KeyCode::Char('5'));
        assert_eq!(app.tab, 3, "no fifth tab");
    }

    #[test]
    fn number_keys_pick_the_four_tabs_and_step_titles_flash_but_info_does_not() {
        let mut app = populated();
        for (k, want) in [('2', 1), ('3', 2), ('1', 0), ('4', 3)] {
            key(&mut app, KeyCode::Char(k));
            assert_eq!(app.tab, want, "key {k}");
        }
        app.msg(Msg::Log(Level::Step, "review (pass) → codex".into()));
        assert!(screen(&app, 120, 30).lines().last().unwrap().contains("review (pass) → codex"));
        app.msg(Msg::Log(Level::Info, "build pass 3: fixed; src/a.rs".into()));
        let s = screen(&app, 120, 30);
        let foot = s.lines().last().unwrap();
        assert!(foot.contains("review (pass) → codex") && !foot.contains("build pass 3"), "{s}");
    }

    #[test]
    fn a_later_rounds_run_names_its_round() {
        let mut app = history_app("h-round");
        let mut st = app.st.clone().unwrap();
        st.runs.push(StepRun { round: 2, ..step_run("test", 1, &[("r2p1-test-area", "claude")]) });
        app.msg(Msg::State(Box::new(st)));
        ran(&mut app, "r2p1-test-area", "claude", &["round two tests"], true);
        app.pick("test".into());
        let s = screen(&app, 120, 30);
        assert!(s.contains("test · round 2 · pass 1 · claude") && s.contains("round two tests"), "{s}");
        assert!(s.lines().nth(row_y(&s, "test") as usize).unwrap().contains("3/3"), "{s}");
        // Back across the round, to round 1's pass 2: no round in its title.
        key(&mut app, KeyCode::Char('['));
        let s = screen(&app, 120, 30);
        assert!(s.contains("test · pass 2 · claude") && !s.contains("round 2 ·"), "{s}");
    }

    #[test]
    fn clicks_in_the_pipeline_pick_rows_and_select_nothing() {
        let mut app = history_app("h-mouse");
        let s = screen(&app, 120, 30);
        let pipe = rect_of(&app, Region::Pipeline);
        let test = row_y(&s, "test");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), pipe.x + 3, test);
        assert!(app.focus == Focus::Pipeline && app.selection.get().is_none());
        assert_eq!(pinned(&app), Some(("test".into(), Some(4))));
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), pipe.x + 3, test);
        assert!(app.copied.is_none());
        // The build loop row, the blank first line and below the rows change nothing.
        let s = screen(&app, 120, 30);
        for y in [row_y(&s, "loop"), pipe.y, pipe.bottom() - 1] {
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), pipe.x + 3, y);
            assert_eq!(pinned(&app), Some(("test".into(), Some(4))), "at y {y}");
        }
        // The wheel over the pipeline does nothing.
        mouse(&mut app, MouseEventKind::ScrollUp, pipe.x + 3, test);
        assert_eq!((app.agent_scroll, app.tab_scroll), (0, 0));
        // A history pane takes drags and the wheel as the live one does.
        frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        drag(&mut app, (r.x, r.y), (r.x + 30, r.y));
        assert_eq!(app.copied.as_deref(), Some("pass two ok"));
        mouse(&mut app, MouseEventKind::ScrollUp, r.x, r.y);
        assert_eq!(app.agent_scroll, 3);
    }

    #[test]
    fn a_new_workflow_drops_the_old_ones_panes() {
        let mut app = history_app("h-old");
        app.msg(Msg::AgentEnd { label: "r1p2-review-pass".into(), secs: 9, ok: true, usage: None });
        app.msg(Msg::Workflow(true));
        let mut st = populated().st.unwrap();
        st.slug = "h-new".into();
        st.project = PathBuf::from("/tmp/scarn-history-tests");
        st.at = Pos::Environment;
        st.runs = vec![step_run("triage", 0, &[("r1p0-triage", "claude")])];
        app.msg(Msg::State(Box::new(st)));
        app.pick("triage".into());
        let s = screen(&app, 120, 30);
        assert!(!s.contains("triage looked around") && s.contains("files missing: reports/r1p0-triage.md"), "{s}");
    }

    // ---------------------------------------------- prompt history, scrollbars

    fn send(app: &mut App, text: &str) {
        type_in(app, text);
        key(app, KeyCode::Enter);
    }

    /// What the Message box shows: the text before the `█` cursor, on the
    /// box's last line.
    fn message_box(s: &str) -> String {
        let l = s.lines().rfind(|l| l.contains('█')).unwrap_or_else(|| panic!("no Message box\n{s}"));
        let before = &l[..l.find('█').unwrap()];
        before.rsplit("│ ").next().unwrap().to_string()
    }

    /// The symbols of column `x` over rows `ys`.
    fn column(buf: &Buffer, x: u16, ys: std::ops::Range<u16>) -> String {
        ys.map(|y| buf[(x, y)].symbol().to_string()).collect()
    }

    /// A bar over `col`: only track and thumb glyphs, the thumb at the bottom
    /// when `end`, else at the top.
    fn assert_bar(col: &str, end: bool, what: &str) {
        assert!(col.chars().all(|c| c == '│' || c == '┃'), "{what}: {col:?}");
        assert!(col.contains('│') && col.contains('┃'), "{what}: a thumb shorter than the bar: {col:?}");
        if end {
            assert!(col.ends_with('┃') && col.starts_with('│'), "{what} at the end: {col:?}");
        } else {
            assert!(col.starts_with('┃') && col.ends_with('│'), "{what} scrolled back: {col:?}");
        }
    }

    fn lines(app: &mut App, label: &str, n: usize) {
        for i in 1..=n {
            app.msg(Msg::AgentLine { label: label.into(), line: format!("{label} line {i}") });
        }
    }

    #[test]
    fn arrows_walk_the_sent_prompts_in_the_message_box() {
        let (mut app, rx) = idle_chat();
        send(&mut app, "why does review run read-only?");
        send(&mut app, "and the test step?");
        assert_eq!((rx.try_recv().unwrap(), rx.try_recv().unwrap()), ("why does review run read-only?".into(), "and the test step?".into()));
        assert_eq!(message_box(&screen(&app, 120, 30)), "");
        let walk = [(KeyCode::Up, "and the test step?"), (KeyCode::Up, "why does review run read-only?"), (KeyCode::Up, "why does review run read-only?"), (KeyCode::Down, "and the test step?")];
        for (k, want) in walk {
            key(&mut app, k);
            let s = screen(&app, 120, 30);
            assert_eq!(message_box(&s), want, "after {k:?}\n{s}");
        }

        // The same in the chat pane over a running workflow.
        key(&mut app, KeyCode::Down);
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        app.msg(Msg::AgentStart { label: "r1p2-review-pass".into(), agent: "codex".into() });
        key(&mut app, KeyCode::Char('c'));
        assert!(app.view == View::Workflow && app.chat_open);
        assert_eq!(app.input, "");
        for (k, want) in walk {
            key(&mut app, k);
            let s = screen(&app, 120, 30);
            assert!(s.contains("read-only while the workflow runs"), "{s}");
            assert_eq!(message_box(&s), want, "pane, after {k:?}\n{s}");
        }
        assert_eq!(app.agent_scroll, 0, "the arrows didn't reach the agent pane");
    }

    #[test]
    fn down_past_the_newest_gives_the_draft_back() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "first");
        send(&mut app, "second");
        type_in(&mut app, "half a thought");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "second");
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "second");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "half a thought");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "half a thought", "a further ↓ changes nothing");
        // Nothing typed: ↓ past the newest empties the box.
        app.set_input("", 0);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "second");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.chat_scroll), ("", 0));
    }

    #[test]
    fn with_nothing_sent_the_arrows_change_nothing() {
        let (mut app, _rx) = idle_chat();
        for k in [KeyCode::Up, KeyCode::Down, KeyCode::Up, KeyCode::Up] {
            key(&mut app, k);
            assert_eq!((app.input.as_str(), app.chat_scroll), ("", 0), "empty, after {k:?}");
        }
        type_in(&mut app, "typed");
        for k in [KeyCode::Up, KeyCode::Down, KeyCode::Down, KeyCode::Up] {
            key(&mut app, k);
            assert_eq!((app.input.as_str(), app.chat_scroll), ("typed", 0), "typed, after {k:?}");
        }
    }

    #[test]
    fn editing_a_recalled_prompt_ends_the_walk() {
        let (mut app, rx) = idle_chat();
        send(&mut app, "A prompt");
        send(&mut app, "B prompt");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "B prompt");
        type_in(&mut app, "x");
        assert_eq!(app.input, "B promptx");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "B prompt", "the walk starts again from the newest");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "B promptx", "the edit is the new draft");
        // Backspace and Shift-Enter are edits too.
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "B promp");
        key(&mut app, KeyCode::Up);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "B prompt\n");
        // Enter sends what a walk shows.
        while rx.try_recv().is_ok() {}
        app.set_input("", 0);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert_eq!(rx.try_recv().unwrap(), "A prompt");
        assert_eq!(app.input, "");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "A prompt", "the resent prompt is the newest");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "B prompt");
    }

    #[test]
    fn what_goes_into_the_prompt_history() {
        let (mut app, rx) = idle_chat();
        let walk_back = |app: &mut App, n: usize| -> Vec<String> {
            app.set_input("", 0);
            let mut seen = vec![];
            for _ in 0..n {
                key(app, KeyCode::Up);
                seen.push(app.input.clone());
            }
            key(app, KeyCode::Down);
            for _ in 0..n {
                key(app, KeyCode::Down);
            }
            seen
        };
        // Slash commands, trimmed text, a repeat recalled once.
        send(&mut app, "/kb on");
        send(&mut app, "  how do cursors work?  ");
        send(&mut app, "how do cursors work?");
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec!["/kb on", "how do cursors work?", "how do cursors work?"]);
        assert_eq!(walk_back(&mut app, 3), vec!["how do cursors work?", "/kb on", "/kb on"]);
        // Refused while the agent answers: kept in the box, not recorded.
        app.msg(Msg::AgentStart { label: "chat-1".into(), agent: "claude".into() });
        send(&mut app, "and offsets?");
        assert!(rx.try_recv().is_err());
        assert_eq!(app.input, "and offsets?");
        app.msg(Msg::AgentEnd { label: "chat-1".into(), secs: 2, ok: true, usage: None });
        assert_eq!(walk_back(&mut app, 2), vec!["how do cursors work?", "/kb on"]);
        // `/clear` empties the conversation, not the history.
        app.msg(Msg::ChatClear);
        assert!(app.chat.is_empty());
        assert_eq!(walk_back(&mut app, 2), vec!["how do cursors work?", "/kb on"]);
    }

    #[test]
    fn page_keys_and_end_scroll_the_chat_and_the_arrows_dont() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "one");
        send(&mut app, "two");
        let steps = [
            (KeyCode::PageUp, 15),
            (KeyCode::Up, 15),
            (KeyCode::PageUp, 30),
            (KeyCode::Down, 30),
            (KeyCode::Down, 30),
            (KeyCode::PageDown, 15),
            (KeyCode::PageDown, 0),
            (KeyCode::PageDown, 0),
            (KeyCode::PageUp, 15),
            (KeyCode::PageUp, 30),
            (KeyCode::End, 0),
        ];
        for (k, want) in steps {
            key(&mut app, k);
            assert_eq!(app.chat_scroll, want, "after {k:?}");
        }
    }

    #[test]
    fn in_the_workflow_view_the_arrows_still_scroll_the_focused_pane() {
        // A chat session with a sent prompt, then a workflow: the workflow
        // view's arrows scroll, they don't recall.
        let (mut app, _rx) = idle_chat();
        send(&mut app, "/run archive items");
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        app.msg(Msg::AgentStart { label: "r1p2-review-pass".into(), agent: "codex".into() });
        lines(&mut app, "r1p2-review-pass", 40);
        assert_eq!(app.view, View::Workflow);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.agent_scroll, 2);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.agent_scroll, 1);
        key(&mut app, KeyCode::Char('f'));
        assert!(app.focus == Focus::Tabs);
        key(&mut app, KeyCode::Up);
        assert_eq!((app.tab_scroll, app.agent_scroll), (1, 1));
        key(&mut app, KeyCode::Down);
        assert_eq!(app.tab_scroll, 0);
        assert_eq!(app.input, "", "nothing recalled");
    }

    #[test]
    fn chat_footers_name_history_and_page_scrolling() {
        let foot = |app: &App| {
            let s = screen(app, 160, 30);
            s.lines().last().unwrap().to_string()
        };
        let (app, _rx) = idle_chat();
        let mut with_state = idle_chat().0;
        with_state.msg(Msg::State(Box::new(populated().st.unwrap())));
        assert_eq!(with_state.view, View::Chat);
        let mut pane = idle_chat().0;
        pane.msg(Msg::Workflow(true));
        pane.msg(Msg::State(Box::new(populated().st.unwrap())));
        key(&mut pane, KeyCode::Char('c'));
        assert!(pane.chat_open && pane.view == View::Workflow);
        for (what, app) in [("chat view", &app), ("chat view with a workflow", &with_state), ("chat pane", &pane)] {
            let f = foot(app);
            assert!(f.contains("↑↓  history") && f.contains("PgUp PgDn  scroll"), "{what}: {f}");
            assert!(!f.contains("↑↓ PgUp PgDn"), "{what}: {f}");
        }
        assert!(foot(&with_state).contains("Ctrl-W  workflow"));
        assert!(foot(&pane).contains("Esc  close chat"));
        // The workflow view keeps `↑↓` as scrolling.
        key(&mut pane, KeyCode::Esc);
        assert!(foot(&pane).contains("↑↓ PgUp PgDn  scroll"), "{}", foot(&pane));
    }

    #[test]
    fn a_live_agent_pane_draws_a_scrollbar_on_its_right_border() {
        let mut app = populated();
        lines(&mut app, "r1p2-review-pass", 60);
        let buf = frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        assert_bar(&column(&buf, r.right(), r.y..r.bottom()), true, "agent pane");
        assert_eq!(buf[(r.right(), r.y - 1)].symbol(), "╮", "the corner stays");
        assert_eq!(buf[(r.right(), r.bottom())].symbol(), "╯");
        app.agent_scroll = 1000;
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, r.right(), r.y..r.bottom()), false, "agent pane");
        // Focused: the thumb takes the accent; unfocused: muted.
        assert_eq!(buf[(r.right(), r.y)].fg, app.accent);
        app.focus = Focus::Tabs;
        let buf = frame(&app, 120, 30);
        assert_eq!(buf[(r.right(), r.y)].fg, c(MUTED));
    }

    #[test]
    fn side_by_side_live_panes_each_draw_their_own_scrollbar() {
        let mut app = populated();
        app.msg(Msg::AgentEnd { label: "r1p2-review-pass".into(), secs: 9, ok: true, usage: None });
        app.msg(Msg::AgentStart { label: "r1p2-test-final".into(), agent: "claude".into() });
        app.msg(Msg::AgentStart { label: "r1p2-review-final".into(), agent: "codex".into() });
        lines(&mut app, "r1p2-test-final", 60);
        lines(&mut app, "r1p2-review-final", 60);
        let buf = frame(&app, 120, 30);
        let (left, right) = (rect_of(&app, Region::Agent(0)), rect_of(&app, Region::Agent(1)));
        assert!(left.right() < right.x, "{left:?} {right:?}");
        for r in [left, right] {
            assert_bar(&column(&buf, r.right(), r.y..r.bottom()), true, &format!("pane at x {}", r.x));
        }
        app.agent_scroll = 1000;
        let buf = frame(&app, 120, 30);
        for r in [left, right] {
            assert_bar(&column(&buf, r.right(), r.y..r.bottom()), false, &format!("pane at x {}", r.x));
            assert_eq!(selection_text(&buf, &[(r.y, r.x, r.right() - 1)]).split(" line ").nth(1), Some("1"), "scrolled to the top");
        }
    }

    #[test]
    fn a_history_pane_from_disk_draws_a_scrollbar() {
        let mut app = history_app("h-scrollbar");
        let dir = app.st.as_ref().unwrap().dir();
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        let report = (1..=60).map(|i| format!("design note {i}")).collect::<Vec<_>>().join("\n");
        std::fs::write(dir.join("reports/r1p0-design.md"), report).unwrap();
        app.pick("design".into());
        let s = screen(&app, 120, 30);
        assert!(s.contains("from disk") && s.contains("design note 60"), "{s}");
        let buf = frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        assert_bar(&column(&buf, r.right(), r.y..r.bottom()), true, "history pane");
        app.agent_scroll = 1000;
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, r.right(), r.y..r.bottom()), false, "history pane");
        assert_eq!(selection_text(&buf, &[(r.y, r.x, r.right() - 1)]), "design note 1");
    }

    #[test]
    fn the_tab_content_draws_a_scrollbar_beside_its_rows_only() {
        let mut app = populated();
        app.tab = 3;
        app.focus = Focus::Tabs;
        frame(&app, 120, 30);
        let t = rect_of(&app, Region::Tabs);
        let max = app.tab_max.get();
        assert!(max > 0, "the State tab must overflow");
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, t.right(), t.y..t.bottom()), false, "tab at the top");
        assert_eq!(buf[(t.right(), t.y - 1)].symbol(), "│", "beside the tab bar: plain border");
        app.tab_scroll = max;
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, t.right(), t.y..t.bottom()), true, "tab at the end");
        assert_eq!(buf[(t.right(), t.y - 1)].symbol(), "│", "beside the tab bar: plain border");
    }

    #[test]
    fn a_dialog_body_draws_a_scrollbar_beside_its_body_only() {
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        let body = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        app.msg(Msg::Ask(Request::Choose { title: "t".into(), body, options: vec!["a".into(), "b".into()] }, tx));
        frame(&app, 120, 30);
        let d = rect_of(&app, Region::Dialog);
        let x = d.right() + 1;
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, x, d.y..d.bottom()), false, "dialog at the top");
        // The spacer and the two options below the body.
        assert_eq!(column(&buf, x, d.bottom()..d.bottom() + 3), "│││", "beside the options: plain border");
        if let Overlay::Modal(m) = &mut app.overlay {
            m.body_scroll = m.body_max.get();
        }
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, x, d.y..d.bottom()), true, "dialog at the end");
        assert_eq!(column(&buf, x, d.bottom()..d.bottom() + 3), "│││");
    }

    #[test]
    fn the_chat_conversation_draws_a_scrollbar() {
        let mut app = chatting();
        for i in 1..=20 {
            app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: format!("question {i}") });
        }
        let buf = frame(&app, 120, 30);
        let ch = rect_of(&app, Region::Chat);
        // The conversation's inner rect sits 2 columns in from its border.
        let x = ch.right() + 2;
        assert_eq!(buf[(x, ch.y - 2)].symbol(), "╮");
        assert_bar(&column(&buf, x, ch.y..ch.bottom()), true, "chat");
        app.chat_scroll = 1000;
        let buf = frame(&app, 120, 30);
        assert_bar(&column(&buf, x, ch.y..ch.bottom()), false, "chat");
        assert_eq!(buf[(x, ch.y)].fg, app.accent, "the chat is always focused");
    }

    #[test]
    fn a_short_chat_sits_at_the_bottom_of_the_conversation() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "hello");
        let buf = frame(&app, 120, 30);
        let ch = rect_of(&app, Region::Chat);
        let row = |y: u16| selection_text(&buf, &[(y, ch.x, ch.right() - 1)]);
        assert!(row(ch.y).trim().is_empty(), "the top is blank: {:?}", row(ch.y));
        let at = (ch.y..ch.bottom()).find(|&y| row(y).contains("hello")).expect("hello is shown");
        assert!(at >= ch.y + ch.height / 2, "hello at row {at}, inner {ch:?}");
    }

    #[test]
    fn panes_whose_content_fits_draw_a_plain_border() {
        let plain = |col: &str, what: &str| assert!(!col.is_empty() && col.chars().all(|c| c == '│'), "{what}: {col:?}");
        // The workflow screen: four lines in the agent pane, the Decisions tab.
        let mut app = populated();
        app.tab = 1;
        let buf = frame(&app, 120, 30);
        let (r, t) = (rect_of(&app, Region::Agent(0)), rect_of(&app, Region::Tabs));
        plain(&column(&buf, r.right(), r.y..r.bottom()), "agent pane");
        plain(&column(&buf, t.right(), t.y..t.bottom()), "decisions tab");
        assert!(!screen(&app, 120, 30).contains('┃'));
        // No agent has run yet.
        let mut app = App::new(DashboardConfig::default(), mpsc::channel().0);
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        let s = screen(&app, 120, 30);
        assert!(s.contains("No agent has run yet.") && !s.contains('┃'), "{s}");
        let buf = frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        plain(&column(&buf, r.right(), r.y..r.bottom()), "empty agent pane");
        // An empty chat, and a short one.
        let (app, _rx) = idle_chat();
        let buf = frame(&app, 120, 30);
        let ch = rect_of(&app, Region::Chat);
        plain(&column(&buf, ch.right() + 2, ch.y..ch.bottom()), "empty chat");
        let (mut app, _rx) = idle_chat();
        send(&mut app, "hello");
        let buf = frame(&app, 120, 30);
        plain(&column(&buf, ch.right() + 2, ch.y..ch.bottom()), "short chat");
        // A dialog whose body fits.
        let mut app = populated();
        let (tx, _rx) = mpsc::channel();
        app.msg(Msg::Ask(Request::Choose { title: "t".into(), body: "one\ntwo".into(), options: vec!["a".into(), "b".into()] }, tx));
        assert!(!screen(&app, 120, 30).contains('┃'));
    }

    #[test]
    fn a_drag_past_a_scrolled_agent_panes_border_copies_only_its_text() {
        let mut app = populated();
        lines(&mut app, "r1p2-review-pass", 60);
        app.agent_scroll = 10;
        let buf = frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        assert!(column(&buf, r.right(), r.y..r.bottom()).contains('┃'), "a bar is drawn");
        drag(&mut app, (r.x, r.y), (r.right() + 6, r.y + 2));
        // 64 lines (populated's 4, then 60), `h` shown, 10 back from the end.
        let top = 64 - r.height as usize - 10;
        let want = (top..top + 3).map(|i| format!("r1p2-review-pass line {}", i - 3)).collect::<Vec<_>>().join("\n");
        let copied = app.copied.clone().unwrap();
        assert_eq!(copied, want);
        assert!(!copied.contains('┃') && !copied.contains('│'), "{copied:?}");
    }

    #[test]
    fn a_drag_past_the_chat_border_copies_only_the_conversation() {
        let mut app = chatting();
        for i in 1..=20 {
            app.msg(Msg::Chat { role: "user".into(), who: "you".into(), text: format!("question {i}") });
        }
        app.chat_scroll = 6;
        let buf = frame(&app, 120, 30);
        let ch = rect_of(&app, Region::Chat);
        assert!(column(&buf, ch.right() + 2, ch.y..ch.bottom()).contains('┃'), "a bar is drawn");
        drag(&mut app, (ch.x, ch.y), (ch.right() + 8, ch.y + 3));
        let want = selection_text(&buf, &(ch.y..ch.y + 4).map(|y| (y, ch.x, ch.right() - 1)).collect::<Vec<_>>());
        let copied = app.copied.clone().unwrap();
        assert_eq!(copied, want);
        assert!(copied.contains("question"), "{copied:?}");
        assert!(!copied.contains('┃') && !copied.contains('│'), "{copied:?}");
    }

    #[test]
    fn a_scrollbar_doesnt_change_the_wrap_width() {
        let mut app = populated();
        lines(&mut app, "r1p2-review-pass", 40);
        app.msg(Msg::AgentLine { label: "r1p2-review-pass".into(), line: "x".repeat(300) });
        let buf = frame(&app, 120, 30);
        let r = rect_of(&app, Region::Agent(0));
        let last = r.bottom() - 1;
        // 300 columns over the full inner width: the last row is the remainder.
        let full = r.width as usize;
        let rows: Vec<String> = (r.y..r.bottom()).map(|y| selection_text(&buf, &[(y, r.x, r.right() - 1)])).collect();
        let xs: Vec<&String> = rows.iter().filter(|l| l.chars().all(|c| c == 'x')).collect();
        assert_eq!(xs.iter().map(|l| l.len()).sum::<usize>(), 300, "{rows:#?}");
        assert!(xs.iter().rev().skip(1).all(|l| l.len() == full), "every row but the last is full width: {rows:#?}");
        assert_eq!(rows.last().unwrap().len(), 300 % full);
        assert!(column(&buf, r.right(), r.y..r.bottom()).contains('┃') && buf[(r.right(), last)].symbol() == "┃", "the bar is shown");
    }

    // ------------------------------------------------- the Message box cursor

    fn ctrl(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::CONTROL));
    }

    #[test]
    fn left_and_right_move_one_character_and_stop_at_the_ends() {
        let (mut app, rx) = idle_chat();
        send(&mut app, "earlier");
        type_in(&mut app, "zażółć");
        for want in (0..6).rev() {
            key(&mut app, KeyCode::Left);
            assert_eq!(app.cursor, want, "one letter per press");
        }
        key(&mut app, KeyCode::Left);
        assert_eq!((app.input.as_str(), app.cursor), ("zażółć", 0), "stops at the start, no history");
        for want in 1..=6 {
            key(&mut app, KeyCode::Right);
            assert_eq!(app.cursor, want);
        }
        key(&mut app, KeyCode::Right);
        assert_eq!((app.input.as_str(), app.cursor), ("zażółć", 6), "stops at the end");
        for _ in 0..3 {
            key(&mut app, KeyCode::Left);
        }
        type_in(&mut app, "X");
        assert_eq!((app.input.as_str(), app.cursor), ("zażXółć", 4), "typed at the cursor");
        assert_eq!(rx.try_recv().unwrap(), "earlier");
        assert!(rx.try_recv().is_err(), "nothing else sent");
    }

    #[test]
    fn ctrl_left_and_right_jump_words() {
        let (mut app, _rx) = idle_chat();
        app.set_input("one two\nthree", 13);
        for want in [8, 4, 0, 0] {
            ctrl(&mut app, KeyCode::Left);
            assert_eq!(app.cursor, want);
        }
        for want in [4, 8, 13, 13] {
            ctrl(&mut app, KeyCode::Right);
            assert_eq!(app.cursor, want);
        }
        app.set_input("foo.bar  baz", 12);
        ctrl(&mut app, KeyCode::Left);
        ctrl(&mut app, KeyCode::Left);
        assert_eq!(app.cursor, 0, "foo.bar is one word");
        assert_eq!(app.input, "foo.bar  baz");
    }

    #[test]
    fn editing_keys_work_at_the_cursor() {
        let (mut app, rx) = idle_chat();
        app.set_input("fix the bug", 7);
        type_in(&mut app, "X");
        assert_eq!((app.input.as_str(), app.cursor), ("fix theX bug", 8));
        key(&mut app, KeyCode::Backspace);
        assert_eq!((app.input.as_str(), app.cursor), ("fix the bug", 7));
        key(&mut app, KeyCode::Delete);
        assert_eq!((app.input.as_str(), app.cursor), ("fix thebug", 7));
        app.key(CTRL_BACKSPACE);
        assert_eq!((app.input.as_str(), app.cursor), ("fix bug", 4), "the word before the cursor");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!((app.input.as_str(), app.cursor), ("fix \nbug", 5));
        app.set_input("zażółć", 3);
        key(&mut app, KeyCode::Delete);
        assert_eq!((app.input.as_str(), app.cursor), ("zażłć", 3));
        key(&mut app, KeyCode::Backspace);
        assert_eq!((app.input.as_str(), app.cursor), ("załć", 2));
        // Nothing to delete at the ends.
        app.set_input("abc", 0);
        key(&mut app, KeyCode::Backspace);
        app.key(CTRL_BACKSPACE);
        assert_eq!((app.input.as_str(), app.cursor), ("abc", 0));
        app.set_input("abc", 3);
        key(&mut app, KeyCode::Delete);
        assert_eq!((app.input.as_str(), app.cursor), ("abc", 3));
        // Enter sends all of it, wherever the cursor is.
        app.set_input("send all of this", 4);
        key(&mut app, KeyCode::Enter);
        assert_eq!(rx.try_recv().unwrap(), "send all of this");
        assert_eq!((app.input.as_str(), app.cursor), ("", 0));
    }

    #[test]
    fn up_and_down_move_a_line_and_recall_only_from_the_first_and_last() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "old");
        let text = "first line\nsecond\nthird one";
        app.set_input(text, text.chars().count());
        key(&mut app, KeyCode::Up);
        assert_eq!((app.input.as_str(), app.cursor), (text, 17), "column 9, clamped to the end of `second`");
        key(&mut app, KeyCode::Up);
        assert_eq!((app.input.as_str(), app.cursor), (text, 9), "column 9 again on the first line");
        key(&mut app, KeyCode::Up);
        assert_eq!((app.input.as_str(), app.cursor), ("old", 3), "the first line: history");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), (text, 9), "the draft, with its cursor");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), (text, 27), "down to the last line");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), (text, 27), "the last line, no walk: nothing");
        // An empty box recalls at once.
        app.set_input("", 0);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "old");
    }

    #[test]
    fn a_run_of_up_and_down_keeps_its_column() {
        let (mut app, _rx) = idle_chat();
        let text = "0123456789ab\nxyz\n0123456789ab";
        app.set_input(text, 27);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 16, "the end of xyz");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 10, "column 10 again");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.cursor, 27);
        // Any other key forgets the column.
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 9, "the column from after ←");
    }

    #[test]
    fn where_the_cursor_lands_after_a_recall() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "p1 line1\nmore of p1");
        send(&mut app, "p2 a\np2 b");
        type_in(&mut app, "my draft");
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Up);
        assert_eq!((app.input.as_str(), app.cursor), ("p2 a\np2 b", 4), "the end of its first line");
        key(&mut app, KeyCode::Up);
        assert_eq!((app.input.as_str(), app.cursor), ("p1 line1\nmore of p1", 8), "↑ again keeps walking");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), ("p1 line1\nmore of p1", 17), "↓ moves down inside it first, column 8");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), ("p2 a\np2 b", 9), "the end of the text");
        key(&mut app, KeyCode::Down);
        assert_eq!((app.input.as_str(), app.cursor), ("my draft", 7), "the draft where its cursor was");
    }

    #[test]
    fn moving_the_cursor_doesnt_end_a_walk() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "A prompt");
        send(&mut app, "B prompt");
        type_in(&mut app, "dr");
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Left);
        ctrl(&mut app, KeyCode::Left);
        ctrl(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.input, "B prompt");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "A prompt", "still walking");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, "dr");
        // Delete is an edit: it ends the walk.
        key(&mut app, KeyCode::Up);
        ctrl(&mut app, KeyCode::Left);
        ctrl(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Delete);
        assert_eq!(app.input, " prompt");
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, " prompt", "the edit is the new draft");
    }

    #[test]
    fn up_and_down_walk_the_rows_drawn() {
        let (mut app, _rx) = idle_chat();
        send(&mut app, "old");
        let text = (1..=30).map(|i| format!("w{i:02}")).collect::<Vec<_>>().join(" ");
        let n = text.chars().count();
        // Before any draw the rows are the \n lines: one line, so ↑ recalls.
        app.set_input(text.clone(), n);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "old");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.input, text);
        screen(&app, 70, 30);
        let rows = input_rows(&text, app.input_w.get());
        assert!(rows.len() >= 3, "wraps at {}: {rows:?}", app.input_w.get());
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, text, "not a recall");
        assert_eq!(row_of(&rows, app.cursor), rows.len() - 2, "the row above");
        let chars: Vec<char> = text.chars().collect();
        let buf = frame(&app, 70, 30);
        let under: Vec<String> = reversed(&buf).iter().map(|p| buf[*p].symbol().to_string()).collect();
        assert_eq!(under, vec![chars.get(app.cursor).map_or(" ".to_string(), |c| c.to_string())], "the cursor's char is drawn reversed");
        for _ in 2..rows.len() {
            key(&mut app, KeyCode::Up);
        }
        assert_eq!(row_of(&rows, app.cursor), 0);
        assert_eq!(app.input, text);
        // ↓ walks the same drawn rows back down.
        for want in 1..rows.len() {
            key(&mut app, KeyCode::Down);
            assert_eq!((app.input.as_str(), row_of(&rows, app.cursor)), (text.as_str(), want), "↓ to the row below");
        }
        for _ in 1..rows.len() {
            key(&mut app, KeyCode::Up);
        }
        assert_eq!(row_of(&rows, app.cursor), 0);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "old", "the first row: history");
    }

    #[test]
    fn the_message_box_draws_the_cursor_and_follows_it() {
        let (mut app, _rx) = idle_chat();
        app.set_input("hello world", 4);
        let buf = frame(&app, 120, 30);
        let under: Vec<&str> = reversed(&buf).iter().map(|p| buf[*p].symbol()).collect();
        assert_eq!(under, vec!["o"]);
        let s = screen(&app, 120, 30);
        assert!(s.contains("│ hello world ") && !s.contains('█'), "no █ inside the text\n{s}");
        // Before a \n: the █ after the row's text.
        app.set_input("one\ntwo", 3);
        let s = screen(&app, 120, 30);
        assert!(s.contains("│ one█") && s.contains("│ two "), "{s}");
        assert!(reversed(&frame(&app, 120, 30)).is_empty());
        // More rows than the box shows: the cursor's row stays in view.
        let text = (0..10).map(|i| format!("row{i}")).collect::<Vec<_>>().join("\n");
        let n = text.chars().count();
        let in_box = |app: &App| -> Vec<usize> {
            let s = screen(app, 120, 30);
            (0..10).filter(|i| s.contains(&format!("│ row{i}"))).collect()
        };
        app.set_input(text.clone(), n);
        assert_eq!(in_box(&app), (4..10).collect::<Vec<_>>(), "typing at the end shows the last rows");
        assert_eq!(message_box(&screen(&app, 120, 30)), "row9");
        for _ in 0..6 {
            key(&mut app, KeyCode::Up);
        }
        assert_eq!(in_box(&app), (3..9).collect::<Vec<_>>(), "moving up scrolls the box up");
        for _ in 0..3 {
            key(&mut app, KeyCode::Up);
        }
        assert_eq!(in_box(&app), (0..6).collect::<Vec<_>>());
        key(&mut app, KeyCode::Down);
        assert_eq!(in_box(&app), (0..6).collect::<Vec<_>>(), "it moves only as far as needed");
        // Typing at the end brings the last rows back.
        for _ in 0..9 {
            key(&mut app, KeyCode::Down);
        }
        type_in(&mut app, "!");
        assert!(app.input.ends_with("row9!"), "{:?}", app.input);
        assert_eq!(in_box(&app), (4..10).collect::<Vec<_>>(), "typing at the end shows the last rows");
        // The chat pane shows 3.
        app.set_input(text.clone(), 0);
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.unwrap())));
        app.chat_open = true;
        app.view = View::Workflow;
        assert_eq!(in_box(&app), vec![0, 1, 2]);
        app.set_input(text, n);
        assert_eq!(in_box(&app), vec![7, 8, 9]);
    }

    #[test]
    fn no_position_or_width_panics() {
        let text = "zaż ół\nć  x\n\nfoo.bar  gęś ";
        let n = text.chars().count();
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        let keys = [
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('ę'), KeyModifiers::NONE),
            CTRL_BACKSPACE,
            shift(KeyCode::Enter),
        ];
        for width in [0, 1, 2, 3, 5, 8, 40] {
            for at in 0..=n {
                for k in keys {
                    let (mut app, _rx) = idle_chat();
                    send(&mut app, "sent\nbefore");
                    app.set_input(text, at);
                    app.input_w.set(width);
                    for _ in 0..3 {
                        app.key(k);
                        assert!(app.cursor <= app.input.chars().count(), "{k:?} from {at} at {width}: {} in {:?}", app.cursor, app.input);
                        app.input_lines(width, 3);
                    }
                }
            }
        }
        // A stale cursor past the end is clamped, not used.
        let (mut app, _rx) = idle_chat();
        app.set_input("ab", 2);
        app.cursor = 10;
        app.input_lines(5, 3);
        key(&mut app, KeyCode::Backspace);
        assert_eq!((app.input.as_str(), app.cursor), ("a", 1));
    }

    #[test]
    fn the_thread_draft_and_dialogs_keep_their_arrow_keys() {
        let (mut app, _rx) = thread_app();
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        type_in(&mut app, "ab");
        key(&mut app, KeyCode::Left);
        type_in(&mut app, "c");
        assert_eq!(app.thread_draft, "abc", "the thread draft still types at the end");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.thread_scroll, 1, "↑ still scrolls the thread");
        let (tx, _rx) = mpsc::channel();
        let mut m = Modal::new(Request::Multiline { prompt: "Describe the work".into() }, tx);
        for code in [KeyCode::Char('a'), KeyCode::Left, KeyCode::Right, KeyCode::Char('b')] {
            assert!(m.key(KeyEvent::new(code, KeyModifiers::NONE)).is_none());
        }
        assert_eq!(m.input.as_deref(), Some("ab"));
    }

    // ---------------------------------------------------------- speech input

    /// An idle chat with speech on: `spec` runs in a temp dir, and the
    /// runs' events come out of the returned receiver for `pump`.
    fn speech_chat(record: Option<Vec<String>>, transcribe: Vec<String>, output: crate::config::SpeechOutput) -> (App, Receiver<String>, Receiver<Msg>, tempfile::TempDir) {
        let (mut app, rx) = idle_chat();
        let (tx, events) = mpsc::channel();
        app.tx = tx;
        let dir = tempfile::tempdir().unwrap();
        app.speech_spec = Some(crate::speech::tests::spec(dir.path(), record, transcribe, output));
        (app, rx, events, dir)
    }

    use crate::speech::tests::sh;
    use crate::config::SpeechOutput;

    fn record_key(app: &mut App) {
        app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    }

    /// Feeds the runs' events to the app until `done` holds.
    fn pump_until(app: &mut App, events: &Receiver<Msg>, done: impl Fn(&App) -> bool) {
        while !done(app) {
            let m = events.recv_timeout(Duration::from_secs(10)).expect("a speech event");
            app.msg(m);
        }
    }

    fn pump(app: &mut App, events: &Receiver<Msg>) {
        pump_until(app, events, |a| a.speech.is_none());
    }

    fn last_note(app: &App) -> String {
        let e = app.chat.last().expect("a chat entry");
        assert_eq!((e.role.as_str(), e.who.as_str()), ("system", "scarn"));
        e.text.clone()
    }

    fn wav_count(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".wav")).count()
    }

    #[test]
    fn the_record_key_with_speech_off_only_says_how_to_turn_it_on() {
        let (mut app, rx) = idle_chat();
        type_in(&mut app, "half typed");
        key(&mut app, KeyCode::Left);
        record_key(&mut app);
        assert_eq!((app.input.as_str(), app.cursor), ("half typed", 9));
        assert!(app.speech.is_none());
        assert!(last_note(&app).starts_with("Speech input is off. Add a [speech] section with a transcribe command"), "{}", last_note(&app));
        assert!(rx.try_recv().is_err());
        let s = screen(&app, 120, 30);
        assert!(s.contains("Enter send · Shift-Enter new line · /help ") && !s.contains("speak"), "{s}");
    }

    #[test]
    fn a_batch_run_fills_the_box_and_sends_nothing() {
        let record = sh("printf RIFF > \"$1\"", &["{wav}"]);
        let transcribe = sh("test -s \"$1\" && echo ' Fix the parser.' && echo '[BLANK_AUDIO]' && echo ' and its tests'", &["{wav}"]);
        let (mut app, rx, events, dir) = speech_chat(Some(record), transcribe, SpeechOutput::Whole);
        let s = screen(&app, 120, 30);
        assert!(s.contains("Enter send · Shift-Enter new line · /help · Ctrl-R speak"), "idle hint\n{s}");
        record_key(&mut app);
        assert_eq!(app.speech.as_ref().map(|s| s.phase), Some(Phase::Recording));
        pump(&mut app, &events);
        let s = screen(&app, 120, 30);
        assert_eq!(message_box(&s), "Fix the parser. and its tests", "{s}");
        assert_eq!(app.cursor, app.input.chars().count(), "the cursor at the end");
        assert!(s.contains("╭ Message ─") && s.contains("Ctrl-R speak"), "back to idle\n{s}");
        assert!(rx.try_recv().is_err() && app.chat.is_empty(), "nothing sent");
        assert_eq!(wav_count(dir.path()), 0);
        // The next run gets the next number.
        record_key(&mut app);
        assert_eq!(app.speech.as_ref().map(|s| s.run), Some(2));
        pump(&mut app, &events);
    }

    #[test]
    fn stream_lines_replace_the_box_and_stop_keeps_the_last() {
        let t = sh("echo 'fix the'; sleep 0.1; echo ''; echo '[ Silence ]'; echo 'fix the parser'; sleep 30", &[]);
        let (mut app, rx, events, _dir) = speech_chat(None, t, SpeechOutput::Stream);
        record_key(&mut app);
        pump_until(&mut app, &events, |a| a.input == "fix the");
        let s = screen(&app, 120, 30);
        assert!(s.contains("╭ Message · ● recording ") && s.contains(" Ctrl-R stop · Esc cancel ╮"), "{s}");
        assert_eq!(message_box(&s), "fix the");
        pump_until(&mut app, &events, |a| a.input == "fix the parser");
        record_key(&mut app);
        pump(&mut app, &events);
        assert_eq!((app.input.as_str(), app.cursor), ("fix the parser", 14));
        assert!(app.chat.is_empty(), "a stop isn't a failure: {:?}", app.chat.last().map(|e| &e.text));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_box_is_read_only_while_speech_runs() {
        let t = sh("echo 'so far'; sleep 30", &[]);
        let (mut app, rx, events, _dir) = speech_chat(None, t, SpeechOutput::Stream);
        for i in 0..40 {
            app.msg(Msg::Chat { role: "assistant".into(), who: "claude".into(), text: format!("answer {i}") });
        }
        record_key(&mut app);
        pump_until(&mut app, &events, |a| a.input == "so far");
        type_in(&mut app, "typed");
        for k in [KeyCode::Enter, KeyCode::Backspace, KeyCode::Delete, KeyCode::Up, KeyCode::Down, KeyCode::Left] {
            key(&mut app, k);
        }
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.input(Event::Paste("pasted".into()));
        assert_eq!((app.input.as_str(), app.cursor), ("so far", 6), "unchanged");
        assert!(rx.try_recv().is_err(), "nothing sent");
        assert!(app.speech.is_some(), "still running");
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.chat_scroll, 15);
        key(&mut app, KeyCode::PageDown);
        key(&mut app, KeyCode::PageUp);
        key(&mut app, KeyCode::End);
        assert_eq!(app.chat_scroll, 0);
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(!app.session_pane, "Ctrl-S still hides the Session pane");
    }

    #[test]
    fn batch_transcription_shows_its_title_ignores_the_key_and_esc_cancels() {
        let record = sh("printf RIFF > \"$1\"", &["{wav}"]);
        let transcribe = sh("echo 'partial'; sleep 30", &["{wav}"]);
        let (mut app, _rx, events, dir) = speech_chat(Some(record), transcribe, SpeechOutput::Stream);
        record_key(&mut app);
        pump_until(&mut app, &events, |a| a.input == "partial");
        let s = screen(&app, 120, 30);
        assert!(s.contains("╭ Message · … transcribing ") && s.contains(" Esc cancel ╮") && !s.contains("Ctrl-R stop"), "{s}");
        record_key(&mut app);
        assert!(events.recv_timeout(Duration::from_millis(300)).is_err(), "the key did nothing");
        assert_eq!(app.speech.as_ref().map(|s| s.phase), Some(Phase::Transcribing));
        let run = app.speech.as_ref().unwrap().run;
        key(&mut app, KeyCode::Esc);
        assert!(app.speech.is_none());
        assert_eq!(app.input, "", "Esc leaves the box empty");
        assert_eq!(wav_count(dir.path()), 0, "and deletes the WAV");
        // A line or exit from the killed run that comes later changes nothing.
        app.msg(Msg::Speech { run, event: crate::speech::Event::Text("late".into()) });
        app.msg(Msg::Speech { run, event: crate::speech::Event::Done(Ok("late".into())) });
        assert_eq!(app.input, "");
        assert!(app.chat.is_empty());
    }

    #[test]
    fn esc_in_the_chat_pane_cancels_without_closing_it() {
        let (mut app, _rx, _events, _dir) = speech_chat(None, sh("sleep 30", &[]), SpeechOutput::Stream);
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.clone().unwrap())));
        key(&mut app, KeyCode::Char('c'));
        assert!(app.chat_open);
        record_key(&mut app);
        assert!(app.speech.is_some(), "the chat pane has speech input");
        let s = screen(&app, 120, 30);
        assert!(s.contains("Message · ● recording"), "{s}");
        key(&mut app, KeyCode::Esc);
        assert!(app.speech.is_none() && app.chat_open, "cancelled, pane still open");
        key(&mut app, KeyCode::Esc);
        assert!(!app.chat_open, "the next Esc closes it");
        // Ctrl-W still works while a run is active.
        key(&mut app, KeyCode::Char('c'));
        record_key(&mut app);
        app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(!app.chat_open && app.speech.is_some());
    }

    #[test]
    fn a_draft_goes_to_the_history_when_a_run_starts() {
        let (mut app, _rx, events, _dir) = speech_chat(None, sh("echo heard", &[]), SpeechOutput::Stream);
        send(&mut app, "first");
        type_in(&mut app, "half a thought");
        record_key(&mut app);
        assert_eq!(app.input, "", "the box is cleared");
        pump(&mut app, &events);
        assert_eq!(app.input, "heard");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "half a thought", "↑ brings the draft back");
        assert_eq!(app.sent, ["first", "half a thought"]);

        // During a walk the saved draft goes, not the recalled prompt; a
        // repeat of the last entry isn't added twice.
        app.set_input("", 0);
        app.recall = None;
        type_in(&mut app, "first");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "half a thought");
        record_key(&mut app);
        assert!(app.recall.is_none());
        assert_eq!(app.sent, ["first", "half a thought", "first"]);
        key(&mut app, KeyCode::Esc);
        record_key(&mut app);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.sent, ["first", "half a thought", "first"], "an empty box adds nothing");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "first", "after Esc ↑ brings it back");
    }

    #[test]
    fn a_draft_that_repeats_the_last_prompt_isnt_added_again() {
        let (mut app, _rx, events, _dir) = speech_chat(None, sh("echo heard", &[]), SpeechOutput::Stream);
        send(&mut app, "first");
        send(&mut app, "run the tests");
        // Typed again rather than recalled: no walk, the plain draft path.
        type_in(&mut app, "run the tests");
        record_key(&mut app);
        assert_eq!(app.input, "", "the box is cleared");
        pump(&mut app, &events);
        assert_eq!(app.sent, ["first", "run the tests"]);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "run the tests");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input, "first");
    }

    #[test]
    fn failures_and_silence_leave_the_box_empty_with_a_note() {
        let t = sh("echo 'half'; echo 'model not found' >&2; exit 2", &[]);
        let (mut app, _rx, events, _dir) = speech_chat(None, t, SpeechOutput::Whole);
        record_key(&mut app);
        pump(&mut app, &events);
        let note = last_note(&app);
        assert!(note.contains("`sh` failed") && note.contains("model not found"), "{note}");
        assert_eq!(app.input, "");

        app.speech_spec.as_mut().unwrap().transcribe = sh("echo '[BLANK_AUDIO]'", &[]);
        record_key(&mut app);
        pump(&mut app, &events);
        assert_eq!((last_note(&app).as_str(), app.input.as_str()), ("Nothing was heard.", ""));

        // A recorder that fails: its warning, and no transcriber.
        let spec = app.speech_spec.as_mut().unwrap();
        spec.record = Some(sh("echo 'no input device' >&2; exit 1", &["{wav}"]));
        spec.transcribe = sh("echo should-not-run", &["{wav}"]);
        record_key(&mut app);
        pump(&mut app, &events);
        assert!(last_note(&app).contains("no input device"));
        assert_eq!(app.input, "");
    }

    #[test]
    fn the_record_key_does_nothing_outside_the_chat_message_box() {
        let (mut app, _rx, _events, _dir) = speech_chat(None, sh("sleep 30", &[]), SpeechOutput::Stream);
        let chat_len = |a: &App| a.chat.len();
        // The workflow view, every focus.
        app.msg(Msg::Workflow(true));
        app.msg(Msg::State(Box::new(populated().st.clone().unwrap())));
        for focus in [Focus::Agent, Focus::Tabs, Focus::Pipeline, Focus::Thread] {
            app.focus = focus;
            record_key(&mut app);
            assert!(app.speech.is_none() && app.thread_draft.is_empty(), "{focus:?}");
        }
        // A dialog.
        key(&mut app, KeyCode::Char('c'));
        let (reply, _wait) = mpsc::channel();
        app.msg(Msg::Ask(Request::Input { prompt: "Name?".into() }, reply));
        if let Overlay::Modal(m) = &mut app.overlay {
            m.opened -= GRACE;
        }
        record_key(&mut app);
        assert!(app.speech.is_none());
        // The quit confirmation.
        app.overlay = Overlay::QuitConfirm;
        record_key(&mut app);
        assert!(app.speech.is_none());
        assert_eq!((app.speech_runs, chat_len(&app)), (0, 0), "no command started, nothing said");
    }
}
