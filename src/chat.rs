//! Chat with the agent of your choice. Runs on its own thread: the main
//! thread runs workflows (`/run`), and the chat carries on next to them,
//! read-only, so you can ask about the work while it happens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::agent::{self, Invocation, Usage};
use crate::config::{AgentConfig, Config};
use crate::kb::{self, Hit, KnowledgeBases};
use crate::prompt;
use crate::report;
use crate::state::{State, project_dir};
use crate::ui;

/// What the chat asks the main thread to do.
pub enum Command {
    /// Start a workflow: the request, and the conversation as context.
    Run { request: String, context: String },
    Resume(Option<String>),
    Quit,
}

/// The workflow running now, if any: the chat reads its state.
#[derive(Clone)]
pub struct ActiveWork {
    pub slug: String,
    pub state_md: PathBuf,
    pub dir: PathBuf,
}

#[derive(Default)]
pub struct Shared {
    pub work: Mutex<Option<ActiveWork>>,
}

impl Shared {
    fn active(&self) -> Option<ActiveWork> {
        self.work.lock().unwrap().clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    /// user | assistant
    pub role: String,
    pub who: String,
    pub text: String,
    pub at: String,
}

pub struct ChatSession {
    root: PathBuf,
    cfg: Config,
    agent: String,
    /// The agent's own session, when it can resume one; per agent, so
    /// switching back and forth keeps each one's memory.
    sessions: HashMap<String, String>,
    /// How many turns each agent's native session has already seen.
    seen: HashMap<String, usize>,
    turns: Vec<Turn>,
    kb: Option<KnowledgeBases>,
    kb_auto: bool,
    attached: Vec<Hit>,
    dir: PathBuf,
    n: usize,
    cost: Usage,
}

/// Most characters of conversation replayed to an agent that can't resume.
const MAX_HISTORY: usize = 40_000;
/// Most characters of conversation handed to a workflow.
const MAX_CONTEXT: usize = 8_000;
/// Most characters of conversation `/compact` hands the agent.
const MAX_COMPACT: usize = 400_000;

const HELP: &str = "\
Commands
  /run <request>     start the workflow on it, with this conversation as context
  /resume [slug]     continue unfinished work (asks which, without a slug)
  /work              every workflow with its tokens and cost; pick one to resume,
                     rename or delete it (also /workflows, /w)
  /list              this project's work: slug, workflow, next step (also /ls)
  /doctor            check git, config, agents, workflows and the knowledge base
  /agent [name]      show the agents, or switch (the new one hears what it missed)
  /kb <query>        attach knowledge-base sources to your next message
  /kb on | off       search the knowledge base with every message (off by default)
  /compact [focus]   have the agent summarize the conversation; the summary replaces
                     it (and the agents' sessions). `focus` says what to keep most
  /clear             clear the window and forget the conversation (also /new);
                     Claude's memory is per conversation, so it starts empty too
  /help              this help
  /quit              leave: save the conversation, discard it, or stay (also /exit)

Agent
  Talks to `--agent`, else `[steps] chat`, else `default_agent` from the config.
  Agents with a `resume` setting (Claude) keep their own session: each turn sends
  only the new message. Others get the conversation replayed, up to ~40k characters.

Workflow
  /run hands the last ~8k characters of this chat to the workflow: it lands in the
  work's state.md (\"From the chat that started this\"), and the steps treat what you
  agreed here as your decisions. /run needs a git repo; chatting doesn't.
  While a workflow runs, the chat agent is read-only and knows which work is running
  and where its state.md is, so you can ask about it without it touching the tree.

Saved
  Every conversation is kept in ~/.scarn/work/<project>/chats/<time>/ (prompts,
  answers, transcript.json and the agent's memory), unless you discard it when
  leaving. An empty one leaves nothing behind.";

const KEYS_DASHBOARD: &str = "\
Keys (dashboard)
  Enter              send            Shift-Enter  new line
  Shift-Backspace    delete word
  ↑↓ PgUp PgDn End   scroll the chat
  Ctrl-W             switch between the chat and the workflow
  c                  in the workflow view: open the chat pane under the agent output
  Esc                close the chat pane
  Ctrl-C             stop: the answer or workflow step in view, else the other one;
                     press it again while stopping to go on to leaving. With nothing
                     running, leave like /quit (the conversation is saved). With the
                     workflow waiting on you and nothing running, pause the work
Workflow thread (the workflow's questions and gates, as cards; nothing pops up)
  Ctrl-T             go to the thread (again, or Esc: back to the agent output)
  Enter              ask the read-only discussion agent about the open cards
  Tab / Shift-Tab    next / previous open card
  Alt-1..9           answer the selected card with that option
  Alt-Y              accept the agent's proposal for the card
  Alt-E              write your own answer for the card";

const KEYS_SIMPLE: &str = "\
Keys (simple)
  Enter              send
  \\ at line end      continue the message on the next line
  Ctrl-D             leave and save the conversation (Ctrl-C too)
  There's one input here, so the chat waits while a workflow runs. For chatting
  alongside one, use the dashboard (--ui dashboard).";

fn help() -> String {
    format!("{HELP}\n\n{}", if ui::side_chat() { KEYS_DASHBOARD } else { KEYS_SIMPLE })
}

impl ChatSession {
    pub fn new(root: PathBuf, cfg: Config, agent: Option<String>) -> Result<ChatSession> {
        let agent = match agent {
            Some(a) => a,
            None => cfg.agent_for("chat")?.0.to_string(),
        };
        if !cfg.agents.contains_key(&agent) {
            bail!("no agent `{agent}` configured (have: {})", cfg.agents.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        let kb = KnowledgeBases::from_config(&cfg.kb);
        let dir = new_chat_dir(&root)?;
        Ok(ChatSession {
            root,
            cfg,
            agent,
            sessions: HashMap::new(),
            seen: HashMap::new(),
            turns: vec![],
            kb,
            kb_auto: false,
            attached: vec![],
            dir,
            n: 0,
            cost: Usage::default(),
        })
    }

    /// Forgets the conversation; the old one stays on disk, the next one
    /// gets a directory of its own.
    fn clear(&mut self) {
        self.turns.clear();
        self.sessions.clear();
        self.seen.clear();
        self.attached.clear();
        if let Ok(dir) = new_chat_dir(&self.root) {
            self.dir = dir;
            self.n = 0;
        }
    }

    /// Asks whether to keep the conversation. Returns true to stay.
    fn leave(&mut self) -> bool {
        if self.turns.is_empty() {
            self.discard();
            return false;
        }
        let body = format!(
            "Save keeps the conversation (transcript, agent outputs, agent memory) in\n{}\n\n\
             Discard deletes that folder. Workflows started from this chat keep their own state.",
            self.dir.display()
        );
        // A closed terminal or a second Ctrl-C keeps what there is.
        match ui::choose_in("Leave the chat?", &body, &["Save and leave", "Discard and leave", "Stay"]) {
            Ok(2) => {
                self.system("Still here.");
                true
            }
            Ok(1) => {
                self.discard();
                false
            }
            _ => {
                self.save();
                false
            }
        }
    }

    /// Deletes this conversation's folder, and only that.
    fn discard(&mut self) {
        let chats = project_dir(&self.root).join(crate::state::CHATS);
        if self.dir.parent() == Some(chats.as_path()) && self.dir.starts_with(crate::state::work_root()) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        self.turns.clear();
    }

    /// The agent's `chat_args` for this conversation.
    fn chat_args(&self, cfg: &AgentConfig) -> Vec<String> {
        let dir = self.dir.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        cfg.chat_args.iter().map(|a| a.replace("{chat_dir}", &dir)).collect()
    }

    fn compact_prompt(&self, focus: &str) -> Result<String> {
        let mut parts = vec![];
        let mut used = 0;
        for t in self.turns.iter().rev() {
            let entry = format!("**{}:** {}\n\n", speaker(t), t.text.trim());
            if used + entry.len() > MAX_COMPACT {
                parts.push("(earlier messages left out)\n\n".to_string());
                break;
            }
            used += entry.len();
            parts.push(entry);
        }
        let conversation: String = parts.into_iter().rev().collect();
        let focus = if focus.is_empty() { String::new() } else { format!("- The user asks you to keep especially: {focus}") };
        let vars: HashMap<String, String> = [("git_root", self.root.display().to_string()), ("focus", focus), ("conversation", conversation)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        Ok(prompt::render(&prompt::template("compact.md")?, &vars))
    }

    /// Replaces the conversation with the agent's summary of it.
    fn compact(&mut self, focus: &str) {
        if self.turns.is_empty() {
            return self.system("Nothing to compact yet.");
        }
        let Some(cfg) = self.cfg.agents.get(&self.agent).cloned() else { return };
        let text = match self.compact_prompt(focus) {
            Ok(t) => t,
            Err(e) => return self.system(&format!("{e:#}")),
        };
        self.system(&format!("Asking {} to compact {} messages…", self.agent, self.turns.len()));
        self.n += 1;
        let label = format!("chat-{}-compact", self.n);
        let result = agent::run_full(&Invocation {
            agent_name: &self.agent,
            agent: &cfg,
            prompt: &text,
            prompt_file: &self.dir.join(format!("{label}.prompt.md")),
            out_file: &self.dir.join(format!("{label}.md")),
            cwd: &self.root,
            // Summarizing needs no tools.
            readonly: true,
            label: &label,
            extra_args: &self.chat_args(&cfg),
        });
        match result {
            Ok(out) if !out.report.trim().is_empty() => {
                self.cost.add(&out.usage.unwrap_or_default());
                let before = self.turns.len();
                let _ = std::fs::write(self.dir.join(format!("transcript-before-compact-{}.json", self.n)), serde_json::to_string_pretty(&self.turns).unwrap_or_default());
                let now = chrono::Local::now().format("%H:%M").to_string();
                self.turns = vec![Turn { role: "summary".into(), who: self.agent.clone(), text: out.report.trim().to_string(), at: now }];
                // Every agent starts over from the summary.
                self.sessions.clear();
                self.seen.clear();
                ui::chat_clear();
                ui::chat_message("assistant", "summary", out.report.trim());
                self.system(&format!("Compacted {before} messages into this summary; the next message starts from it."));
                self.save();
            }
            Ok(_) => self.system(&format!("{} returned an empty summary; the conversation is unchanged.", self.agent)),
            Err(e) if e.is::<agent::Stopped>() => self.system("Compacting stopped, the conversation is unchanged."),
            Err(e) => self.system(&format!("Compacting failed, the conversation is unchanged: {e:#}")),
        }
    }

    fn info(&self) {
        ui::chat_info(&self.agent, self.kb_auto, self.attached.len(), &self.cost);
    }

    fn system(&self, text: &str) {
        ui::chat_message("system", "scarn", text);
    }

    /// The conversation for a workflow's state file, newest last.
    fn context(&self) -> String {
        let mut out: Vec<String> = vec![];
        let mut used = 0;
        for t in self.turns.iter().rev() {
            let who = match t.role.as_str() {
                "user" => "user",
                "summary" => "summary of the earlier conversation",
                _ => t.who.as_str(),
            };
            let entry = format!("**{who}**: {}", t.text.trim());
            // + the blank line that joins it to the next.
            if used + entry.len() + 2 > MAX_CONTEXT {
                break;
            }
            used += entry.len() + 2;
            out.push(entry);
        }
        out.reverse();
        out.join("\n\n")
    }

    fn save(&self) {
        let _ = std::fs::write(self.dir.join("transcript.json"), serde_json::to_string_pretty(&self.turns).unwrap_or_default());
    }

    // -------------------------------------------------------------- commands

    /// Returns false to leave the chat.
    fn command(&mut self, line: &str, shared: &Shared, cmds: &Sender<Command>, done: &Receiver<String>) -> bool {
        let (cmd, arg) = line.split_once(' ').map(|(c, a)| (c, a.trim())).unwrap_or((line, ""));
        match cmd {
            "help" | "h" | "?" => self.system(&help()),
            "quit" | "exit" | "q" => return self.leave(),
            "clear" | "new" => {
                self.clear();
                ui::chat_clear();
                let memory = if self.cfg.agents.values().any(|a| !a.chat_args.is_empty()) { ", with an empty agent memory" } else { "" };
                self.system(&format!("Cleared: the next message starts a new conversation{memory}."));
            }
            "compact" => self.compact(arg),
            "agent" => self.switch_agent(arg),
            "kb" => self.kb_command(arg),
            "list" | "ls" => self.system(&report::plain(&report::list(&self.root))),
            "doctor" => match report::doctor(&self.root) {
                Ok(r) => self.system(&report::plain(&r)),
                Err(e) => self.system(&format!("{e:#}")),
            },
            "work" | "workflows" | "w" => return self.work_page(shared, cmds, done),
            "run" | "resume" => {
                if let Some(w) = shared.active() {
                    self.system(&format!("A workflow is running already ({}). Ask about it here; start another when it's done.", w.slug));
                    return true;
                }
                let c = if cmd == "run" {
                    if arg.is_empty() {
                        self.system("What should the workflow do? `/run <request>`, e.g. `/run add cursor pagination to /items`.");
                        return true;
                    }
                    Command::Run { request: arg.to_string(), context: self.context() }
                } else {
                    Command::Resume((!arg.is_empty()).then(|| arg.to_string()))
                };
                return self.start(c, cmds, done);
            }
            _ => self.system(&format!("Unknown command `/{cmd}`.\n\n{HELP}")),
        }
        self.info();
        true
    }

    /// Hands a workflow to the main thread. Returns false to leave the chat.
    fn start(&mut self, c: Command, cmds: &Sender<Command>, done: &Receiver<String>) -> bool {
        if cmds.send(c).is_err() {
            return false;
        }
        if !ui::side_chat() && done.recv().is_err() {
            // One stdin: wait until the workflow hands it back.
            return false;
        }
        self.info();
        true
    }

    /// `/work`: every workflow of the project, newest first, with what it
    /// spent; picking one offers to resume, rename or delete it. While a
    /// workflow runs, the dialogs belong to it: the list is printed instead.
    fn work_page(&mut self, shared: &Shared, cmds: &Sender<Command>, done: &Receiver<String>) -> bool {
        let mut note = String::new();
        loop {
            let mut all: Vec<(State, Usage)> = State::list(&self.root).into_iter().map(|s| { let u = s.spent(); (s, u) }).collect();
            all.reverse();
            if all.is_empty() {
                self.system("No workflows here yet. `/run <request>` starts one.");
                return true;
            }
            let total = all.iter().fold(Usage::default(), |mut t, (_, u)| {
                t.add(u);
                t
            });
            let rows = report::work_rows(&all);
            let summary = format!("{} workflows · {} · {} tokens", all.len(), ui::money(&total), ui::tokens(total.tokens()));
            if let Some(w) = shared.active() {
                self.system(&format!(
                    "{summary}\n\n{}\n\n`{}` is running: resume, rename and delete are here once it's done or paused.",
                    rows.join("\n"),
                    w.slug
                ));
                return true;
            }
            let body = if note.is_empty() { summary } else { format!("{note}\n\n{summary}") };
            let mut options: Vec<&str> = rows.iter().map(String::as_str).collect();
            options.push("Close");
            let pick = match ui::choose_in("Workflows", &body, &options) {
                Ok(i) if i < all.len() => i,
                _ => return true,
            };
            let (st, spent) = &all[pick];
            let slug = st.slug.clone();
            let mut actions = vec![];
            if !st.is_done() {
                actions.push("Resume");
            }
            actions.extend(["Rename", "Delete", "Back"]);
            let Ok(a) = ui::choose_in(&slug, &report::work_details(st, spent), &actions) else { return true };
            note = match actions[a] {
                "Resume" => {
                    self.system(&format!("Resuming `{slug}`."));
                    return self.start(Command::Resume(Some(slug)), cmds, done);
                }
                "Rename" => match ui::ask(&format!("New name for `{slug}` (empty keeps it):")) {
                    Ok(name) if !name.trim().is_empty() => match State::rename(&self.root, &slug, &name) {
                        Ok(new) => format!("Renamed `{slug}` to `{new}`."),
                        Err(e) => format!("Couldn't rename `{slug}`: {e:#}"),
                    },
                    _ => String::new(),
                },
                "Delete" => match ui::confirm_in(&format!("Delete `{slug}`?"), "Its state, prompts and reports go; code changes stay.") {
                    Ok(true) => match State::delete(&self.root, &slug) {
                        Ok(()) => format!("Deleted `{slug}`."),
                        Err(e) => format!("Couldn't delete `{slug}`: {e:#}"),
                    },
                    _ => String::new(),
                },
                _ => String::new(),
            };
        }
    }

    fn switch_agent(&mut self, name: &str) {
        if name.is_empty() {
            let list = self
                .cfg
                .agents
                .iter()
                .map(|(n, a)| {
                    let mark = if *n == self.agent { "▸" } else { " " };
                    let ok = if agent::available(a) { "" } else { "  (not on PATH)" };
                    format!("{mark} {n}  {}{ok}", a.command)
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.system(&format!("Agents (`/agent <name>` to switch):\n{list}"));
            return;
        }
        match self.cfg.agents.get(name) {
            None => self.system(&format!("No agent `{name}`. `/agent` lists them.")),
            Some(a) if !agent::available(a) => self.system(&format!("`{}` isn't on PATH, so `{name}` can't run here.", a.command)),
            Some(_) => {
                self.agent = name.to_string();
                self.system(&format!("Now chatting with {name}. It gets the conversation so far with your next message."));
            }
        }
    }

    fn kb_command(&mut self, arg: &str) {
        match arg {
            "on" => {
                self.kb_auto = true;
                self.system("Knowledge base: every message is searched and the hits go with it. `/kb off` to stop.");
            }
            "off" => {
                self.kb_auto = false;
                self.system("Knowledge base: only on `/kb <query>`.");
            }
            "" => self.system(&format!(
                "Knowledge base is {}; {} sources attached to your next message.\n`/kb <query>` attaches, `/kb on|off` toggles.",
                if self.kb_auto { "on for every message" } else { "off" },
                self.attached.len()
            )),
            q => match self.search(q) {
                Ok(0) => self.system("Nothing new found."),
                Ok(n) => {
                    let list = self.attached.iter().rev().take(n).map(|h| format!("{:.2}  {}\n      {}", h.score, h.label, h.url)).collect::<Vec<_>>();
                    self.system(&format!("Attached {n} sources to your next message:\n{}", list.into_iter().rev().collect::<Vec<_>>().join("\n")));
                }
                Err(e) => self.system(&format!("Knowledge base unavailable: {e:#}")),
            },
        }
    }

    /// Adds new hits to `attached`; returns how many.
    fn search(&mut self, q: &str) -> Result<usize> {
        let Some(kb) = &self.kb else { bail!("disabled in the config ([kb] enabled = false, or no source enabled)") };
        let found = kb.search(&[q.to_string()], None);
        if found.failed.len() == kb.len() {
            bail!("{}", found.failed.join("; "));
        }
        let before = self.attached.len();
        for h in found.hits {
            if !self.attached.iter().any(|a| a.key() == h.key()) {
                self.attached.push(h);
            }
        }
        if !found.failed.is_empty() {
            self.system(&format!("Some knowledge bases are unavailable: {}", found.failed.join("; ")));
        }
        Ok(self.attached.len() - before)
    }

    // --------------------------------------------------------------- talking

    fn prompt(&self, message: &str, work: Option<&ActiveWork>, resumed: bool) -> Result<String> {
        let kb_block = kb::prompt_block(&self.attached, self.cfg.kb.max_chars);
        let workflow = match work {
            Some(w) => format!(
                "\n## A workflow is running\n\nscarn is running the workflow `{}` on this repo right now. Its state (request, \
                 criteria, proof, decisions, log) is in `{}`, the agents' reports in `{}/reports/`. Read them to answer \
                 questions about it.\n",
                w.slug,
                w.state_md.display(),
                w.dir.display()
            ),
            None => String::new(),
        };
        let mode_rules = if work.is_some() {
            "- **Read only while the workflow runs**: don't change files, install anything or run commands that modify \
             the tree; the workflow's agents are working in it, and its tests and review need it to hold still."
        } else {
            "- You may read and change files when the user asks you to; say what you changed."
        };
        // Turns this agent hasn't seen: all of them for a fresh agent, those
        // with other agents since its session last ran for a resumed one.
        let seen = if resumed { self.seen.get(&self.agent).copied().unwrap_or(0) } else { 0 };
        let mut history = String::new();
        let mut used = 0;
        let mut parts = vec![];
        for t in self.turns[seen.min(self.turns.len())..].iter().rev() {
            let entry = format!("**{}:** {}\n\n", speaker(t), t.text.trim());
            if used + entry.len() > MAX_HISTORY {
                parts.push("(earlier messages left out)\n\n".to_string());
                break;
            }
            used += entry.len();
            parts.push(entry);
        }
        if !parts.is_empty() {
            history.push_str(if resumed {
                "## Meanwhile, the user talked to other agents\n\n"
            } else {
                "## The conversation so far\n\n"
            });
            for p in parts.into_iter().rev() {
                history.push_str(&p);
            }
        }
        if resumed {
            // The agent remembers its own conversation: just what's new.
            let mut p = String::new();
            for block in [if work.is_some() { format!("{mode_rules}\n{workflow}") } else { String::new() }, kb_block, history] {
                if !block.is_empty() {
                    p.push_str(&block);
                    p.push('\n');
                }
            }
            p.push_str(message);
            return Ok(p);
        }
        let vars: std::collections::HashMap<String, String> = [
            ("git_root", self.root.display().to_string()),
            ("mode_rules", mode_rules.to_string()),
            ("workflow", workflow),
            ("kb", kb_block),
            ("history", history),
            ("message", message.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Ok(prompt::render(&prompt::template("chat.md")?, &vars))
    }

    fn say(&mut self, message: &str, shared: &Shared) {
        if self.kb_auto
            && let Err(e) = self.search(message)
        {
            self.system(&format!("Knowledge base unavailable: {e:#}"));
        }
        let Some(cfg) = self.cfg.agents.get(&self.agent).cloned() else { return };
        let work = shared.active();
        let session = self.sessions.get(&self.agent).cloned();
        let resume_args: Vec<String> = match (&session, &cfg.resume) {
            (Some(id), Some(args)) => args.iter().map(|a| a.replace("{session_id}", id)).collect(),
            _ => vec![],
        };
        let resumed = !resume_args.is_empty();
        let extra: Vec<String> = resume_args.into_iter().chain(self.chat_args(&cfg)).collect();
        let text = match self.prompt(message, work.as_ref(), resumed) {
            Ok(t) => t,
            Err(e) => return self.system(&format!("{e:#}")),
        };
        self.n += 1;
        let label = format!("chat-{}", self.n);
        let prompt_file = self.dir.join(format!("{label}.prompt.md"));
        let out_file = self.dir.join(format!("{label}.md"));
        let result = agent::run_full(&Invocation {
            agent_name: &self.agent,
            agent: &cfg,
            prompt: &text,
            prompt_file: &prompt_file,
            out_file: &out_file,
            cwd: &self.root,
            readonly: work.is_some(),
            label: &label,
            extra_args: &extra,
        });
        let now = chrono::Local::now().format("%H:%M").to_string();
        match result {
            Ok(out) => {
                self.turns.push(Turn { role: "user".into(), who: "you".into(), text: message.into(), at: now.clone() });
                self.turns.push(Turn { role: "assistant".into(), who: self.agent.clone(), text: out.report.clone(), at: now });
                if let Some(id) = out.session_id
                    && cfg.resume.is_some()
                {
                    self.sessions.insert(self.agent.clone(), id);
                    // Its session now holds everything up to here.
                    self.seen.insert(self.agent.clone(), self.turns.len());
                }
                self.cost.add(&out.usage.unwrap_or_default());
                self.attached.clear();
                ui::chat_message("assistant", &self.agent, out.report.trim());
                self.save();
            }
            // Dropped like a failure: no turn, the kept session stays as it was.
            Err(e) if e.is::<agent::Stopped>() => {
                self.system(&format!("Stopped. {}'s answer was dropped; your message isn't part of the conversation.", self.agent))
            }
            Err(e) => self.system(&format!("{} failed: {e:#}", self.agent)),
        }
        self.info();
    }
}

/// How a turn is introduced to an agent.
fn speaker(t: &Turn) -> String {
    match t.role.as_str() {
        "user" => "User".into(),
        "summary" => "Summary of the earlier conversation (compacted)".into(),
        _ => format!("Assistant ({})", t.who),
    }
}

/// A folder no other conversation has: `chats/<time>`, or `<time>-2`, …
/// when two start in the same second.
fn new_chat_dir(root: &Path) -> Result<PathBuf> {
    let chats = project_dir(root).join(crate::state::CHATS);
    std::fs::create_dir_all(&chats)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for i in 1.. {
        let dir = chats.join(if i == 1 { stamp.clone() } else { format!("{stamp}-{i}") });
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!()
}

/// The chat thread: reads what the user types until they leave.
pub fn chat_loop(mut s: ChatSession, shared: Arc<Shared>, cmds: Sender<Command>, done: Receiver<String>) {
    s.info();
    s.system(&format!(
        "Chatting with {} in {}. `/run <request>` starts the workflow, `/help` lists the commands.",
        s.agent,
        s.root.display()
    ));
    loop {
        // The main thread reports a workflow's end itself.
        while done.try_recv().is_ok() {}
        let line = match ui::chat_read() {
            Some(l) => l,
            // Input closed (Ctrl-D): keep the conversation.
            None => {
                s.save();
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(cmd) = line.strip_prefix('/') {
            if !s.command(cmd, &shared, &cmds, &done) {
                break;
            }
            continue;
        }
        s.say(line, &shared);
    }
    let _ = cmds.send(Command::Quit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> ChatSession {
        let cfg = Config::load(None).unwrap();
        ChatSession {
            root: PathBuf::from("/repo"),
            cfg,
            agent: "claude".into(),
            sessions: HashMap::new(),
            seen: HashMap::new(),
            turns: vec![
                Turn { role: "user".into(), who: "you".into(), text: "how is pagination done?".into(), at: String::new() },
                Turn { role: "assistant".into(), who: "claude".into(), text: "offset/limit in api.rs".into(), at: String::new() },
            ],
            kb: None,
            kb_auto: false,
            attached: vec![],
            dir: PathBuf::from("/tmp"),
            n: 0,
            cost: Usage::default(),
        }
    }

    #[test]
    fn discard_deletes_only_a_chat_folder() {
        let mut s = session();
        let outside = std::env::temp_dir().join(format!("scarn-discard-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        s.dir = outside.clone();
        s.discard();
        assert!(outside.exists(), "a folder outside ~/.scarn/work/<project>/chats was deleted");
        assert!(s.turns.is_empty());
        std::fs::remove_dir(&outside).unwrap();
    }

    #[test]
    fn replays_the_conversation_to_a_fresh_agent() {
        let s = session();
        let p = s.prompt("and cursors?", None, false).unwrap();
        assert!(p.contains("## The conversation so far"));
        assert!(p.contains("**User:** how is pagination done?"));
        assert!(p.contains("**Assistant (claude):** offset/limit"));
        assert!(p.contains("and cursors?"));
        assert!(p.contains("You may read and change files"));
    }

    #[test]
    fn a_resumed_session_gets_only_whats_new() {
        let mut s = session();
        s.seen.insert("claude".into(), 2);
        let p = s.prompt("and cursors?", None, true).unwrap();
        assert_eq!(p, "and cursors?");
    }

    #[test]
    fn a_resumed_session_hears_what_other_agents_were_told() {
        let mut s = session();
        s.seen.insert("claude".into(), 2);
        s.turns.push(Turn { role: "user".into(), who: "you".into(), text: "asked codex something".into(), at: String::new() });
        s.turns.push(Turn { role: "assistant".into(), who: "codex".into(), text: "codex answered".into(), at: String::new() });
        let p = s.prompt("back to you", None, true).unwrap();
        assert!(!p.contains("how is pagination done?"), "its own session has that");
        assert!(p.contains("Meanwhile") && p.contains("asked codex something") && p.contains("Assistant (codex):** codex answered"));
        assert!(p.ends_with("back to you"));
    }

    #[test]
    fn during_a_workflow_the_chat_is_read_only_and_knows_where_to_look() {
        let s = session();
        let w = ActiveWork { slug: "add-cursors".into(), state_md: "/w/state.md".into(), dir: "/w".into() };
        for resumed in [false, true] {
            let p = s.prompt("why did review flag api.rs?", Some(&w), resumed).unwrap();
            assert!(p.contains("Read only while the workflow runs"));
            assert!(p.contains("/w/state.md"));
        }
    }

    #[test]
    fn context_for_a_workflow_keeps_the_latest_turns() {
        let mut s = session();
        for i in 0..400 {
            s.turns.push(Turn { role: "user".into(), who: "you".into(), text: format!("message {i} {}", "x".repeat(40)), at: String::new() });
        }
        let c = s.context();
        assert!(c.len() <= MAX_CONTEXT);
        assert!(c.contains("message 399"));
        assert!(!c.contains("how is pagination done?"));
    }

    #[test]
    fn compact_prompt_carries_the_whole_conversation_and_the_focus() {
        let s = session();
        let p = s.compact_prompt("the pagination decision").unwrap();
        assert!(p.contains("**User:** how is pagination done?"));
        assert!(p.contains("**Assistant (claude):** offset/limit in api.rs"));
        assert!(p.contains("keep especially: the pagination decision"));
        assert!(!p.contains("{{"), "all placeholders filled");
    }

    #[test]
    fn a_summary_stands_in_for_the_conversation() {
        let mut s = session();
        s.turns = vec![Turn { role: "summary".into(), who: "claude".into(), text: "Agreed: cursor pagination on created_at.".into(), at: String::new() }];
        let p = s.prompt("go on", None, false).unwrap();
        assert!(p.contains("**Summary of the earlier conversation (compacted):** Agreed: cursor pagination"));
        assert!(s.context().contains("**summary of the earlier conversation**: Agreed"));
    }

    #[test]
    fn dashboard_keys_name_shift_enter_for_a_new_line() {
        assert!(KEYS_DASHBOARD.contains("Shift-Enter  new line"), "{KEYS_DASHBOARD}");
        assert!(KEYS_DASHBOARD.contains("Shift-Backspace    delete word"), "{KEYS_DASHBOARD}");
        for key in ["Ctrl-T", "Tab / Shift-Tab", "Alt-1..9", "Alt-Y", "Alt-E", "pause the work"] {
            assert!(KEYS_DASHBOARD.contains(key), "{key}: {KEYS_DASHBOARD}");
        }
        assert!(!KEYS_DASHBOARD.contains("switches to the workflow"), "{KEYS_DASHBOARD}");
        // Split, so a grep for the old key over src only finds real UI text.
        assert!(!KEYS_DASHBOARD.contains(concat!("Alt", "-Enter")), "{KEYS_DASHBOARD}");
        assert!(!help().contains(concat!("Alt", "-Enter")));
    }

    #[test]
    fn dashboard_keys_say_ctrl_c_stops_first() {
        assert!(KEYS_DASHBOARD.contains("Ctrl-C             stop: the answer or workflow step in view"), "{KEYS_DASHBOARD}");
        assert!(KEYS_DASHBOARD.contains("With nothing\n                     running, leave like /quit"), "{KEYS_DASHBOARD}");
    }

    /// Keeps the chat's messages; everything else is ignored.
    #[cfg(unix)]
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<(String, String)>>);

    #[cfg(unix)]
    impl ui::Frontend for Recorder {
        fn step(&self, _: &str) {}
        fn info(&self, _: &str) {}
        fn warn(&self, _: &str) {}
        fn panel(&self, _: &str, _: &str) {}
        fn choose(&self, _: &str, _: &str, _: &[&str]) -> Result<usize> {
            Ok(0)
        }
        fn confirm(&self, _: &str, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn input(&self, _: &str) -> Result<String> {
            Ok(String::new())
        }
        fn multiline(&self, _: &str) -> Result<String> {
            Ok(String::new())
        }
        fn question(&self, _: &str, _: &crate::results::Ask) -> Result<String> {
            Ok(String::new())
        }
        fn agent_started(&self, _: &str, _: &str) {}
        fn agent_line(&self, _: &str, _: &str) {}
        fn agent_finished(&self, _: &str, _: u64, _: bool, _: Option<agent::Usage>) {}
        fn state(&self, _: &crate::state::State) {}
        fn finish(&self, _: &str, _: bool) {}
        fn chat_read(&self) -> Option<String> {
            None
        }
        fn chat_message(&self, role: &str, _: &str, text: &str) {
            self.0.lock().unwrap().push((role.to_string(), text.to_string()));
        }
        fn chat_info(&self, _: &str, _: bool, _: usize, _: &Usage) {}
        fn chat_clear(&self) {}
        fn workflow_active(&self, _: bool) {}
        fn side_chat(&self) -> bool {
            true
        }
        fn close(&self, _: &str) {}
    }

    /// Stops the chat's run `label` as soon as it starts, like Ctrl-C.
    #[cfg(unix)]
    fn stop_when_running(label: &str) -> std::thread::JoinHandle<()> {
        let label = label.to_string();
        std::thread::spawn(move || {
            agent::wait_running(&label);
            agent::stop(agent::Kind::Chat);
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_stopped_answer_is_dropped_and_the_chat_goes_on() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let last = || shown.0.lock().unwrap().last().cloned().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.dir = dir.path().to_path_buf();
        s.root = dir.path().to_path_buf();
        s.agent = "sh".into();
        s.cfg.agents.insert("sh".into(), agent::sh_agent("sleep 30"));
        let shared = Shared { work: Mutex::new(None) };

        let stopper = stop_when_running("chat-1");
        s.say("and cursors?", &shared);
        stopper.join().unwrap();
        assert_eq!(last(), ("system".into(), "Stopped. sh's answer was dropped; your message isn't part of the conversation.".into()));
        assert!(!shown.0.lock().unwrap().iter().any(|(_, t)| t.contains("failed")));
        assert_eq!(s.turns.len(), 2, "no turn saved");

        // The next message is answered as usual.
        s.cfg.agents.insert("sh".into(), agent::sh_agent("echo offset it is"));
        s.say("so?", &shared);
        assert_eq!(last(), ("assistant".into(), "offset it is".into()));
        assert_eq!(s.turns.len(), 4);
        assert_eq!(s.turns[2].text, "so?");

        // A stopped /compact leaves the conversation alone.
        s.cfg.agents.insert("sh".into(), agent::sh_agent("sleep 30"));
        let stopper = stop_when_running("chat-3-compact");
        s.compact("");
        stopper.join().unwrap();
        assert_eq!(last(), ("system".into(), "Compacting stopped, the conversation is unchanged.".into()));
        assert_eq!(s.turns.len(), 4);
    }

    #[test]
    fn chat_args_point_claude_memory_at_the_conversation() {
        let mut s = session();
        s.dir = PathBuf::from("/w/chats/x\"y");
        let args = s.chat_args(&s.cfg.agents["claude"]);
        assert_eq!(args[0], "--settings");
        let v: serde_json::Value = serde_json::from_str(&args[1]).expect("still valid JSON with a quote in the path");
        assert_eq!(v["autoMemoryDirectory"], "/w/chats/x\"y/memory");
        assert!(s.chat_args(&s.cfg.agents["codex"]).is_empty());
    }
}

