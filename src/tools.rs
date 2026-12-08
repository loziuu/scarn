//! The tools scarn tells every agent about (`docs/tools.md` TL1–TL9): the
//! built-in ones (`scarn kb`, `scarn mem`) and the user's tool files in
//! `<repo>/.scarn/tools/` and `~/.config/scarn/tools/`. One list feeds
//! `scarn tools`, the prompt block (`prompts/tools.md`) and the resumed
//! chat's reminder, so an agent is never told about a tool that can't work.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::config::Config;
use crate::kb::KnowledgeBases;
use crate::prompt;
use crate::workflow::defs::{Layers, Problem, split_frontmatter};

/// Set to `1` in every read-only agent run (`agent::run_full`): `scarn
/// tools` then lists, and runs, only readonly tools (TL8).
pub const READONLY_ENV: &str = "SCARN_READONLY";

/// Built-in names, reserved for tool files. `run` is reserved too: it's
/// the `scarn tools run` subcommand.
const BUILTIN: &[&str] = &["kb", "mem"];

#[derive(Debug, Clone, PartialEq)]
pub enum ToolSource {
    Builtin,
    /// `<repo>/.scarn/tools/<name>.md`
    Repo(PathBuf),
    /// `<config_dir>/tools/<name>.md`
    User(PathBuf),
}

impl fmt::Display for ToolSource {
    /// Repo tools relative to the git root, user tools as full paths.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolSource::Builtin => f.write_str("built in"),
            ToolSource::Repo(p) => {
                let n = p.components().count();
                let rel: PathBuf = p.components().skip(n.saturating_sub(3)).collect();
                write!(f, "{}", rel.display())
            }
            ToolSource::User(p) => write!(f, "{}", p.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    /// One line: what it's for, when to reach for it.
    pub description: String,
    /// The full command an agent types.
    pub usage: String,
    /// The file's body: arguments, output, examples. Never in a prompt.
    pub details: String,
    /// Changes nothing: offered to read-only runs.
    pub readonly: bool,
    pub source: ToolSource,
    /// Directory tools only: the argv to execute.
    pub run: Option<Vec<String>>,
}

impl Tool {
    /// How the agent calls it, without arguments.
    fn command(&self) -> String {
        match self.source {
            ToolSource::Builtin => format!("scarn {}", self.name),
            _ => format!("scarn tools run {}", self.name),
        }
    }

