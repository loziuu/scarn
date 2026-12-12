//! Configuration: which agent runs which step, how each agent is invoked,
//! the knowledge base and the loop limits.
//!
//! Layers, later wins: built-in presets → `~/.config/scarn/config.toml` →
//! `<git root>/.scarn/config.toml`. Within a layer, an `[agents.<name>]`
//! table replaces that agent wholesale; `[steps]` entries are merged;
//! `[kb]` (with its `[kb.sources]`) and `[limits]` replace the previous
//! layer's table (unset fields take their defaults).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The steps the harness runs itself (not step files), plus the chat.
/// `[steps]` can set their agent like any other step's.
pub const BUILTIN_STEPS: [&str; 4] = ["profile", "triage", "environment", "chat"];

/// One `[steps]` value: an agent name (`review = "codex"`) or a table of
/// per-use options (`[steps.code_review]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StepSetting {
    Agent(String),
    Table(StepOptions),
}

/// Options a step can get from its frontmatter, `[steps]` or a workflow
/// entry. Unset means "the layer before decides".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StepOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readonly: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kb: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl StepSetting {
    pub fn options(&self) -> StepOptions {
        match self {
            StepSetting::Agent(a) => StepOptions { agent: Some(a.clone()), ..Default::default() },
            StepSetting::Table(t) => t.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PromptVia {
    /// The prompt is written to the agent's stdin.
    #[default]
    Stdin,
    /// `{prompt}` in the args is replaced by the prompt text.
    Arg,
    /// `{prompt_file}` in the args is replaced by the prompt file's path.
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Plain text: the output is the report.
    #[default]
    Text,
    /// Claude Code's `--output-format stream-json --verbose`: live tool
    /// calls in the UI, the final `result` event is the report.
    ClaudeStreamJson,
    /// pi's `--mode json`: live tool calls in the UI, the last assistant
    /// message is the report.
    PiJson,
}

/// Where an agent's usage comes from; the unit follows the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageSource {
    /// Reports no usage.
    None,
    /// The stream's `result` events: USD and tokens.
    ClaudeStream,
    /// The file Copilot writes for `--usage-output-file {usage_file}`:
    /// AI credits and tokens.
    CopilotFile,
    /// pi's `--mode json` stream, summed per message: USD (pi's own
    /// estimate from its price table) and tokens.
    PiStream,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Args for read-only steps (review). Falls back to `args`.
    #[serde(default)]
    pub readonly_args: Option<Vec<String>>,
    #[serde(default)]
    pub prompt_via: PromptVia,
    #[serde(default)]
    pub output: OutputFormat,
    /// How the agent reports usage. Unset: `claude-stream` for
    /// `output = "claude-stream-json"`, `pi-stream` for `output = "pi-json"`,
    /// else `none`.
    #[serde(default)]
    pub usage: Option<UsageSource>,
    /// Args put first to continue an earlier session, `{session_id}`
    /// replaced (Claude: `["--resume", "{session_id}"]`). Without it,
    /// chat replays the conversation to the agent every turn.
    #[serde(default)]
    pub resume: Option<Vec<String>>,
    /// Args added to every chat turn, `{chat_dir}` replaced by the
    /// conversation's directory (JSON-escaped). Claude's preset points its
    /// auto memory there, so each conversation remembers on its own and
    /// `/clear` starts with an empty memory.
    #[serde(default)]
    pub chat_args: Vec<String>,
    /// Free-form tags. Known: `browser` (can drive a UI and take
    /// screenshots, needed for firedrill), `kb-mcp` (has the raggamuffin
    /// MCP tools and may search further on its own).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Extra environment variables for the agent process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl AgentConfig {
    pub fn usage_source(&self) -> UsageSource {
        self.usage.unwrap_or(match self.output {
            OutputFormat::ClaudeStreamJson => UsageSource::ClaudeStream,
            OutputFormat::PiJson => UsageSource::PiStream,
            OutputFormat::Text => UsageSource::None,
        })
    }

    pub fn has(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

/// The shared knowledge-base settings, and the knowledge bases themselves
/// in `[kb.sources.<name>]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KbConfig {
    pub enabled: bool,
    /// Without `[kb.sources]`: the one raggamuffin's URL (`raggamuffin serve`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Without `[kb.sources]`: exact-match filters passed to its /search
    /// (`space`, `repo`, `source`, `language`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub filters: BTreeMap<String, String>,
    /// Hits per query, per source.
    pub top_k: usize,
    /// Most characters of retrieved text injected into one prompt.
    pub max_chars: usize,
    /// Steps whose prompts get the retrieved text. Unset: each step's
    /// frontmatter decides (triage is on). Every step sees the source list
    /// in the state file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<String>>,
    /// Drop hits scoring below this.
    pub min_score: f32,
    /// The knowledge bases, by name. Empty: one raggamuffin at `url`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, KbSource>,
}

pub const DEFAULT_KB_URL: &str = "http://127.0.0.1:8080";

impl Default for KbConfig {
    fn default() -> Self {
        KbConfig {
            enabled: true,
            url: None,
            filters: BTreeMap::new(),
            top_k: 6,
            max_chars: 12_000,
            steps: None,
            min_score: 0.0,
            sources: BTreeMap::new(),
        }
    }
}

impl KbConfig {
    /// The knowledge bases by name: `[kb.sources]`, else one raggamuffin
    /// called `default` from `url` and `filters`.
    pub fn sources(&self) -> Vec<(String, KbSource)> {
        if !self.sources.is_empty() {
            return self.sources.iter().map(|(n, s)| (n.clone(), s.clone())).collect();
        }
        let url = self.url.clone().unwrap_or_else(|| DEFAULT_KB_URL.into());
        vec![("default".into(), KbSource { url: Some(url), filters: self.filters.clone(), ..KbSource::default() })]
    }

    fn validate(&self) -> Result<()> {
        if !self.sources.is_empty() && (self.url.is_some() || !self.filters.is_empty()) {
            bail!("[kb] `url` and `filters` are for a single knowledge base; with [kb.sources.<name>] set them in each source");
        }
        for (name, s) in &self.sources {
            match s.kind {
                KbKind::Raggamuffin if s.url.as_deref().is_none_or(|u| u.trim().is_empty()) => {
                    bail!("[kb.sources.{name}]: a raggamuffin source needs a `url`")
                }
                KbKind::Raggamuffin => {}
            }
        }
        Ok(())
    }
}

/// The backend a knowledge base runs on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbKind {
    /// raggamuffin's HTTP API (`raggamuffin serve`): hybrid dense + BM25
    /// over Qdrant.
    #[default]
    Raggamuffin,
}

/// One `[kb.sources.<name>]`. Unset `top_k` and `min_score` come from `[kb]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KbSource {
    #[serde(rename = "type")]
    pub kind: KbKind,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Exact-match filters passed to /search (`space`, `repo`, `source`, `language`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub filters: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f32>,
}

impl Default for KbSource {
    fn default() -> Self {
        KbSource { kind: KbKind::Raggamuffin, enabled: true, url: None, filters: BTreeMap::new(), top_k: None, min_score: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Default `max` of an `on_fail` edge: times it is taken per round
    /// before `on_max` applies.
    pub passes: u32,
    /// Acceptance rounds before scarn suggests going back to the design.
    pub rounds: u32,
    /// Times a step may come back with questions before scarn moves on.
    pub ask_rounds: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { passes: 3, rounds: 3, ask_rounds: 4 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    /// Dashboard on a terminal, simple when stdin or stdout is piped.
    #[default]
    Auto,
    Dashboard,
    Simple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabName {
    /// `log` named the Log tab, the shipped default until the pipeline's
    /// step history replaced it; configs copied from the example still say it.
    #[default]
    #[serde(alias = "log")]
    Proof,
    Decisions,
    Knowledge,
    State,
}

impl TabName {
    pub fn index(self) -> usize {
        self as usize
    }
}

/// How much of an agent's activity the dashboard streams. Its own text is
/// always shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToolCalls {
    #[default]
    All,
    /// Only failed tool calls.
    Errors,
    None,
}

/// How much agent output the simple interface echoes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentOutput {
    /// Every line, as it comes.
    #[default]
    Full,
    /// The last lines, once the agent finishes.
    Tail,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DashboardConfig {
    /// Width of the pipeline column.
    pub sidebar_width: u16,
    /// % of the right side for agent output; the tabs get the rest.
    pub agent_pane: u16,
    pub default_tab: TabName,
    /// The colour scheme: `everforest` (the default) or `scarn` (warm).
    pub theme: crate::ui::theme::ThemeName,
    /// The theme's own accent when unset. A terminal colour name (`magenta`, `lightblue`, …),
    /// an index (`208`) or `#rrggbb`.
    pub accent: Option<String>,
    pub show_cost: bool,
    pub tool_calls: ToolCalls,
    /// Capture the mouse: drag selects inside one pane and copies through
    /// OSC 52, click focuses, the wheel scrolls. Off leaves the terminal's
    /// own selection and wheel, for terminals without OSC 52.
    pub mouse: bool,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        DashboardConfig {
            sidebar_width: 26,
            agent_pane: 58,
            default_tab: TabName::Proof,
            theme: Default::default(),
            accent: None,
            show_cost: true,
            tool_calls: ToolCalls::All,
            mouse: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SimpleConfig {
    pub agent_output: AgentOutput,
    /// Lines shown per agent with `agent_output = "tail"`.
    pub tail_lines: usize,
    /// ANSI colours. Also off when NO_COLOR is set.
    pub color: bool,
}

impl Default for SimpleConfig {
    fn default() -> Self {
        SimpleConfig { agent_output: AgentOutput::Full, tail_lines: 8, color: true }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub mode: UiMode,
    pub dashboard: DashboardConfig,
    pub simple: SimpleConfig,
}

impl UiConfig {
    fn validate(&self) -> Result<()> {
        let d = &self.dashboard;
        if !(16..=60).contains(&d.sidebar_width) {
            bail!("ui.dashboard.sidebar_width must be 16–60, not {}", d.sidebar_width);
        }
        if !(20..=80).contains(&d.agent_pane) {
            bail!("ui.dashboard.agent_pane must be 20–80 (%), not {}", d.agent_pane);
        }
        if let Some(accent) = &d.accent
            && accent.parse::<ratatui::style::Color>().is_err()
        {
            bail!("ui.dashboard.accent: `{accent}` isn't a colour (use a name like `cyan`, an index like `208`, or `#rrggbb`)");
        }
        if self.simple.tail_lines == 0 {
            bail!("ui.simple.tail_lines must be at least 1");
        }
        Ok(())
    }
}

/// How scarn reads the transcriber's stdout (docs/speech-input.md S10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpeechOutput {
    /// Each line is the whole transcript so far and replaces the box; the
    /// last line is the result.
    #[default]
    Stream,
    /// All of stdout, once the transcriber exits, joined into one line.
    Whole,
}

/// `[speech]`: the commands that record and transcribe for the dashboard's
/// record key (docs/speech-input.md). Without it, speech input is off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechConfig {
    #[serde(default = "default_speech_key")]
    pub key: String,
    #[serde(default)]
    pub output: SpeechOutput,
    /// Writes the microphone to `{wav}` and stops on its own. Unset: the
    /// transcriber records too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Vec<String>>,
    pub transcribe: Vec<String>,
}

fn default_speech_key() -> String {
    "ctrl-r".into()
}

/// The record key, parsed from `[speech] key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordKey {
    pub code: crossterm::event::KeyCode,
    pub mods: crossterm::event::KeyModifiers,
    /// For hints: `Ctrl-R`.
    pub label: String,
}

impl Default for RecordKey {
    fn default() -> Self {
        parse_key(&default_speech_key()).expect("the default key parses")
    }
}

impl RecordKey {
    /// Whether `k` is this key. Shift is ignored: some terminals add it to
    /// an Alt or Ctrl letter typed with Caps Lock on.
    pub fn matches(&self, k: &crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        let code = match k.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            c => c,
        };
        code == self.code && k.modifiers.difference(KeyModifiers::SHIFT) == self.mods
    }
}

/// `ctrl-<letter>`, `alt-<letter>`, `ctrl-alt-<letter>` or `f1`–`f12`,
/// any case (S20). Keys scarn already uses, and the Ctrl letters terminals
/// send as Backspace, Tab and Enter, are refused, as is a plain letter,
/// which would no longer type.
fn parse_key(key: &str) -> Result<RecordKey> {
    use crossterm::event::{KeyCode, KeyModifiers};
    const FORMS: &str = "use ctrl-<letter>, alt-<letter>, ctrl-alt-<letter> or f1–f12";
    let lower = key.trim().to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=12).contains(&n)
    {
        return Ok(RecordKey { code: KeyCode::F(n), mods: KeyModifiers::NONE, label: format!("F{n}") });
    }
    let letter = |s: &str| {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphabetic() => Some(c),
            _ => None,
        }
    };
    if letter(&lower).is_some() {
        bail!("[speech] key = \"{key}\": a plain letter would no longer type; {FORMS}");
    }
    let (mods, label, rest) = if let Some(l) = lower.strip_prefix("ctrl-alt-") {
        (KeyModifiers::CONTROL | KeyModifiers::ALT, "Ctrl-Alt-", l)
    } else if let Some(l) = lower.strip_prefix("ctrl-") {
        (KeyModifiers::CONTROL, "Ctrl-", l)
    } else if let Some(l) = lower.strip_prefix("alt-") {
        (KeyModifiers::ALT, "Alt-", l)
    } else {
        bail!("[speech] key = \"{key}\" isn't a key scarn knows; {FORMS}")
    };
    let Some(c) = letter(rest) else { bail!("[speech] key = \"{key}\" isn't a key scarn knows; {FORMS}") };
    if mods == KeyModifiers::CONTROL && "ctws".contains(c) {
        bail!("[speech] key = \"{key}\" is taken: scarn uses Ctrl-C, Ctrl-T, Ctrl-W and Ctrl-S");
    }
    if mods == KeyModifiers::CONTROL && "hijm".contains(c) {
        bail!("[speech] key = \"{key}\": many terminals send Ctrl-H, Ctrl-I, Ctrl-J and Ctrl-M as Backspace, Tab and Enter");
    }
    Ok(RecordKey { code: KeyCode::Char(c), mods, label: format!("{label}{}", c.to_ascii_uppercase()) })
}

impl SpeechConfig {
    pub fn record_key(&self) -> Result<RecordKey> {
        parse_key(&self.key)
    }

    fn validate(&self) -> Result<()> {
        let has_wav = |argv: &[String]| argv.iter().any(|a| a.contains("{wav}"));
        if self.transcribe.is_empty() {
            bail!("[speech] transcribe is empty: it needs a program to run");
        }
        match &self.record {
            Some(r) if r.is_empty() => bail!("[speech] record is empty: it needs a program to run (or leave record out)"),
            Some(r) if !has_wav(r) => bail!("[speech] record has no {{wav}}: it must write the recording there"),
            Some(_) if !has_wav(&self.transcribe) => bail!("[speech] transcribe has no {{wav}}: with record set, it must read the recording from there"),
            None if has_wav(&self.transcribe) => bail!("[speech] transcribe has {{wav}} but there is no record command to write it"),
            _ => {}
        }
        self.record_key()?;
        Ok(())
    }
}

/// Merges `over` into `base` key by key, tables recursively.
fn deep_merge(base: &mut toml::Value, over: toml::Value) {
    match (base, over) {
        (toml::Value::Table(b), toml::Value::Table(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) => deep_merge(existing, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    default_agent: Option<String>,
    steps: BTreeMap<String, StepSetting>,
    agents: BTreeMap<String, AgentConfig>,
    kb: Option<KbConfig>,
    limits: Option<Limits>,
    profile: Option<String>,
    /// Kept raw here: merged key by key across layers, then parsed.
    ui: Option<toml::Value>,
    speech: Option<SpeechConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub default_agent: String,
    pub steps: BTreeMap<String, StepSetting>,
    pub agents: BTreeMap<String, AgentConfig>,
    pub kb: KbConfig,
    pub limits: Limits,
    /// Project profile path, relative to the git root.
    pub profile: Option<String>,
    pub ui: UiConfig,
    /// None: speech input is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech: Option<SpeechConfig>,
    #[serde(skip)]
    pub loaded_from: Vec<PathBuf>,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn presets() -> BTreeMap<String, AgentConfig> {
    let mut m = BTreeMap::new();
    // Claude Code, headless. Edits are accepted and every tool listed is
    // allowed without a prompt: tests need Bash. Tighten `--allowedTools`
    // in your config if that's too broad. raggamuffin's MCP tools are
    // disallowed: scarn does the knowledge-base retrieval itself.
    m.insert(
        "claude".into(),
        AgentConfig {
            command: "claude".into(),
            args: s(&[
                "-p", "--output-format", "stream-json", "--verbose",
                "--permission-mode", "acceptEdits", "--allowedTools", "Bash,Read,Edit,Write,Glob,Grep",
                "--disallowedTools", "mcp__raggamuffin",
            ]),
            readonly_args: Some(s(&[
                "-p", "--output-format", "stream-json", "--verbose", "--allowedTools", "Read,Glob,Grep,Bash(git:*),Bash(scarn tools:*),Bash(scarn kb:*),Bash(scarn mem:*)",
                "--disallowedTools", "mcp__raggamuffin",
            ])),
            prompt_via: PromptVia::Stdin,
            output: OutputFormat::ClaudeStreamJson,
            usage: Some(UsageSource::ClaudeStream),
            resume: Some(s(&["--resume", "{session_id}"])),
            chat_args: s(&["--settings", r#"{"autoMemoryDirectory":"{chat_dir}/memory"}"#]),
            capabilities: vec![],
            env: BTreeMap::new(),
        },
    );
    // OpenAI Codex CLI, `codex exec` reads the prompt from stdin with `-`.
    m.insert(
        "codex".into(),
        AgentConfig {
            command: "codex".into(),
            args: s(&["exec", "--full-auto", "-"]),
            readonly_args: Some(s(&["exec", "--sandbox", "read-only", "-"])),
            prompt_via: PromptVia::Stdin,
            output: OutputFormat::Text,
            usage: Some(UsageSource::None),
            resume: None,
            chat_args: vec![],
            capabilities: vec![],
            env: BTreeMap::new(),
        },
    );
    // GitHub Copilot CLI, non-interactive with -p.
    m.insert(
        "copilot".into(),
        AgentConfig {
            command: "copilot".into(),
            args: s(&["-p", "{prompt}", "--allow-all-tools", "--add-dir", "{cwd}", "--add-dir", "{config_dir}", "--add-dir", "{scarn_dir}", "--usage-output-file", "{usage_file}"]),
            readonly_args: None,
            prompt_via: PromptVia::Arg,
            output: OutputFormat::Text,
            usage: Some(UsageSource::CopilotFile),
            resume: None,
            chat_args: vec![],
            capabilities: vec![],
            env: BTreeMap::new(),
        },
    );
    // pi (pi.dev), JSON mode, the prompt on stdin. Build steps keep pi's own
    // default tools. Read-only runs get an allowlist of tools and scarn's
    // bash gate (`{pi_readonly}`, see `agent::PI_READONLY`). raggamuffin's
    // MCP tools are excluded: scarn does the retrieval itself.
    m.insert(
        "pi".into(),
        AgentConfig {
            command: "pi".into(),
            args: s(&["--mode", "json", "--exclude-tools", "mcp__raggamuffin__*"]),
            readonly_args: Some(s(&["--mode", "json", "--tools", "read,grep,find,ls,bash", "--no-mcp", "-e", "{pi_readonly}"])),
            prompt_via: PromptVia::Stdin,
            output: OutputFormat::PiJson,
            usage: Some(UsageSource::PiStream),
            resume: Some(s(&["--session", "{session_id}"])),
            chat_args: vec![],
            capabilities: vec![],
            env: BTreeMap::new(),
        },
    );
    m
}

/// `$XDG_CONFIG_HOME/scarn`, else `~/.config/scarn`. Tests ignore
/// `$XDG_CONFIG_HOME`, so they never see the user's real config.
pub fn config_dir() -> PathBuf {
    #[cfg(not(test))]
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    #[cfg(test)]
    let xdg = None;
    config_dir_from(xdg, &home())
}

/// The rule behind `config_dir`, pure. A set but empty `XDG_CONFIG_HOME`
/// is used as is.
pub fn config_dir_from(xdg: Option<OsString>, home: &Path) -> PathBuf {
    match xdg {
        Some(x) => PathBuf::from(x).join("scarn"),
        None => home.join(".config/scarn"),
    }
}

/// The built-in defaults as `scarn config` prints them with no config
/// file: what `scarn init` writes. Generated from the structs, so it
/// can't drift from what scarn uses.
pub fn default_toml() -> Result<String> {
    Ok(toml::to_string_pretty(&Config::builtin())?)
}

/// `scarn init`: writes `default_toml()` to `dir/config.toml`, creating
/// `dir` and its parents. Never overwrites: the file is opened with
/// `create_new`, so the check and the write are one step. A write that
/// fails halfway removes the file, so a retry isn't refused.
pub fn init(dir: &Path) -> Result<PathBuf> {
    use std::io::Write;
    let text = default_toml()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("config.toml");
    let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} already exists; scarn init leaves it as it is. Edit it, or remove it and run scarn init again.", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    };
    if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&path);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(path)
}

/// The chat's `/kb on|off`: turns the knowledge base on or off for the
/// project at `root`, in `<root>/.scarn/config.toml`, keeping the rest of
/// the file as it is. Off writes `[kb] enabled = false`, which replaces the
/// global `[kb]` (see `KnowledgeBases::from_config`). On removes that key,
/// and the `[kb]` table too when nothing else is left in it, so a project
/// that only had it switched off goes back to the global `[kb]`. Returns
/// the file, or None when on had nothing to remove.
pub fn set_project_kb(root: &Path, on: bool) -> Result<Option<PathBuf>> {
    let path = root.join(".scarn/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", path.display()))?;
    if on {
        let Some(kb) = doc.get_mut("kb").and_then(|k| k.as_table_like_mut()) else { return Ok(None) };
        if kb.remove("enabled").is_none() {
            return Ok(None);
        }
        if kb.is_empty() {
            doc.remove("kb");
        } else if let Some(t) = doc["kb"].as_table_mut()
            && t.iter().all(|(_, v)| v.is_table())
        {
            // Only `[kb.sources.*]` left: no bare `[kb]` header.
            t.set_implicit(true);
        }
    } else {
        let kb = doc.entry("kb").or_insert(toml_edit::table());
        let Some(kb) = kb.as_table_like_mut() else { bail!("{}: `kb` isn't a table", path.display()) };
        kb.insert("enabled", toml_edit::value(false));
    }
    let new = doc.to_string();
    toml::from_str::<FileConfig>(&new).with_context(|| format!("{} would no longer parse", path.display()))?;
    std::fs::create_dir_all(root.join(".scarn")).with_context(|| format!("creating {}", root.join(".scarn").display()))?;
    std::fs::write(&path, new).with_context(|| format!("writing {}", path.display()))?;
    Ok(Some(path))
}

#[cfg(not(test))]
pub fn home() -> PathBuf {
    home_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

/// Windows usually has no HOME, only USERPROFILE; HOME still wins where
/// both are set (Git Bash, MSYS) so a Unix-style setup keeps its folder.
fn home_from(home: Option<std::ffi::OsString>, profile: Option<std::ffi::OsString>) -> PathBuf {
    home.or(profile).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Tests never read or write the user's real config and work: one empty
/// home for the whole test run (setting HOME would race between threads).
#[cfg(test)]
pub fn home() -> PathBuf {
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| tempfile::Builder::new().prefix("scarn-home-").tempdir().expect("temp home").keep()).clone()
}

/// The config of a chat session: read from the files once at startup, then
/// shared by the chat and the workflows it starts. Changes made in the chat
/// (`/agent`; `/kb on|off`, after writing the project file) are written here; the chat reads it for every
/// message and a workflow before every step, so both see the same settings.
#[derive(Clone)]
pub struct Live(Arc<RwLock<Config>>);

impl Live {
    pub fn new(cfg: Config) -> Live {
        Live(Arc::new(RwLock::new(cfg)))
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Config> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    /// A copy, for code that holds a config of its own.
    pub fn get(&self) -> Config {
        self.read().clone()
    }

    pub fn update<T>(&self, f: impl FnOnce(&mut Config) -> T) -> T {
        f(&mut self.0.write().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Config {
    /// Makes `name` the agent of the chat and of every step that doesn't
    /// pick one itself (`default_agent`). Steps given an agent in their
    /// frontmatter, `[steps]` or a workflow entry keep it.
    pub fn use_agent(&mut self, name: &str) {
        self.default_agent = name.to_string();
        match self.steps.get_mut("chat") {
            Some(StepSetting::Agent(a)) => *a = name.to_string(),
            Some(StepSetting::Table(t)) => t.agent = Some(name.to_string()),
            None => {}
        }
    }

    /// The built-in defaults, before any config file.
    pub fn builtin() -> Config {
        Config {
            default_agent: "claude".into(),
            steps: BTreeMap::new(),
            agents: presets(),
            kb: KbConfig::default(),
            limits: Limits::default(),
            profile: None,
            ui: UiConfig::default(),
            speech: None,
            loaded_from: vec![],
        }
    }

    /// `~/.config/scarn/config.toml`, then `<git root>/.scarn/config.toml`.
    pub fn load(git_root: Option<&Path>) -> Result<Config> {
        let mut files = vec![config_dir().join("config.toml")];
        if let Some(root) = git_root {
            files.push(root.join(".scarn/config.toml"));
        }
        Config::load_files(&files)
    }

    /// The built-in defaults with these files layered on, later wins.
    /// Missing files are skipped.
    pub fn load_files(files: &[PathBuf]) -> Result<Config> {
        let mut cfg = Config::builtin();
        let mut ui = toml::Value::Table(Default::default());
        for f in files {
            if !f.exists() {
                continue;
            }
            let text = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
            let fc: FileConfig = toml::from_str(&text).with_context(|| format!("parsing {}", f.display()))?;
            if let Some(a) = fc.default_agent {
                cfg.default_agent = a;
            }
            cfg.steps.extend(fc.steps);
            cfg.agents.extend(fc.agents);
            if let Some(kb) = fc.kb {
                cfg.kb = kb;
            }
            if let Some(l) = fc.limits {
                cfg.limits = l;
            }
            if fc.profile.is_some() {
                cfg.profile = fc.profile;
            }
            if let Some(u) = fc.ui {
                deep_merge(&mut ui, u);
            }
            // Wholesale: a recorder from one file and a transcriber from
            // another would be a setup nobody wrote (S18).
            if fc.speech.is_some() {
                cfg.speech = fc.speech;
            }
            cfg.loaded_from.push(f.clone());
        }
        cfg.ui = ui.try_into().context("parsing [ui]")?;
        cfg.ui.validate()?;
        cfg.kb.validate()?;
        if let Some(s) = &cfg.speech {
            s.validate()?;
        }
        Ok(cfg)
    }

    /// `[steps] <step>` for this step, empty if it isn't set.
    pub fn step_options(&self, step: &str) -> StepOptions {
        self.steps.get(step).map(StepSetting::options).unwrap_or_default()
    }

    /// The agent `[steps]` gives a step, else `default_agent`.
    pub fn agent_for(&self, step: &str) -> Result<(&str, &AgentConfig)> {
        let name = match self.steps.get(step) {
            Some(StepSetting::Agent(a)) => Some(a.as_str()),
            Some(StepSetting::Table(t)) => t.agent.as_deref(),
            None => None,
        };
        self.agent_named(name).with_context(|| format!("step `{step}`"))
    }

    /// An agent by name (`None`: `default_agent`).
    pub fn agent_named(&self, name: Option<&str>) -> Result<(&str, &AgentConfig)> {
        let name = name.unwrap_or(&self.default_agent);
        match self.agents.get_key_value(name) {
            Some((k, a)) => Ok((k.as_str(), a)),
            None => bail!("agent `{name}` isn't configured (have: {})", self.agents.keys().cloned().collect::<Vec<_>>().join(", ")),
        }
    }

    /// Whether a built-in step (profile, triage, environment) gets the
    /// retrieved text: `[steps]`, then `[kb] steps`, else only triage.
    pub fn builtin_kb(&self, step: &str) -> bool {
        if let Some(kb) = self.step_options(step).kb {
            return kb;
        }
        match &self.kb.steps {
            Some(list) => list.iter().any(|s| s == step),
            None => step == "triage",
        }
    }

    /// Where the project profile lives: the configured path, else
    /// `.scarn/profile.md`, else an existing gangbang profile.
    pub fn profile_path(&self, root: &Path) -> PathBuf {
        if let Some(p) = &self.profile {
            return root.join(p);
        }
        let own = root.join(".scarn/profile.md");
        let gangbang = root.join(".claude/gangbang.md");
        if !own.exists() && gangbang.exists() { gangbang } else { own }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_falls_back_to_userprofile() {
        let some = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(home_from(some("/home/me"), some("C:\\Users\\me")), PathBuf::from("/home/me"));
        assert_eq!(home_from(None, some("C:\\Users\\me")), PathBuf::from("C:\\Users\\me"));
        assert_eq!(home_from(None, None), PathBuf::from("/"));
    }

    #[test]
    fn ui_tables_merge_key_by_key() {
        let mut base: toml::Value = toml::from_str("mode = \"simple\"\n[dashboard]\naccent = \"cyan\"\nshow_cost = false").unwrap();
        let over: toml::Value = toml::from_str("[dashboard]\naccent = \"#ff8800\"").unwrap();
        deep_merge(&mut base, over);
        let ui: UiConfig = base.try_into().unwrap();
        assert_eq!(ui.mode, UiMode::Simple);
        assert_eq!(ui.dashboard.accent.as_deref(), Some("#ff8800"));
        assert!(!ui.dashboard.show_cost);
        assert_eq!(ui.dashboard.agent_pane, 58);
        ui.validate().unwrap();
    }

    #[test]
    fn bad_ui_values_are_refused() {
        let mut ui = UiConfig::default();
        ui.dashboard.accent = Some("mauve-ish".into());
        assert!(ui.validate().unwrap_err().to_string().contains("accent"));
        let mut ui = UiConfig::default();
        ui.dashboard.agent_pane = 95;
        assert!(ui.validate().is_err());
        assert!(toml::from_str::<UiConfig>("[dashboard]\ntheme = \"gruvbox\"").is_err());
        let ui: UiConfig = toml::from_str("[dashboard]\ntheme = \"everforest\"").unwrap();
        assert_eq!(ui.dashboard.theme, crate::ui::theme::ThemeName::Everforest);
        let typo: Result<UiConfig, _> = toml::from_str("[dashboard]\nacent = \"red\"");
        assert!(typo.is_err());
    }

    #[test]
    fn usage_defaults_to_the_output_format_and_refuses_typos() {
        let cfg = |s: &str| toml::from_str::<AgentConfig>(s);
        assert_eq!(cfg("command = \"c\"\noutput = \"claude-stream-json\"").unwrap().usage_source(), UsageSource::ClaudeStream);
        assert_eq!(cfg("command = \"c\"").unwrap().usage_source(), UsageSource::None);
        assert!(cfg("command = \"c\"\nusage = \"gold\"").is_err());
        let p = presets();
        assert_eq!(p["claude"].usage_source(), UsageSource::ClaudeStream);
        assert_eq!(p["codex"].usage_source(), UsageSource::None);
        assert_eq!(p["copilot"].usage_source(), UsageSource::CopilotFile);
        assert!(p["copilot"].args.iter().any(|a| a == "{usage_file}"));
    }

    #[test]
    fn the_pi_preset_streams_json_and_resumes_by_session() {
        let pi = &presets()["pi"];
        assert_eq!(pi.command, "pi");
        assert_eq!(pi.args, s(&["--mode", "json", "--exclude-tools", "mcp__raggamuffin__*"]));
        assert_eq!(pi.readonly_args, Some(s(&["--mode", "json", "--tools", "read,grep,find,ls,bash", "--no-mcp", "-e", "{pi_readonly}"])));
        assert_eq!((pi.prompt_via, pi.output, pi.usage_source()), (PromptVia::Stdin, OutputFormat::PiJson, UsageSource::PiStream));
        assert_eq!(pi.resume, Some(s(&["--session", "{session_id}"])));
        assert!(pi.chat_args.is_empty() && pi.capabilities.is_empty() && pi.env.is_empty());
        let cfg = |s: &str| toml::from_str::<AgentConfig>(s);
        assert_eq!(cfg("command = \"c\"\noutput = \"pi-json\"").unwrap().usage_source(), UsageSource::PiStream);
        assert!(cfg("command = \"c\"\noutput = \"pi-jsonl\"").is_err());
        assert!(cfg("command = \"c\"\nusage = \"pi\"").is_err());
    }

    #[test]
    fn mouse_is_on_unless_turned_off() {
        assert!(UiConfig::default().dashboard.mouse);
        let ui: UiConfig = toml::from_str("[dashboard]\naccent = \"cyan\"").unwrap();
        assert!(ui.dashboard.mouse);
        let ui: UiConfig = toml::from_str("[dashboard]\nmouse = false").unwrap();
        assert!(!ui.dashboard.mouse);
        assert!(toml::from_str::<UiConfig>("[dashboard]\nmouse = \"yes\"").is_err());
    }

    #[test]
    fn the_old_log_tab_opens_criteria_and_proof() {
        assert_eq!(UiConfig::default().dashboard.default_tab, TabName::Proof);
        let ui: UiConfig = toml::from_str("[dashboard]\ndefault_tab = \"log\"").unwrap();
        assert_eq!(ui.dashboard.default_tab, TabName::Proof);
        let ui: UiConfig = toml::from_str("[dashboard]\ndefault_tab = \"state\"").unwrap();
        assert_eq!(ui.dashboard.default_tab.index(), 3);
        assert!(toml::from_str::<UiConfig>("[dashboard]\ndefault_tab = \"logs\"").is_err());
    }

    #[test]
    fn steps_take_an_agent_name_or_a_table() {
        let fc: FileConfig = toml::from_str(
            "[steps]\nreview = \"codex\"\n[steps.code_review]\nagent = \"claude\"\nreadonly = true\nkb = true\n[kb]\nsteps = [\"design\"]",
        )
        .unwrap();
        assert_eq!(fc.steps["review"], StepSetting::Agent("codex".into()));
        assert_eq!(
            fc.steps["code_review"],
            StepSetting::Table(StepOptions { agent: Some("claude".into()), readonly: Some(true), kb: Some(true), mode: None })
        );
        assert_eq!(fc.kb.unwrap().steps, Some(vec!["design".to_string()]));
        assert!(toml::from_str::<FileConfig>("[steps.x]\nagnet = \"claude\"").is_err(), "a mistyped key is refused");

        let mut cfg = Config::load(None).unwrap();
        assert_eq!(cfg.kb.steps, None);
        assert!(cfg.builtin_kb("triage") && !cfg.builtin_kb("environment"));
        cfg.steps = fc.steps;
        assert_eq!(cfg.agent_for("review").unwrap().0, "codex");
        assert_eq!(cfg.agent_for("code_review").unwrap().0, "claude");
        assert_eq!(cfg.agent_for("profile").unwrap().0, "claude");
        cfg.steps.insert("chat".into(), StepSetting::Agent("ghost".into()));
        assert!(format!("{:#}", cfg.agent_for("chat").unwrap_err()).contains("agent `ghost` isn't configured"));
        cfg.kb.steps = Some(vec![]);
        assert!(!cfg.builtin_kb("triage"));
        // `scarn config` prints both forms.
        let printed = toml::to_string_pretty(&cfg).unwrap();
        assert!(printed.contains("review = \"codex\"") && printed.contains("[steps.code_review]"), "{printed}");
    }

    #[test]
    fn kb_sources_are_named_tables() {
        let fc: FileConfig = toml::from_str(
            "[kb]\ntop_k = 4\n[kb.sources.team]\ntype = \"raggamuffin\"\nurl = \"http://a:8080\"\nfilters = { space = \"TEAM\" }\n\
             [kb.sources.payments]\nurl = \"http://b:8080\"\ntop_k = 2\nmin_score = 0.3\nenabled = false",
        )
        .unwrap();
        let kb = fc.kb.unwrap();
        kb.validate().unwrap();
        let sources = kb.sources();
        assert_eq!(sources.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["payments", "team"]);
        assert_eq!((sources[0].1.top_k, sources[0].1.min_score, sources[0].1.enabled), (Some(2), Some(0.3), false));
        assert_eq!((sources[1].1.kind, sources[1].1.filters["space"].as_str()), (KbKind::Raggamuffin, "TEAM"));

        // The old single-table form is one source called `default`.
        let old: KbConfig = toml::from_str("url = \"http://c:8080\"\nfilters = { repo = \"x\" }").unwrap();
        let s = old.sources();
        assert_eq!((s[0].0.as_str(), s[0].1.url.as_deref(), s[0].1.filters["repo"].as_str()), ("default", Some("http://c:8080"), "x"));
        assert_eq!(KbConfig::default().sources()[0].1.url.as_deref(), Some(DEFAULT_KB_URL));

        let bad = |t: &str| toml::from_str::<KbConfig>(t).map_err(|e| e.to_string()).and_then(|k| k.validate().map_err(|e| e.to_string()));
        assert!(bad("[sources.x]\nfilters = { a = \"b\" }").unwrap_err().contains("needs a `url`"));
        assert!(bad("url = \"http://c\"\n[sources.x]\nurl = \"http://d\"").unwrap_err().contains("each source"));
        assert!(bad("[sources.x]\nurl = \"http://d\"\nurll = 1").is_err(), "a mistyped key is refused");
        assert!(bad("[sources.x]\ntype = \"pinecone\"\nurl = \"http://d\"").is_err(), "an unknown type is refused");
    }

    #[test]
    fn init_creates_missing_parents_and_writes_the_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("xdg/nested/scarn");
        assert!(!tmp.path().join("xdg").exists());
        let path = init(&dir).unwrap();
        assert_eq!(path, dir.join("config.toml"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, default_toml().unwrap());
        // What `scarn config` prints with no config file.
        assert_eq!(default_toml().unwrap(), toml::to_string_pretty(&Config::load_files(&[]).unwrap()).unwrap());
        assert!(written.contains("default_agent = \"claude\"") && written.contains("[agents.claude]"), "{written}");
    }

    #[test]
    fn the_written_file_loads_and_renders_back_the_same() {
        let tmp = tempfile::tempdir().unwrap();
        let path = init(tmp.path()).unwrap();
        let cfg = Config::load_files(std::slice::from_ref(&path)).unwrap();
        assert_eq!(cfg.loaded_from, vec![path.clone()]);
        assert_eq!(toml::to_string_pretty(&cfg).unwrap(), std::fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn config_dir_follows_xdg_else_home() {
        let home = Path::new("/home/someone");
        assert_eq!(config_dir_from(Some("/x/cfg".into()), home), PathBuf::from("/x/cfg/scarn"));
        assert_eq!(config_dir_from(None, home), PathBuf::from("/home/someone/.config/scarn"));
        // Under test `config_dir()` ignores `$XDG_CONFIG_HOME`.
        assert_eq!(config_dir(), config_dir_from(None, &super::home()));
    }

    #[test]
    fn init_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for existing in ["default_agent = \"codex\"\n", "this is [not toml\n", ""] {
            std::fs::write(&path, existing).unwrap();
            let err = format!("{:#}", init(tmp.path()).unwrap_err());
            assert!(err.contains(&path.display().to_string()) && err.contains("already exists"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        }
    }

    #[test]
    fn init_fails_when_the_dir_is_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("scarn");
        std::fs::write(&dir, "a file, not a directory").unwrap();
        let err = format!("{:#}", init(&dir).unwrap_err());
        assert!(err.contains(&dir.display().to_string()), "{err}");
        assert!(!dir.join("config.toml").exists());
        assert_eq!(std::fs::read_to_string(&dir).unwrap(), "a file, not a directory");
    }

    #[test]
    fn load_files_layers_later_wins_and_skips_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user.toml");
        let repo = tmp.path().join("repo.toml");
        std::fs::write(&user, "default_agent = \"codex\"\n[ui.dashboard]\naccent = \"red\"\nshow_cost = false\n").unwrap();
        std::fs::write(&repo, "[ui.dashboard]\naccent = \"#ff8800\"\n").unwrap();
        let cfg = Config::load_files(&[user.clone(), tmp.path().join("missing.toml"), repo.clone()]).unwrap();
        assert_eq!(cfg.loaded_from, vec![user, repo.clone()]);
        assert_eq!(cfg.default_agent, "codex");
        assert_eq!(cfg.ui.dashboard.accent.as_deref(), Some("#ff8800"));
        assert!(!cfg.ui.dashboard.show_cost);
        std::fs::write(&repo, "nope = 1\n").unwrap();
        assert!(format!("{:#}", Config::load_files(std::slice::from_ref(&repo)).unwrap_err()).contains(&repo.display().to_string()));
    }

    #[test]
    fn a_project_kb_replaces_the_global_one_and_can_turn_it_off() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user.toml");
        let repo = tmp.path().join("repo.toml");
        std::fs::write(&user, "[kb]\ntop_k = 2\n[kb.sources.team]\nurl = \"http://team:8080\"\n").unwrap();
        // No project [kb]: the global one applies.
        let cfg = Config::load_files(&[user.clone(), repo.clone()]).unwrap();
        assert!(crate::kb::KnowledgeBases::from_config(&cfg.kb).is_some());
        // Project turns it off: the global sources aren't used at all.
        std::fs::write(&repo, "[kb]\nenabled = false\n").unwrap();
        let cfg = Config::load_files(&[user.clone(), repo.clone()]).unwrap();
        assert!(crate::kb::KnowledgeBases::from_config(&cfg.kb).is_none());
        assert!(!cfg.kb.sources.contains_key("team"));
        // Project has its own sources: only those, none of the global ones.
        std::fs::write(&repo, "[kb.sources.mine]\nurl = \"http://mine:8080\"\n").unwrap();
        let cfg = Config::load_files(&[user, repo]).unwrap();
        assert_eq!(cfg.kb.sources().into_iter().map(|(n, _)| n).collect::<Vec<_>>(), ["mine"]);
        assert_eq!(cfg.kb.top_k, 6);
    }

    #[test]
    fn kb_off_and_on_edit_the_project_file_and_keep_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = root.join(".scarn/config.toml");
        let user = root.join("user.toml");
        std::fs::write(&user, "[kb.sources.team]\nurl = \"http://team:8080\"\n").unwrap();
        let kb_on = || crate::kb::KnowledgeBases::from_config(&Config::load_files(&[user.clone(), file.clone()]).unwrap().kb).is_some();
        // No project file: on has nothing to do, off creates it.
        assert_eq!(set_project_kb(root, true).unwrap(), None);
        assert!(!file.exists() && kb_on());
        assert_eq!(set_project_kb(root, false).unwrap(), Some(file.clone()));
        assert!(!kb_on());
        // On again: the table it made goes, so the global [kb] applies.
        set_project_kb(root, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "");
        assert!(kb_on());
        // An existing file keeps its comments and other keys.
        std::fs::write(&file, "# mine\ndefault_agent = \"codex\"\n\n[kb]\ntop_k = 3 # few\n").unwrap();
        set_project_kb(root, false).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("# mine") && text.contains("top_k = 3 # few") && text.contains("enabled = false"), "{text}");
        set_project_kb(root, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\ndefault_agent = \"codex\"\n\n[kb]\ntop_k = 3 # few\n");
    }

    /// `Config::load_files` on one file holding `text`: the config, or the
    /// whole error chain.
    fn load_one(text: &str) -> Result<Config, String> {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("config.toml");
        std::fs::write(&f, text).unwrap();
        Config::load_files(&[f]).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn speech_loads_and_is_off_without_it() {
        assert!(load_one("").unwrap().speech.is_none());
        assert!(!default_toml().unwrap().contains("speech"), "scarn init writes no [speech]");
        let cfg = load_one("[speech]\ntranscribe = [\"whisper-stream\"]\n").unwrap();
        let sp = cfg.speech.unwrap();
        assert_eq!((sp.key.as_str(), sp.output, sp.record, sp.transcribe), ("ctrl-r", SpeechOutput::Stream, None, vec!["whisper-stream".to_string()]));
        let cfg = load_one("[speech]\nkey = \"F5\"\noutput = \"whole\"\nrecord = [\"sox\", \"-d\", \"{wav}\"]\ntranscribe = [\"whisper-cli\", \"-f\", \"{wav}\"]\n").unwrap();
        let sp = cfg.speech.unwrap();
        assert_eq!(sp.record_key().unwrap().label, "F5");
        assert_eq!((sp.output, sp.record.unwrap()), (SpeechOutput::Whole, s(&["sox", "-d", "{wav}"])));
    }

    #[test]
    fn bad_speech_settings_are_refused_naming_the_key() {
        let batch = "record = [\"sox\", \"{wav}\"]\ntranscribe = [\"w\", \"{wav}\"]";
        let cases = [
            ("record = [\"sox\", \"{wav}\"]", "transcribe"),
            ("transcribe = []", "transcribe"),
            ("record = []\ntranscribe = [\"w\", \"{wav}\"]", "record"),
            ("output = \"lines\"\ntranscribe = [\"w\"]", "output"),
            ("transcribe = [\"w\"]\nlanguage = \"en\"", "language"),
            ("record = [\"sox\", \"out.wav\"]\ntranscribe = [\"w\", \"{wav}\"]", "record"),
            ("record = [\"sox\", \"{wav}\"]\ntranscribe = [\"w\", \"out.wav\"]", "transcribe"),
            ("transcribe = [\"w\", \"-f\", \"{wav}\"]", "transcribe"),
            ("key = \"hyper-r\"\ntranscribe = [\"w\"]", "key"),
            ("key = \"f13\"\ntranscribe = [\"w\"]", "key"),
            ("key = \"ctrl-rr\"\ntranscribe = [\"w\"]", "key"),
        ];
        // serde's own errors name the key through TOML's snippet of the line.
        for (body, key) in cases {
            let err = load_one(&format!("[speech]\n{body}\n")).unwrap_err();
            assert!(err.contains(key), "{body:?}: {err}");
        }
        for taken in ["ctrl-c", "ctrl-t", "ctrl-w", "ctrl-s", "ctrl-h", "ctrl-i", "ctrl-j", "ctrl-m", "CTRL-C", "r", "R"] {
            let err = load_one(&format!("[speech]\nkey = \"{taken}\"\n{batch}\n")).unwrap_err();
            assert!(err.contains("[speech] key") && err.contains(taken), "{taken}: {err}");
        }
    }

    #[test]
    fn record_keys_parse_in_any_case() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |k: &str| parse_key(k).unwrap();
        let (ctrl, alt) = (KeyModifiers::CONTROL, KeyModifiers::ALT);
        assert_eq!(key("ctrl-r"), RecordKey { code: KeyCode::Char('r'), mods: ctrl, label: "Ctrl-R".into() });
        assert_eq!(key("Ctrl-R"), key("ctrl-r"));
        assert_eq!(key("alt-v"), RecordKey { code: KeyCode::Char('v'), mods: alt, label: "Alt-V".into() });
        assert_eq!(key("CTRL-ALT-V"), RecordKey { code: KeyCode::Char('v'), mods: ctrl | alt, label: "Ctrl-Alt-V".into() });
        assert_eq!(key("f5"), RecordKey { code: KeyCode::F(5), mods: KeyModifiers::NONE, label: "F5".into() });
        assert_eq!(RecordKey::default(), key("ctrl-r"));
        let r = key("ctrl-r");
        assert!(r.matches(&KeyEvent::new(KeyCode::Char('r'), ctrl)));
        assert!(r.matches(&KeyEvent::new(KeyCode::Char('R'), ctrl | KeyModifiers::SHIFT)));
        assert!(!r.matches(&KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)), "a plain r still types");
        assert!(!r.matches(&KeyEvent::new(KeyCode::Char('r'), ctrl | alt)));
        assert!(key("f5").matches(&KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE)));
    }

    #[test]
    fn a_later_speech_replaces_the_earlier_one_wholesale() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user.toml");
        let repo = tmp.path().join("repo.toml");
        std::fs::write(&user, "[speech]\nkey = \"alt-v\"\noutput = \"whole\"\nrecord = [\"sox\", \"{wav}\"]\ntranscribe = [\"w\", \"{wav}\"]\n").unwrap();
        std::fs::write(&repo, "[speech]\ntranscribe = [\"whisper-stream\"]\n").unwrap();
        let s = Config::load_files(&[user.clone(), repo.clone()]).unwrap().speech.unwrap();
        assert_eq!((s.key.as_str(), s.output, s.record, s.transcribe), ("ctrl-r", SpeechOutput::Stream, None, vec!["whisper-stream".to_string()]));
        // A layer without [speech] leaves the earlier one.
        std::fs::write(&repo, "default_agent = \"codex\"\n").unwrap();
        assert_eq!(Config::load_files(&[user, repo]).unwrap().speech.unwrap().key, "alt-v");
    }

    #[test]
    fn use_agent_sets_the_default_and_the_chats_agent_but_not_pinned_steps() {
        let mut cfg = Config::load(None).unwrap();
        cfg.steps.insert("chat".into(), StepSetting::Agent("claude".into()));
        cfg.steps.insert("review".into(), StepSetting::Agent("claude".into()));
        cfg.use_agent("codex");
        assert_eq!(cfg.default_agent, "codex");
        assert_eq!(cfg.agent_for("chat").unwrap().0, "codex");
        assert_eq!(cfg.agent_for("design").unwrap().0, "codex");
        assert_eq!(cfg.agent_for("review").unwrap().0, "claude");
    }
}
