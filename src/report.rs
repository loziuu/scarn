//! What `scarn list` and `scarn doctor` print, and `/list` and `/doctor`
//! show in the chat. ANSI-coloured; the chat strips the colours.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;

use crate::agent;
use crate::config::{BUILTIN_STEPS, Config};
use crate::git;
use crate::kb;
use crate::state::State;
use crate::ui::{BOLD, DIM, GREEN, RED, RESET};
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
                "{BOLD}{}{RESET}  {}  next: {}  round {} pass {}\n  {DIM}{}{RESET}",
                s.slug,
                s.workflow_name(),
                s.position(),
                s.round,
                s.build_pass,
                s.log.last().map(String::as_str).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Git, config, the agent of every step, workflows and knowledge bases.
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
    fn list_shows_each_works_slug_workflow_and_position() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_path_buf();
        assert_eq!(list(&root), format!("No work in {}.", root.display()));
        let st = State { slug: "add-cursors".into(), request: "add cursors".into(), project: root.clone(), round: 1, ..Default::default() };
        st.save().unwrap();
        let out = plain(&list(&root));
        assert_eq!(out.lines().collect::<Vec<_>>(), ["add-cursors  -  next: profile  round 1 pass 0", "  "], "{out}");
    }

    #[test]
    fn doctor_reports_each_section_on_its_own_line() {
        let repo = tempfile::tempdir().unwrap();
        let out = plain(&doctor(repo.path()).unwrap());
        for section in ["git root", "config", "steps", "workflows", "knowledge base"] {
            assert!(out.lines().any(|l| l.starts_with(section)), "no `{section}` line in:\n{out}");
        }
        assert!(!out.contains('\x1b'));
    }
}
