//! The two layers users can extend: step files (`steps/<name>.md`, what to
//! do) and workflow files (`workflows/<name>.yaml`, in what order). Both
//! are looked up in `<repo>/.scarn/`, then `~/.config/scarn/`, then the
//! files shipped in the binary; the first location that has the file wins
//! for the whole file. See `docs/workflows.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Config, StepOptions, config_dir};
use crate::state::{Pos, State};

const SHIPPED_STEPS: &[(&str, &str)] = &[
    ("design", include_str!("../../steps/design.md")),
    ("diagnose", include_str!("../../steps/diagnose.md")),
    ("implement", include_str!("../../steps/implement.md")),
    ("test", include_str!("../../steps/test.md")),
    ("review", include_str!("../../steps/review.md")),
    ("firedrill", include_str!("../../steps/firedrill.md")),
];

const SHIPPED_WORKFLOWS: &[(&str, &str)] = &[
    ("feature", include_str!("../../workflows/feature.yaml")),
    ("bug", include_str!("../../workflows/bug.yaml")),
    ("refactor", include_str!("../../workflows/refactor.yaml")),
    ("small", include_str!("../../workflows/small.yaml")),
];

/// Harness steps: a workflow entry can't use these names (`acceptance`
/// may be written last, for readability).
pub const RESERVED: [&str; 5] = ["profile", "triage", "environment", "final", "acceptance"];

/// The prompts that became step files: overrides of them in
/// `~/.config/scarn/prompts/` are no longer read.
pub const LEGACY_PROMPTS: [&str; 6] = ["design", "diagnose", "implement", "test", "review", "firedrill"];

/// How the harness reads a step's result and updates the state with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Contract {
    Design,
    Diagnose,
    Implement,
    Test,
    Review,
    Firedrill,
    Generic,
}

impl Contract {
    pub const ALL: [Contract; 7] =
        [Contract::Design, Contract::Diagnose, Contract::Implement, Contract::Test, Contract::Review, Contract::Firedrill, Contract::Generic];

    pub fn name(self) -> &'static str {
        match self {
            Contract::Design => "design",
            Contract::Diagnose => "diagnose",
            Contract::Implement => "implement",
            Contract::Test => "test",
            Contract::Review => "review",
            Contract::Firedrill => "firedrill",
            Contract::Generic => "generic",
        }
    }

    pub fn parse(s: &str) -> Option<Contract> {
        Contract::ALL.into_iter().find(|c| c.name() == s)
    }

    /// The modes a workflow may pick, the default first. `final` is the
    /// final check's own.
    pub fn modes(self) -> &'static [&'static str] {
        match self {
            Contract::Test => &["area", "pin"],
            Contract::Review => &["pass"],
            _ => &[],
        }
    }

    fn check_mode(self, mode: &str) -> Result<()> {
        if mode == "final" {
            bail!("mode `final` is reserved for the final check");
        }
        if !self.modes().contains(&mode) {
            match self.modes() {
                [] => bail!("the `{}` contract takes no mode (got `{mode}`)", self.name()),
                m => bail!("the `{}` contract's modes are {} (got `{mode}`)", self.name(), m.join(", ")),
            }
        }
        Ok(())
    }
}

impl fmt::Display for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What happens when an `on_fail` edge has been taken `max` times this round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnMax {
    #[default]
    Ask,
    Stop,
    Continue,
}

/// Where a step or workflow file came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    /// Shipped in the binary: `steps/x.md` or `workflows/x.yaml`.
    Shipped(String),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::File(p) => write!(f, "{}", p.display()),
            Source::Shipped(p) => write!(f, "shipped with scarn ({p})"),
        }
    }
}

/// The directories looked in before the shipped files, first wins.
#[derive(Debug, Clone, Default)]
pub struct Layers {
    /// `<repo>/.scarn`
    pub repo: Option<PathBuf>,
    /// `~/.config/scarn` (`$XDG_CONFIG_HOME/scarn`)
    pub global: Option<PathBuf>,
}

impl Layers {
    pub fn new(root: Option<&Path>) -> Layers {
        Layers { repo: root.map(|r| r.join(".scarn")), global: Some(config_dir()) }
    }

    fn dirs(&self, sub: &str) -> Vec<PathBuf> {
        [&self.repo, &self.global].into_iter().flatten().map(|d| d.join(sub)).collect()
    }

    fn find(&self, sub: &str, file: &str, shipped: &[(&str, &str)], stem: &str) -> Result<Option<(String, Source)>> {
        for d in self.dirs(sub) {
            let p = d.join(file);
            if p.is_file() {
                let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
                return Ok(Some((text, Source::File(p))));
            }
        }
        Ok(shipped.iter().find(|(n, _)| *n == stem).map(|(_, t)| (t.to_string(), Source::Shipped(format!("{sub}/{file}")))))
    }

    /// Where a step or workflow was looked for, for error messages.
    fn looked(&self, sub: &str) -> String {
        let mut v: Vec<String> = self.dirs(sub).iter().map(|d| d.display().to_string()).collect();
        v.push(format!("the shipped {sub}"));
        v.join(", ")
    }

    /// A step file's text and where it came from.
    pub fn find_step(&self, name: &str) -> Result<Option<(String, Source)>> {
        self.find("steps", &format!("{name}.md"), SHIPPED_STEPS, name)
    }

    /// A workflow file's text and where it came from.
    pub fn find_workflow(&self, name: &str) -> Result<Option<(String, Source)>> {
        self.find("workflows", &format!("{name}.yaml"), SHIPPED_WORKFLOWS, name)
    }