    /// The directory holding the tool file.
    fn dir(&self) -> Option<&Path> {
        match &self.source {
            ToolSource::Repo(p) | ToolSource::User(p) => p.parent(),
            ToolSource::Builtin => None,
        }
    }
}

/// The tools that work now, and a line for every tool file skipped.
#[derive(Debug, Default)]
pub struct Found {
    pub tools: Vec<Tool>,
    pub warnings: Vec<String>,
}

/// Built-in tools first, then directory tools by name. With `readonly`,
/// only tools that change nothing.
pub fn available(layers: &Layers, cfg: &Config, readonly: bool) -> Found {
    let mut tools = vec![];
    if KnowledgeBases::from_config(&cfg.kb).is_some() {
        tools.push(Tool {
            name: "kb".into(),
            description: "the team's docs and indexed code: designs, decisions, runbooks.".into(),
            usage: "scarn kb \"<query>\"".into(),
            details: "Searches every enabled knowledge base and prints the hits best first, each with its score, title, URL \
                      and source, then the text a prompt would get. `-k <n>` sets the hits per source. Cite the URLs you rely on; \
                      where a page and the code disagree, the code is what runs."
                .into(),
            readonly: true,
            source: ToolSource::Builtin,
            run: None,
        });
    }
    if layers.repo.as_deref().and_then(Path::parent).is_some_and(has_chats) {
        tools.push(Tool {
            name: "mem".into(),
            description: "earlier chats in this project: past questions, answers and decisions, found by their words; \
                          `--chats` lists them, `--chat <id> [--turns A-B]` prints one, `--sql \"<select>\"` queries them."
                .into(),
            usage: "scarn mem \"<query>\"".into(),
            details: format!(
                "Every stored turn of this project's chats: the user's messages, the agents' answers and compaction \
                 summaries, this chat included. Other projects' chats are never shown.\n\
                 \n\
                 - `scarn mem \"<query>\"`: full-text search. Any of the words may match; words are stemmed and diacritics \
                 ignored. Prints the best hits first, each under a header with its score, time, chat, turn number and \
                 who said it, then a one-line snippet of the best-matching part, matches in «». `-n <k>` sets how many \
                 (5); `--full` prints each turn whole instead.\n\
                 - `scarn mem --chats`: every chat, the latest first: its id, last turn's time, turn count and first message.\n\
                 - `scarn mem --chat <id>`: one chat's turns, whole, in order. `--turns <range>` prints only some: `N`, \
                 `A-B` or `A-` (to the end), e.g. a few turns around a search hit.\n\
                 - `scarn mem --sql \"<select>\"`: one read-only SQL query (SQLite: SELECT, WITH … SELECT or VALUES) over \
                 a copy of this project's chats; anything that writes is refused. Each row prints as `column: value` \
                 lines, at most 200 rows, and a query is stopped after 10 seconds. `turns_fts` is a full-text index of \
                 `turns.text` (`WHERE turns_fts MATCH '...'`, `bm25(turns_fts)`, `turns_fts.rowid = turns.id`). \
                 The tables:\n\n{}",
                crate::db::SANDBOX_SCHEMA
            ),
            readonly: true,
            source: ToolSource::Builtin,
            run: None,
        });
    }
    let (mine, problems) = load(layers);
    tools.extend(mine);
    if readonly {
        tools.retain(|t| t.readonly);
    }
    Found { tools, warnings: problems.iter().map(|p| p.to_string()).collect() }
}

/// Whether the memory store has turns of the project at `root`; a store
/// that can't be opened has none.
fn has_chats(root: &Path) -> bool {
    has_chats_in(&crate::db::path(), root)
}

fn has_chats_in(store: &Path, root: &Path) -> bool {
    crate::db::Db::open_at(store).and_then(|db| db.has_turns(root)).unwrap_or(false)
}

/// The `tools/` directories, repo first, and whether each is the repo's.
fn dirs(layers: &Layers) -> Vec<(PathBuf, bool)> {
    [layers.repo.as_ref().map(|d| (d.join("tools"), true)), layers.global.as_ref().map(|d| (d.join("tools"), false))].into_iter().flatten().collect()
}

/// The `*.md` files directly in `dir`, by name.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md") && p.is_file()).collect();
    v.sort();
    v
}

fn read(path: &Path, repo: bool) -> Result<Tool> {
    let name = path.file_stem().and_then(|s| s.to_str()).ok_or_else(|| anyhow!("the file name isn't valid UTF-8"))?;
    let text = std::fs::read_to_string(path).map_err(|e| anyhow!("can't read it: {e}"))?;
    parse(name, &text, if repo { ToolSource::Repo(path.to_path_buf()) } else { ToolSource::User(path.to_path_buf()) })
}

