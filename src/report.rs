//! What `scarn list` and `scarn doctor` print, and `/list` and `/doctor`
//! show in the chat. ANSI-coloured; the chat strips the colours.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;

use crate::agent::{self, Usage};
use crate::config::{BUILTIN_STEPS, Config};
use crate::git;
use crate::kb;
use crate::state::State;
use crate::tools;
use crate::ui::{BOLD, DIM, GREEN, RED, RESET, tokens};
use crate::workflow::defs::{self, Layers};

/// A report without its colours, for the chat. Line by line: `strip_ansi`
/// drops newlines too.
pub fn plain(report: &str) -> String {
    report.trim_end().lines().map(crate::ui::strip_ansi).collect::<Vec<_>>().join("\n")
}

/// This project's work, oldest first.
pub fn list(root: &Path) -> String {
    let all = State::list(root);
    if all.is_empty() {
        return format!("No work in {}.", root.display());
    }
    all.iter()
        .map(|s| {
            format!(
                "{BOLD}{}{RESET}  {}  next: {}  round {} pass {}  {}\n  {DIM}{}{RESET}",
                s.slug,
                s.workflow_name(),
                s.position(),
                s.round,
                s.build_pass,
                spend(&s.spent()),
                s.log.last().map(String::as_str).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn spend(u: &Usage) -> String {
    crate::ui::spent_line(u)
}

/// Where a work stands, for the workflows page: `done`, or the step it
/// continues at.
pub fn status(s: &State) -> String {
    if s.is_done() { "done".into() } else { format!("at {}", s.position()) }
}

/// The workflows page's rows, one per work, in columns that need no header:
/// `fix-login  at review  bug  $1.23  340.2k tok  2026-11-30 14:02`.
pub fn work_rows(all: &[(State, Usage)]) -> Vec<String> {
    const MAX_SLUG: usize = 40;
    let cut = |s: &str| if s.chars().count() > MAX_SLUG { format!("{}…", s.chars().take(MAX_SLUG - 1).collect::<String>()) } else { s.to_string() };
    let width = |f: &dyn Fn(&(State, Usage)) -> String| all.iter().map(|w| f(w).chars().count()).max().unwrap_or(0);
    let slug = |(s, _): &(State, Usage)| cut(&s.slug);
    let at = |(s, _): &(State, Usage)| status(s);
    let flow = |(s, _): &(State, Usage)| s.workflow_name().to_string();
    let cost = |(_, u): &(State, Usage)| crate::ui::money(u);
    let tok = |(_, u): &(State, Usage)| format!("{} tok", tokens(u.tokens()));
    let (ws, wa, wf, wc, wt) = (width(&slug), width(&at), width(&flow), width(&cost), width(&tok));
    all.iter()
        .map(|w| format!("{:<ws$}  {:<wa$}  {:<wf$}  {:>wc$}  {:>wt$}  {}", slug(w), at(w), flow(w), cost(w), tok(w), w.0.created))
        .collect()
}

/// A work's details, above the page's actions for it.
pub fn work_details(s: &State, u: &Usage) -> String {
    format!(
        "{}\n\nWorkflow  {}\nStatus    {}, round {} pass {}\nStarted   {}\nSpent     {}, {} tokens ({} in, {} cache write, {} cache read, {} out)\nLast      {}",
        s.request,
        s.workflow_name(),
        status(s),
        s.round,
        s.build_pass,
        s.created,
        crate::ui::money(u),
        tokens(u.tokens()),
        tokens(u.input),
        tokens(u.cache_write),
        tokens(u.cache_read),
        tokens(u.output),
        s.log.last().map(String::as_str).unwrap_or("-")
    )
}

/// Git, config, the agent of every step, workflows, tools and knowledge bases.
pub fn doctor(cwd: &Path) -> Result<String> {
    let mut o = String::new();
    let ok = |b: bool| if b { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") };
    let root = git::root(cwd);
    let _ = writeln!(o, "git root     {}", root.as_ref().map(|r| r.display().to_string()).unwrap_or_else(|e| format!("{RED}{e}{RESET}")));
    let cfg = Config::load(root.as_ref().ok().map(|p| p.as_path()))?;
    let _ = writeln!(
        o,
        "config       {}",
        if cfg.loaded_from.is_empty() { "built-in defaults".into() } else { cfg.loaded_from.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ") }
    );
    if let Ok(r) = &root {
        let p = cfg.profile_path(r);
        let _ = writeln!(o, "profile      {} {}", p.display(), ok(p.exists()));
    }
    let layers = Layers::new(root.as_ref().ok().map(|p| p.as_path()));
    let _ = writeln!(o, "\nsteps");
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
        let _ = match found {
            Ok((name, a)) => writeln!(o, "  {:<12} {:<10} {} {}", step, name, a.command, ok(agent::available(a))),
            Err(e) => writeln!(o, "  {:<12} {RED}{e:#}{RESET}", step),
        };
    }
    let _ = writeln!(o, "\nworkflows");
    for (name, source) in layers.workflows() {
        let _ = match workflows.iter().find(|w| w.name == name) {
            Some(w) => writeln!(o, "  {:<12} {}\n  {:<12} {DIM}{source}{RESET}", name, w.route(), ""),
            None => writeln!(o, "  {:<12} {RED}doesn't load{RESET} {DIM}{source}{RESET}", name),
        };
    }
    let problems = defs::check(&cfg, &layers);
    if problems.is_empty() {
        let _ = writeln!(o, "  steps and workflows {}", ok(true));
    }
    for p in &problems {
        let _ = writeln!(o, "  {RED}problem{RESET} {p}");
    }
    // Tool files: every broken one, shadowed ones too (docs/tools.md TL4).
    let _ = writeln!(o, "\ntools");
    for t in &tools::available(&layers, &cfg, false).tools {
        let _ = writeln!(o, "  {:<12} {DIM}{}{RESET}", t.name, t.source);
    }
    for p in tools::check(&layers) {
        let _ = writeln!(o, "  {RED}problem{RESET} {p}");
    }
    let _ = write!(o, "\nknowledge base");
    if !cfg.kb.enabled {
        let _ = writeln!(o, "  disabled");
    } else {
        let _ = writeln!(o, "  injected into: {}", match &cfg.kb.steps {
            Some(l) => l.join(", "),
            None => "triage, and the steps whose frontmatter or entry sets `kb: true`".into(),
        });
        for (name, s) in cfg.kb.sources().iter().filter(|(_, s)| !s.enabled) {
            let _ = writeln!(o, "  {:<12} {DIM}disabled ({}){RESET}", name, s.url.as_deref().unwrap_or_default());
        }
        for (name, what, health) in kb::KnowledgeBases::from_config(&cfg.kb).map(|k| k.health()).unwrap_or_default() {
            let _ = match health {
                Ok(()) => writeln!(o, "  {:<12} {what} {}", name, ok(true)),
                Err(e) => writeln!(o, "  {:<12} {RED}{e:#}{RESET}\n  {:<12} start it: raggamuffin serve (needs Qdrant)", name, ""),
            };
        }
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_with_both_agents_shows_both_units_in_rows_and_details() {
        let st = State { slug: "mixed".into(), created: "2026-11-30 14:02".into(), ..Default::default() };
        let u = Usage { cost: 0.42, credits: 12.4, output: 100, ..Default::default() };
        let rows = work_rows(&[(st.clone(), u)]);
        assert!(rows[0].contains("$0.42 + 12.4 AIC"), "{rows:?}");
        assert!(work_details(&st, &u).contains("\nSpent     $0.42 + 12.4 AIC"));
        let copilot_only = Usage { credits: 2.0, ..Default::default() };
        assert!(work_rows(&[(st, copilot_only)])[0].contains("2.0 AIC"));
    }

    #[test]
    fn work_rows_line_up_without_a_header() {
        let st = |slug: &str, done: bool| State {
            slug: slug.into(),
            created: "2026-11-30 14:02".into(),
            at: if done { crate::state::Pos::Done } else { crate::state::Pos::Triage },
            ..Default::default()
        };
        let long = "a".repeat(60);
        let rows = work_rows(&[
            (st("fix-login", false), Usage { cost: 1.234, cache_read: 340_000, output: 200, ..Default::default() }),
            (st("x", true), Usage::default()),
            (st(&long, true), Usage::default()),
        ]);
        let slug = format!("{}…", "a".repeat(39));
        assert_eq!(rows, [
            format!("{:<40}  at triage  -  $1.23  340.2k tok  2026-11-30 14:02", "fix-login"),
            format!("{:<40}  done       -  $0.00       0 tok  2026-11-30 14:02", "x"),
            format!("{slug}  done       -  $0.00       0 tok  2026-11-30 14:02"),
        ]);
    }

    #[test]
    fn spend_shows_each_unit_its_agents_bill_in() {
        let u = |cost, credits, partial| Usage { cost, credits, partial, output: 1_200_000, ..Default::default() };
        assert_eq!(spend(&u(0.42, 0.0, false)), "$0.42 · 1.20M tok");
        assert_eq!(spend(&u(0.0, 12.4, false)), "12.4 AIC · 1.20M tok");
        assert_eq!(spend(&u(0.42, 12.4, false)), "$0.42 + 12.4 AIC · 1.20M tok");
        assert_eq!(spend(&u(0.0, 12.4, true)), "12.4+ AIC · 1.20M tok");
        assert_eq!(spend(&Usage::default()), "$0.00 · 0 tok");
    }

    #[test]
    fn list_shows_each_works_slug_workflow_and_position() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_path_buf();
        assert_eq!(list(&root), format!("No work in {}.", root.display()));
        let st = State { slug: "add-cursors".into(), request: "add cursors".into(), project: root.clone(), round: 1, ..Default::default() };
        st.save().unwrap();
        let out = plain(&list(&root));
        assert_eq!(out.lines().collect::<Vec<_>>(), ["add-cursors  -  next: profile  round 1 pass 0  $0.00 · 0 tok", "  "], "{out}");
    }

    #[test]
    fn doctor_reports_each_section_on_its_own_line() {
        let repo = tempfile::tempdir().unwrap();
        let out = plain(&doctor(repo.path()).unwrap());
        for section in ["git root", "config", "steps", "workflows", "tools", "knowledge base"] {
            assert!(out.lines().any(|l| l.starts_with(section)), "no `{section}` line in:\n{out}");
        }
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn doctor_lists_tools_and_reports_each_broken_tool_file() {
        let repo = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").arg("init").arg("-q").current_dir(repo.path()).status().unwrap().success());
        let tools = repo.path().join(".scarn/tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("db.md"), "---\ndescription: Query the dev database.\nrun: ./db.sh\n---\n").unwrap();
        std::fs::write(tools.join("kb.md"), "---\ndescription: Mine.\nrun: ./kb.sh\n---\n").unwrap();
        std::fs::write(tools.join("norun.md"), "---\ndescription: No run.\n---\n").unwrap();
        let out = plain(&doctor(repo.path()).unwrap());
        let section: Vec<&str> = out.lines().skip_while(|l| *l != "tools").skip(1).take_while(|l| !l.is_empty()).collect();
        assert!(section.iter().any(|l| l.trim_start().starts_with("db") && l.contains(".scarn/tools/db.md")), "{out}");
        assert!(section.iter().any(|l| l.contains("problem") && l.contains("kb.md: `kb` is reserved")), "{out}");
        assert!(section.iter().any(|l| l.contains("problem") && l.contains("norun.md: frontmatter: missing field `run`")), "{out}");
    }
}
