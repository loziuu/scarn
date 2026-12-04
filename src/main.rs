//! scarn: the gangbang workflow as a harness, with any coding agent
//! plugged into any step.

mod agent;
mod chat;
mod config;
mod db;
mod git;
mod kb;
mod prompt;
mod report;
mod results;
mod state;
mod thread;
mod tools;
mod ui;
mod workflow;

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use config::Config;
use state::{Pos, State};
use workflow::defs::{self, Layers};
use ui::{BOLD, DIM, GREEN, RED, RESET};

#[derive(Parser)]
#[command(
    version,
    about = "Chat with the coding agent of your choice, and run requests through profile → triage → design/diagnose → build loop → final check → acceptance, with any agent on any step",
    after_help = "\
Without a command, scarn opens the chat with `[steps] chat` (else `default_agent`).
In the chat:
  /run <request>   start the workflow, with the conversation as its context
  /resume [slug]   continue unfinished work
  /work            every workflow with its tokens and cost: resume, rename or delete one
  /list, /doctor   what `scarn list` and `scarn doctor` print
  /agent [name]    list the agents, or switch
  /kb <query>      attach knowledge-base sources to the next message; /kb on|off for every message
  /compact [focus] the agent summarizes the conversation, the summary replaces it
  /clear           clear the window and forget the conversation
  /help, /quit (save, discard or stay)
In the dashboard chat, `↑↓` recall sent prompts and `PgUp`/`PgDn` scroll. The chat stays open
while a workflow runs (read-only): `c` opens a chat pane, Ctrl-W switches between chat and workflow. Chats are saved in ~/.scarn/work/<project>/chats/.
In the workflow view, `f` moves focus (agent → tabs → pipeline), `1`-`4` pick a tab (the Log tab is
gone: its messages head the State tab). With the pipeline focused, `↑↓` pick a step and show its
newest run; `[`/`]` older/newer run, `i` its prompt or output, `Esc`/`End` back to live.
Mouse in the dashboard: drag copies text from one pane (OSC 52; tmux needs `set -g set-clipboard on`),
click focuses a pane or picks a pipeline row, the wheel scrolls it. Shift/Option-drag selects natively;
`[ui.dashboard] mouse = false` turns it off."
)]
struct Cli {
    /// Repository to work in (default: the current directory).
    #[arg(short = 'C', long, global = true)]
    dir: Option<PathBuf>,
    /// Interface for run/resume: the full-screen dashboard, or simple line
    /// output. Overrides `ui.mode` in the config (default: dashboard on a
    /// terminal, simple in pipes).
    #[arg(long, global = true, env = "SCARN_UI", value_enum)]
    ui: Option<ui::Mode>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Chat with an agent (what plain `scarn` does); `/run` starts the workflow.
    Chat {
        /// Agent to talk to (default: `[steps] chat`, else `default_agent`).
        #[arg(long)]
        agent: Option<String>,
    },
    /// Start a new request.
    Run {
        /// What to build or fix.
        #[arg(required = true, num_args = 1..)]
        request: Vec<String>,
    },
    /// Continue unfinished work (asks which, if no slug is given).
    Resume { slug: Option<String> },
    /// List this project's work.
    List,
    /// Abandon a piece of work: deletes its state and reports, keeps code changes.
    Drop { slug: String },
    /// Rename a piece of work (the name is slugified); resume it by the new name.
    Rename {
        slug: String,
        #[arg(required = true, num_args = 1..)]
        name: Vec<String>,
    },
    /// Search the knowledge base the way the harness does.
    Kb {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(short = 'k', long)]
        top_k: Option<usize>,
    },
    /// Search this project's earlier chats: the best-matching turns, whole.
    Mem {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// How many turns to print (at least 1).
        #[arg(short = 'n', long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
        limit: u32,
    },
    /// List the tools scarn tells agents about, show one, or run one.
    #[command(args_conflicts_with_subcommands = true)]
    Tools {
        #[command(subcommand)]
        run: Option<ToolsCmd>,
        /// Show this tool's details.
        name: Option<String>,
    },
    /// Write the default configuration to ~/.config/scarn/config.toml.
    Init,
    /// Check git, config, agents and the knowledge base.
    Doctor,
    /// Print the effective configuration, a prompt template, a step file or a workflow file.
    Config {
        /// Print this built-in prompt template instead (e.g. triage.md).
        #[arg(long, conflicts_with_all = ["step", "workflow"])]
        prompt: Option<String>,
        /// Print the step file that wins for this name (e.g. review), and where it comes from.
        #[arg(long, conflicts_with = "workflow")]
        step: Option<String>,
        /// Print the workflow file that wins for this name (e.g. bug), and where it comes from.
        #[arg(long)]
        workflow: Option<String>,
    },
}

