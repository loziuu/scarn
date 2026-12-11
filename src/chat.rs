//! Chat with the agent of your choice. Runs on its own thread: the main
//! thread runs workflows (`/run`), and the chat carries on next to them,
//! read-only, so you can ask about the work while it happens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};

use crate::agent::{self, Invocation, Usage};
use crate::config::{self, AgentConfig, Config, Live};
use crate::db::{ChatRow, Db, NewTurn};
use crate::kb::{self, Hit, KnowledgeBases};
use crate::prompt;
use crate::report;
use crate::state::{State, project_dir};
use crate::tools;
use crate::ui;
use crate::workflow::defs::Layers;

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

#[derive(Debug, Clone)]
pub struct Turn {
    /// user | assistant | summary
    pub role: String,
    pub who: String,
    pub text: String,
}

pub struct ChatSession {
    root: PathBuf,
    /// Shared with the workflows the chat starts: the chat's agent is its
    /// `chat` step, `/agent` and `/kb` write to it.
    cfg: Live,
    /// The agent's own session, when it can resume one; per agent, so
    /// switching back and forth keeps each one's memory.
    sessions: HashMap<String, String>,
    /// How many turns each agent's native session has already seen.
    seen: HashMap<String, usize>,
    turns: Vec<Turn>,
    kb: Option<KnowledgeBases>,
    attached: Vec<Hit>,
    dir: PathBuf,
    n: usize,
    cost: Usage,
    /// `~/.scarn/scarn.db`; None when it couldn't be opened (the chat goes
    /// on without it).
    db: Option<Db>,
    /// This conversation's row, created with its first turn so an empty
    /// chat leaves nothing behind.
    chat_id: Option<i64>,
    /// The database after a failed write: nothing more is written to it,
    /// but discarding the chat still deletes its row.
    failed_db: Option<Db>,
    /// Set when `/clear` couldn't make a new folder: `dir` is still the
    /// previous chat's, with its row and files, so this conversation isn't
    /// stored and discarding it leaves that folder alone.
    old_dir: bool,
    /// Set when this conversation was brought back with `/chats`: discarding
    /// it deletes what was said before it was resumed too.
    resumed: bool,
    /// Where tool files are looked up (`<root>/.scarn`, the config dir).
    layers: Layers,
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
  /agent [name]      show the agents, or switch (the new one hears what it missed);
                     workflow steps without an agent of their own use it too
  /kb <query>        attach knowledge-base sources to your next message
  /kb on | off       turn the knowledge base on or off for this project: writes
                     [kb] enabled in .scarn/config.toml. On, agents may search it
                     (`scarn kb`); off, they can't and no step gets retrieved text
  /compact [focus]   have the agent summarize the conversation; the summary replaces
                     it (and the agents' sessions). `focus` says what to keep most
  /clear             clear the window and forget the conversation (also /new);
                     Claude's memory is per conversation, so it starts empty too
  /chats [n]         this project's earlier chats, n per page (10); Enter resumes one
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
  Every conversation is stored in ~/.scarn/scarn.db: its turns (compacted ones
  too) and the agent sessions it started. Its folder, ~/.scarn/work/<project>/
  chats/<time>/, keeps the agent prompts, outputs and memory. Discarding when
  leaving deletes both; an empty one leaves nothing behind. /chats brings an
  earlier one back.";

const KEYS_DASHBOARD: &str = "\
Keys (dashboard)
  Enter              send            Shift-Enter  new line
  Ctrl-Backspace     delete the word before the cursor   Delete  the character after it
  ← → Ctrl-← Ctrl-→  move the cursor: a character, a word
  ↑ ↓                move a line; on the first / last line, the prompts sent before
  PgUp PgDn End      scroll the chat
  Ctrl-S             session pane: hide or show it in the chat view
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
    pub fn new(root: PathBuf, cfg: Live, agent: Option<String>) -> Result<ChatSession> {
        let kb = {
            let c = cfg.read();
            let agent = match &agent {
                Some(a) => a.clone(),
                None => c.agent_for("chat")?.0.to_string(),
            };
            if !c.agents.contains_key(&agent) {
                bail!("no agent `{agent}` configured (have: {})", c.agents.keys().cloned().collect::<Vec<_>>().join(", "));
            }
            KnowledgeBases::from_config(&c.kb)
        };
        // `--agent` is `/agent` at startup.
        if let Some(a) = &agent {
            cfg.update(|c| c.use_agent(a));
        }
        let dir = new_chat_dir(&root)?;
        let db = Db::open().map_err(|e| ui::warn(&format!("Chat history database unavailable, chats are kept only as files: {e:#}"))).ok();
        Ok(ChatSession {
            layers: Layers::new(Some(&root)),
            root,
            cfg,
            sessions: HashMap::new(),
            seen: HashMap::new(),
            turns: vec![],
            kb,
            attached: vec![],
            dir,
            n: 0,
            cost: Usage::default(),
            db,
            chat_id: None,
            failed_db: None,
            old_dir: false,
            resumed: false,
        })
    }

    /// Writes to this conversation's rows in the database, creating its
    /// chat row first if needed. A failure is said once, then the chat goes
    /// on without the database.
    fn store(&mut self, f: impl FnOnce(&mut Db, i64) -> Result<()>) {
        if self.old_dir {
            return;
        }
        let Some(db) = self.db.as_mut() else { return };
        let r = (|| {
            let id = match self.chat_id {
                Some(id) => id,
                None => *self.chat_id.insert(db.chat(&self.root, &self.dir)?),
            };
            f(db, id)
        })();
        if let Err(e) = r {
            self.failed_db = self.db.take();
            self.system(&format!("Couldn't write to the chat history database, the rest of this chat is kept only as files: {e:#}"));
        }
    }

    /// Forgets the conversation; the old one stays on disk, the next one
    /// gets a directory of its own.
    fn clear(&mut self) {
        self.turns.clear();
        self.sessions.clear();
        self.seen.clear();
        self.attached.clear();
        self.chat_id = None;
        self.resumed = false;
        match new_chat_dir(&self.root) {
            Ok(dir) => {
                self.dir = dir;
                self.n = 0;
                self.old_dir = false;
            }
            Err(e) => {
                self.old_dir = true;
                self.system(&format!("Couldn't make a folder for the new chat, so it isn't kept in the chat history database: {e:#}"));
            }
        }
    }

    /// Asks whether to keep the conversation. Returns true to stay.
    fn leave(&mut self) -> bool {
        if self.turns.is_empty() {
            self.discard();
            return false;
        }
        let whole = if self.resumed { " Discard deletes this whole conversation, also what was said before you resumed it." } else { "" };
        let body = format!(
            "Save keeps the conversation in {} and its folder (agent prompts, outputs, memory)\n{}\n\n\
             Discard deletes both. Workflows started from this chat keep their own state.{whole}",
            crate::db::path().display(),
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
            // Each turn was stored as it came: saving is leaving it be.
            _ => false,
        }
    }

    /// Deletes this conversation's folder, and only that.
    fn discard(&mut self) {
        let chats = project_dir(&self.root).join(crate::state::CHATS);
        if !self.old_dir && self.dir.parent() == Some(chats.as_path()) && self.dir.starts_with(crate::state::work_root()) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        if let (Some(db), Some(id)) = (self.db.as_ref().or(self.failed_db.as_ref()), self.chat_id.take()) {
            let _ = db.delete_chat(id);
        }
        self.turns.clear();
    }

    /// The agent the chat talks to: the `chat` step's in the shared config.
    fn agent(&self) -> String {
        let c = self.cfg.read();
        c.agent_for("chat").map(|(n, _)| n.to_string()).unwrap_or_else(|_| c.default_agent.clone())
    }

    /// The chat's agent, by name and configuration.
    fn agent_cfg(&self) -> Option<(String, AgentConfig)> {
        let name = self.agent();
        let a = self.cfg.read().agents.get(&name).cloned()?;
        Some((name, a))
    }

    /// Whether the knowledge base is on (`/kb on|off`, the config files).
    fn kb_on(&self) -> bool {
        self.kb.is_some()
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
        let Some((name, cfg)) = self.agent_cfg() else { return };
        let text = match self.compact_prompt(focus) {
            Ok(t) => t,
            Err(e) => return self.system(&format!("{e:#}")),
        };
        self.system(&format!("Asking {name} to compact {} messages…", self.turns.len()));
        self.n += 1;
        let label = format!("chat-{}-compact", self.n);
        let result = agent::run_full(&Invocation {
            agent_name: &name,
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
                // The database keeps the turns it replaces: a summary is appended.
                let agent = name.clone();
                self.store(|db, c| {
                    db.add_turns(c, &[NewTurn { role: "summary", who: &agent, text: out.report.trim(), usage: out.usage.as_ref(), session: out.session_id.as_deref() }])?;
                    match &out.session_id {
                        Some(id) => db.add_session(c, &agent, id),
                        None => Ok(()),
                    }
                });
                let before = self.turns.len();
                self.turns = vec![Turn { role: "summary".into(), who: name.clone(), text: out.report.trim().to_string() }];
                // Every agent starts over from the summary.
                self.sessions.clear();
                self.seen.clear();
                ui::chat_clear();
                ui::chat_message("assistant", "summary", out.report.trim());
                self.system(&format!("Compacted {before} messages into this summary; the next message starts from it."));
            }
            Ok(_) => self.system(&format!("{name} returned an empty summary; the conversation is unchanged.")),
            Err(e) if e.is::<agent::Stopped>() => self.system("Compacting stopped, the conversation is unchanged."),
            Err(e) => self.system(&format!("Compacting failed, the conversation is unchanged: {e:#}")),
        }
    }

    fn info(&self) {
        ui::chat_info(&self.agent(), self.kb_on(),self.attached.len(), &self.cost);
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
                let memory = if self.cfg.read().agents.values().any(|a| !a.chat_args.is_empty()) { ", with an empty agent memory" } else { "" };
                self.system(&format!("Cleared: the next message starts a new conversation{memory}."));
            }
            "compact" => self.compact(arg),
            "chats" => self.chats_page(arg, shared),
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

    /// `/chats [n]`: this project's other stored chats, latest first, `n` per
    /// page; picking one resumes it. While a workflow runs, the dialogs
    /// belong to it: the first page is printed instead (like `/work`).
    fn chats_page(&mut self, arg: &str, shared: &Shared) {
        let size = if arg.is_empty() { Some(CHATS_PAGE) } else { arg.parse::<u32>().ok().filter(|n| (1..=MAX_CHATS_PAGE).contains(n)) };
        let Some(size) = size.map(i64::from) else { return self.system(CHATS_USAGE) };
        let mut page = 0;
        loop {
            let Some(db) = self.db.as_ref() else {
                return self.system("The chat history database is unavailable, so there are no chats to list.");
            };
            let listed = db.chat_count(&self.root, self.chat_id).and_then(|count| Ok((count, db.chats(&self.root, self.chat_id, size, page * size)?)));
            let (count, rows) = match listed {
                Ok(l) => l,
                Err(e) => return self.system(&format!("Couldn't read the chat history: {e:#}")),
            };
            if count == 0 {
                return self.system("No other chats stored for this project yet.");
            }
            let pages = (count + size - 1) / size;
            let lines = chat_lines(&rows);
            let title = format!("Chats · page {} of {pages}", page + 1);
            if shared.active().is_some() {
                return self.system(&format!(
                    "{title}: {count} other chats in this project.\n\n{}\n\nPick one to resume once the workflow is done or paused.",
                    lines.join("\n")
                ));
            }
            let body = format!("{count} other chats in this project. Enter resumes the selected one.");
            let mut options: Vec<&str> = lines.iter().map(String::as_str).collect();
            let next = page + 1 < pages;
            if next {
                options.push("Next page");
            }
            if page > 0 {
                options.push("Previous page");
            }
            options.push("Close");
            let pick = match ui::choose_in(&title, &body, &options) {
                Ok(i) => i,
                Err(_) => return,
            };
            match options.get(pick).copied() {
                _ if pick < rows.len() => {
                    let _ = self.resume_chat(&rows[pick]);
                    return;
                }
                Some("Next page") => page += 1,
                Some("Previous page") => page -= 1,
                _ => return,
            }
        }
    }

    /// Makes a stored chat the conversation: its row, its folder, its turns
    /// from the last summary on, and the agents' sessions where they can
    /// resume them. The conversation you were in stays stored as it is (an
    /// empty one is discarded, as when leaving). If the chat can't be
    /// brought back, says why and leaves everything as it was.
    fn resume_chat(&mut self, row: &ChatRow) -> Result<()> {
        let loaded = (|| {
            let Some(db) = self.db.as_ref() else { bail!("the chat history database is unavailable") };
            let stored = db.turns(row.id)?;
            // The folder holds the agents' files and memory: bring it back if it went.
            std::fs::create_dir_all(&row.dir).map_err(|e| anyhow::anyhow!("couldn't create its folder {}: {e}", row.dir.display()))?;
            Ok(stored)
        })();
        let stored = match loaded {
            Ok(s) => s,
            Err(e) => {
                self.system(&format!("Couldn't resume the chat, you're still in this one: {e:#}"));
                return Err(e);
            }
        };
        if self.turns.is_empty() {
            self.discard();
        }
        // After a /compact the summary stands in for what came before it.
        let from = stored.iter().rposition(|t| t.role == "summary").unwrap_or(0);
        let stored = &stored[from..];
        self.sessions.clear();
        self.seen.clear();
        let resumable: Vec<String> = self.cfg.read().agents.iter().filter(|(_, a)| a.resume.is_some()).map(|(n, _)| n.clone()).collect();
        for name in resumable {
            if let Some((i, id)) = stored.iter().enumerate().rev().find_map(|(i, t)| (t.role == "assistant" && t.who == name).then_some(t.session_id.as_ref().map(|id| (i, id))).flatten()) {
                self.sessions.insert(name.clone(), id.clone());
                // Its session holds everything up to its answer.
                self.seen.insert(name, i + 1);
            }
        }
        self.turns = stored.iter().map(|t| Turn { role: t.role.clone(), who: t.who.clone(), text: t.text.clone() }).collect();
        self.chat_id = Some(row.id);
        self.dir = row.dir.clone();
        self.n = last_run(&self.dir);
        self.attached.clear();
        self.old_dir = false;
        self.resumed = true;
        ui::chat_clear();
        for t in &self.turns {
            match t.role.as_str() {
                "user" => ui::chat_message("user", "you", t.text.trim()),
                "summary" => ui::chat_message("assistant", "summary", t.text.trim()),
                _ => ui::chat_message("assistant", &t.who, t.text.trim()),
            }
        }
        self.system(&format!(
            "Resumed the chat from {} ({} {}). Your next message continues it.",
            local_time(&row.last_at),
            row.turns,
            if row.turns == 1 { "message" } else { "messages" }
        ));
        Ok(())
    }

    fn switch_agent(&mut self, name: &str) {
        if name.is_empty() {
            let current = self.agent();
            let list = self
                .cfg
                .read()
                .agents
                .iter()
                .map(|(n, a)| {
                    let mark = if *n == current { "▸" } else { " " };
                    let ok = if agent::available(a) { "" } else { "  (not on PATH)" };
                    format!("{mark} {n}  {}{ok}", a.command)
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.system(&format!("Agents (`/agent <name>` to switch):\n{list}"));
            return;
        }
        let found = self.cfg.read().agents.get(name).cloned();
        match found {
            None => self.system(&format!("No agent `{name}`. `/agent` lists them.")),
            Some(a) if !agent::available(&a) => self.system(&format!("`{}` isn't on PATH, so `{name}` can't run here.", a.command)),
            Some(_) => {
                self.cfg.update(|c| c.use_agent(name));
                self.system(&format!(
                    "Now chatting with {name}. It gets the conversation so far with your next message. \
                     Workflows use it too, from their next step, wherever no agent is set for the step."
                ));
            }
        }
    }

    fn kb_command(&mut self, arg: &str) {
        match arg {
            "on" | "off" => match self.kb_switch(arg == "on") {
                Ok(msg) => self.system(&msg),
                Err(e) => self.system(&format!("Knowledge base unchanged: {e:#}")),
            },
            "" => self.system(&format!(
                "Knowledge base is {} for this project; {} sources attached to your next message.\n\
                 `/kb <query>` attaches, `/kb on|off` turns it on or off (in .scarn/config.toml).",
                if self.kb_on() { "on: agents can search it with `scarn kb`" } else { "off" },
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

    /// `/kb on|off`: writes the project's config file, then reloads `[kb]`
    /// from the files, so the chat, its tools and the workflows it started
    /// (from their next step) all follow it.
    fn kb_switch(&mut self, on: bool) -> Result<String> {
        let file = config::set_project_kb(&self.root, on)?;
        let kb = Config::load(Some(&self.root))?.kb;
        self.cfg.update(|c| c.kb = kb);
        self.kb = KnowledgeBases::from_config(&self.cfg.read().kb);
        let place = file.map(|f| format!(" ({})", f.strip_prefix(&self.root).unwrap_or(&f).display())).unwrap_or_default();
        Ok(match (on, &self.kb) {
            (false, _) => {
                self.attached.clear();
                format!("Knowledge base off for this project{place}: no `scarn kb`, no kb tool, no retrieved text in prompts. `/kb on` to turn it back on.")
            }
            (true, Some(k)) => format!("Knowledge base on for this project{place}: {} source(s).", k.len()),
            (true, None) => format!(
                "Nothing in this project turns it off any more{place}, but it's still off: `[kb] enabled = false` or no \
                 enabled source in {}.",
                config::config_dir().join("config.toml").display()
            ),
        })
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
        let kb_block = kb::prompt_block(&self.attached, self.cfg.read().kb.max_chars);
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
        let seen = if resumed { self.seen.get(&self.agent()).copied().unwrap_or(0) } else { 0 };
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
        // A chat during a workflow runs read-only: only readonly tools (TL8).
        let tools = tools::available(&self.layers, &self.cfg.read(), work.is_some()).tools;
        if resumed {
            // The agent remembers its own conversation: just what's new, and
            // a line naming its tools, in case it compacted the first prompt
            // away (TL7).
            let mut p = String::new();
            for block in [tools::reminder(&tools), if work.is_some() { format!("{mode_rules}\n{workflow}") } else { String::new() }, kb_block, history] {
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
            ("tools", tools::prompt_block(&tools)?),
            ("history", history),
            ("message", message.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Ok(prompt::render(&prompt::template("chat.md")?, &vars))
    }

    fn say(&mut self, message: &str, shared: &Shared) {
        let Some((name, cfg)) = self.agent_cfg() else { return };
        let work = shared.active();
        let session = self.sessions.get(&name).cloned();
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
            agent_name: &name,
            agent: &cfg,
            prompt: &text,
            prompt_file: &prompt_file,
            out_file: &out_file,
            cwd: &self.root,
            readonly: work.is_some(),
            label: &label,
            extra_args: &extra,
        });
        match result {
            Ok(out) => {
                self.turns.push(Turn { role: "user".into(), who: "you".into(), text: message.into() });
                self.turns.push(Turn { role: "assistant".into(), who: name.clone(), text: out.report.clone() });
                let agent = name.clone();
                self.store(|db, c| {
                    db.add_turns(
                        c,
                        &[
                            NewTurn { role: "user", who: "you", text: message, usage: None, session: None },
                            NewTurn { role: "assistant", who: &agent, text: &out.report, usage: out.usage.as_ref(), session: out.session_id.as_deref() },
                        ],
                    )?;
                    // Which session answered, whether or not the agent can resume it.
                    match &out.session_id {
                        Some(id) => db.add_session(c, &agent, id),
                        None => Ok(()),
                    }
                });
                if let Some(id) = out.session_id
                    && cfg.resume.is_some()
                {
                    self.sessions.insert(name.clone(), id);
                    // Its session now holds everything up to here.
                    self.seen.insert(name.clone(), self.turns.len());
                }
                self.cost.add(&out.usage.unwrap_or_default());
                self.attached.clear();
                ui::chat_message("assistant", &name, out.report.trim());
            }
            // Dropped like a failure: no turn, the kept session stays as it was.
            Err(e) if e.is::<agent::Stopped>() => {
                self.system(&format!("Stopped. {name}'s answer was dropped; your message isn't part of the conversation."))
            }
            Err(e) => self.system(&format!("{name} failed: {e:#}")),
        }
        self.info();
    }
}

/// `/chats` page size without an argument, and the most it takes.
const CHATS_PAGE: u32 = 10;
const MAX_CHATS_PAGE: u32 = 100;
const CHATS_USAGE: &str = "Usage: /chats [n], n from 1 to 100 chats per page (10 by default).";
/// Characters of a chat's first message `/chats` shows.
const PREVIEW: usize = 60;

/// `/chats` rows: the last turn's time, the message count (aligned to the
/// page's widest) and the first message on one line.
fn chat_lines(rows: &[ChatRow]) -> Vec<String> {
    let width = rows.iter().map(|r| r.turns.to_string().len()).max().unwrap_or(1);
    rows.iter()
        .map(|r| {
            let unit = if r.turns == 1 { "message " } else { "messages" };
            format!("{}   {:>width$} {unit}  {}", local_time(&r.last_at), r.turns, preview(&r.preview))
        })
        .collect()
}

/// A message on one line (whitespace collapsed), cut to `PREVIEW` characters with `…`.
fn preview(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= PREVIEW {
        return line;
    }
    let mut cut: String = line.chars().take(PREVIEW - 1).collect();
    cut.push('…');
    cut
}

/// A stored RFC 3339 time as local `2026-12-04 11:40` (as stored if it doesn't parse).
fn local_time(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|_| at.to_string())
}

/// The highest `chat-N` run number in a chat folder, so a resumed chat's
/// runs don't overwrite earlier prompts and outputs.
fn last_run(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            let digits: String = name.strip_prefix("chat-")?.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .max()
        .unwrap_or(0)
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
        s.agent(),
        s.root.display()
    ));
    loop {
        // The main thread reports a workflow's end itself.
        while done.try_recv().is_ok() {}
        let line = match ui::chat_read() {
            Some(l) => l,
            // Input closed (Ctrl-D): keep the conversation (already stored).
            None => break,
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
    use crate::config::Config;

    fn session() -> ChatSession {
        let mut cfg = Config::load(None).unwrap();
        cfg.use_agent("claude");
        ChatSession {
            root: PathBuf::from("/repo"),
            cfg: Live::new(cfg),
            sessions: HashMap::new(),
            seen: HashMap::new(),
            turns: vec![
                Turn { role: "user".into(), who: "you".into(), text: "how is pagination done?".into() },
                Turn { role: "assistant".into(), who: "claude".into(), text: "offset/limit in api.rs".into() },
            ],
            kb: None,
            attached: vec![],
            dir: PathBuf::from("/tmp"),
            n: 0,
            cost: Usage::default(),
            db: None,
            chat_id: None,
            failed_db: None,
            old_dir: false,
            resumed: false,
            layers: Layers::default(),
        }
    }

    #[test]
    fn kb_off_and_on_write_the_project_config_and_follow_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = tmp.path().to_path_buf();
        std::fs::create_dir_all(tmp.path().join(".scarn")).unwrap();
        std::fs::write(tmp.path().join(".scarn/config.toml"), "[kb.sources.x]\nurl = \"http://x\"\n").unwrap();
        s.kb_command("off");
        assert!(std::fs::read_to_string(tmp.path().join(".scarn/config.toml")).unwrap().contains("enabled = false"));
        assert!(!s.kb_on() && !s.cfg.read().kb.enabled);
        s.kb_command("on");
        assert!(s.kb_on() && s.cfg.read().kb.enabled);
        assert_eq!(std::fs::read_to_string(tmp.path().join(".scarn/config.toml")).unwrap(), "[kb.sources.x]\nurl = \"http://x\"\n");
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
        assert_eq!(p, "scarn tools you can run: scarn kb. Details: scarn tools <name>.\nand cursors?");
    }

    /// `s` with no knowledge base and the tool files in `repo`.
    fn with_tools(s: &mut ChatSession, repo: &Path) {
        s.cfg.update(|c| {
            c.kb.sources.insert("x".into(), crate::config::KbSource { url: Some("http://x".into()), enabled: false, ..Default::default() });
        });
        s.layers = Layers { repo: Some(repo.join(".scarn")), global: None };
    }

    fn tool(repo: &Path, name: &str, text: &str) {
        let p = repo.join(".scarn/tools").join(format!("{name}.md"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn a_fresh_turn_gets_the_tools_block_a_resumed_one_the_reminder() {
        let repo = tempfile::tempdir().unwrap();
        let mut s = session();
        with_tools(&mut s, repo.path());
        let none = s.prompt("hi", None, false).unwrap();
        assert!(!none.contains("Tools scarn provides") && !none.contains("scarn tools"), "{none}");
        s.seen.insert("claude".into(), 2);
        assert_eq!(s.prompt("hi", None, true).unwrap(), "hi", "no tools, no reminder");

        tool(repo.path(), "db", "---\ndescription: Query the dev database.\nrun: ./db.sh\nusage: '\"<sql>\"'\nreadonly: true\n---\nThe body.\n");
        tool(repo.path(), "deploy", "---\ndescription: Deploy to dev.\nrun: ./deploy.sh\n---\n");
        let fresh = s.prompt("hi", None, false).unwrap();
        assert!(fresh.contains("## Tools scarn provides"), "{fresh}");
        assert!(fresh.contains("- `scarn tools run db \"<sql>\"`: Query the dev database.") && fresh.contains("- `scarn tools run deploy`: Deploy to dev."), "{fresh}");
        assert!(!fresh.contains("scarn tools you can run"), "{fresh}");
        let resumed = s.prompt("hi", None, true).unwrap();
        assert_eq!(resumed, "scarn tools you can run: scarn tools run db, scarn tools run deploy. Details: scarn tools <name>.\nhi");
        assert!(!s.compact_prompt("").unwrap().contains("scarn tools"), "compaction gets no tools");
    }

    #[test]
    fn during_a_workflow_the_chat_is_told_only_readonly_tools() {
        let repo = tempfile::tempdir().unwrap();
        let mut s = session();
        with_tools(&mut s, repo.path());
        tool(repo.path(), "db", "---\ndescription: Query the dev database.\nrun: ./db.sh\nreadonly: true\n---\n");
        tool(repo.path(), "deploy", "---\ndescription: Deploy to dev.\nrun: ./deploy.sh\n---\n");
        let w = ActiveWork { slug: "add-cursors".into(), state_md: "/w/state.md".into(), dir: "/w".into() };
        let fresh = s.prompt("hi", Some(&w), false).unwrap();
        assert!(fresh.contains("scarn tools run db") && !fresh.contains("deploy"), "{fresh}");
        let resumed = s.prompt("hi", Some(&w), true).unwrap();
        assert!(resumed.starts_with("scarn tools you can run: scarn tools run db. Details"), "{resumed}");
    }

    #[test]
    fn a_resumed_session_hears_what_other_agents_were_told() {
        let mut s = session();
        s.seen.insert("claude".into(), 2);
        s.turns.push(Turn { role: "user".into(), who: "you".into(), text: "asked codex something".into() });
        s.turns.push(Turn { role: "assistant".into(), who: "codex".into(), text: "codex answered".into() });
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
            s.turns.push(Turn { role: "user".into(), who: "you".into(), text: format!("message {i} {}", "x".repeat(40)) });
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
        s.turns = vec![Turn { role: "summary".into(), who: "claude".into(), text: "Agreed: cursor pagination on created_at.".into() }];
        let p = s.prompt("go on", None, false).unwrap();
        assert!(p.contains("**Summary of the earlier conversation (compacted):** Agreed: cursor pagination"));
        assert!(s.context().contains("**summary of the earlier conversation**: Agreed"));
    }

    #[test]
    fn dashboard_keys_name_shift_enter_for_a_new_line() {
        assert!(KEYS_DASHBOARD.contains("Shift-Enter  new line"), "{KEYS_DASHBOARD}");
        assert!(KEYS_DASHBOARD.contains("Ctrl-Backspace     delete the word before the cursor   Delete  the character after it"), "{KEYS_DASHBOARD}");
        assert!(!KEYS_DASHBOARD.contains("Shift-Backspace"), "Shift-Backspace no longer deletes a word: {KEYS_DASHBOARD}");
        assert!(KEYS_DASHBOARD.contains("Ctrl-S             session pane"), "{KEYS_DASHBOARD}");
        for key in ["Ctrl-T", "Tab / Shift-Tab", "Alt-1..9", "Alt-Y", "Alt-E", "pause the work"] {
            assert!(KEYS_DASHBOARD.contains(key), "{key}: {KEYS_DASHBOARD}");
        }
        assert!(!KEYS_DASHBOARD.contains("switches to the workflow"), "{KEYS_DASHBOARD}");
        // Split, so a grep for the old key over src only finds real UI text.
        assert!(!KEYS_DASHBOARD.contains(concat!("Alt", "-Enter")), "{KEYS_DASHBOARD}");
        assert!(!help().contains(concat!("Alt", "-Enter")));
    }

    #[test]
    fn dashboard_keys_name_the_cursor_keys() {
        for line in [
            "  ← → Ctrl-← Ctrl-→  move the cursor: a character, a word\n",
            "  ↑ ↓                move a line; on the first / last line, the prompts sent before\n",
            "  PgUp PgDn End      scroll the chat\n",
        ] {
            assert!(KEYS_DASHBOARD.contains(line), "{line:?}: {KEYS_DASHBOARD}");
        }
        assert!(!KEYS_DASHBOARD.contains("↑↓ PgUp"), "↑↓ no longer scroll the chat: {KEYS_DASHBOARD}");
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
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("sleep 30")));
        s.db = Some(Db::memory());
        let shared = Shared { work: Mutex::new(None) };

        let stopper = stop_when_running("chat-1");
        s.say("and cursors?", &shared);
        stopper.join().unwrap();
        assert_eq!(last(), ("system".into(), "Stopped. sh's answer was dropped; your message isn't part of the conversation.".into()));
        assert!(!shown.0.lock().unwrap().iter().any(|(_, t)| t.contains("failed")));
        assert_eq!(s.turns.len(), 2, "no turn saved");
        assert_eq!(s.chat_id, None, "a stopped answer stores nothing, not even the chat");

        // The next message is answered as usual.
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo offset it is")));
        s.say("so?", &shared);
        assert_eq!(last(), ("assistant".into(), "offset it is".into()));
        assert_eq!(s.turns.len(), 4);
        assert_eq!(s.turns[2].text, "so?");
        let row = |s: &ChatSession| s.db.as_ref().unwrap().dump(s.chat_id.unwrap()).0;
        let t = |r: &str, w: &str, x: &str| (r.to_string(), w.to_string(), x.to_string());
        // Stored as the agent answered, untrimmed.
        assert_eq!(row(&s), vec![t("user", "you", "so?"), t("assistant", "sh", "offset it is\n")]);

        // A stopped /compact leaves the conversation alone.
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("sleep 30")));
        let stopper = stop_when_running("chat-3-compact");
        s.compact("");
        stopper.join().unwrap();
        assert_eq!(last(), ("system".into(), "Compacting stopped, the conversation is unchanged.".into()));
        assert_eq!(s.turns.len(), 4);

        // A compact appends the summary; the turns it replaced stay stored.
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo they settled on offset")));
        s.compact("");
        assert_eq!(s.turns.len(), 1);
        assert_eq!(row(&s), vec![t("user", "you", "so?"), t("assistant", "sh", "offset it is\n"), t("summary", "sh", "they settled on offset")]);

        // /clear starts a new chat row; discarding deletes only that one.
        let first = s.chat_id.unwrap();
        s.clear();
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo fresh")));
        s.say("new topic", &shared);
        let second = s.chat_id.unwrap();
        assert_ne!(first, second);
        s.discard();
        let db = s.db.as_ref().unwrap();
        assert!(db.dump(second).0.is_empty(), "the discarded chat is gone");
        assert_eq!(db.dump(first).0.len(), 3, "the earlier one stays");
    }

    #[cfg(unix)]
    #[test]
    fn discarding_after_a_failed_write_removes_the_chat_row() {
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = dir.path().join("chat");
        s.db = Some(Db::open_at(&file).unwrap());
        // The chat row is created, then the write itself fails.
        s.store(|_, _| bail!("disk full"));
        assert!(s.db.is_none(), "the chat goes on without the database");
        s.discard();
        assert!(Db::open_at(&file).unwrap().chat_dirs().is_empty(), "the discarded chat's row is still in the database");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_after_stored_turns_still_lets_discard_remove_them() {
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = dir.path().join("chat");
        s.db = Some(Db::open_at(&file).unwrap());
        s.store(|db, c| db.add_turns(c, &[NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }]));
        s.store(|_, _| bail!("disk full"));
        assert_eq!(shown.0.lock().unwrap().iter().filter(|(_, t)| t.contains("Couldn't write")).count(), 1, "said once");
        // Nothing more is written once a write failed.
        s.store(|_, _| panic!("wrote after a failure"));
        s.discard();
        assert!(Db::open_at(&file).unwrap().chat_dirs().is_empty());
    }

    /// An agent like Claude's stream-json output, without a `resume` setting.
    #[cfg(unix)]
    fn stream_agent(session: &str, result: &str, cost: f64) -> AgentConfig {
        let mut a = agent::sh_agent(&format!(
            "printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session}\",\"model\":\"m\"}}' \
             '{{\"type\":\"result\",\"is_error\":false,\"num_turns\":1,\"result\":\"{result}\",\"session_id\":\"{session}\",\"total_cost_usd\":{cost}}}'"
        ));
        a.output = crate::config::OutputFormat::ClaudeStreamJson;
        a
    }

    #[cfg(unix)]
    #[test]
    fn sessions_and_costs_are_stored_for_an_agent_without_resume() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.turns.clear();
        s.cfg.update(|c| c.use_agent("sj"));
        s.db = Some(Db::open_at(&dir.path().join("scarn.db")).unwrap());
        let shared = Shared { work: Mutex::new(None) };
        s.cfg.update(|c| c.agents.insert("sj".into(), stream_agent("sess-1", "offset", 0.5)));
        s.say("how?", &shared);
        assert!(s.sessions.is_empty(), "it can't resume, so the session isn't kept for the next message");
        s.cfg.update(|c| c.agents.insert("sj".into(), stream_agent("sess-2", "they chose offset", 0.25)));
        s.compact("");
        assert_eq!(s.turns.len(), 1, "compacted");
        let db = s.db.as_ref().unwrap();
        let c = s.chat_id.unwrap();
        assert_eq!(db.dump(c).1, vec!["sess-1", "sess-2"], "both sessions recorded");
        assert_eq!(
            db.costs(c),
            vec![("user".to_string(), None), ("assistant".to_string(), Some(0.5)), ("summary".to_string(), Some(0.25))],
            "the summary turn stores what compacting cost"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_chat_leaves_no_row_and_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.turns.clear();
        let file = dir.path().join("scarn.db");
        s.db = Some(Db::open_at(&file).unwrap());
        assert!(!s.leave(), "leaves without asking");
        assert!(!s.dir.exists());
        assert!(Db::open_at(&file).unwrap().chat_dirs().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn leaving_a_cleared_chat_removes_only_the_new_one() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo first")));
        s.db = Some(Db::open_at(&dir.path().join("scarn.db")).unwrap());
        let shared = Shared { work: Mutex::new(None) };
        s.say("old topic", &shared);
        let old = s.dir.clone();
        s.clear();
        let new = s.dir.clone();
        assert_ne!(old, new);
        assert!(!s.leave());
        assert!(old.exists() && !new.exists(), "only the new, empty folder goes");
        let db = s.db.as_ref().unwrap();
        assert_eq!(db.chat_dirs(), vec![old.to_string_lossy().to_string()], "the earlier chat's row stays");
    }

    #[cfg(unix)]
    #[test]
    fn an_answer_after_a_failed_clear_does_not_join_the_previous_chat() {
        use std::os::unix::fs::PermissionsExt;
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo first")));
        s.db = Some(Db::open_at(&dir.path().join("scarn.db")).unwrap());
        let shared = Shared { work: Mutex::new(None) };
        s.say("old topic", &shared);
        let first = s.chat_id.unwrap();

        // The chats folder can't take a new chat folder: /clear can't make one.
        let chats = s.dir.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(0o555)).unwrap();
        s.clear();
        std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(s.turns.is_empty(), "the conversation was forgotten");
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo second")));
        s.say("new topic", &shared);
        let texts: Vec<String> = s.db.as_ref().unwrap().dump(first).0.into_iter().map(|t| t.2).collect();
        assert_eq!(texts, vec!["old topic", "first\n"], "the cleared chat's row got the new conversation");
        assert_eq!(s.db.as_ref().unwrap().chat_dirs().len(), 1, "no other row either");

        // Leaving with nothing to keep leaves the previous chat's folder and row alone.
        let old = s.dir.clone();
        s.turns.clear();
        assert!(!s.leave());
        assert!(old.exists(), "the previous chat's folder was deleted");
        assert_eq!(s.db.as_ref().unwrap().dump(first).0.len(), 2, "the previous chat's row was deleted");
    }

    #[test]
    fn help_lists_chats() {
        assert!(HELP.contains("  /chats [n]         this project's earlier chats, n per page (10); Enter resumes one\n"), "{HELP}");
    }

    #[test]
    fn chat_rows_show_time_count_and_a_one_line_preview() {
        let row = |turns, preview: &str| ChatRow { id: 1, dir: "/w".into(), last_at: "2026-12-04T11:40:00+00:00".into(), turns, preview: preview.into() };
        let long = format!("how is\npagination   done {}", "x".repeat(80));
        let lines = chat_lines(&[row(12, &long), row(1, "hi")]);
        let time = local_time("2026-12-04T11:40:00+00:00");
        let cut = preview(&long);
        assert_eq!(cut.chars().count(), 60);
        assert!(cut.starts_with("how is pagination done x") && cut.ends_with('…'), "{cut}");
        assert_eq!(lines[0], format!("{time}   12 messages  {cut}"));
        assert_eq!(lines[1], format!("{time}    1 message   hi"));
    }

    /// Answers `choose` with scripted picks and records each dialog's title and options.
    #[cfg(unix)]
    #[derive(Default)]
    struct Picker {
        picks: std::sync::Mutex<Vec<usize>>,
        dialogs: std::sync::Mutex<Vec<(String, Vec<String>)>>,
        bodies: std::sync::Mutex<Vec<String>>,
        shown: Recorder,
    }

    #[cfg(unix)]
    impl ui::Frontend for Picker {
        fn step(&self, _: &str) {}
        fn info(&self, _: &str) {}
        fn warn(&self, _: &str) {}
        fn panel(&self, _: &str, _: &str) {}
        fn choose(&self, title: &str, body: &str, options: &[&str]) -> Result<usize> {
            self.dialogs.lock().unwrap().push((title.to_string(), options.iter().map(|o| o.to_string()).collect()));
            self.bodies.lock().unwrap().push(body.to_string());
            let mut p = self.picks.lock().unwrap();
            if p.is_empty() { bail!("closed") } else { Ok(p.remove(0)) }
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
        fn chat_read(&self) -> Option<String> {
            None
        }
        fn chat_message(&self, role: &str, who: &str, text: &str) {
            self.shown.chat_message(role, who, text)
        }
        fn chat_info(&self, _: &str, _: bool, _: usize, _: &Usage) {}
        fn chat_clear(&self) {
            self.shown.0.lock().unwrap().clear()
        }
        fn workflow_active(&self, _: bool) {}
        fn side_chat(&self) -> bool {
            true
        }
        fn close(&self, _: &str) {}
    }

    #[cfg(unix)]
    #[test]
    fn chats_pages_and_resumes_the_picked_chat_with_its_session() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let ui_: &'static Picker = Box::leak(Box::default());
        ui::set_test_frontend(ui_);
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.turns.clear();
        s.db = Some(Db::open_at(&dir.path().join("scarn.db")).unwrap());
        let shared = Shared { work: Mutex::new(None) };
        // A Claude-like agent that can resume: run through `env`, so the resume
        // args (which go first) set a variable the script can show.
        let resumable = |session: &str, result: &str| {
            let mut a = stream_agent(session, result, 0.1);
            a.args.insert(0, "sh".into());
            a.command = "env".into();
            a.resume = Some(vec!["SCARN_SESSION={session_id}".into()]);
            a
        };
        s.cfg.update(|c| c.use_agent("sj"));
        s.cfg.update(|c| c.agents.insert("sj".into(), resumable("sess-old", "old answer")));
        s.say("the first topic", &shared);
        let first = s.chat_id.unwrap();
        let first_dir = s.dir.clone();
        // Eleven more, each a chat of its own.
        s.cfg.update(|c| c.agents.insert("sj".into(), resumable("sess-x", "x")));
        for i in 0..11 {
            s.clear();
            s.say(&format!("topic {i}"), &shared);
        }
        s.clear();
        assert!(s.turns.is_empty());

        // Next page, then the last row there: the first chat.
        *ui_.picks.lock().unwrap() = vec![10, 1];
        s.chats_page("", &shared);
        let dialogs = ui_.dialogs.lock().unwrap().clone();
        assert_eq!(dialogs[0].0, "Chats · page 1 of 2");
        assert_eq!(dialogs[0].1.len(), 12, "{:?}", dialogs[0].1);
        assert_eq!(&dialogs[0].1[10..], ["Next page", "Close"]);
        assert_eq!(dialogs[1].0, "Chats · page 2 of 2");
        assert_eq!(&dialogs[1].1[2..], ["Previous page", "Close"]);
        assert!(dialogs[1].1[1].ends_with("the first topic"), "{:?}", dialogs[1].1);

        assert_eq!(s.chat_id, Some(first));
        assert_eq!(s.dir, first_dir);
        assert!(s.resumed);
        assert_eq!(s.sessions.get("sj").map(String::as_str), Some("sess-old"));
        assert_eq!(s.seen.get("sj"), Some(&2));
        let shown = ui_.shown.0.lock().unwrap().clone();
        assert_eq!(shown[0], ("user".into(), "the first topic".into()));
        assert_eq!(shown[1], ("assistant".into(), "old answer".into()));
        assert!(shown[2].1.starts_with("Resumed the chat from ") && shown[2].1.ends_with("(2 messages). Your next message continues it."), "{shown:?}");

        // The next message resumes the old session, under the same row and folder.
        // It answers with the session id it was resumed with.
        let mut a = resumable("sess-old", "");
        a.args[2] = "printf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-old\",\"model\":\"m\"}\\n{\"type\":\"result\",\"is_error\":false,\"num_turns\":1,\"result\":\"%s\",\"session_id\":\"sess-old\",\"total_cost_usd\":0}\\n' \"$SCARN_SESSION\"".into();
        s.cfg.update(|c| c.agents.insert("sj".into(), a));
        s.say("more on it", &shared);
        assert_eq!(s.chat_id, Some(first));
        let db = s.db.as_ref().unwrap();
        let texts: Vec<String> = db.dump(first).0.into_iter().map(|t| t.2).collect();
        assert_eq!(texts, vec!["the first topic", "old answer", "more on it", "sess-old"], "resumed with the stored session id: {:?}", ui_.shown.0.lock().unwrap());
        assert_eq!(db.chat_dirs().len(), 12, "no new row; the empty chat left none");
        assert!(first_dir.join("chat-2.prompt.md").exists(), "the run number continues in the folder");
        let prompt = std::fs::read_to_string(first_dir.join("chat-2.prompt.md")).unwrap();
        assert_eq!(prompt, "scarn tools you can run: scarn kb. Details: scarn tools <name>.\nmore on it", "only the tools line and the new message for a resumed session");
        assert!(std::fs::read_to_string(first_dir.join("chat-1.prompt.md")).unwrap().contains("the first topic"), "the first run's prompt was overwritten");
        assert_eq!(db.turns(first).unwrap()[3].session_id.as_deref(), Some("sess-old"));
    }

    /// A stored chat of this project in a folder of its own, with
    /// `(role, who, text, session)` turns, as earlier answers left it.
    #[cfg(unix)]
    fn stored_chat(s: &mut ChatSession, turns: &[(&str, &str, &str, Option<&str>)]) -> (i64, PathBuf) {
        let dir = new_chat_dir(&s.root).unwrap();
        let db = s.db.as_mut().unwrap();
        let id = db.chat(&s.root, &dir).unwrap();
        let new: Vec<NewTurn> = turns.iter().map(|&(role, who, text, session)| NewTurn { role, who, text, usage: None, session }).collect();
        db.add_turns(id, &new).unwrap();
        (id, dir)
    }

    /// The `/chats` row of a stored chat.
    #[cfg(unix)]
    fn listed(s: &ChatSession, id: i64) -> ChatRow {
        s.db.as_ref().unwrap().chats(&s.root, None, 1000, 0).unwrap().into_iter().find(|r| r.id == id).unwrap()
    }

    /// A chat in a temp project with a database and a scripted picker; the
    /// conversation in it is new and empty.
    #[cfg(unix)]
    fn picker_session(dir: &Path) -> (&'static Picker, ChatSession) {
        let ui_: &'static Picker = Box::leak(Box::default());
        ui::set_test_frontend(ui_);
        let mut s = session();
        s.root = dir.to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.turns.clear();
        s.db = Some(Db::open_at(&dir.join("scarn.db")).unwrap());
        (ui_, s)
    }

    /// An agent with a `resume` setting (run through `env`, so the resume args
    /// set `SCARN_SESSION`) that answers with the session it was resumed with
    /// and reports session `new-sess`.
    #[cfg(unix)]
    fn session_echo_agent() -> AgentConfig {
        let mut a = stream_agent("new-sess", "", 0.0);
        a.args = vec![
            "sh".into(),
            "-c".into(),
            "printf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"new-sess\",\"model\":\"m\"}\\n{\"type\":\"result\",\"is_error\":false,\"num_turns\":1,\"result\":\"resumed:%s\",\"session_id\":\"new-sess\",\"total_cost_usd\":0}\\n' \"$SCARN_SESSION\"".into(),
        ];
        a.command = "env".into();
        a.resume = Some(vec!["SCARN_SESSION={session_id}".into()]);
        a
    }

    #[cfg(unix)]
    #[test]
    fn chats_rows_are_cut_and_previous_page_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        let long = format!("how is\n  pagination done in the items api, and {}", "why ".repeat(30));
        stored_chat(&mut s, &[("user", "you", &long, None), ("assistant", "sh", "offset", None)]);
        for i in 0..11 {
            stored_chat(&mut s, &[("user", "you", &format!("topic {i}"), None), ("assistant", "sh", "ok", None), ("user", "you", "more", None)]);
        }
        let shared = Shared::default();
        // Next page, Previous page, then Close.
        *ui_.picks.lock().unwrap() = vec![10, 2, 11];
        s.chats_page("", &shared);
        let dialogs = ui_.dialogs.lock().unwrap().clone();
        assert_eq!(dialogs.len(), 3, "{dialogs:?}");
        let (title, options) = &dialogs[0];
        assert_eq!(title, "Chats · page 1 of 2");
        assert_eq!(options.len(), 12);
        assert_eq!(&options[10..], ["Next page", "Close"], "no Previous page on the first page");
        assert_eq!(ui_.bodies.lock().unwrap()[0], "12 other chats in this project. Enter resumes the selected one.");
        // Stored one after another: the newest (the highest id) first.
        let time = |id| local_time(&listed(&s, id).last_at);
        for (i, row) in options[..10].iter().enumerate() {
            let id = 12 - i as i64;
            assert_eq!(row, &format!("{}   3 messages  topic {}", time(id), id - 2));
        }
        let (title, options) = &dialogs[1];
        assert_eq!(title, "Chats · page 2 of 2");
        assert_eq!(options.len(), 4, "the remaining 2 chats: {options:?}");
        assert_eq!(&options[2..], ["Previous page", "Close"], "no Next page on the last page");
        assert_eq!(options[0], format!("{}   3 messages  topic 0", time(2)));
        // The oldest chat, its first message on one line, cut to 60 characters.
        let cut: String = format!("how is pagination done in the items api, and {}", "why ".repeat(30)).chars().take(59).collect();
        assert_eq!(options[1], format!("{}   2 messages  {cut}…", time(1)));
        assert_eq!(options[1].rsplit("  ").next().unwrap().chars().count(), 60);
        assert_eq!(dialogs[2], dialogs[0], "Previous page goes back to the first 10");
        assert_eq!(s.chat_id, None, "Close resumes nothing");
        assert!(!s.resumed);
    }

    #[cfg(unix)]
    #[test]
    fn chats_page_size_comes_from_the_argument_and_bad_ones_open_no_picker() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        for i in 0..25 {
            stored_chat(&mut s, &[("user", "you", &format!("topic {i}"), None)]);
        }
        let shared = Shared::default();
        let (cmds, _cmds_rx) = std::sync::mpsc::channel();
        let (_done_tx, done) = std::sync::mpsc::channel();
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo still here")));
        for bad in ["chats 0", "chats abc", "chats -3", "chats 101", "chats 2 3"] {
            assert!(s.command(bad, &shared, &cmds, &done), "{bad}: the chat goes on");
            assert_eq!(ui_.shown.0.lock().unwrap().last().unwrap(), &("system".to_string(), CHATS_USAGE.to_string()), "{bad}");
        }
        assert!(ui_.dialogs.lock().unwrap().is_empty(), "a bad page size opened a picker");
        assert_eq!(CHATS_USAGE, "Usage: /chats [n], n from 1 to 100 chats per page (10 by default).");
        s.say("are you there?", &shared);
        assert_eq!(ui_.shown.0.lock().unwrap().last().unwrap(), &("assistant".to_string(), "still here".to_string()), "the next message is answered");

        // The picker closes (no picks left) after the first page each time.
        assert!(s.command("chats 20", &shared, &cmds, &done));
        assert!(s.command("chats 100", &shared, &cmds, &done));
        assert!(s.command("chats", &shared, &cmds, &done));
        let dialogs = ui_.dialogs.lock().unwrap().clone();
        assert_eq!(dialogs[0].0, "Chats · page 1 of 2");
        assert_eq!(dialogs[0].1.len(), 22, "20 rows, Next page, Close");
        assert_eq!(&dialogs[0].1[20..], ["Next page", "Close"]);
        assert_eq!(dialogs[1].0, "Chats · page 1 of 1");
        assert_eq!(dialogs[1].1.len(), 26, "25 rows and Close");
        assert_eq!(dialogs[2].0, "Chats · page 1 of 3");
        assert_eq!(dialogs[2].1.len(), 12, "10 rows by default");
        assert_eq!(s.chat_id.map(|c| listed(&s, c).turns), Some(2), "still the chat with the answered message");
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_agent_without_its_session_gets_the_conversation_replayed() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (_ui, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        // Stored before migration 2: no session ids on its turns.
        let (old, old_dir) = stored_chat(&mut s, &[("user", "you", "the old question", None), ("assistant", "sj", "the old answer", None)]);
        s.resume_chat(&listed(&s, old)).unwrap();
        assert!(s.sessions.is_empty() && s.seen.is_empty());
        s.cfg.update(|c| c.use_agent("sj"));
        s.cfg.update(|c| c.agents.insert("sj".into(), session_echo_agent()));
        s.say("go on", &shared);
        let prompt = std::fs::read_to_string(old_dir.join("chat-1.prompt.md")).unwrap();
        assert!(prompt.contains("## The conversation so far") && prompt.contains("the old question") && prompt.contains("the old answer"), "{prompt}");
        assert_eq!(s.turns.last().unwrap().text, "resumed:", "no session to resume");

        // An agent without `resume` gets the turns replayed, even with a session stored.
        let (other, other_dir) = stored_chat(&mut s, &[("user", "you", "another question", None), ("assistant", "sj", "another answer", Some("sess-a"))]);
        s.cfg.update(|c| c.agents.insert("sj".into(), stream_agent("sess-b", "fine", 0.0)));
        s.resume_chat(&listed(&s, other)).unwrap();
        assert!(s.sessions.is_empty(), "{:?}", s.sessions);
        s.say("and now?", &shared);
        let prompt = std::fs::read_to_string(other_dir.join("chat-1.prompt.md")).unwrap();
        assert!(prompt.contains("## The conversation so far") && prompt.contains("another question") && prompt.contains("another answer"), "{prompt}");
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_session_hears_only_what_came_after_its_last_answer() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (_ui, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        let (id, chat_dir) = stored_chat(
            &mut s,
            &[
                ("user", "you", "first question", None),
                ("assistant", "sj", "first answer", Some("sess-1")),
                ("user", "you", "second question", None),
                ("assistant", "sj", "second answer", Some("sess-2")),
                ("user", "you", "asked codex", None),
                ("assistant", "codex", "codex said so", Some("cx-1")),
            ],
        );
        s.cfg.update(|c| c.use_agent("sj"));
        s.cfg.update(|c| c.agents.insert("sj".into(), session_echo_agent()));
        s.resume_chat(&listed(&s, id)).unwrap();
        assert_eq!(s.sessions.get("sj").map(String::as_str), Some("sess-2"), "its last answer's session");
        assert_eq!(s.seen.get("sj"), Some(&4));
        assert!(!s.sessions.contains_key("codex"), "codex has no resume setting in this config");
        s.say("back to you", &shared);
        assert_eq!(s.turns.last().unwrap().text, "resumed:sess-2", "run with resume args carrying the stored session");
        let prompt = std::fs::read_to_string(chat_dir.join("chat-1.prompt.md")).unwrap();
        assert!(!prompt.contains("first question") && !prompt.contains("second answer"), "its session has those: {prompt}");
        assert!(prompt.contains("Meanwhile") && prompt.contains("asked codex") && prompt.contains("codex said so"), "{prompt}");
        assert!(prompt.ends_with("back to you"), "{prompt}");
    }

    #[cfg(unix)]
    #[test]
    fn a_compacted_chat_resumes_from_its_last_summary() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        let (id, chat_dir) = stored_chat(
            &mut s,
            &[
                ("user", "you", "early question", None),
                ("assistant", "sj", "early answer", Some("sess-early")),
                ("summary", "sj", "an older summary", Some("sess-sum1")),
                ("user", "you", "middle question", None),
                ("assistant", "sj", "middle answer", Some("sess-middle")),
                ("summary", "sj", "they chose offset paging", Some("sess-sum2")),
                ("user", "you", "later question", None),
                ("assistant", "codex", "later answer", None),
            ],
        );
        s.cfg.update(|c| c.use_agent("sj"));
        s.cfg.update(|c| c.agents.insert("sj".into(), session_echo_agent()));
        s.resume_chat(&listed(&s, id)).unwrap();
        let shown = ui_.shown.0.lock().unwrap().clone();
        let texts: Vec<&str> = shown.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(&texts[..3], ["they chose offset paging", "later question", "later answer"], "{shown:?}");
        assert!(texts[3].starts_with("Resumed the chat from ") && texts[3].ends_with("(8 messages). Your next message continues it."), "{shown:?}");
        assert_eq!(texts.len(), 4);
        assert!(s.sessions.is_empty(), "no session from before the summary: {:?}", s.sessions);
        s.say("go on", &shared);
        assert_eq!(s.turns[s.turns.len() - 1].text, "resumed:", "no session was resumed");
        let prompt = std::fs::read_to_string(chat_dir.join("chat-1.prompt.md")).unwrap();
        assert!(prompt.contains("they chose offset paging") && prompt.contains("later question") && prompt.contains("later answer"), "{prompt}");
        for gone in ["early question", "early answer", "an older summary", "middle question", "middle answer"] {
            assert!(!prompt.contains(gone), "{gone}: {prompt}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn say_and_compact_store_the_session_on_their_turns() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (_ui, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        s.cfg.update(|c| c.use_agent("sj"));
        s.cfg.update(|c| c.agents.insert("sj".into(), stream_agent("sess-1", "offset", 0.5)));
        s.say("how?", &shared);
        s.cfg.update(|c| c.agents.insert("sj".into(), stream_agent("sess-2", "they chose offset", 0.25)));
        s.compact("");
        let sessions: Vec<(String, Option<String>)> = s.db.as_ref().unwrap().turns(s.chat_id.unwrap()).unwrap().into_iter().map(|t| (t.role, t.session_id)).collect();
        assert_eq!(sessions, vec![("user".into(), None), ("assistant".into(), Some("sess-1".into())), ("summary".into(), Some("sess-2".into()))]);
    }

    #[cfg(unix)]
    #[test]
    fn resuming_keeps_the_chat_you_leave_and_drops_an_empty_one() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (_ui, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        let (target, target_dir) = stored_chat(&mut s, &[("user", "you", "stored topic", None), ("assistant", "sh", "stored answer", None)]);
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo current answer")));
        s.say("current topic", &shared);
        let (current, current_dir) = (s.chat_id.unwrap(), s.dir.clone());
        s.resume_chat(&listed(&s, target)).unwrap();
        assert_eq!(s.chat_id, Some(target));
        let db = s.db.as_ref().unwrap();
        let texts: Vec<String> = db.dump(current).0.into_iter().map(|t| t.2).collect();
        assert_eq!(texts, vec!["current topic", "current answer\n"], "the chat you left stays as it was");
        assert!(current_dir.join("chat-1.md").exists(), "its folder stays");

        // A new, empty conversation leaves no row and no folder.
        s.clear();
        let empty_dir = s.dir.clone();
        assert!(empty_dir.exists());
        s.resume_chat(&listed(&s, current)).unwrap();
        assert!(!empty_dir.exists(), "the empty chat's folder is removed");
        let db = s.db.as_ref().unwrap();
        let dirs = db.chat_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert!(dirs.contains(&target_dir.to_string_lossy().to_string()) && dirs.contains(&current_dir.to_string_lossy().to_string()));
        assert_eq!(db.dump(target).0.len(), 2, "the chat left a second time is kept too");
        assert!(target_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_current_chat_isnt_listed_and_a_lost_folder_comes_back() {
        use std::os::unix::fs::PermissionsExt;
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        let (gone, gone_dir) = stored_chat(&mut s, &[("user", "you", "folder deleted", None)]);
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo here")));
        s.say("the current chat", &shared);
        let current = s.chat_id.unwrap();
        s.chats_page("", &shared);
        let options = ui_.dialogs.lock().unwrap()[0].1.clone();
        assert_eq!(ui_.dialogs.lock().unwrap()[0].0, "Chats · page 1 of 1");
        assert_eq!(options.len(), 2, "only the other chat and Close: {options:?}");
        assert!(options[0].ends_with("folder deleted"));

        // A deleted folder is created again when the chat is resumed.
        std::fs::remove_dir_all(&gone_dir).unwrap();
        *ui_.picks.lock().unwrap() = vec![0];
        s.chats_page("", &shared);
        assert_eq!(s.chat_id, Some(gone));
        assert!(gone_dir.is_dir(), "the folder wasn't made again");

        // A folder that can't be made: nothing changes.
        s.resume_chat(&listed(&s, current)).unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let unreachable = locked.join("chat");
        let lost = s.db.as_ref().unwrap().chat(&s.root, &unreachable).unwrap();
        s.db.as_mut().unwrap().add_turns(lost, &[NewTurn { role: "user", who: "you", text: "unreachable", usage: None, session: None }]).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let before = (s.chat_id, s.dir.clone(), s.turns.len(), s.n, s.resumed);
        let shown_before = ui_.shown.0.lock().unwrap().len();
        let r = s.resume_chat(&listed(&s, lost));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert_eq!((s.chat_id, s.dir.clone(), s.turns.len(), s.n, s.resumed), before, "the current conversation changed");
        let shown = ui_.shown.0.lock().unwrap().clone();
        assert_eq!(shown.len(), shown_before + 1, "one line: {shown:?}");
        let (role, line) = shown.last().unwrap();
        assert_eq!(role, "system");
        assert!(line.starts_with("Couldn't resume the chat, you're still in this one: couldn't create its folder"), "{line}");
        assert!(line.contains(&unreachable.display().to_string()), "{line}");
        assert!(s.db.as_ref().unwrap().dump(current).0.len() == 2, "the current chat's turns are still stored");
        assert!(!unreachable.exists());
    }

    #[cfg(unix)]
    #[test]
    fn chats_says_so_when_there_is_nothing_to_list() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        let shared = Shared::default();
        let last = || ui_.shown.0.lock().unwrap().last().cloned().unwrap();
        s.cfg.update(|c| c.use_agent("sh"));
        s.cfg.update(|c| c.agents.insert("sh".into(), agent::sh_agent("echo yes")));
        // Nothing stored at all, then only the chat you're in.
        s.chats_page("", &shared);
        assert_eq!(last(), ("system".into(), "No other chats stored for this project yet.".into()));
        s.say("only this one", &shared);
        // Another project's chat isn't this project's.
        let elsewhere = s.db.as_ref().unwrap().chat(Path::new("/elsewhere"), Path::new("/w/chats/x")).unwrap();
        s.db.as_mut().unwrap().add_turns(elsewhere, &[NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }]).unwrap();
        let shown_before = ui_.shown.0.lock().unwrap().len();
        s.chats_page("", &shared);
        assert_eq!(last(), ("system".into(), "No other chats stored for this project yet.".into()));
        assert_eq!(ui_.shown.0.lock().unwrap().len(), shown_before + 1, "one line");
        s.say("still there?", &shared);
        assert_eq!(last(), ("assistant".into(), "yes".into()), "the chat goes on");

        // After a failed write, the database is gone for this chat.
        stored_chat(&mut s, &[("user", "you", "another chat", None)]);
        s.store(|_, _| bail!("disk full"));
        assert!(s.db.is_none());
        let shown_before = ui_.shown.0.lock().unwrap().len();
        s.chats_page("5", &shared);
        assert_eq!(last(), ("system".into(), "The chat history database is unavailable, so there are no chats to list.".into()));
        assert_eq!(ui_.shown.0.lock().unwrap().len(), shown_before + 1, "one line");
        s.say("and now?", &shared);
        assert_eq!(last(), ("assistant".into(), "yes".into()), "the chat goes on");
        assert!(ui_.dialogs.lock().unwrap().is_empty(), "no picker");

        // No database from the start.
        let (ui2, mut s) = picker_session(dir.path());
        s.db = None;
        s.chats_page("", &shared);
        assert_eq!(ui2.shown.0.lock().unwrap().last().unwrap().1, "The chat history database is unavailable, so there are no chats to list.");
        assert!(ui2.dialogs.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn while_a_workflow_runs_chats_prints_the_first_page() {
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        for i in 0..12 {
            stored_chat(&mut s, &[("user", "you", &format!("topic {i}"), None)]);
        }
        let shared = Shared { work: Mutex::new(Some(ActiveWork { slug: "add-cursors".into(), state_md: "/w/state.md".into(), dir: "/w".into() })) };
        *ui_.picks.lock().unwrap() = vec![0];
        s.chats_page("", &shared);
        assert!(ui_.dialogs.lock().unwrap().is_empty(), "a picker opened while the workflow runs");
        assert_eq!(s.chat_id, None, "nothing resumed");
        let shown = ui_.shown.0.lock().unwrap().clone();
        assert_eq!(shown.len(), 1, "{shown:?}");
        let text = &shown[0].1;
        assert!(text.starts_with("Chats · page 1 of 2: 12 other chats in this project."), "{text}");
        assert!(text.ends_with("Pick one to resume once the workflow is done or paused."), "{text}");
        assert!(text.contains("topic 11") && text.contains("topic 2") && !text.contains("topic 1\n") && !text.contains("topic 0"), "the first page only: {text}");
    }

    #[cfg(unix)]
    #[test]
    fn leaving_a_resumed_chat_says_discard_deletes_all_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let (ui_, mut s) = picker_session(dir.path());
        let (id, chat_dir) = stored_chat(&mut s, &[("user", "you", "earlier", None), ("assistant", "sh", "answer", None)]);
        let whole = "Discard deletes this whole conversation, also what was said before you resumed it.";
        // A chat that wasn't resumed doesn't say it.
        s.turns.push(Turn { role: "user".into(), who: "you".into(), text: "x".into() });
        *ui_.picks.lock().unwrap() = vec![2];
        assert!(s.leave(), "Stay");
        assert!(!ui_.bodies.lock().unwrap()[0].contains(whole));
        s.resume_chat(&listed(&s, id)).unwrap();
        *ui_.picks.lock().unwrap() = vec![1];
        assert!(!s.leave(), "Discard and leave");
        let bodies = ui_.bodies.lock().unwrap().clone();
        assert_eq!(ui_.dialogs.lock().unwrap()[1].0, "Leave the chat?");
        assert!(bodies[1].ends_with(whole), "{}", bodies[1]);
        assert!(s.db.as_ref().unwrap().chat_dirs().iter().all(|d| Path::new(d) != chat_dir), "the row is still there");
        assert!(s.db.as_ref().unwrap().dump(id).0.is_empty(), "its turns are still there");
        assert!(!chat_dir.exists(), "the folder is still there");
    }

    #[cfg(unix)]
    #[test]
    fn chats_takes_a_page_size_from_1_to_100() {
        let shown: &'static Recorder = Box::leak(Box::default());
        ui::set_test_frontend(shown);
        let mut s = session();
        let shared = Shared { work: Mutex::new(None) };
        for bad in ["0", "abc", "-3", "101", "2 3"] {
            s.chats_page(bad, &shared);
            assert_eq!(shown.0.lock().unwrap().last().unwrap().1, CHATS_USAGE, "{bad}");
        }
        s.chats_page("20", &shared);
        assert!(shown.0.lock().unwrap().last().unwrap().1.contains("database is unavailable"));
    }

    #[test]
    fn chat_args_point_claude_memory_at_the_conversation() {
        let mut s = session();
        s.dir = PathBuf::from("/w/chats/x\"y");
        let args = s.chat_args(&s.cfg.read().agents["claude"].clone());
        assert_eq!(args[0], "--settings");
        let v: serde_json::Value = serde_json::from_str(&args[1]).expect("still valid JSON with a quote in the path");
        assert_eq!(v["autoMemoryDirectory"], "/w/chats/x\"y/memory");
        assert!(s.chat_args(&s.cfg.read().agents["codex"].clone()).is_empty());
    }

    #[test]
    fn a_pi_chat_continues_its_session_with_only_the_new_message() {
        let _turn = agent::TEST_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.root = dir.path().to_path_buf();
        s.dir = new_chat_dir(&s.root).unwrap();
        s.turns.clear();
        s.db = Some(Db::open_at(&dir.path().join("scarn.db")).unwrap());
        let shared = Shared::default();
        // pi's stream; the reply says which args pi was run with.
        let stream = r#"{"type":"session","version":3,"id":"pi-sess-1","timestamp":"2026-12-11T12:00:00Z","cwd":"/r"}
{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"q"}]}}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"args:@ARGS@"}],"stopReason":"stop","usage":{"input":10,"output":2,"cost":{"total":0.001}}}}
{"type":"turn_end"}
{"type":"agent_settled","aborted":false}
"#;
        let pi = agent::fake_pi(dir.path(), "pi", stream, 0);
        assert_eq!(pi.resume, Some(vec!["--session".to_string(), "{session_id}".to_string()]));
        s.cfg.update(|c| c.agents.insert("pi".into(), pi));
        s.cfg.update(|c| c.use_agent("pi"));

        s.say("how is pagination done?", &shared);
        assert_eq!(s.turns.last().unwrap().text, "args:", "the first message starts a session");
        assert_eq!(s.sessions.get("pi").map(String::as_str), Some("pi-sess-1"), "the header's id is kept");

        s.say("and cursors?", &shared);
        assert_eq!(s.turns.last().unwrap().text, "args:--session pi-sess-1");
        let prompt = std::fs::read_to_string(s.dir.join("chat-2.prompt.md")).unwrap();
        assert!(!prompt.contains("how is pagination done?") && prompt.ends_with("and cursors?"), "only the new message: {prompt}");
        let first = std::fs::read_to_string(s.dir.join("chat-1.prompt.md")).unwrap();
        assert!(first.trim_end().ends_with("how is pagination done?"), "{first}");
        let stored = s.db.as_ref().unwrap().turns(s.chat_id.unwrap()).unwrap();
        assert_eq!(stored[1].session_id.as_deref(), Some("pi-sess-1"));
    }
}