/// The directory tools: a repo tool wins over a user tool of the same
/// name (whose file isn't read then); a broken file is skipped, so the
/// next layer's file of that name is used.
fn load(layers: &Layers) -> (Vec<Tool>, Vec<Problem>) {
    let mut tools: Vec<Tool> = vec![];
    let mut problems = vec![];
    for (dir, repo) in dirs(layers) {
        for p in files(&dir) {
            if p.file_stem().and_then(|s| s.to_str()).is_some_and(|n| tools.iter().any(|t| t.name == n)) {
                continue;
            }
            match read(&p, repo) {
                Ok(t) => tools.push(t),
                Err(e) => problems.push(Problem { file: p.display().to_string(), message: format!("{e:#}") }),
            }
        }
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    (tools, problems)
}

/// Every broken tool file in every layer, shadowed ones too (`scarn doctor`).
pub fn check(layers: &Layers) -> Vec<Problem> {
    let mut out = vec![];
    for (dir, repo) in dirs(layers) {
        for p in files(&dir) {
            if let Err(e) = read(&p, repo) {
                out.push(Problem { file: p.display().to_string(), message: format!("{e:#}") });
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    description: String,
    run: Run,
    #[serde(default)]
    usage: Option<String>,
    #[serde(default)]
    readonly: bool,
}

/// One program, or the argv. Never split on spaces, never a shell.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Run {
    One(String),
    Argv(Vec<String>),
}

fn valid_name(n: &str) -> bool {
    let mut c = n.chars();
    c.next().is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit()) && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_' || x == '-')
}

/// A tool file: frontmatter (`description`, `run`, optional `usage` and
/// `readonly`) and a free markdown body.
pub fn parse(name: &str, text: &str, source: ToolSource) -> Result<Tool> {
    if !valid_name(name) {
        bail!("`{name}` isn't a tool name: use lowercase letters, digits, `-` and `_`, starting with a letter or digit");
    }
    if BUILTIN.contains(&name) || name == "run" {
        bail!("`{name}` is reserved: name the file something else");
    }
    let (yaml, body) = split_frontmatter(text)?;
    let m: Meta = serde_yaml_ng::from_str(yaml).map_err(|e| anyhow!("frontmatter: {e}"))?;
    let description = m.description.split_whitespace().collect::<Vec<_>>().join(" ");
    if description.is_empty() {
        bail!("`description` is empty");
    }
    let argv = match m.run {
        Run::One(p) => vec![p],
        Run::Argv(v) => v,
    };
    if argv.first().is_none_or(|p| p.trim().is_empty()) {
        bail!("`run` is empty");
    }
    let usage = m.usage.map(|u| u.trim().to_string()).unwrap_or_default();
    let command = format!("scarn tools run {name}");
    Ok(Tool {
        name: name.to_string(),
        description,
        usage: if usage.is_empty() { command } else { format!("{command} {usage}") },
        details: body.trim().to_string(),
        readonly: m.readonly,
        source,
        run: Some(argv),
    })
}

// ------------------------------------------------------------ rendering

fn block(t: &Tool) -> String {
    format!("{}  ({})\n    {}\n    {}\n", t.name, t.source, t.description, t.usage)
}

/// `scarn tools`: one plain-text block per tool, for agents (TL9).
pub fn render_list(tools: &[Tool]) -> String {
    if tools.is_empty() {
        return "No tools. Add one as .scarn/tools/<name>.md (see the README, \"Tools\").\n".into();
    }
    tools.iter().map(block).collect::<Vec<_>>().join("\n")
}

fn names(tools: &[Tool]) -> String {
    if tools.is_empty() { "there are none".into() } else { format!("there are: {}", tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")) }
}

/// `scarn tools <name>`: the block, whether it's read-only, the body.
pub fn render_one(tools: &[Tool], name: &str) -> Result<String> {
    let t = tools.iter().find(|t| t.name == name).ok_or_else(|| anyhow!("no tool `{name}`; {}", names(tools)))?;
    let mut out = format!("{}\nread-only: {}\n", block(t), if t.readonly { "yes" } else { "no" });
    if !t.details.is_empty() {
        out.push('\n');
        out.push_str(&t.details);
        out.push('\n');
    }
    Ok(out)
}

/// The prompt block (`prompts/tools.md`); empty without tools, so a prompt
/// shows no heading.
pub fn prompt_block(tools: &[Tool]) -> Result<String> {
    if tools.is_empty() {
        return Ok(String::new());
    }
    let lines = tools.iter().map(|t| format!("- `{}`: {}", t.usage, t.description)).collect::<Vec<_>>().join("\n");
    let vars = [("tools".to_string(), lines)].into_iter().collect();
    Ok(format!("\n{}", prompt::render(&prompt::template("tools.md")?, &vars)))
}

/// One line for a resumed chat turn (TL7); empty without tools.
pub fn reminder(tools: &[Tool]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    format!("scarn tools you can run: {}. Details: scarn tools <name>.", tools.iter().map(Tool::command).collect::<Vec<_>>().join(", "))
}

// ------------------------------------------------------------- running

/// A writing tool asked for in a read-only run: `scarn tools run` exits 2.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether this process runs inside a read-only agent run.
pub fn readonly_env() -> bool {
    std::env::var_os(READONLY_ENV).is_some_and(|v| !v.is_empty())
}

/// `scarn tools run <name> [args…]` (TL5): the tool's argv with `args`
/// appended, in `cwd` (the git root), with `SCARN_TOOL_DIR` set; returns
/// its exit code. `tools` is the unfiltered list, so a writing tool in a
/// read-only run is refused by name rather than unknown.
pub fn run(tools: &[Tool], name: &str, args: &[String], cwd: &Path, readonly: bool) -> Result<i32> {
    if BUILTIN.contains(&name) {
        bail!("{name} is built in: run scarn {name} \"<query>\"");
    }
    let t = tools.iter().find(|t| t.name == name).ok_or_else(|| anyhow!("no tool `{name}`; {}", names(tools)))?;
    if readonly && !t.readonly {
        return Err(Refused(format!("{name} can change things, so it isn't run in a read-only step")).into());
    }
    let (Some(argv), Some(dir)) = (&t.run, t.dir()) else { bail!("{name} is built in: run {}", t.usage) };
    let program = if argv[0].starts_with("./") || argv[0].starts_with("../") { dir.join(&argv[0]) } else { PathBuf::from(&argv[0]) };
    let status = Command::new(&program)
        .args(&argv[1..])
        .args(args)
        .current_dir(cwd)
        .env("SCARN_TOOL_DIR", dir)
        .status()
        .with_context(|| format!("tool `{name}`: couldn't start {}", program.display()))?;
    // Killed by a signal: no code.
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KbSource;

    /// Temp repo and user layers.
    struct Dirs {
        repo: tempfile::TempDir,
        user: tempfile::TempDir,
    }

    impl Dirs {
        fn new() -> Dirs {
            Dirs { repo: tempfile::tempdir().unwrap(), user: tempfile::tempdir().unwrap() }
        }

        fn layers(&self) -> Layers {
            Layers { repo: Some(self.repo.path().join(".scarn")), global: Some(self.user.path().to_path_buf()) }
        }

        fn repo_tool(&self, file: &str, text: &str) -> PathBuf {
            write(&self.repo.path().join(".scarn/tools").join(file), text)
        }

        fn user_tool(&self, file: &str, text: &str) -> PathBuf {
            write(&self.user.path().join("tools").join(file), text)
        }
    }

    fn write(p: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        p.to_path_buf()
    }

    /// No knowledge base, so only directory tools are listed.
    fn no_kb() -> Config {
        let mut cfg = Config::builtin();
        cfg.kb.sources.insert("x".into(), KbSource { url: Some("http://x".into()), enabled: false, ..KbSource::default() });
        cfg
    }

    fn with_kb() -> Config {
        let mut cfg = Config::builtin();
        cfg.kb.sources.insert("x".into(), KbSource { url: Some("http://x".into()), ..KbSource::default() });
        cfg
    }

    const DB: &str = "---\ndescription: Query the dev database.\nrun: ./db-query.sh\nusage: '\"<sql>\"'\nreadonly: true\n---\nRuns one SQL statement.\n";
    const DEPLOY: &str = "---\ndescription: Deploy to dev.\nrun: [make, deploy]\n---\n";

    fn names(f: &Found) -> Vec<&str> {
        f.tools.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn kb_is_listed_only_with_an_enabled_source() {
        let d = Dirs::new();
        assert_eq!(names(&available(&d.layers(), &with_kb(), false)), ["kb"]);
        assert!(available(&d.layers(), &no_kb(), false).tools.is_empty());
        let mut off = with_kb();
        off.kb.enabled = false;
        assert!(available(&d.layers(), &off, false).tools.is_empty());
        let t =&available(&d.layers(), &with_kb(), true).tools[0];
        assert_eq!((t.usage.as_str(), t.readonly, &t.source), ("scarn kb \"<query>\"", true, &ToolSource::Builtin));
    }

    #[test]
    fn the_list_renders_each_tool_in_plain_text() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        let user = d.user_tool("deploy.md", DEPLOY);
        let f = available(&d.layers(), &with_kb(), false);
        assert_eq!(names(&f), ["kb", "db", "deploy"]);
        let out = render_list(&f.tools);
        assert!(!out.contains('\x1b'), "{out}");
        assert!(out.contains("kb  (built in)\n    the team's docs"), "{out}");
        assert!(out.contains("db  (.scarn/tools/db.md)\n    Query the dev database.\n    scarn tools run db \"<sql>\"\n"), "{out}");
        assert!(out.contains(&format!("deploy  ({})\n    Deploy to dev.\n    scarn tools run deploy\n", user.display())), "{out}");
        assert_eq!(render_list(&[]), "No tools. Add one as .scarn/tools/<name>.md (see the README, \"Tools\").\n");
    }

    #[test]
    fn one_tool_shows_its_block_read_only_and_body() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        d.repo_tool("deploy.md", DEPLOY);
        let f = available(&d.layers(), &no_kb(), false);
        let out = render_one(&f.tools, "db").unwrap();
        assert_eq!(out, "db  (.scarn/tools/db.md)\n    Query the dev database.\n    scarn tools run db \"<sql>\"\n\nread-only: yes\n\nRuns one SQL statement.\n");
        assert!(render_one(&f.tools, "deploy").unwrap().contains("read-only: no"));
        let e = render_one(&f.tools, "nope").unwrap_err().to_string();
        assert_eq!(e, "no tool `nope`; there are: db, deploy");
    }

    #[test]
    fn one_list_feeds_the_command_the_prompt_and_the_reminder() {
        let d = Dirs::new();
        let f = available(&d.layers(), &no_kb(), false);
        assert_eq!((prompt_block(&f.tools).unwrap(), reminder(&f.tools)), (String::new(), String::new()));
        d.repo_tool("db.md", DB);
        let f = available(&d.layers(), &with_kb(), false);
        assert!(render_list(&f.tools).contains("db  (.scarn/tools/db.md)"));
        let block = prompt_block(&f.tools).unwrap();
        assert!(block.contains("## Tools scarn provides"), "{block}");
        assert!(block.contains("- `scarn kb \"<query>\"`: the team's docs"), "{block}");
        assert!(block.contains("- `scarn tools run db \"<sql>\"`: Query the dev database."), "{block}");
        assert!(!block.contains("Runs one SQL statement"), "the body never goes in a prompt");
        assert_eq!(reminder(&f.tools), "scarn tools you can run: scarn kb, scarn tools run db. Details: scarn tools <name>.");
    }

    #[test]
    fn repo_tools_win_and_other_files_are_ignored() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        d.user_tool("db.md", "---\ndescription: The user's own.\nrun: x\n---\n");
        d.user_tool("other.md", "---\ndescription: Other.\nrun: x\n---\n");
        d.repo_tool("db-query.sh", "echo hi\n");
        d.repo_tool("notes.txt", "x");
        d.repo_tool("sub/inner.md", DEPLOY);
        std::fs::create_dir_all(d.repo.path().join(".scarn/tools/dir.md")).unwrap();
        let f = available(&d.layers(), &no_kb(), false);
        assert_eq!(names(&f), ["db", "other"]);
        assert_eq!(f.tools[0].description, "Query the dev database.");
        assert!(matches!(f.tools[0].source, ToolSource::Repo(_)));
        assert!(matches!(f.tools[1].source, ToolSource::User(_)));
        assert!(f.warnings.is_empty(), "{:?}", f.warnings);
    }

    #[test]
    fn broken_tool_files_are_skipped_with_a_warning_naming_them() {
        let cases = [
            ("nofront.md", "description: x\nrun: y\n", "no frontmatter"),
            ("badyaml.md", "---\ndescription: [x\nrun: y\n---\n", "frontmatter:"),
            ("nodesc.md", "---\nrun: y\n---\n", "missing field `description`"),
            ("emptydesc.md", "---\ndescription: '  '\nrun: y\n---\n", "`description` is empty"),
            ("norun.md", "---\ndescription: x\n---\n", "missing field `run`"),
            ("emptyrun.md", "---\ndescription: x\nrun: ''\n---\n", "`run` is empty"),
            ("emptyargv.md", "---\ndescription: x\nrun: []\n---\n", "`run` is empty"),
            ("unknown.md", "---\ndescription: x\nrun: y\nshell: true\n---\n", "unknown field `shell`"),
            ("Bad Name.md", "---\ndescription: x\nrun: y\n---\n", "isn't a tool name"),
            ("_x.md", "---\ndescription: x\nrun: y\n---\n", "isn't a tool name"),
            ("kb.md", "---\ndescription: x\nrun: y\n---\n", "`kb` is reserved"),
            ("run.md", "---\ndescription: x\nrun: y\n---\n", "`run` is reserved"),
            ("mem.md", "---\ndescription: x\nrun: y\n---\n", "`mem` is reserved"),
        ];
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        for (file, text, _) in cases {
            d.repo_tool(file, text);
        }
        let f = available(&d.layers(), &no_kb(), false);
        assert_eq!(names(&f), ["db"]);
        assert_eq!(f.warnings.len(), cases.len(), "{:#?}", f.warnings);
        for (file, _, why) in cases {
            let path = d.repo.path().join(".scarn/tools").join(file).display().to_string();
            assert!(f.warnings.iter().any(|w| w.starts_with(&format!("{path}: ")) && w.contains(why)), "{file}: {why} not in {:#?}", f.warnings);
        }
    }

    #[test]
    fn a_broken_repo_file_falls_back_to_the_users() {
        let d = Dirs::new();
        let bad = d.repo_tool("db.md", "---\ndescription: x\n---\n");
        d.user_tool("db.md", DB);
        let f = available(&d.layers(), &no_kb(), false);
        assert_eq!(names(&f), ["db"]);
        assert!(matches!(f.tools[0].source, ToolSource::User(_)));
        assert_eq!(f.warnings, [format!("{}: frontmatter: missing field `run`", bad.display())]);
    }

    #[test]
    fn doctor_check_reports_every_broken_file_shadowed_ones_too() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        let shadowed = d.user_tool("db.md", "---\ndescription: x\n---\n");
        let bad = d.repo_tool("kb.md", DB);
        let problems = check(&d.layers());
        let files: Vec<&str> = problems.iter().map(|p| p.file.as_str()).collect();
        assert_eq!(files, [bad.display().to_string(), shadowed.display().to_string()]);
    }

    #[test]
    fn read_only_lists_only_readonly_tools() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        d.repo_tool("deploy.md", DEPLOY);
        assert_eq!(names(&available(&d.layers(), &with_kb(), true)), ["kb", "db"]);
        let block = prompt_block(&available(&d.layers(), &with_kb(), true).tools).unwrap();
        assert!(block.contains("scarn tools run db") && !block.contains("deploy"), "{block}");
        assert_eq!(names(&available(&d.layers(), &with_kb(), false)), ["kb", "db", "deploy"]);
    }

    #[test]
    fn a_read_only_run_refuses_a_writing_tool() {
        let d = Dirs::new();
        d.repo_tool("deploy.md", DEPLOY);
        let f = available(&d.layers(), &no_kb(), false);
        let e = run(&f.tools, "deploy", &[], d.repo.path(), true).unwrap_err();
        let r = e.downcast_ref::<Refused>().expect("refused");
        assert_eq!(r.to_string(), "deploy can change things, so it isn't run in a read-only step");
        // A readonly tool still runs in a read-only step.
        d.repo_tool("look.md", "---\ndescription: Look.\nrun: [sh, -c, 'exit 4']\nreadonly: true\n---\n");
        let f = available(&d.layers(), &no_kb(), false);
        assert_eq!(run(&f.tools, "look", &[], d.repo.path(), true).unwrap(), 4);
    }

    #[test]
    fn read_only_claude_may_run_scarn_tools_and_kb() {
        let ro = Config::builtin().agents["claude"].readonly_args.clone().unwrap();
        let allowed = &ro[ro.iter().position(|a| a == "--allowedTools").unwrap() + 1];
        assert!(allowed.split(',').any(|a| a == "Bash(scarn tools:*)") && allowed.split(',').any(|a| a == "Bash(scarn kb:*)") && allowed.split(',').any(|a| a == "Bash(scarn mem:*)"), "{allowed}");
        assert!(ro.windows(2).any(|w| w == ["--disallowedTools", "mcp__raggamuffin"]), "{ro:?}");
        let example = include_str!("../scarn.example.toml");
        let line = example.lines().find(|l| l.starts_with("readonly_args = [\"-p\"")).unwrap();
        assert!(line.contains(&format!("\"{allowed}\"")), "{line}");
    }

    #[test]
    fn mem_is_listed_once_the_project_has_stored_chats() {
        let d = Dirs::new();
        assert!(available(&d.layers(), &no_kb(), false).tools.is_empty(), "no chats yet");
        let mut db = crate::db::Db::open().unwrap();
        let c = db.chat(d.repo.path(), &d.repo.path().join("chat")).unwrap();
        assert!(available(&d.layers(), &no_kb(), false).tools.is_empty(), "a chat with no turns");
        db.add_turns(c, &[crate::db::NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }]).unwrap();
        let f = available(&d.layers(), &with_kb(), true);
        assert_eq!(names(&f), ["kb", "mem"], "built in, readonly");
        assert_eq!((f.tools[1].usage.as_str(), &f.tools[1].source), ("scarn mem \"<query>\"", &ToolSource::Builtin));
        assert_eq!(reminder(&f.tools), "scarn tools you can run: scarn kb, scarn mem. Details: scarn tools <name>.");
        assert!(prompt_block(&f.tools).unwrap().contains("- `scarn mem \"<query>\"`: earlier chats in this project"));
        assert_eq!(run(&f.tools, "mem", &[], d.repo.path(), false).unwrap_err().to_string(), "mem is built in: run scarn mem \"<query>\"");
        let other = Dirs::new();
        assert!(available(&other.layers(), &no_kb(), false).tools.is_empty(), "another project's chats don't count");
    }

    #[test]
    fn without_mem_the_other_tools_stay_and_nothing_warns() {
        let d = Dirs::new();
        d.repo_tool("db.md", DB);
        let no_repo = Layers { repo: None, global: Some(d.user.path().to_path_buf()) };
        let f = available(&no_repo, &with_kb(), false);
        assert_eq!((names(&f), f.warnings.len()), (vec!["kb"], 0), "no repo: no mem");
        // A store that can't be opened (a folder where the file should be) has no chats.
        let store = d.user.path().join("scarn.db");
        std::fs::create_dir_all(&store).unwrap();
        assert!(!has_chats_in(&store, d.repo.path()));
        let f = available(&d.layers(), &with_kb(), false);
        assert_eq!((names(&f), f.warnings.len()), (vec!["kb", "db"], 0));
    }

    #[test]
    fn kb_and_unknown_tools_are_errors() {
        let d = Dirs::new();
        let f = available(&d.layers(), &with_kb(), false);
        assert_eq!(run(&f.tools, "kb", &[], d.repo.path(), false).unwrap_err().to_string(), "kb is built in: run scarn kb \"<query>\"");
        assert!(run(&f.tools, "nope", &[], d.repo.path(), false).unwrap_err().to_string().contains("no tool `nope`"));
    }

    #[cfg(unix)]
    #[test]
    fn runs_the_tool_with_the_agents_args_in_the_git_root() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dirs::new();
        let tool = d.user_tool("echo.md", "---\ndescription: Echo.\nrun: [./echo.sh, --first]\n---\n");
        let dir = tool.parent().unwrap();
        // `./echo.sh` is the tool file's neighbour, not a file in the cwd.
        let script = write(
            &dir.join("echo.sh"),
            "#!/bin/sh\nfor a in \"$@\"; do echo \"arg:$a\"; done > \"$SCARN_TOOL_DIR/out\"\npwd >> \"$SCARN_TOOL_DIR/out\"\necho \"dir:$SCARN_TOOL_DIR\" >> \"$SCARN_TOOL_DIR/out\"\nexit 3\n",
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let f = available(&d.layers(), &no_kb(), false);
        let args: Vec<String> = ["-x", "a b", "--flag"].map(String::from).to_vec();
        let root = d.repo.path().canonicalize().unwrap();
        assert_eq!(run(&f.tools, "echo", &args, &root, false).unwrap(), 3);
        let out = std::fs::read_to_string(dir.join("out")).unwrap();
        assert_eq!(out, format!("arg:--first\narg:-x\narg:a b\narg:--flag\n{}\ndir:{}\n", root.display(), dir.display()));
    }

    #[test]
    fn a_program_that_cant_start_names_the_tool() {
        let d = Dirs::new();
        d.repo_tool("gone.md", "---\ndescription: Gone.\nrun: ./missing.sh\n---\n");
        let f = available(&d.layers(), &no_kb(), false);
        let e = format!("{:#}", run(&f.tools, "gone", &[], d.repo.path(), false).unwrap_err());
        assert!(e.starts_with("tool `gone`: couldn't start ") && e.contains("missing.sh"), "{e}");
    }
}