    fn names(&self, sub: &str, ext: &str, shipped: &[(&str, &str)]) -> Vec<(String, Source)> {
        let mut seen = BTreeSet::new();
        let mut out = vec![];
        for d in self.dirs(sub) {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()).collect();
            files.sort();
            for p in files {
                if p.extension().and_then(|e| e.to_str()) != Some(ext) || !p.is_file() {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
                if seen.insert(stem.to_string()) {
                    out.push((stem.to_string(), Source::File(p.clone())));
                }
            }
        }
        for (n, _) in shipped {
            if seen.insert(n.to_string()) {
                out.push((n.to_string(), Source::Shipped(format!("{sub}/{n}.{ext}"))));
            }
        }
        // The shipped workflows first, in their order, then the rest by name.
        let rank = |n: &str| shipped.iter().position(|(s, _)| *s == n).unwrap_or(usize::MAX);
        out.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Every workflow name in any location, once, with the file that wins.
    pub fn workflows(&self) -> Vec<(String, Source)> {
        self.names("workflows", "yaml", SHIPPED_WORKFLOWS)
    }

    /// Every step file in every location, shadowed ones included (they
    /// may still be broken, and `scarn doctor` says so).
    pub fn all_step_files(&self) -> Vec<(String, Source)> {
        let mut out = vec![];
        for d in self.dirs("steps") {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()).collect();
            files.sort();
            for p in files {
                if p.extension().and_then(|e| e.to_str()) == Some("md")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                {
                    out.push((stem.to_string(), Source::File(p.clone())));
                }
            }
        }
        out.extend(SHIPPED_STEPS.iter().map(|(n, _)| (n.to_string(), Source::Shipped(format!("steps/{n}.md")))));
        out
    }
}

// ------------------------------------------------------------------ steps

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepMeta {
    #[serde(default)]
    name: Option<String>,
    description: String,
    result: String,
    #[serde(default)]
    readonly: Option<bool>,
    #[serde(default)]
    kb: Option<bool>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

/// A parsed step file.
#[derive(Debug, Clone)]
pub struct StepFile {
    pub name: String,
    pub description: String,
    pub contract: Contract,
    /// The frontmatter's options (the first layer of D7).
    pub options: StepOptions,
    /// The prompt template, rendered with the step's variables and
    /// wrapped by `common.md`.
    pub body: String,
}

/// The YAML between a leading `---` line and the next `---` line, and
/// what follows. Tool files (`tools.rs`) use the same format.
pub(crate) fn split_frontmatter(text: &str) -> Result<(&str, &str)> {
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")).ok_or_else(|| anyhow!("no frontmatter: the file must start with a `---` line"))?;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Ok((&rest[..at], &rest[at + line.len()..]));
        }
        at += line.len();
    }
    bail!("the frontmatter has no closing `---` line")
}

pub fn parse_step(name: &str, text: &str, source: Source) -> Result<StepFile> {
    let parse = || -> Result<StepFile> {
        let (yaml, body) = split_frontmatter(text)?;
        let m: StepMeta = serde_yaml_ng::from_str(yaml).map_err(|e| anyhow!("frontmatter: {e}"))?;
        if let Some(n) = &m.name
            && n != name
        {
            bail!("`name: {n}` doesn't match the file name `{name}`");
        }
        let contract = Contract::parse(m.result.trim())
            .ok_or_else(|| anyhow!("unknown result contract `{}` (use one of: {})", m.result, Contract::ALL.map(|c| c.name()).join(", ")))?;
        if let Some(mode) = &m.mode {
            contract.check_mode(mode)?;
        }
        Ok(StepFile {
            name: name.to_string(),
            description: m.description.trim().to_string(),
            contract,
            options: StepOptions { agent: m.agent, readonly: m.readonly, kb: m.kb, mode: m.mode },
            body: body.to_string(),
        })
    };
    parse().with_context(|| format!("step file {source}"))
}

/// The step file that wins for `name`, parsed.
pub fn load_step(layers: &Layers, name: &str) -> Result<StepFile> {
    match layers.find_step(name)? {
        Some((text, source)) => parse_step(name, &text, source),
        None => bail!("no step file `{name}.md` in {}", layers.looked("steps")),
    }
}

// -------------------------------------------------------------- workflows

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowFile {
    #[serde(default)]
    name: Option<String>,
    description: String,
    #[serde(default)]
    when: Option<String>,
    steps: Vec<serde_yaml_ng::Value>,
}

/// The options a workflow entry may set.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntryOptions {
    pub id: Option<String>,
    pub gate: Option<bool>,
    pub on_fail: Option<String>,
    pub max: Option<u32>,
    pub on_max: Option<OnMax>,
    pub agent: Option<String>,
    pub readonly: Option<bool>,
    pub kb: Option<bool>,
    pub mode: Option<String>,
}

/// One workflow entry with every option resolved. Frozen in the state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub step: String,
    pub description: String,
    pub contract: Contract,
    pub gate: bool,
    pub on_fail: Option<String>,
    pub max: u32,
    pub on_max: OnMax,
    /// None: `default_agent`.
    pub agent: Option<String>,
    pub readonly: bool,
    pub kb: bool,
    /// Empty for contracts that take no mode.
    pub mode: String,
}

/// A resolved workflow. The state keeps a copy, so `resume` survives
/// later edits to its file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub name: String,
    pub description: String,
    pub when: String,
    pub source: String,
    pub entries: Vec<Entry>,
}

