//! A piece of work's thread (`docs/workflow-thread.md`): every question,
//! gate and choice the engine raised, as cards in rounds, and what the user
//! and the read-only discussion agent said about them. The engine owns it
//! and writes it to `<work dir>/thread.json`; the dashboard only shows it
//! and sends `ThreadEvent`s back.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::results::Ask;

/// The file next to `state.json`.
pub const FILE: &str = "thread.json";
/// How much of the discussion goes into the step's feedback (T5).
pub const TRANSCRIPT_MAX: usize = 8_000;

/// One piece of work's thread: every round of cards and what was said about them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thread {
    pub version: u32,
    pub rounds: Vec<Round>,
}

impl Default for Thread {
    fn default() -> Thread {
        Thread { version: 1, rounds: vec![] }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RoundKind {
    /// A step's `asks`: the step runs again with the answers.
    #[default]
    Asks,
    /// A gate or another choice the engine needs: one card.
    Choice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Closed {
    Settled,
    /// The user paused on one of its cards.
    Paused,
    /// scarn stopped while it was open, and it can't be offered again.
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Round {
    /// `r1p0-design-1`: unique in the work.
    pub id: String,
    /// `design`, `triage`, `acceptance`, …
    pub step: String,
    /// `State::row_key` of the position when it opened.
    pub row: String,
    pub round: u32,
    pub pass: u32,
    pub kind: RoundKind,
    /// `2026-12-03 14:02`
    pub opened: String,
    /// The asking step's report, for the discussion agent.
    pub report: Option<PathBuf>,
    pub cards: Vec<Card>,
    pub messages: Vec<Message>,
    /// None while it's open.
    pub closed: Option<Closed>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum CardKind {
    Ask(Ask),
    #[default]
    Choose,
    Confirm,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Card {
    /// 1-based within the round.
    pub n: usize,
    pub kind: CardKind,
    /// `design asks`, `Design: approve?`
    pub title: String,
    /// The question, or the gate's text.
    pub body: String,
    pub options: Vec<Opt>,
    pub recommended: Option<usize>,
    pub settled: Option<Settled>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Opt {
    pub label: String,
    /// What picking it answers: the option's full text.
    pub value: String,
    /// The prompt, when picking it needs the user's own words.
    pub words: Option<String>,
    /// Picking it pauses the work.
    pub pause: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum How {
    /// `Alt-N`, or the dialog in the simple UI.
    #[default]
    Pick,
    /// `Alt-Y`: the discussion agent's proposal.
    Proposal,
    /// The user's own words (`Alt-E`, or an option's prompt).
    Own,
    /// An option that needs words took the round's discussion.
    Discussion,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settled {
    pub pick: Option<usize>,
    pub text: String,
    pub how: How,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Who {
    #[default]
    You,
    /// The discussion agent, by its config name.
    Agent(String),
    /// scarn: stopped, failed, interrupted.
    Note,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub who: Who,
    pub text: String,
    pub at: String,
    pub proposals: Vec<Proposal>,
}

/// The discussion agent's suggested answer for one card.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Proposal {
    pub card: usize,
    /// 0-based option; required for choice cards.
    pub option: Option<usize>,
    pub answer: String,
}

/// What the user did in the thread. Each event names its round, so the
/// engine can drop stale ones.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadEvent {
    Settle { round: String, card: usize, pick: Option<usize>, text: String, how: How },
    Say { round: String, text: String },
    Pause,
}

pub fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
}

impl Card {
    /// An agent's question. Options are built as the old dialog built them:
    /// a recommendation that isn't one of the options comes first.
    pub fn ask(step: &str, ask: &Ask) -> Card {
        let mut options = vec![];
        let mut recommended = None;
        if let Some(r) = &ask.recommendation
            && !ask.options.iter().any(|o| o == r)
        {
            recommended = Some(0);
            options.push(Opt { label: r.clone(), value: r.clone(), ..Default::default() });
        }
        for o in &ask.options {
            if ask.recommendation.as_ref() == Some(o) {
                recommended = Some(options.len());
            }
            options.push(Opt { label: o.clone(), value: o.clone(), ..Default::default() });
        }
        Card { kind: CardKind::Ask(ask.clone()), title: format!("{step} asks"), body: ask.question.clone(), options, recommended, ..Default::default() }
    }

    /// A choice: `labels` in order; `words` gives the prompt for the ones
    /// that need the user's own words, and `Pause` pauses.
    pub fn choose(title: &str, body: &str, labels: &[&str], words: &[(usize, &str)]) -> Card {
        let options = labels
            .iter()
            .enumerate()
            .map(|(i, l)| Opt {
                label: l.to_string(),
                value: l.to_string(),
                words: words.iter().find(|(w, _)| *w == i).map(|(_, p)| p.to_string()),
                pause: *l == "Pause",
            })
            .collect();
        Card { kind: CardKind::Choose, title: title.into(), body: body.into(), options, ..Default::default() }
    }

    /// Yes or No; `no_words` is the prompt for No's words, if it needs any.
    pub fn confirm(title: &str, body: &str, no_words: Option<&str>) -> Card {
        let options = vec![
            Opt { label: "Yes".into(), value: "Yes".into(), ..Default::default() },
            Opt { label: "No".into(), value: "No".into(), words: no_words.map(String::from), ..Default::default() },
        ];
        Card { kind: CardKind::Confirm, title: title.into(), body: body.into(), options, ..Default::default() }
    }

    pub fn is_open(&self) -> bool {
        self.settled.is_none()
    }
}

impl Round {
    pub fn is_open(&self) -> bool {
        self.closed.is_none()
    }

    pub fn open_cards(&self) -> impl Iterator<Item = &Card> {
        self.cards.iter().filter(|c| c.is_open())
    }

    pub fn card(&self, n: usize) -> Option<&Card> {
        self.cards.iter().find(|c| c.n == n)
    }

    /// Something was said: at least one message from the user.
    pub fn discussed(&self) -> bool {
        self.messages.iter().any(|m| m.who == Who::You)
    }

    /// `you:` and `{agent}:` lines, at most `max` characters, the oldest
    /// dropped first. Notes are left out.
    pub fn transcript(&self, max: usize) -> String {
        let mut lines: Vec<String> = self
            .messages
            .iter()
            .filter_map(|m| match &m.who {
                Who::You => Some(format!("you: {}", m.text.trim())),
                Who::Agent(a) => Some(format!("{a}: {}", m.text.trim())),
                Who::Note => None,
            })
            .collect();
        while lines.len() > 1 && lines.iter().map(|l| l.chars().count() + 1).sum::<usize>() > max {
            lines.remove(0);
        }
        let all = lines.join("\n");
        match all.char_indices().nth(max) {
            // One message longer than the cap: keep its end.
            Some(_) => all.chars().rev().take(max).collect::<Vec<_>>().into_iter().rev().collect(),
            None => all,
        }
    }

    /// Only the user's own messages, for a Decision.
    pub fn user_words(&self) -> String {
        self.messages.iter().filter(|m| m.who == Who::You).map(|m| m.text.trim().to_string()).collect::<Vec<_>>().join(" / ")
    }

    /// The proposals an agent may make now: for an open card, with an
    /// option the card has. Choice cards need an option; an empty answer
    /// takes the option's text.
    pub fn valid_proposals(&self, proposals: Vec<Proposal>) -> Vec<Proposal> {
        proposals
            .into_iter()
            .filter_map(|mut p| {
                let c = self.card(p.card).filter(|c| c.is_open())?;
                match p.option {
                    Some(o) if o >= c.options.len() => return None,
                    None if !matches!(c.kind, CardKind::Ask(_)) => return None,
                    None if p.answer.trim().is_empty() => return None,
                    _ => {}
                }
                if p.answer.trim().is_empty()
                    && let Some(o) = p.option
                {
                    p.answer = c.options[o].value.clone();
                }
                Some(p)
            })
            .collect()
    }

    /// The newest valid proposal for card `n`.
    pub fn proposal(&self, n: usize) -> Option<&Proposal> {
        self.messages.iter().rev().flat_map(|m| m.proposals.iter().rev()).find(|p| p.card == n)
    }

    pub fn note(&mut self, text: &str) {
        self.messages.push(Message { who: Who::Note, text: text.into(), at: now(), proposals: vec![] });
    }
}

impl Thread {
    /// The open round; the engine has at most one at a time.
    pub fn open(&self) -> Option<&Round> {
        self.rounds.iter().rev().find(|r| r.is_open())
    }

    pub fn open_mut(&mut self) -> Option<&mut Round> {
        self.rounds.iter_mut().rev().find(|r| r.is_open())
    }

    /// A new id for a round of `step` in round/pass `rp` (`r1p0`).
    pub fn next_id(&self, rp: &str, step: &str) -> String {
        let base = format!("{rp}-{step}-");
        let n = self.rounds.iter().filter(|r| r.id.starts_with(&base)).count() + 1;
        format!("{base}{n}")
    }

    /// Reads `<dir>/thread.json`. A missing file is an empty thread; one
    /// that can't be read is moved to `thread.json.bad` and the warning says
    /// so, so the work goes on.
    pub fn load(dir: &Path) -> (Thread, Option<String>) {
        let p = dir.join(FILE);
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Thread::default(), None),
            Err(e) => return (Thread::default(), Some(Thread::set_aside(&p, &e.to_string()))),
        };
        match serde_json::from_str::<Thread>(&text) {
            Ok(t) => (t, None),
            Err(e) => (Thread::default(), Some(Thread::set_aside(&p, &e.to_string()))),
        }
    }

    fn set_aside(p: &Path, why: &str) -> String {
        let bad = p.with_extension("json.bad");
        let moved = std::fs::rename(p, &bad).map(|_| format!(", moved to {}", bad.display())).unwrap_or_default();
        format!("Couldn't read the workflow thread ({why}){moved}. Going on with an empty one.")
    }

    /// Writes the whole thread: a temp file, then a rename, so a crash
    /// leaves the old file or the new one.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("thread.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, dir.join(FILE))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask() -> Ask {
        Ask { question: "Link?".into(), options: vec!["Yes".into(), "No".into()], recommendation: Some("Maybe".into()) }
    }

    fn sample() -> Thread {
        let mut t = Thread::default();
        let mut c1 = Card::ask("design", &ask());
        c1.n = 1;
        c1.settled = Some(Settled { pick: Some(0), text: "Maybe".into(), how: How::Pick, at: now() });
        let mut c2 = Card::choose("Design: approve?", "Doc: x", &["Approve", "Give feedback and revise", "Pause"], &[(1, "What should change?")]);
        c2.n = 2;
        t.rounds.push(Round {
            id: "r1p0-design-1".into(),
            step: "design".into(),
            row: "design".into(),
            round: 1,
            kind: RoundKind::Asks,
            opened: now(),
            report: Some("/tmp/r.md".into()),
            cards: vec![c1, c2],
            messages: vec![Message {
                who: Who::Agent("claude".into()),
                text: "hi".into(),
                at: now(),
                proposals: vec![Proposal { card: 2, option: Some(0), answer: "Approve".into() }],
            }],
            ..Default::default()
        });
        t
    }

    #[test]
    fn ask_cards_put_a_recommendation_that_is_no_option_first() {
        let c = Card::ask("design", &ask());
        let labels: Vec<&str> = c.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, ["Maybe", "Yes", "No"]);
        assert_eq!(c.recommended, Some(0));
        let c = Card::ask("design", &Ask { recommendation: Some("No".into()), ..ask() });
        assert_eq!(c.recommended, Some(1));
    }

    #[test]
    fn saves_and_loads_back_equal() {
        let dir = tempfile::tempdir().unwrap();
        let t = sample();
        t.save(dir.path()).unwrap();
        assert_eq!(Thread::load(dir.path()), (t, None));
    }

    #[test]
    fn a_missing_file_is_empty_and_a_broken_one_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Thread::load(dir.path()), (Thread::default(), None));
        std::fs::write(dir.path().join(FILE), "{not json").unwrap();
        let (t, warn) = Thread::load(dir.path());
        assert_eq!(t, Thread::default());
        assert!(warn.unwrap().contains("thread.json.bad"));
        assert!(dir.path().join("thread.json.bad").exists() && !dir.path().join(FILE).exists());
    }

    #[test]
    fn proposals_for_unknown_settled_or_missing_options_are_dropped() {
        let r = &sample().rounds[0];
        let p = |card, option: Option<usize>, answer: &str| Proposal { card, option, answer: answer.into() };
        let kept = r.valid_proposals(vec![p(1, Some(0), "x"), p(3, None, "x"), p(2, Some(5), "x"), p(2, None, "x"), p(2, Some(1), "")]);
        assert_eq!(kept, vec![p(2, Some(1), "Give feedback and revise")]);
    }

    #[test]
    fn the_transcript_drops_the_oldest_first_and_leaves_notes_out() {
        let mut r = Round::default();
        for (who, text) in [(Who::You, "a".repeat(50)), (Who::Note, "stopped".into()), (Who::Agent("claude".into()), "b".repeat(50)), (Who::You, "c".into())] {
            r.messages.push(Message { who, text, ..Default::default() });
        }
        assert_eq!(r.transcript(1000), format!("you: {}\nclaude: {}\nyou: c", "a".repeat(50), "b".repeat(50)));
        assert_eq!(r.transcript(70), format!("claude: {}\nyou: c", "b".repeat(50)));
        assert_eq!(r.user_words(), format!("{} / c", "a".repeat(50)));
    }
}
