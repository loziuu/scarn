//! scarn: the gangbang workflow as a harness, with any coding agent
//! plugged into any step.

mod agent;
mod chat;
mod config;
mod git;
mod kb;
mod prompt;
mod results;
mod state;
mod ui;
mod workflow;

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use config::{BUILTIN_STEPS, Config};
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
  /agent [name]    list the agents, or switch
  /kb <query>      attach knowledge-base sources to the next message; /kb on|off for every message
  /compact [focus] the agent summarizes the conversation, the summary replaces it
  /clear           clear the window and forget the conversation
  /help, /quit (save, discard or stay)
In the dashboard the chat stays open while a workflow runs (read-only): `c` opens a chat
pane, Ctrl-W switches between chat and workflow. Chats are saved in ~/.scarn/work/<project>/chats/."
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
    /// Search the knowledge base the way the harness does.
    Kb {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(short = 'k', long)]
        top_k: Option<usize>,
    },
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

fn main() {
    if let Err(e) = real_main() {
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
        Cmd::Kb { query, top_k } => kb_search(&cwd, &query.join(" "), top_k),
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
    let Some((cfg, st)) = prepare_new(cwd, request, String::new())? else { return Ok(None) };
    let slug = st.slug.clone();
    Ok(Some((workflow::Engine::new(cfg, st).run()?, slug)))
}

fn resume(cwd: &Path, slug: Option<String>) -> Result<Option<(workflow::Outcome, String)>> {
    let Some((cfg, st)) = prepare_resume(cwd, slug)? else { return Ok(None) };
    let slug = st.slug.clone();
    Ok(Some((workflow::Engine::new(cfg, st).run()?, slug)))
}

/// A new piece of work, ready for the engine; None if the user backed out.
fn prepare_new(cwd: &Path, request: String, chat_context: String) -> Result<Option<(Config, State)>> {
    let root = git::root(cwd)?;
    let cfg = Config::load(Some(&root))?;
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
fn prepare_resume(cwd: &Path, slug: Option<String>) -> Result<Option<(Config, State)>> {
    let root = git::root(cwd)?;
    let cfg = Config::load(Some(&root))?;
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
    let session = match chat::ChatSession::new(root.clone(), cfg, agent) {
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
            chat::Command::Run { request, context } => prepare_new(&root, request, context),
            chat::Command::Resume(slug) => prepare_resume(&root, slug),
        };
        let msg = match prepared {
            Ok(None) => "The workflow didn't start.".to_string(),
            Err(e) if e.is::<ui::Paused>() => "The workflow didn't start.".to_string(),
            Err(e) => format!("Couldn't start the workflow: {e:#}"),
            Ok(Some((cfg, st))) => {
                let slug = st.slug.clone();
                *shared.work.lock().unwrap() = Some(chat::ActiveWork { slug: slug.clone(), state_md: st.md_path(), dir: st.dir() });
                let r = workflow::Engine::new(cfg, st).run();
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
    let root = git::root(cwd)?;
    let all = State::list(&root);
    if all.is_empty() {
        println!("No work in {}.", root.display());
    }
    for s in all {
        println!(
            "{BOLD}{}{RESET}  {}  next: {}  round {} pass {}\n  {DIM}{}{RESET}",
            s.slug,
            s.workflow_name(),
            s.position(),
            s.round,
            s.build_pass,
            s.log.last().map(String::as_str).unwrap_or("")
        );
    }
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
    git::worktree_remove(&root, &dir.join("before"));
    std::fs::remove_dir_all(&dir)?;
    println!("Dropped.");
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

fn doctor(cwd: &std::path::Path) -> Result<()> {
    let ok = |b: bool| if b { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") };
    let root = git::root(cwd);
    println!("git root     {}", root.as_ref().map(|r| r.display().to_string()).unwrap_or_else(|e| format!("{RED}{e}{RESET}")));
    let cfg = Config::load(root.as_ref().ok().map(|p| p.as_path()))?;
    println!(
        "config       {}",
        if cfg.loaded_from.is_empty() { "built-in defaults".into() } else { cfg.loaded_from.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ") }
    );
    if let Ok(r) = &root {
        let p = cfg.profile_path(r);
        println!("profile      {} {}", p.display(), ok(p.exists()));
    }
    let layers = Layers::new(root.as_ref().ok().map(|p| p.as_path()));
    println!("\nsteps");
    let (workflows, _) = defs::load_all(&layers, &cfg);
    let mut shown: Vec<(String, Option<String>)> = BUILTIN_STEPS.iter().map(|s| (s.to_string(), None)).collect();
    for w in &workflows {
        for e in &w.entries {
            if !shown.iter().any(|(n, _)| *n == e.id) {
                shown.push((e.id.clone(), Some(e.agent.clone().unwrap_or_default())));
            }
        }
    }
    for (step, entry_agent) in &shown {
        let found = match entry_agent {
            None => cfg.agent_for(step),
            Some(a) => cfg.agent_named((!a.is_empty()).then_some(a.as_str())),
        };
        match found {
            Ok((name, a)) => println!("  {:<12} {:<10} {} {}", step, name, a.command, ok(agent::available(a))),
            Err(e) => println!("  {:<12} {RED}{e:#}{RESET}", step),
        }
    }
    println!("\nworkflows");
    for (name, source) in layers.workflows() {
        match workflows.iter().find(|w| w.name == name) {
            Some(w) => println!("  {:<12} {}\n  {:<12} {DIM}{source}{RESET}", name, w.route(), ""),
            None => println!("  {:<12} {RED}doesn't load{RESET} {DIM}{source}{RESET}", name),
        }
    }
    let problems = defs::check(&cfg, &layers);
    if problems.is_empty() {
        println!("  steps and workflows {}", ok(true));
    }
    for p in &problems {
        println!("  {RED}problem{RESET} {p}");
    }
    print!("\nknowledge base");
    if !cfg.kb.enabled {
        println!("  disabled");
    } else {
        println!("  injected into: {}", match &cfg.kb.steps {
            Some(l) => l.join(", "),
            None => "triage, and the steps whose frontmatter or entry sets `kb: true`".into(),
        });
        for (name, s) in cfg.kb.sources().iter().filter(|(_, s)| !s.enabled) {
            println!("  {:<12} {DIM}disabled ({}){RESET}", name, s.url.as_deref().unwrap_or_default());
        }
        for (name, what, health) in kb::KnowledgeBases::from_config(&cfg.kb).map(|k| k.health()).unwrap_or_default() {
            match health {
                Ok(()) => println!("  {:<12} {what} {}", name, ok(true)),
                Err(e) => println!("  {:<12} {RED}{e:#}{RESET}\n  {:<12} start it: raggamuffin serve (needs Qdrant)", name, ""),
            }
        }
    }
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
}
