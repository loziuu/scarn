//! The work's state. Only the harness writes it; agents read the rendered
//! `state.md`. Lives outside the repo, in `~/.scarn/work/<project>/<slug>/`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::home;
use crate::kb::Hit;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Feature,
    Bug,
    Refactor,
    Small,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Feature, Kind::Bug, Kind::Refactor, Kind::Small];

    pub fn parse(s: &str) -> Option<Kind> {
        match s.trim().to_lowercase().replace(['-', '_'], " ").as_str() {
            "feature" => Some(Kind::Feature),
            "bug" => Some(Kind::Bug),
            "refactor" => Some(Kind::Refactor),
            "small" | "small change" => Some(Kind::Small),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Feature => "feature",
            Kind::Bug => "bug",
            Kind::Refactor => "refactor",
            Kind::Small => "small change",
        }
    }

    pub fn route(self) -> &'static str {
        match self {
            Kind::Feature => "design → ✋ → build loop → final check → checks → ✋ acceptance",
            Kind::Bug => "diagnose → ✋ → build loop → final check → checks → ✋ acceptance",
            Kind::Refactor => "pin tests → build loop → final check → checks → ✋ acceptance",
            Kind::Small => "build loop → final check → checks → ✋ acceptance",
        }
    }

    /// The first step after triage and environment.
    pub fn first(self) -> Next {
        match self {
            Kind::Feature => Next::Design,
            Kind::Bug => Next::Diagnose,
            Kind::Refactor => Next::Pin,
            Kind::Small => Next::Implement,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Next {
    #[default]
    Profile,
    Triage,
    Environment,
    Design,
    Diagnose,
    Pin,
    Implement,
    TestArea,
    ReviewPass,
    Final,
    FireDrill,
    Acceptance,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProofLine {
    pub criterion: String,
    /// test | manual | code-read | measured
    pub kind: String,
    /// Test name and file, steps, file:line, or command → baseline → now.
    pub evidence: String,
    /// The data and why it can really occur.
    pub data: String,
    /// fails before | passes before (weak: why) | passes as required | new API | couldn't run
    pub before: String,
    /// For manual checks: ✅/❌ and the screenshot, once firedrill ran.
    pub checked: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct State {
    pub slug: String,
    pub request: String,
    pub project: PathBuf,
    pub created: String,
    pub start: String,
    pub kind: Option<Kind>,
    pub design_doc: Option<String>,
    pub profile: Option<PathBuf>,
    pub profile_declined: bool,
    pub round: u32,
    pub build_pass: u32,
    pub pass_limit_from: u32,
    /// Snapshot the last review covered.
    pub reviewed: Option<String>,
    pub last_review_report: Option<PathBuf>,
    pub next: Next,
    /// Where to go once the environment is up.
    pub after_env: Option<Next>,
    pub excluded: Vec<String>,
    pub criteria: Vec<String>,
    pub proof: Vec<ProofLine>,
    pub decisions: Vec<String>,
    pub diagnosis: Option<String>,
    /// What the next step must address: test failures, review fixes,
    /// what acceptance sent back.
    pub pending: Vec<String>,
    pub drops: Vec<String>,
    pub caught: Vec<String>,
    pub final_summary: Vec<String>,
    pub kb_queries: Vec<String>,
    pub context: Vec<Hit>,
    pub env_started: Vec<String>,
    /// The conversation this work was started from, if it came from chat.
    pub chat_context: String,
    pub log: Vec<String>,
}

pub fn work_root() -> PathBuf {
    home().join(".scarn/work")
}

/// `~/.scarn/work/<git root with / replaced by ->`
pub fn project_dir(root: &Path) -> PathBuf {
    work_root().join(root.to_string_lossy().replace('/', "-"))
}

pub fn slug_dir(root: &Path, slug: &str) -> PathBuf {
    project_dir(root).join(slug)
}

pub fn slugify(request: &str) -> String {
    let words: Vec<String> = request
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
        .map(|w| w.to_lowercase())
        .collect();
    let s = words.join("-");
    if s.is_empty() { "work".into() } else { s.chars().take(48).collect() }
}

impl State {
    pub fn dir(&self) -> PathBuf {
        slug_dir(&self.project, &self.slug)
    }

    pub fn load(dir: &Path) -> Result<State> {
        let p = dir.join("state.json");
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))
    }

    pub fn save(&self) -> Result<()> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("state.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, dir.join("state.json"))?;
        std::fs::write(dir.join("state.md"), self.render())?;
        Ok(())
    }

    pub fn md_path(&self) -> PathBuf {
        self.dir().join("state.md")
    }

    pub fn list(root: &Path) -> Vec<State> {
        let mut v: Vec<State> = std::fs::read_dir(project_dir(root))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| State::load(&e.path()).ok())
            .collect();
        v.sort_by(|a, b| a.created.cmp(&b.created));
        v
    }

    /// What agents read.
    pub fn render(&self) -> String {
        let mut o = String::new();
        let none = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        let _ = writeln!(o, "# {}\n", self.request);
        let _ = writeln!(o, "- Project: {}", self.project.display());
        let _ = writeln!(o, "- Start: {}", self.start);
        let _ = writeln!(o, "- Kind: {}", self.kind.map(|k| k.label()).unwrap_or("-"));
        let _ = writeln!(o, "- Route: {}", self.kind.map(|k| k.route()).unwrap_or("-"));
        let _ = writeln!(o, "- Design doc: {}", none(&self.design_doc));
        let _ = writeln!(o, "- Profile: {}", self.profile.as_ref().map(|p| p.display().to_string()).unwrap_or("-".into()));
        let _ = writeln!(o, "- Round: {}, build pass: {}", self.round, self.build_pass);
        let _ = writeln!(o, "- Reviewed up to: {}", none(&self.reviewed));
        let _ = writeln!(o, "- Next: {:?}", self.next);
        let _ = writeln!(
            o,
            "- Excluded (not this work's): {}",
            if self.excluded.is_empty() { "none".into() } else { self.excluded.join(", ") }
        );

        let _ = writeln!(o, "\n## Acceptance criteria\n");
        if self.criteria.is_empty() {
            let _ = writeln!(o, "Not set yet.");
        }
        for (i, c) in self.criteria.iter().enumerate() {
            let _ = writeln!(o, "{}. {}", i + 1, c);
        }
        if self.design_doc.is_some() {
            let _ = writeln!(o, "\n(The design doc is the source of truth for the criteria.)");
        }

        if let Some(d) = &self.diagnosis {
            let _ = writeln!(o, "\n## Diagnosis\n\n{d}");
        }

        let _ = writeln!(o, "\n## Proof\n");
        if self.proof.is_empty() {
            let _ = writeln!(o, "None yet.");
        }
        for p in &self.proof {
            let _ = writeln!(o, "- {} → [{}] {} → data: {} → before: {}{}", p.criterion, p.kind, p.evidence, p.data, p.before,
                if p.checked.is_empty() { String::new() } else { format!(" → checked: {}", p.checked) });
        }

        if !self.pending.is_empty() {
            let _ = writeln!(o, "\n## To address next\n");
            for p in &self.pending {
                let _ = writeln!(o, "- {p}");
            }
        }

        if !self.chat_context.is_empty() {
            let _ = writeln!(
                o,
                "\n## From the chat that started this\n\nThe user discussed this request with an agent before starting the work; \
                 decisions made there count as theirs.\n\n{}",
                self.chat_context
            );
        }

        let _ = writeln!(o, "\n## Decisions\n");
        if self.decisions.is_empty() {
            let _ = writeln!(o, "None yet.");
        }
        for d in &self.decisions {
            let _ = writeln!(o, "- {d}");
        }

        let _ = writeln!(o, "\n## Knowledge base sources\n");
        if self.context.is_empty() {
            let _ = writeln!(o, "None retrieved.");
        }
        for h in &self.context {
            let _ = writeln!(o, "- {} → {} (query: \"{}\")", h.label, h.url, h.query);
        }

        if !self.drops.is_empty() {
            let _ = writeln!(o, "\n## Review findings dropped\n");
            for d in &self.drops {
                let _ = writeln!(o, "- {d}");
            }
        }

        let _ = writeln!(o, "\n## Log\n");
        for l in &self.log {
            let _ = writeln!(o, "- {l}");
        }
        o
    }
}
