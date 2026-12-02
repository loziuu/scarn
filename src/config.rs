//! Configuration: which agent runs which step, how each agent is invoked,
//! the knowledge base and the loop limits.
//!
//! Layers, later wins: built-in presets → `~/.config/scarn/config.toml` →
//! `<git root>/.scarn/config.toml`. Within a layer, an `[agents.<name>]`
//! table replaces that agent wholesale; `[steps]` entries are merged;
//! `[kb]` and `[limits]` replace the previous layer's table (unset fields
//! take their defaults).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Profile,
    Triage,
    Environment,
    Design,
    Diagnose,
    Implement,
    Test,
    Review,
    Firedrill,
    /// Not a workflow step: the agent you chat with.
    Chat,
}

impl StepKind {
    pub const ALL: [StepKind; 10] = [
        StepKind::Profile,
        StepKind::Triage,
        StepKind::Environment,
        StepKind::Design,
        StepKind::Diagnose,
        StepKind::Implement,
        StepKind::Test,
        StepKind::Review,
        StepKind::Firedrill,
        StepKind::Chat,
    ];

    pub fn name(self) -> &'static str {
        match self {
            StepKind::Profile => "profile",
            StepKind::Triage => "triage",
            StepKind::Environment => "environment",
            StepKind::Design => "design",
            StepKind::Diagnose => "diagnose",
            StepKind::Implement => "implement",
            StepKind::Test => "test",
            StepKind::Review => "review",
            StepKind::Firedrill => "firedrill",
            StepKind::Chat => "chat",
        }
    }
}

impl fmt::Display for StepKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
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
    pub fn has(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KbConfig {
    pub enabled: bool,
    /// raggamuffin's HTTP API (`raggamuffin serve`).
    pub url: String,
    /// Hits per query.
    pub top_k: usize,
    /// Most characters of retrieved text injected into one prompt.
    pub max_chars: usize,
    /// Exact-match filters passed to /search (`space`, `repo`, `source`, `language`).
    pub filters: BTreeMap<String, String>,
    /// Steps whose prompts get the retrieved text. Every step sees the
    /// source list in the state file.
    pub steps: Vec<StepKind>,
    /// Drop hits scoring below this.
    pub min_score: f32,
}

impl Default for KbConfig {
    fn default() -> Self {
        KbConfig {
            enabled: true,
            url: "http://127.0.0.1:8080".into(),
            top_k: 6,
            max_chars: 12_000,
            filters: BTreeMap::new(),
            steps: vec![StepKind::Triage, StepKind::Design, StepKind::Diagnose],
            min_score: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Build passes per round before scarn stops and asks.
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
    #[default]
    Log,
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
    /// Lavender by default. A terminal colour name (`magenta`, `lightblue`, …), an index (`208`)
    /// or `#rrggbb`.
    pub accent: String,
    pub show_cost: bool,
    pub tool_calls: ToolCalls,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        DashboardConfig {
            sidebar_width: 26,
            agent_pane: 58,
            default_tab: TabName::Log,
            accent: crate::ui::theme::DEFAULT_ACCENT.into(),
            show_cost: true,
            tool_calls: ToolCalls::All,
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
        if d.accent.parse::<ratatui::style::Color>().is_err() {
            bail!("ui.dashboard.accent: `{}` isn't a colour (use a name like `cyan`, an index like `208`, or `#rrggbb`)", d.accent);
        }
        if self.simple.tail_lines == 0 {
            bail!("ui.simple.tail_lines must be at least 1");
        }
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
    steps: BTreeMap<StepKind, String>,
    agents: BTreeMap<String, AgentConfig>,
    kb: Option<KbConfig>,
    limits: Option<Limits>,
    profile: Option<String>,
    /// Kept raw here: merged key by key across layers, then parsed.
    ui: Option<toml::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub default_agent: String,
    pub steps: BTreeMap<StepKind, String>,
    pub agents: BTreeMap<String, AgentConfig>,
    pub kb: KbConfig,
    pub limits: Limits,
    /// Project profile path, relative to the git root.
    pub profile: Option<String>,
    pub ui: UiConfig,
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
    // in your config if that's too broad.
    m.insert(
        "claude".into(),
        AgentConfig {
            command: "claude".into(),
            args: s(&[
                "-p", "--output-format", "stream-json", "--verbose",
                "--permission-mode", "acceptEdits", "--allowedTools", "Bash,Read,Edit,Write,Glob,Grep",
            ]),
            readonly_args: Some(s(&["-p", "--output-format", "stream-json", "--verbose", "--allowedTools", "Read,Glob,Grep,Bash(git:*)"])),
            prompt_via: PromptVia::Stdin,
            output: OutputFormat::ClaudeStreamJson,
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
            args: s(&["-p", "{prompt}", "--allow-all-tools"]),
            readonly_args: None,
            prompt_via: PromptVia::Arg,
            output: OutputFormat::Text,
            resume: None,
            chat_args: vec![],
            capabilities: vec![],
            env: BTreeMap::new(),
        },
    );
    m
}

pub fn config_dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(x).join("scarn");
    }
    home().join(".config/scarn")
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

impl Config {
    pub fn load(git_root: Option<&Path>) -> Result<Config> {
        let mut cfg = Config {
            default_agent: "claude".into(),
            steps: BTreeMap::new(),
            agents: presets(),
            kb: KbConfig::default(),
            limits: Limits::default(),
            profile: None,
            ui: UiConfig::default(),
            loaded_from: vec![],
        };
        let mut ui = toml::Value::Table(Default::default());
        let mut files = vec![config_dir().join("config.toml")];
        if let Some(root) = git_root {
            files.push(root.join(".scarn/config.toml"));
        }
        for f in files {
            if !f.exists() {
                continue;
            }
            let text = std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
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
            cfg.loaded_from.push(f);
        }
        cfg.ui = ui.try_into().context("parsing [ui]")?;
        cfg.ui.validate()?;
        Ok(cfg)
    }

    pub fn agent_for(&self, step: StepKind) -> Result<(&str, &AgentConfig)> {
        let name = self.steps.get(&step).unwrap_or(&self.default_agent);
        match self.agents.get(name) {
            Some(a) => Ok((name.as_str(), a)),
            None => bail!("step `{step}` uses agent `{name}`, which isn't configured"),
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
    fn ui_tables_merge_key_by_key() {
        let mut base: toml::Value = toml::from_str("mode = \"simple\"\n[dashboard]\naccent = \"cyan\"\nshow_cost = false").unwrap();
        let over: toml::Value = toml::from_str("[dashboard]\naccent = \"#ff8800\"").unwrap();
        deep_merge(&mut base, over);
        let ui: UiConfig = base.try_into().unwrap();
        assert_eq!(ui.mode, UiMode::Simple);
        assert_eq!(ui.dashboard.accent, "#ff8800");
        assert!(!ui.dashboard.show_cost);
        assert_eq!(ui.dashboard.agent_pane, 58);
        ui.validate().unwrap();
    }

    #[test]
    fn bad_ui_values_are_refused() {
        let mut ui = UiConfig::default();
        ui.dashboard.accent = "mauve-ish".into();
        assert!(ui.validate().unwrap_err().to_string().contains("accent"));
        let mut ui = UiConfig::default();
        ui.dashboard.agent_pane = 95;
        assert!(ui.validate().is_err());
        let typo: Result<UiConfig, _> = toml::from_str("[dashboard]\nacent = \"red\"");
        assert!(typo.is_err());
    }
}