#[derive(Subcommand)]
enum ToolsCmd {
    /// Run a tool from .scarn/tools/ or ~/.config/scarn/tools/; the arguments go to it unchanged.
    Run {
        /// The tool's name, then its arguments. One list, so scarn's own
        /// flags (`-C`) after the name are the tool's too.
        #[arg(required = true, value_name = "NAME [ARGS]", trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
}

fn main() {
    if let Err(e) = real_main() {
        // A writing tool in a read-only run (docs/tools.md TL8).
        if let Some(r) = e.downcast_ref::<tools::Refused>() {
            eprintln!("{r}");
            std::process::exit(2);
        }
        eprintln!("{RED}error:{RESET} {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let cwd = match cli.dir {
        Some(d) => d,
        None => std::env::current_dir()?,
    };
    let ui_cfg = || -> Result<config::UiConfig> { Ok(Config::load(git::root(&cwd).ok().as_deref())?.ui) };
    match cli.cmd.unwrap_or(Cmd::Chat { agent: None }) {
        Cmd::Chat { agent } => chat_session(&cwd, cli.ui, agent),
        Cmd::Run { request } => interactive(cli.ui, ui_cfg()?, || run(&cwd, request.join(" "))),
        Cmd::Resume { slug } => interactive(cli.ui, ui_cfg()?, || resume(&cwd, slug)),
        Cmd::List => list(&cwd),
        Cmd::Drop { slug } => drop_work(&cwd, &slug),
        Cmd::Rename { slug, name } => rename_work(&cwd, &slug, &name.join(" ")),
        Cmd::Kb { query, top_k } => kb_search(&cwd, &query.join(" "), top_k),
        Cmd::Mem { query, limit } => mem_search(&cwd, &query.join(" "), limit),
        Cmd::Tools { run, name } => tools_cmd(&cwd, run, name),
        Cmd::Init => init(),
        Cmd::Doctor => doctor(&cwd),
        Cmd::Config { prompt, step, workflow } => show_config(&cwd, prompt, step, workflow),
    }
}

/// Runs `f` in the chosen frontend and always hands the terminal back,
/// whatever happens.
fn interactive(
    flag: Option<ui::Mode>,
    cfg: config::UiConfig,
    f: impl FnOnce() -> Result<Option<(workflow::Outcome, String)>>,
) -> Result<()> {
    ui::init(ui::resolve_mode(flag, &cfg), &cfg)?;
    let r = f();
    match &r {
        Ok(Some((workflow::Outcome::Done, slug))) => ui::finish(
            &format!("{GREEN}{BOLD}Done:{RESET} {slug}. Commit and open the PR when you're ready; scarn never commits."),
            true,
        ),
        Ok(Some((workflow::Outcome::Paused, slug))) => {
            ui::finish(&format!("Paused. Continue with: {BOLD}scarn resume {slug}{RESET}"), false)
        }
        Ok(None) => ui::finish("Nothing to do.", false),
        // Ctrl-C at a question before the work had a state to save.
        Err(e) if e.is::<ui::Paused>() => {
            ui::finish("Stopped before the work started; nothing was saved.", false);
            return Ok(());
        }
        Err(e) => ui::finish(&format!("{RED}Stopped:{RESET} {e:#}"), false),
    }
    r.map(|_| ()).map_err(|e| anyhow::anyhow!("{e:#}").context("scarn stopped"))
}

fn run(cwd: &Path, request: String) -> Result<Option<(workflow::Outcome, String)>> {
    let cfg = Config::load(Some(&git::root(cwd)?))?;
    let Some((cfg, st)) = prepare_new(cwd, cfg, request, String::new())? else { return Ok(None) };
    let slug = st.slug.clone();
    Ok(Some((workflow::Engine::new(cfg, st).run()?, slug)))
}

fn resume(cwd: &Path, slug: Option<String>) -> Result<Option<(workflow::Outcome, String)>> {
    let cfg = Config::load(Some(&git::root(cwd)?))?;
    let Some((cfg, st)) = prepare_resume(cwd, cfg, slug)? else { return Ok(None) };
    let slug = st.slug.clone();
    Ok(Some((workflow::Engine::new(cfg, st).run()?, slug)))
}

/// A new piece of work, ready for the engine; None if the user backed out.
fn prepare_new(cwd: &Path, cfg: Config, request: String, chat_context: String) -> Result<Option<(Config, State)>> {
    let root = git::root(cwd)?;
    for s in State::list(&root).iter().filter(|s| !s.is_done()) {
        if s.request.eq_ignore_ascii_case(&request) {
            bail!("this request is already open as `{}`: scarn resume {}", s.slug, s.slug);
        }
    }

    let mut excluded = vec![];
    let dirty = git::dirty(&root)?;
    if !dirty.is_empty() {
        let body = format!(
            "The work's scope is everything that changes from now on. These files changed before it:\n\n{}",
            dirty.iter().map(|d| format!("  {d}")).collect::<Vec<_>>().join("\n")
        );
        match ui::choose_in(
            "The working tree isn't clean",
            &body,
            &["Aren't this work's: leave them out (excluded)", "Are part of this work", "Abort: I'll commit or stash them first"],
        )? {
            0 => excluded = dirty,
            1 => {}
            _ => return Ok(None),
        }
    }
    let start = git::head(&root)?;

    let base = state::slugify(&request);
    let mut slug = base.clone();
    let mut n = 2;
    while state::slug_dir(&root, &slug).exists() {
        slug = format!("{base}-{n}");
        n += 1;
    }
    let mut st = State {
        slug,
        request,
        project: root,
        created: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        start,
        round: 1,
        excluded,
        at: Pos::Profile,
        chat_context,
        ..Default::default()
    };
    st.log.push(format!("{} r1p0: started at {}", st.created, &st.start[..10]));
    st.save()?;
    ui::info(&format!("work: {} ({})", st.slug, st.dir().display()));
    Ok(Some((cfg, st)))
}

/// Unfinished work, ready for the engine; None if the user backed out.
fn prepare_resume(cwd: &Path, cfg: Config, slug: Option<String>) -> Result<Option<(Config, State)>> {
    let root = git::root(cwd)?;
    let open: Vec<State> = State::list(&root).into_iter().filter(|s| !s.is_done()).collect();
    let mut st = match slug {
        Some(s) => State::load(&state::slug_dir(&root, &s)).with_context(|| format!("no work named `{s}` here"))?,
        None if open.is_empty() => bail!("nothing unfinished in {}", root.display()),
        None => {
            let labels: Vec<String> = open.iter().map(|s| format!("{} ({}, {}, round {})", s.slug, s.workflow_name(), s.position(), s.round)).collect();
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            open.into_iter().nth(ui::choose("Resume which?", &refs)?).unwrap()
        }
    };
    if st.is_done() {
        bail!("`{}` is finished. Start a new request instead.", st.slug);
    }
    // The excluded list was taken when the work started; paths the repo has
    // ignored since (a build folder added to .gitignore) don't belong in it.
    let ignored = git::ignored(&root, &st.excluded)?;
    if !ignored.is_empty() {
        st.excluded.retain(|p| !ignored.contains(p));
        ui::info(&format!("{} excluded path(s) are now gitignored and were dropped from the list", ignored.len()));
    }
    // Work saved before workflows existed (D11).
    if st.legacy.is_some() {
        defs::migrate(&mut st, &Layers::new(Some(&root)), &cfg)?;
        ui::info(&format!("`{}` was saved by an older scarn: it continues in workflow `{}` at {}", st.slug, st.workflow_name(), st.position()));
    }
    if !git::is_ancestor(&root, &st.start) {
        ui::warn(&format!("Start commit {} is no longer an ancestor of HEAD (rebased?).", &st.start[..10]));
        let c = ui::ask("Commit the work started from (empty to abort):")?;
        if c.is_empty() {
            return Ok(None);
        }
        st.start = git::git(&root, &["rev-parse", &c])?;
        st.reviewed = None;
    }
    ui::step(&format!("resuming {} at {} (round {}, pass {})", st.slug, st.position(), st.round, st.build_pass));
    if let Some(l) = st.log.last() {
        ui::info(&format!("last: {l}"));
    }
    Ok(Some((cfg, st)))
}

/// The chat: its own thread reads what the user types; this one runs the
/// workflows it asks for, while the chat carries on next to them.
fn chat_session(cwd: &Path, flag: Option<ui::Mode>, agent: Option<String>) -> Result<()> {
    let root = git::root(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cfg = Config::load(Some(&root))?;
    ui::init(ui::resolve_mode(flag, &cfg.ui), &cfg.ui)?;
    // Read once; the chat's changes go here and the workflows read them.
    let live = config::Live::new(cfg);
    let session = match chat::ChatSession::new(root.clone(), live.clone(), agent) {
        Ok(s) => s,
        Err(e) => {
            ui::close("");
            return Err(e);
        }
    };
    let shared = Arc::new(chat::Shared::default());
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let chat_thread = {
        let shared = shared.clone();
        std::thread::Builder::new().name("chat".into()).spawn(move || chat::chat_loop(session, shared, cmd_tx, done_rx))?
    };
    for cmd in cmd_rx {
        ui::workflow_active(true);
        let prepared = match cmd {
            chat::Command::Quit => break,
            chat::Command::Run { request, context } => prepare_new(&root, live.get(), request, context),
            chat::Command::Resume(slug) => prepare_resume(&root, live.get(), slug),
        };
        let msg = match prepared {
            Ok(None) => "The workflow didn't start.".to_string(),
            Err(e) if e.is::<ui::Paused>() => "The workflow didn't start.".to_string(),
            Err(e) => format!("Couldn't start the workflow: {e:#}"),
            Ok(Some((cfg, st))) => {
                let slug = st.slug.clone();
                *shared.work.lock().unwrap() = Some(chat::ActiveWork { slug: slug.clone(), state_md: st.md_path(), dir: st.dir() });
                let r = workflow::Engine::new(cfg, st).live(live.clone()).run();
                *shared.work.lock().unwrap() = None;
                match r {
                    Ok(workflow::Outcome::Done) => format!("Workflow `{slug}` is done. Commit and open the PR when you're ready; scarn never commits."),
                    Ok(workflow::Outcome::Paused) => format!("Workflow `{slug}` paused. `/resume {slug}` continues it."),
                    Err(e) => format!("Workflow `{slug}` stopped: {e:#}. `/resume {slug}` tries again."),
                }
            }
        };
        ui::workflow_active(false);
        ui::chat_message("system", "scarn", &msg);
        let _ = done_tx.send(msg);
    }
    ui::close("Bye.");
    let _ = chat_thread.join();
    Ok(())
}

fn list(cwd: &Path) -> Result<()> {
    println!("{}", report::list(&git::root(cwd)?));
    Ok(())
}

fn drop_work(cwd: &std::path::Path, slug: &str) -> Result<()> {
    let root = git::root(cwd)?;
    let dir = state::slug_dir(&root, slug);
    let st = State::load(&dir).with_context(|| format!("no work named `{slug}` here"))?;
    for l in st.log.iter().rev().take(5).collect::<Vec<_>>().into_iter().rev() {
        println!("  {l}");
    }
    if !ui::confirm(&format!("Drop `{slug}`? Its state and reports go; code changes stay."))? {
        return Ok(());
    }
    State::delete(&root, slug)?;
    println!("Dropped.");
    Ok(())
}

fn rename_work(cwd: &Path, slug: &str, name: &str) -> Result<()> {
    let new = State::rename(&git::root(cwd)?, slug, name)?;
    println!("Renamed `{slug}` to `{new}`. Continue it with: {BOLD}scarn resume {new}{RESET}");
    Ok(())
}

fn kb_search(cwd: &std::path::Path, query: &str, top_k: Option<usize>) -> Result<()> {
    let root = git::root(cwd).ok();
    let cfg = Config::load(root.as_deref())?;
    let Some(kbs) = kb::KnowledgeBases::build(&cfg.kb) else { bail!("no knowledge base is enabled in [kb.sources]") };
    let found = kbs.search(&[query.to_string()], top_k);
    for e in &found.failed {
        println!("{RED}unavailable{RESET} {e}");
    }
    if found.failed.len() == kbs.len() {
        bail!("no knowledge base answered");
    }
    for h in &found.hits {
        println!("{BOLD}{:.3}  {}{RESET}\n       {DIM}{}  ({}){RESET}", h.score, h.label, h.url, h.kb);
    }
    println!("\n{DIM}What a prompt would get:{RESET}\n{}", kb::prompt_block(&found.hits, cfg.kb.max_chars).chars().take(1500).collect::<String>());
    Ok(())
}

/// `scarn mem "<query>"`: plain text, its main reader is an agent.
fn mem_search(cwd: &Path, query: &str, limit: u32) -> Result<()> {
    let root = git::root(cwd).context("scarn mem searches a project's chats: run it inside a git repository")?;
    let hits = db::Db::open()?.search(&root, query, limit.into())?;
    print!("{}", render_hits(&hits));
    Ok(())
}

/// Each hit under a one-line header, its text whole.
fn render_hits(hits: &[db::Hit]) -> String {
    if hits.is_empty() {
        return "No turn of this project's chats matches.\n".into();
    }
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        let at = h.at.get(..16).unwrap_or(&h.at).replace('T', " ");
        let who = if h.role == "user" { "user".to_string() } else { format!("{} ({})", h.role, h.who) };
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!("--- {}. score {:.2} · {at} · chat {} turn {} · {who}\n", i + 1, h.score, h.chat_id, h.seq));
        out.push_str(h.text.trim_end());
        out.push('\n');
    }
    out
}

/// `scarn tools [name]` and `scarn tools run <name> [args…]`: plain text,
/// their main reader is an agent. Inside a read-only run (`SCARN_READONLY`)
/// only readonly tools are listed or run.
fn tools_cmd(cwd: &Path, sub: Option<ToolsCmd>, name: Option<String>) -> Result<()> {
    let root = git::root(cwd).ok();
    let cfg = Config::load(root.as_deref())?;
    let layers = Layers::new(root.as_deref());
    let readonly = tools::readonly_env();
    if let Some(ToolsCmd::Run { argv }) = sub {
        let (name, args) = argv.split_first().context("name a tool")?;
        let found = tools::available(&layers, &cfg, false);
        let code = tools::run(&found.tools, name, args, root.as_deref().unwrap_or(cwd), readonly)?;
        std::process::exit(code);
    }
    let found = tools::available(&layers, &cfg, readonly);
    for w in &found.warnings {
        eprintln!("warning: {w}");
    }
    match name {
        Some(n) => print!("{}", tools::render_one(&found.tools, &n)?),
        None => print!("{}", tools::render_list(&found.tools)),
    }
    Ok(())
}

/// `scarn init`: only the user config, read nothing (a broken repo config
/// doesn't stop it), never overwrite.
fn init() -> Result<()> {
    let path = config::init(&config::config_dir())?;
    println!("Wrote {}. Edit it, or see scarn.example.toml for every key.", path.display());
    Ok(())
}

fn doctor(cwd: &Path) -> Result<()> {
    print!("{}", report::doctor(cwd)?);
    Ok(())
}

fn show_config(cwd: &std::path::Path, prompt: Option<String>, step: Option<String>, workflow: Option<String>) -> Result<()> {
    if let Some(p) = prompt {
        let t = prompt::embedded(&p).with_context(|| format!("no template {p}; there are: {}", prompt::names().collect::<Vec<_>>().join(", ")))?;
        print!("{t}");
        return Ok(());
    }
    let root = git::root(cwd).ok();
    if step.is_some() || workflow.is_some() {
        let (text, source) = lookup(&Layers::new(root.as_deref()), step.as_deref(), workflow.as_deref())?;
        // The source on stderr, so stdout can be redirected into a copy.
        eprintln!("{DIM}# {source}{RESET}");
        print!("{text}");
        return Ok(());
    }
    let cfg = Config::load(root.as_deref())?;
    print!("{}", toml::to_string_pretty(&cfg)?);
    Ok(())
}

/// The step or workflow file `scarn config --step/--workflow` prints.
fn lookup(layers: &Layers, step: Option<&str>, workflow: Option<&str>) -> Result<(String, defs::Source)> {
    match (step, workflow) {
        (Some(s), _) => layers.find_step(s)?.with_context(|| format!("no step `{s}`")),
        (None, Some(w)) => layers.find_workflow(w)?.with_context(|| format!("no workflow `{w}`")),
        (None, None) => bail!("name a step or a workflow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_lookup_prints_the_winning_file_and_its_source() {
        let repo = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let layers = Layers { repo: Some(repo.path().to_path_buf()), global: Some(global.path().to_path_buf()) };
        let (text, source) = lookup(&layers, Some("review"), None).unwrap();
        assert!(text.contains("result: review"));
        assert_eq!(source.to_string(), "shipped with scarn (steps/review.md)");
        std::fs::create_dir_all(global.path().join("workflows")).unwrap();
        let mine = global.path().join("workflows/bug.yaml");
        std::fs::write(&mine, "description: mine\nsteps: [implement]\n").unwrap();
        let (text, source) = lookup(&layers, None, Some("bug")).unwrap();
        assert_eq!((text.as_str(), source), ("description: mine\nsteps: [implement]\n", defs::Source::File(mine)));
        assert!(lookup(&layers, Some("nope"), None).unwrap_err().to_string().contains("no step `nope`"));
        assert!(lookup(&layers, None, Some("nope")).is_err());
    }

    #[test]
    fn tools_lists_shows_and_runs_with_the_args_unchanged() {
        let parse = |a: &[&str]| match Cli::try_parse_from(a).unwrap().cmd {
            Some(Cmd::Tools { run, name }) => (run.map(|ToolsCmd::Run { argv }| (argv[0].clone(), argv[1..].to_vec())), name),
            _ => panic!("not tools: {a:?}"),
        };
        assert_eq!(parse(&["scarn", "tools"]), (None, None));
        assert_eq!(parse(&["scarn", "tools", "db"]), (None, Some("db".into())));
        let (run, name) = parse(&["scarn", "tools", "run", "db", "-x", "a b", "--flag"]);
        assert_eq!((run, name), (Some(("db".into(), vec!["-x".into(), "a b".into(), "--flag".into()])), None));
        // `-C` after the tool's name is the tool's.
        let (run, _) = parse(&["scarn", "tools", "run", "db", "-C", "x"]);
        assert_eq!(run.unwrap().1, ["-C", "x"]);
        assert_eq!(Cli::try_parse_from(["scarn", "tools", "run", "db", "-C", "x"]).unwrap().dir, None, "not scarn's -C");
        assert_eq!(parse(&["scarn", "tools", "run", "db"]).0, Some(("db".into(), vec![])));
    }

    #[test]
    fn mem_takes_a_query_and_a_limit() {
        let parse = |a: &[&str]| match Cli::try_parse_from(a).unwrap().cmd {
            Some(Cmd::Mem { query, limit }) => (query, limit),
            _ => panic!("not mem: {a:?}"),
        };
        assert_eq!(parse(&["scarn", "mem", "cursor", "pagination"]), (vec!["cursor".into(), "pagination".into()], 5));
        assert_eq!(parse(&["scarn", "mem", "-n", "2", "cursor"]).1, 2);
        assert!(Cli::try_parse_from(["scarn", "mem"]).is_err(), "a query is required");
        assert_eq!(parse(&["scarn", "mem", "-n", "1", "cursor"]).1, 1);
        for n in ["0", "-1", "x"] {
            assert!(Cli::try_parse_from(["scarn", "mem", "-n", n, "cursor"]).is_err(), "-n {n}");
        }
        assert_eq!(parse(&["scarn", "mem", "--", "--nocapture"]).0, vec!["--nocapture".to_string()], "a query starting with a dash, after --");
        assert_eq!(parse(&["scarn", "mem", "-n", "2", "--", "-x", "y"]), (vec!["-x".into(), "y".into()], 2));
    }

    #[test]
    fn mem_headers_take_any_time_whole_when_it_cant_be_cut() {
        let hit = |at: &str, text: &str| db::Hit { chat_id: 1, seq: 1, role: "user".into(), who: "you".into(), at: at.into(), text: text.into(), score: 1.0 };
        let header = |at: &str| render_hits(&[hit(at, "x")]).lines().next().unwrap().to_string();
        assert_eq!(header("then"), "--- 1. score 1.00 · then · chat 1 turn 1 · user", "shorter than 16 bytes");
        assert_eq!(header(""), "--- 1. score 1.00 ·  · chat 1 turn 1 · user");
        assert_eq!(header("2026-12-04T10:0ż5"), "--- 1. score 1.00 · 2026-12-04 10:0ż5 · chat 1 turn 1 · user", "byte 16 inside a character");
        assert_eq!(header("ż026-12-04T10:00:05"), "--- 1. score 1.00 · ż026-12-04 10:0 · chat 1 turn 1 · user", "a multibyte character before a boundary at 16");
        assert_eq!(header("2026-12-04T10:00"), "--- 1. score 1.00 · 2026-12-04 10:00 · chat 1 turn 1 · user", "exactly 16 bytes");
        for text in ["a\r\n", "a\n\n\n", "a \t\r\n\r\n", "a"] {
            assert_eq!(render_hits(&[hit("then", text)]).split_once('\n').unwrap().1, "a\n", "{text:?}");
        }
        let two = render_hits(&[hit("then", "a\r\n\r\n"), hit("then", "b\n\n")]);
        assert!(two.ends_with("\na\n\n--- 2. score 1.00 · then · chat 1 turn 1 · user\nb\n"), "{two}");
    }

    #[test]
    fn mem_prints_each_turn_whole_under_a_header() {
        let hit = |seq, role: &str, text: &str| db::Hit {
            chat_id: 7,
            seq,
            role: role.into(),
            who: if role == "user" { "you".into() } else { "claude".into() },
            at: "2026-12-04T10:00:05+01:00".into(),
            text: text.into(),
            score: 3.2189,
        };
        let out = render_hits(&[hit(2, "assistant", "line one\nline two\n"), hit(1, "user", "the question")]);
        assert_eq!(
            out,
            "--- 1. score 3.22 · 2026-12-04 10:00 · chat 7 turn 2 · assistant (claude)\nline one\nline two\n\n--- 2. score 3.22 · 2026-12-04 10:00 · chat 7 turn 1 · user\nthe question\n"
        );
        assert!(!out.contains('\x1b'));
        assert_eq!(render_hits(&[]), "No turn of this project's chats matches.\n");
    }

    #[test]
    fn init_takes_no_flags() {
        assert!(matches!(Cli::try_parse_from(["scarn", "init"]).unwrap().cmd, Some(Cmd::Init)));
        let err = Cli::try_parse_from(["scarn", "init", "--force"]).err().unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}