impl Workflow {
    pub fn index(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    fn last(&self, c: Contract) -> Option<usize> {
        self.entries.iter().rposition(|e| e.contract == c)
    }

    /// The entries the final check runs: the last `test` and the last
    /// `review` entry.
    pub fn final_entries(&self) -> (Option<usize>, Option<usize>) {
        (self.last(Contract::Test), self.last(Contract::Review))
    }

    /// The final check runs right after this entry (D5).
    pub fn final_after(&self) -> Option<usize> {
        let (t, r) = self.final_entries();
        t.max(r)
    }

    /// The environment step runs after triage when there is a test entry.
    pub fn needs_environment(&self) -> bool {
        self.entries.iter().any(|e| e.contract == Contract::Test)
    }

    /// `design ✋ → implement → test ↺ implement → … → ✋ acceptance`
    pub fn route(&self) -> String {
        let mut parts = vec![];
        let fin = self.final_after();
        for (i, e) in self.entries.iter().enumerate() {
            let mut s = e.id.clone();
            if e.gate {
                s.push_str(" ✋");
            }
            if let Some(t) = &e.on_fail {
                s.push_str(&format!(" ↺ {t}"));
            }
            parts.push(s);
            if fin == Some(i) {
                parts.push("final check".into());
            }
        }
        parts.push("✋ acceptance".into());
        parts.join(" → ")
    }
}

/// D7: step frontmatter → `[steps]` → the workflow entry, the last one
/// set winning. Review always runs read-only. Returns warnings for
/// `scarn doctor` alongside.
pub fn resolve(step: &StepFile, cfg: &Config, entry: &EntryOptions) -> Result<(StepOptions, Vec<String>)> {
    let fm = &step.options;
    let conf = cfg.step_options(&step.name);
    let pick = |a: &Option<String>, b: &Option<String>, c: &Option<String>| c.clone().or_else(|| b.clone()).or_else(|| a.clone());
    let pick_b = |a: Option<bool>, b: Option<bool>, c: Option<bool>| c.or(b).or(a);
    let mut warnings = vec![];

    let agent = pick(&fm.agent, &conf.agent, &entry.agent);
    let mut readonly = pick_b(fm.readonly, conf.readonly, entry.readonly).unwrap_or(false);
    if step.contract == Contract::Review {
        // The frontmatter and `[steps]` are reported on their own by `check`.
        if entry.readonly == Some(false) {
            warnings.push(format!("`readonly: false` on review step `{}` is ignored: review always runs read-only", step.name));
        }
        readonly = true;
    }
    // `[kb] steps`, when set, is the config layer for kb; `[steps]` is more specific.
    let kb_list = cfg.kb.steps.as_ref().map(|l| l.contains(&step.name));
    let kb = pick_b(fm.kb, conf.kb.or(kb_list), entry.kb).unwrap_or(false);
    let mode = match pick(&fm.mode, &conf.mode, &entry.mode) {
        Some(m) => {
            step.contract.check_mode(&m)?;
            m
        }
        None => step.contract.modes().first().map(|m| m.to_string()).unwrap_or_default(),
    };
    Ok((StepOptions { agent, readonly: Some(readonly), kb: Some(kb), mode: Some(mode) }, warnings))
}

/// Splits one `steps:` item into the step name and its options.
fn parse_entry(v: serde_yaml_ng::Value) -> Result<(String, EntryOptions)> {
    use serde_yaml_ng::Value;
    match v {
        Value::String(s) => Ok((s, EntryOptions::default())),
        Value::Mapping(m) if m.len() == 1 => {
            let (k, v) = m.into_iter().next().unwrap();
            let Some(name) = k.as_str().map(str::to_string) else { bail!("a step name must be a string") };
            let opts = if v.is_null() { EntryOptions::default() } else { serde_yaml_ng::from_value(v).map_err(|e| anyhow!("step `{name}`: {e}"))? };
            Ok((name, opts))
        }
        _ => bail!("each item under `steps:` must be a step name or `<step>: {{options}}`"),
    }
}

/// Parses and resolves a workflow file. Warnings (that don't stop it from
/// loading) come back alongside.
pub fn parse_workflow(name: &str, text: &str, source: Source, layers: &Layers, cfg: &Config) -> Result<(Workflow, Vec<String>)> {
    let parse = || -> Result<(Workflow, Vec<String>)> {
        let f: WorkflowFile = serde_yaml_ng::from_str(text).map_err(|e| anyhow!("{e}"))?;
        if let Some(n) = &f.name
            && n != name
        {
            bail!("`name: {n}` doesn't match the file name `{name}`");
        }
        let n = f.steps.len();
        let mut raw = vec![];
        for (i, v) in f.steps.into_iter().enumerate() {
            let (step, opts) = parse_entry(v)?;
            if step == "acceptance" {
                if i + 1 != n {
                    bail!("`acceptance` always ends the workflow: it can only be the last entry");
                }
                continue;
            }
            if RESERVED.contains(&step.as_str()) {
                bail!("`{step}` is run by scarn itself and can't be a workflow entry");
            }
            raw.push((step, opts));
        }
        let mut warnings = vec![];
        let mut entries: Vec<Entry> = vec![];
        for (step, opts) in &raw {
            let sf = load_step(layers, step)?;
            let id = opts.id.clone().unwrap_or_else(|| step.clone());
            // The dashboard's history keys rows by id and harness step name.
            if RESERVED.contains(&id.as_str()) {
                bail!("`{id}` is the name of a step scarn runs itself: give the entry another `id:`");
            }
            if entries.iter().any(|e| e.id == id) {
                bail!("two entries have the id `{id}`: give one of them `id:`");
            }
            if opts.max == Some(0) {
                bail!("entry `{id}`: `max` must be at least 1");
            }
            let (o, w) = resolve(&sf, cfg, opts).with_context(|| format!("entry `{id}`"))?;
            warnings.extend(w);
            // Agents from the frontmatter or `[steps]` are reported there.
            if let Some(a) = &opts.agent
                && !cfg.agents.contains_key(a)
            {
                warnings.push(format!("entry `{id}` uses agent `{a}`, which isn't configured in [agents]"));
            }
            entries.push(Entry {
                id,
                step: step.clone(),
                description: sf.description.clone(),
                contract: sf.contract,
                gate: opts.gate.unwrap_or(false),
                on_fail: opts.on_fail.clone(),
                max: opts.max.unwrap_or(cfg.limits.passes),
                on_max: opts.on_max.unwrap_or_default(),
                agent: o.agent,
                readonly: o.readonly.unwrap_or(false),
                kb: o.kb.unwrap_or(false),
                mode: o.mode.unwrap_or_default(),
            });
        }
        for e in &entries {
            if let Some(t) = &e.on_fail
                && !entries.iter().any(|x| &x.id == t)
            {
                bail!("entry `{}`: `on_fail: {t}` isn't an entry of this workflow", e.id);
            }
        }
        Ok((
            Workflow {
                name: name.to_string(),
                description: f.description.trim().to_string(),
                when: f.when.unwrap_or_default().trim().to_string(),
                source: source.to_string(),
                entries,
            },
            warnings,
        ))
    };
    parse().with_context(|| format!("workflow file {source}"))
}

/// The workflow file that wins for `name`, resolved.
pub fn load(layers: &Layers, cfg: &Config, name: &str) -> Result<Workflow> {
    match layers.find_workflow(name)? {
        Some((text, source)) => Ok(parse_workflow(name, &text, source, layers, cfg)?.0),
        None => bail!("no workflow `{name}.yaml` in {}", layers.looked("workflows")),
    }
}

/// Every workflow that loads cleanly, and the errors of those that don't.
pub fn load_all(layers: &Layers, cfg: &Config) -> (Vec<Workflow>, Vec<anyhow::Error>) {
    let mut ok = vec![];
    let mut bad = vec![];
    for (name, _) in layers.workflows() {
        match load(layers, cfg, &name) {
            Ok(w) => ok.push(w),
            Err(e) => bad.push(e),
        }
    }
    (ok, bad)
}

/// What triage's prompt gets as `{{workflows}}`.
pub fn prompt_list(workflows: &[Workflow]) -> String {
    workflows
        .iter()
        .map(|w| {
            let mut s = format!("- **{}**: {}", w.name, w.description);
            if !w.when.is_empty() {
                s.push_str(&format!(" When: {}", w.when));
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ----------------------------------------------------------------- checks

/// One thing `scarn doctor` reports.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// The file (or config) it's about.
    pub file: String,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file, self.message)
    }
}

/// Everything wrong with the steps, workflows and their config, without
/// stopping at the first problem.
pub fn check(cfg: &Config, layers: &Layers) -> Vec<Problem> {
    let mut out = vec![];
    let agent_ok = |a: &str| cfg.agents.contains_key(a);

    for (name, source) in layers.all_step_files() {
        let text = match &source {
            Source::File(p) => match std::fs::read_to_string(p) {
                Ok(t) => t,
                Err(e) => {
                    out.push(Problem { file: source.to_string(), message: format!("can't read it: {e}") });
                    continue;
                }
            },
            Source::Shipped(_) => SHIPPED_STEPS.iter().find(|(n, _)| *n == name).map(|(_, t)| t.to_string()).unwrap_or_default(),
        };
        match parse_step(&name, &text, source.clone()) {
            Ok(s) => {
                if let Some(a) = &s.options.agent
                    && !agent_ok(a)
                {
                    out.push(Problem { file: source.to_string(), message: format!("`agent: {a}` isn't configured in [agents]") });
                }
                if s.contract == Contract::Review && s.options.readonly == Some(false) {
                    out.push(Problem { file: source.to_string(), message: "`readonly: false` is ignored: review always runs read-only".into() });
                }
            }
            Err(e) => out.push(Problem { file: source.to_string(), message: format!("{:#}", e.root_cause_chain()) }),
        }
    }

    for (name, source) in layers.workflows() {
        let text = match layers.find_workflow(&name) {
            Ok(Some((t, _))) => t,
            Ok(None) => continue,
            Err(e) => {
                out.push(Problem { file: source.to_string(), message: format!("{e:#}") });
                continue;
            }
        };
        match parse_workflow(&name, &text, source.clone(), layers, cfg) {
            Ok((_, warnings)) => {
                out.extend(warnings.into_iter().map(|w| Problem { file: source.to_string(), message: w }));
            }
            Err(e) => out.push(Problem { file: source.to_string(), message: format!("{:#}", e.root_cause_chain()) }),
        }
    }

    for (step, setting) in &cfg.steps {
        let o = setting.options();
        if let Some(a) = &o.agent
            && !agent_ok(a)
        {
            out.push(Problem { file: "config [steps]".into(), message: format!("`{step}` uses agent `{a}`, which isn't configured in [agents]") });
        }
        if o.readonly == Some(false) && layers.find_step(step).ok().flatten().and_then(|(t, s)| parse_step(step, &t, s).ok()).is_some_and(|s| s.contract == Contract::Review) {
            out.push(Problem { file: "config [steps]".into(), message: format!("`{step}`: `readonly = false` is ignored: review always runs read-only") });
        }
    }
    for (name, a) in &cfg.agents {
        if a.usage_source() == crate::config::UsageSource::CopilotFile && !a.args.iter().chain(a.readonly_args.iter().flatten()).any(|x| x.contains("{usage_file}")) {
            out.push(Problem { file: "config [agents]".into(), message: format!("agent `{name}` has `usage = \"copilot-file\"` but no `{{usage_file}}` in its args, so it reports no usage") });
        }
        // A stream usage source reads the stream of its own output format.
        use crate::config::{OutputFormat, UsageSource};
        let needs = match a.usage_source() {
            UsageSource::ClaudeStream => Some(OutputFormat::ClaudeStreamJson),
            UsageSource::PiStream => Some(OutputFormat::PiJson),
            UsageSource::None | UsageSource::CopilotFile => None,
        };
        if needs.is_some_and(|o| o != a.output) {
            let word = |v: serde_json::Result<serde_json::Value>| v.ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
            let (usage, output) = (word(serde_json::to_value(a.usage_source())), word(serde_json::to_value(a.output)));
            out.push(Problem { file: "config [agents]".into(), message: format!("agent `{name}` has `usage = \"{usage}\"` but `output = \"{output}\"`, so it reports no usage") });
        }
    }
    if !agent_ok(&cfg.default_agent) {
        out.push(Problem { file: "config".into(), message: format!("`default_agent = \"{}\"` isn't configured in [agents]", cfg.default_agent) });
    }

    if let Some(g) = &layers.global {
        for p in LEGACY_PROMPTS {
            let old = g.join("prompts").join(format!("{p}.md"));
            if old.exists() {
                out.push(Problem {
                    file: old.display().to_string(),
                    message: format!(
                        "no longer read: move it to {} and add frontmatter (`description:` and `result: {p}`, see `scarn config --step {p}`)",
                        g.join("steps").join(format!("{p}.md")).display()
                    ),
                });
            }
        }
    }
    out
}

trait ChainExt {
    fn root_cause_chain(&self) -> String;
}

impl ChainExt for anyhow::Error {
    /// The message without the "step file …"/"workflow file …" context:
    /// the problem is already listed under that file.
    fn root_cause_chain(&self) -> String {
        let parts: Vec<String> = self.chain().skip(1).map(|c| c.to_string()).collect();
        if parts.is_empty() { self.to_string() } else { parts.join(": ") }
    }
}

/// D11: work saved before workflows (`kind`, `next`, `after_env`) moves to
/// the shipped workflow for its kind and the matching cursor.
pub fn migrate(st: &mut State, layers: &Layers, cfg: &Config) -> Result<()> {
    let Some(l) = st.legacy.clone() else { return Ok(()) };
    let slug = st.slug.clone();
    let res = (|| -> Result<(Option<Workflow>, Pos, Option<Pos>)> {
        let wf = match l.kind.as_deref() {
            Some(k) => {
                let name = match k {
                    "Feature" => "feature",
                    "Bug" => "bug",
                    "Refactor" => "refactor",
                    "Small" => "small",
                    other => bail!("unknown kind `{other}`"),
                };
                Some(load(layers, cfg, name)?)
            }
            None => None,
        };
        let map = |n: &str| -> Result<Pos> {
            let id = match n {
                "Profile" => return Ok(Pos::Profile),
                "Triage" => return Ok(Pos::Triage),
                "Environment" | "Final" | "Acceptance" | "Done" if wf.is_some() => {
                    return Ok(match n {
                        "Environment" => Pos::Environment,
                        "Final" => Pos::Final,
                        "Acceptance" => Pos::Acceptance,
                        _ => Pos::Done,
                    });
                }
                "Design" => "design",
                "Diagnose" => "diagnose",
                "Implement" => "implement",
                "FireDrill" => "firedrill",
                "Pin" => "pin",
                "TestArea" => "test",
                "ReviewPass" => "review",
                _ if wf.is_none() => bail!("it has no kind, so it must be at Profile or Triage, not `{n}`"),
                other => bail!("unknown step `{other}`"),
            };
            let Some(w) = &wf else { bail!("it has no kind, so it must be at Profile or Triage, not `{n}`") };
            w.index(id).map(Pos::Entry).ok_or_else(|| anyhow!("workflow `{}` has no entry `{id}` (it was at `{n}`)", w.name))
        };
        let at = map(&l.next)?;
        let after_env = l.after_env.as_deref().map(map).transpose()?;
        Ok((wf, at, after_env))
    })();
    let (wf, at, after_env) = res.with_context(|| format!("can't continue `{slug}`, saved by an older scarn"))?;
    st.workflow = wf;
    st.at = at;
    st.after_env = after_env;
    st.loops.clear();
    st.loop_allowance.clear();
    st.legacy = None;
    Ok(())
}

/// Every entry id used as an `on_fail` target, for the dashboard.
pub fn back_edges(w: &Workflow) -> BTreeMap<usize, usize> {
    let mut m = BTreeMap::new();
    for (i, e) in w.entries.iter().enumerate() {
        if let Some(j) = e.on_fail.as_deref().and_then(|t| w.index(t))
            && j < i
        {
            m.insert(i, j);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StepSetting;

    struct Dirs {
        repo: tempfile::TempDir,
        global: tempfile::TempDir,
    }

    impl Dirs {
        fn new() -> Dirs {
            Dirs { repo: tempfile::tempdir().unwrap(), global: tempfile::tempdir().unwrap() }
        }
        fn layers(&self) -> Layers {
            Layers { repo: Some(self.repo.path().to_path_buf()), global: Some(self.global.path().to_path_buf()) }
        }
        fn write(&self, global: bool, rel: &str, text: &str) -> PathBuf {
            let p = if global { self.global.path() } else { self.repo.path() }.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
    }

    fn cfg() -> Config {
        Config::load(None).unwrap()
    }

    // ------------------------------------------------- 2, 3. lookup order

    #[test]
    fn step_files_resolve_repo_then_global_then_shipped() {
        let d = Dirs::new();
        let l = d.layers();
        assert_eq!(l.find_step("review").unwrap().unwrap().1, Source::Shipped("steps/review.md".into()));
        let g = d.write(true, "steps/review.md", "---\ndescription: g\nresult: review\n---\nGLOBAL\n");
        assert_eq!(load_step(&l, "review").unwrap().body, "GLOBAL\n");
        assert_eq!(l.find_step("review").unwrap().unwrap().1, Source::File(g));
        let r = d.write(false, "steps/review.md", "---\ndescription: r\nresult: review\n---\nREPO\n");
        assert_eq!(load_step(&l, "review").unwrap().body, "REPO\n");
        assert_eq!(l.find_step("review").unwrap().unwrap().1, Source::File(r));
        let err = load_step(&l, "nope").unwrap_err().to_string();
        assert!(err.contains("no step file `nope.md`") && err.contains(&d.repo.path().display().to_string()), "{err}");
    }

    /// `Layers::new` takes the global layer from the home scarn uses (a temp
    /// dir under test), and the repo layer from `<root>/.scarn`. A step name
    /// of its own, so the shared test home doesn't change other tests.
    #[test]
    fn layers_from_home_put_the_repo_over_the_global_over_the_shipped() {
        let root = tempfile::tempdir().unwrap();
        let l = Layers::new(Some(root.path()));
        let global = crate::config::home().join(".config/scarn/steps/layer_probe.md");
        assert_eq!(l.global.as_deref(), Some(crate::config::home().join(".config/scarn").as_path()));
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, "---\ndescription: g\nresult: generic\n---\nGLOBAL\n").unwrap();
        assert_eq!((load_step(&l, "layer_probe").unwrap().body.as_str(), l.find_step("layer_probe").unwrap().unwrap().1), ("GLOBAL\n", Source::File(global.clone())));
        let repo = root.path().join(".scarn/steps/layer_probe.md");
        std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
        std::fs::write(&repo, "---\ndescription: r\nresult: generic\n---\nREPO\n").unwrap();
        assert_eq!((load_step(&l, "layer_probe").unwrap().body.as_str(), l.find_step("layer_probe").unwrap().unwrap().1), ("REPO\n", Source::File(repo)));
        std::fs::remove_file(global).unwrap();
    }

    #[test]
    fn workflow_files_resolve_in_the_same_order_and_appear_once() {
        let d = Dirs::new();
        let l = d.layers();
        let body = |desc: &str| format!("description: {desc}\nsteps:\n  - implement\n");
        d.write(true, "workflows/bug.yaml", &body("global bug"));
        d.write(true, "workflows/docs.yaml", &body("global docs"));
        d.write(false, "workflows/docs.yaml", &body("repo docs"));
        d.write(false, "workflows/notes.txt", "not a workflow");
        assert_eq!(load(&l, &cfg(), "bug").unwrap().description, "global bug");
        assert_eq!(load(&l, &cfg(), "docs").unwrap().description, "repo docs");
        assert_eq!(load(&l, &cfg(), "small").unwrap().source, "shipped with scarn (workflows/small.yaml)");
        let names: Vec<String> = l.workflows().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["feature", "bug", "refactor", "small", "docs"]);
        assert_eq!(l.workflows()[1].1, Source::File(d.global.path().join("workflows/bug.yaml")));
    }

    // -------------------------------------------------- 4. parsing

    #[test]
    fn every_option_parses() {
        let d = Dirs::new();
        d.write(false, "steps/lint.md", "---\nname: lint\ndescription: Lints.\nresult: generic\nreadonly: true\nkb: true\nagent: codex\n---\nbody\n");
        d.write(
            false,
            "workflows/all.yaml",
            "name: all\ndescription: All of it.\nwhen: Always.\nsteps:\n  - implement\n  - test:\n      id: check\n      gate: true\n      on_fail: implement\n      max: 2\n      on_max: stop\n      agent: codex\n      readonly: true\n      kb: true\n      mode: pin\n  - lint:\n      on_max: continue\n  - review:\n      on_max: ask\n  - acceptance\n",
        );
        let w = load(&d.layers(), &cfg(), "all").unwrap();
        assert_eq!((w.description.as_str(), w.when.as_str()), ("All of it.", "Always."));
        let ids: Vec<&str> = w.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["implement", "check", "lint", "review"]);
        let c = &w.entries[1];
        assert_eq!(
            (c.step.as_str(), c.contract, c.gate, c.on_fail.as_deref(), c.max, c.on_max, c.agent.as_deref(), c.readonly, c.kb, c.mode.as_str()),
            ("test", Contract::Test, true, Some("implement"), 2, OnMax::Stop, Some("codex"), true, true, "pin")
        );
        let lint = &w.entries[2];
        assert_eq!((lint.contract, lint.on_max, lint.agent.as_deref(), lint.readonly, lint.kb, lint.max), (Contract::Generic, OnMax::Continue, Some("codex"), true, true, 3));
        assert_eq!((w.entries[0].mode.as_str(), w.entries[3].mode.as_str(), w.entries[3].readonly), ("", "pass", true));
        assert_eq!(w.route(), "implement → check ✋ ↺ implement → lint → review → final check → ✋ acceptance");
    }

    #[test]
    fn the_shipped_workflows_are_todays_routes() {
        let l = Layers::default();
        let route = |n: &str| load(&l, &cfg(), n).unwrap().route();
        assert_eq!(route("feature"), "design ✋ → implement → test ↺ implement → review ↺ implement → final check → firedrill ↺ implement → ✋ acceptance");
        assert_eq!(route("bug"), "diagnose ✋ → implement → test ↺ implement → review ↺ implement → final check → firedrill ↺ implement → ✋ acceptance");
        assert_eq!(route("refactor"), "pin ↺ pin → implement → test ↺ implement → review ↺ implement → final check → firedrill ↺ implement → ✋ acceptance");
        assert_eq!(route("small"), "implement → test ↺ implement → review ↺ implement → final check → firedrill ↺ implement → ✋ acceptance");
        let f = load(&l, &cfg(), "feature").unwrap();
        assert_eq!(f.entries.iter().filter(|e| e.gate).map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["design"]);
        assert!(f.entries[0].kb && !f.entries[1].kb, "design keeps its knowledge-base context, implement doesn't get it");
    }

    #[test]
    fn each_load_error_names_the_file() {
        let step = |fm: &str| format!("---\n{fm}\n---\nbody\n");
        let wf = |steps: &str| format!("description: d\nsteps:\n{steps}");
        // (file, text, the workflow that uses it, what the error says)
        let cases: Vec<(&str, String, &str, &str)> = vec![
            ("workflows/w.yaml", "description: [unclosed\n".into(), "w", "w.yaml"),
            ("workflows/w.yaml", "description: d\nsteps: []\ncolour: red\n".into(), "w", "unknown field `colour`"),
            ("workflows/w.yaml", "steps: [implement]\n".into(), "w", "missing field `description`"),
            ("workflows/w.yaml", "name: other\ndescription: d\nsteps: []\n".into(), "w", "`name: other` doesn't match"),
            ("workflows/w.yaml", wf("  - nosuch\n"), "w", "no step file `nosuch.md`"),
            ("workflows/w.yaml", wf("  - triage\n"), "w", "`triage` is run by scarn itself"),
            ("workflows/w.yaml", wf("  - test\n  - test\n"), "w", "two entries have the id `test`"),
            ("workflows/w.yaml", wf("  - test:\n      on_fail: design\n"), "w", "`on_fail: design` isn't an entry"),
            ("workflows/w.yaml", wf("  - test:\n      max: 0\n"), "w", "`max` must be at least 1"),
            ("workflows/w.yaml", wf("  - test:\n      on_max: retry\n"), "w", "unknown variant `retry`"),
            ("workflows/w.yaml", wf("  - test:\n      colour: red\n"), "w", "unknown field `colour`"),
            ("workflows/w.yaml", wf("  - implement:\n      mode: fast\n"), "w", "takes no mode"),
            ("workflows/w.yaml", wf("  - test:\n      mode: final\n"), "w", "reserved for the final check"),
            ("workflows/w.yaml", wf("  - acceptance\n  - implement\n"), "w", "can only be the last entry"),
            ("workflows/w.yaml", wf("  - [implement]\n"), "w", "must be a step name"),
            ("steps/s.md", "no frontmatter\n".into(), "s", "no frontmatter"),
            ("steps/s.md", "---\ndescription: d\nresult: generic\n".into(), "s", "no closing `---`"),
            ("steps/s.md", step("description: [x"), "s", "frontmatter"),
            ("steps/s.md", step("description: d\nresult: generic\ncolour: red"), "s", "unknown field `colour`"),
            ("steps/s.md", step("result: generic"), "s", "missing field `description`"),
            ("steps/s.md", step("description: d"), "s", "missing field `result`"),
            ("steps/s.md", step("name: t\ndescription: d\nresult: generic"), "s", "`name: t` doesn't match"),
            ("steps/s.md", step("description: d\nresult: magic"), "s", "unknown result contract `magic`"),
            ("steps/s.md", step("description: d\nresult: review\nmode: area"), "s", "modes are pass"),
        ];
        for (file, text, used_by, want) in cases {
            let d = Dirs::new();
            let path = d.write(false, file, &text);
            if file.starts_with("steps/") {
                d.write(false, "workflows/w.yaml", &format!("description: d\nsteps:\n  - {used_by}\n"));
            }
            let err = format!("{:#}", load(&d.layers(), &cfg(), "w").unwrap_err());
            assert!(err.contains(&path.display().to_string()), "{file} {text:?}: the error doesn't name the file: {err}");
            assert!(err.contains(want), "{file} {text:?}: expected {want:?} in: {err}");
        }
    }

    // ------------------------------------------------------- 5. resolver

    #[test]
    fn options_resolve_frontmatter_then_config_then_entry_and_review_stays_readonly() {
        let step = |fm: &str, contract: &str| parse_step("s", &format!("---\ndescription: d\nresult: {contract}\n{fm}---\nb\n"), Source::Shipped("x".into())).unwrap();
        let mut c = cfg();
        let none = EntryOptions::default();

        let s = step("agent: a\nkb: true\nreadonly: true\nmode: pin\n", "test");
        let (o, _) = resolve(&s, &c, &none).unwrap();
        assert_eq!((o.agent.as_deref(), o.kb, o.readonly, o.mode.as_deref()), (Some("a"), Some(true), Some(true), Some("pin")));

        c.steps.insert("s".into(), StepSetting::Agent("b".into()));
        assert_eq!(resolve(&s, &c, &none).unwrap().0.agent.as_deref(), Some("b"), "a [steps] string sets the agent");
        c.steps.insert("s".into(), StepSetting::Table(StepOptions { agent: Some("c".into()), kb: Some(false), readonly: Some(false), mode: Some("area".into()) }));
        let (o, _) = resolve(&s, &c, &none).unwrap();
        assert_eq!((o.agent.as_deref(), o.kb, o.readonly, o.mode.as_deref()), (Some("c"), Some(false), Some(false), Some("area")));

        let entry = EntryOptions { agent: Some("d".into()), kb: Some(true), readonly: Some(true), mode: Some("pin".into()), ..Default::default() };
        let (o, _) = resolve(&s, &c, &entry).unwrap();
        assert_eq!((o.agent.as_deref(), o.kb, o.readonly, o.mode.as_deref()), (Some("d"), Some(true), Some(true), Some("pin")));

        // `[kb] steps` is the config layer for kb; a [steps] table beats it.
        let mut c = cfg();
        let plain = step("", "implement");
        assert_eq!(resolve(&plain, &c, &none).unwrap().0.kb, Some(false));
        c.kb.steps = Some(vec!["s".into()]);
        assert_eq!(resolve(&plain, &c, &none).unwrap().0.kb, Some(true));
        c.steps.insert("s".into(), StepSetting::Table(StepOptions { kb: Some(false), ..Default::default() }));
        assert_eq!(resolve(&plain, &c, &none).unwrap().0.kb, Some(false));

        // Review is read-only whatever sets readonly: false.
        let mut c = cfg();
        let r = step("readonly: false\n", "review");
        assert_eq!(resolve(&r, &c, &none).unwrap().0.readonly, Some(true));
        c.steps.insert("s".into(), StepSetting::Table(StepOptions { readonly: Some(false), ..Default::default() }));
        assert_eq!(resolve(&r, &c, &none).unwrap().0.readonly, Some(true));
        let off = EntryOptions { readonly: Some(false), ..Default::default() };
        let (o, w) = resolve(&r, &c, &off).unwrap();
        assert_eq!(o.readonly, Some(true));
        assert!(w[0].contains("review always runs read-only"));
    }

    // ------------------------------------------------------- 11. migration

    fn old_state(kind: Option<&str>, next: &str, after_env: Option<&str>) -> State {
        let mut v = serde_json::json!({"slug": "old-work", "request": "r", "round": 1, "build_pass": 2, "pass_limit_from": 1, "next": next});
        if let Some(k) = kind {
            v["kind"] = k.into();
        }
        if let Some(a) = after_env {
            v["after_env"] = a.into();
        }
        State::parse(&v.to_string()).unwrap()
    }

    #[test]
    fn old_state_files_move_to_the_shipped_workflow_and_cursor() {
        let l = Layers::default();
        let cases = [
            (Some("Bug"), "TestArea", Some("ReviewPass"), "bug", Pos::Entry(2), Some(Pos::Entry(3))),
            (Some("Feature"), "Design", None, "feature", Pos::Entry(0), None),
            (Some("Feature"), "Environment", Some("Design"), "feature", Pos::Environment, Some(Pos::Entry(0))),
            (Some("Refactor"), "Pin", None, "refactor", Pos::Entry(0), None),
            (Some("Small"), "Implement", None, "small", Pos::Entry(0), None),
            (Some("Small"), "FireDrill", None, "small", Pos::Entry(3), None),
            (Some("Small"), "Final", None, "small", Pos::Final, None),
            (Some("Small"), "Acceptance", None, "small", Pos::Acceptance, None),
            (Some("Bug"), "Diagnose", None, "bug", Pos::Entry(0), None),
        ];
        for (kind, next, after, wf, at, after_env) in cases {
            let mut st = old_state(kind, next, after);
            assert!(!st.is_done());
            migrate(&mut st, &l, &cfg()).unwrap();
            assert_eq!((st.workflow_name(), st.at, st.after_env), (wf, at, after_env), "{kind:?} {next}");
            assert!(st.legacy.is_none());
            // The old fields are never written again.
            let saved = serde_json::to_value(&st).unwrap();
            assert!(saved.get("next").is_none() && saved.get("kind").is_none() && saved.get("pass_limit_from").is_none());
        }
        let mut st = old_state(None, "Triage", None);
        migrate(&mut st, &l, &cfg()).unwrap();
        assert_eq!((st.workflow.is_none(), st.at), (true, Pos::Triage));
        assert!(old_state(Some("Bug"), "Done", None).is_done());
    }

    #[test]
    fn an_unmappable_old_state_names_the_slug_and_the_entry() {
        let l = Layers::default();
        let err = format!("{:#}", migrate(&mut old_state(Some("Small"), "Diagnose", None), &l, &cfg()).unwrap_err());
        assert!(err.contains("old-work") && err.contains("no entry `diagnose`"), "{err}");
        let err = format!("{:#}", migrate(&mut old_state(None, "Design", None), &l, &cfg()).unwrap_err());
        assert!(err.contains("old-work") && err.contains("Profile or Triage"), "{err}");
    }

    #[test]
    fn a_new_state_file_round_trips() {
        let mut st = State { slug: "s".into(), at: Pos::Entry(2), after_env: Some(Pos::Final), ..Default::default() };
        st.workflow = Some(load(&Layers::default(), &cfg(), "bug").unwrap());
        st.loops.insert("test→implement".into(), 2);
        let back = State::parse(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!((back.at, back.after_env, back.workflow, back.loops), (st.at, st.after_env, st.workflow, st.loops));
        assert!(back.legacy.is_none());
    }

    // ----------------------------------------------------------- 12. check

    #[test]
    fn check_reports_every_problem() {
        let d = Dirs::new();
        let mut c = cfg();
        c.steps.insert("review".into(), StepSetting::Table(StepOptions { readonly: Some(false), ..Default::default() }));
        c.steps.insert("test".into(), StepSetting::Agent("ghost".into()));
        d.write(false, "steps/odd.md", "---\ndescription: d\nresult: magic\n---\n");
        d.write(false, "steps/strict.md", "---\ndescription: d\nresult: review\nreadonly: false\nagent: phantom\n---\n");
        d.write(false, "workflows/a.yaml", "description: d\nsteps:\n  - nosuch\n");
        d.write(false, "workflows/b.yaml", "description: d\nsteps:\n  - implement:\n      on_fail: elsewhere\n");
        d.write(false, "workflows/c.yaml", "description: d\nsteps:\n  - implement:\n      agent: nobody\n  - review:\n      readonly: false\n");
        d.write(true, "prompts/review.md", "my old review prompt");
        let problems = check(&c, &d.layers());
        let text: Vec<String> = problems.iter().map(|p| p.to_string()).collect();
        let has = |file: &str, msg: &str| {
            assert!(problems.iter().any(|p| p.file.ends_with(file) && p.message.contains(msg)), "no {file}: {msg} in\n{}", text.join("\n"))
        };
        has("steps/odd.md", "unknown result contract `magic`");
        has("steps/strict.md", "`readonly: false` is ignored");
        has("steps/strict.md", "`agent: phantom` isn't configured");
        has("workflows/a.yaml", "no step file `nosuch.md`");
        has("workflows/b.yaml", "`on_fail: elsewhere` isn't an entry");
        has("workflows/c.yaml", "uses agent `nobody`");
        has("workflows/c.yaml", "review always runs read-only");
        has("config [steps]", "`test` uses agent `ghost`");
        has("config [steps]", "`review`: `readonly = false` is ignored");
        has("prompts/review.md", "no longer read: move it to");
        // The shipped files themselves are fine.
        assert!(!problems.iter().any(|p| p.file.starts_with("shipped")), "{}", text.join("\n"));
        assert!(check(&cfg(), &Layers::default()).is_empty());
    }

    #[test]
    fn check_flags_copilot_usage_without_a_usage_file() {
        let mut c = cfg();
        c.agents.get_mut("copilot").unwrap().args.retain(|a| a != "{usage_file}");
        let problems = check(&c, &Layers::default());
        assert!(problems.iter().any(|p| p.message.contains("agent `copilot`") && p.message.contains("{usage_file}")), "{problems:?}");
    }

    #[test]
    fn check_flags_a_stream_usage_source_without_its_stream() {
        use crate::config::{OutputFormat, UsageSource};
        let mut c = cfg();
        c.agents.get_mut("pi").unwrap().output = OutputFormat::Text;
        let claude = c.agents.get_mut("claude").unwrap();
        claude.output = OutputFormat::PiJson;
        claude.usage = Some(UsageSource::ClaudeStream);
        let problems: Vec<String> = check(&c, &Layers::default()).into_iter().map(|p| p.message).collect();
        assert!(problems.contains(&"agent `pi` has `usage = \"pi-stream\"` but `output = \"text\"`, so it reports no usage".to_string()), "{problems:?}");
        assert!(problems.contains(&"agent `claude` has `usage = \"claude-stream\"` but `output = \"pi-json\"`, so it reports no usage".to_string()), "{problems:?}");
        assert_eq!(problems.len(), 2, "{problems:?}");
    }
}
