# Ctrl-C stops what's running

Today `Ctrl-C` in the dashboard always means "leave": an idle chat sends `/quit` (Save /
Discard / Stay), and anything else opens the quit dialog, whose "yes" kills every agent
(`agent::kill_all`) and exits the process (`App::ask_quit`, `App::key` in
`src/ui/dashboard.rs`). To stop a long chat answer or a workflow step you have to leave
scarn.

This design makes `Ctrl-C` stop the running agent first: the chat's answer in chat mode,
the workflow's step in workflow mode. Only when nothing is running does it open the quit
dialog, as it does today. A stopped chat answer is dropped and the chat carries on; a
stopped workflow pauses, and `/resume` or `scarn resume` re-runs the step.

It builds on the existing pause path (`ui::Paused`, `Outcome::Paused`, `docs/workflows.md`
D4: only the user stops a workflow) and on the terminal rules in the profile (every exit
pairs `keyboard_enhancement(false)` with `ratatui::restore()`). The knowledge base was
unavailable for this work, and earlier queries for scarn found nothing relevant.

The simple UI (`--ui simple`, no raw mode) is out of scope. There the terminal turns
`Ctrl-C` into SIGINT, which ends scarn and its agents as it does today.

## Decisions

### C1. Two kinds of agent run: chat and workflow
Every agent run is either a **chat** run (labels `chat-N` and `chat-N-compact`, which the
dashboard already tells apart with `is_chat`) or a **workflow** run (every other label:
profile, triage, environment, steps, both final-check runs). The agent registry
(`CHILDREN` in `src/agent.rs`) keeps each pid with its label, so it can stop one kind and
leave the other running. `is_chat` moves to `agent.rs` and the dashboard uses that one.
*Rejected:* a stop flag per thread or a handle passed through `Invocation`. The label
already says which kind a run is, and every caller (engine, chat, compact) passes one.

### C2. Which run Ctrl-C stops: the one in view, then the other, then quit
With no dialog open, `Ctrl-C` goes down this list and does the first thing that applies:

1. The kind **in view** is running → stop it. The chat is in view when the chat view is
   shown or the chat pane is open under the workflow (`view == Chat || chat_open`).
   Otherwise the workflow is in view.
2. The **other** kind is running → stop that.
3. Nothing is running → leave the way `Ctrl-C` does today (`ask_quit`: `/quit` for an
   idle chat, else the quit dialog).

A kind is "running" when the dashboard has one of its agent panes not yet ended
(`AgentPane.ended == None`) that this `Ctrl-C` handling hasn't already asked to stop. One
press stops one kind, so with both running the first press stops the one in view and
leaves the other alone.
*Rejected:* only ever stopping the kind in view (and quitting otherwise). In the chat view
with an idle chat and a running workflow, that would open the quit dialog, which kills
the workflow and exits, the opposite of "stop first, quit last" the request asks for.
*Rejected:* one press stopping both kinds. It throws away work the user didn't point at.

### C3. A second Ctrl-C while stopping goes on down the list
The dashboard remembers the labels it asked to stop. Until their `AgentEnd` arrives they
don't count as running, so pressing `Ctrl-C` again goes to the next item in C2, and
usually ends at the quit dialog. An agent that ignores the stop can't trap the user.
On a stop request the dashboard shows a short note where the user is looking: a chat
system line `Stopping <agent>… Ctrl-C again to quit.` for the chat, and a warning in the
workflow messages (State tab and footer flash) `Stopping <step>… Ctrl-C again to quit.`
for the workflow.

### C4. `q` and dialogs keep their meaning
`q` in the workflow view still opens the quit dialog. `Ctrl-C` in a dialog still answers
`Reply::Quit` (pause). The quit dialog's "yes" still kills every agent and exits.
Only `Ctrl-C` with no dialog open changes.

### C5. A stopped run is a `Stopped` error, not a failure
`agent::stop(kind)` marks the matching pids as stopped by the user, then stops them.
When `run_full` sees its pid was marked, it returns `Err(agent::Stopped)` (a typed error,
like `NoSession`) whatever the exit status, and the pane ends with `ok = false`. A run
that finished at the same moment the user pressed `Ctrl-C` is still treated as stopped:
the user asked for it, and both callers handle it safely (the chat drops the answer, the
workflow re-runs the step on resume).
*Rejected:* telling a stop apart by exit status (143, SIGTERM). Agents differ (Claude may
exit 0 or 1 on SIGTERM, Windows `taskkill /F` gives 1), so only scarn knows it asked.

### C6. Stopping ends the agent's whole process tree
A step's agent often has children (Bash tools, `cargo test`). If only the agent dies, a
child still holds its stdout and `run_full` keeps reading until the child ends, so the stop
would hang. Quitting never hit this because it exits the process.
- **Windows:** unchanged, `taskkill /PID <pid> /T /F` already ends the tree.
- **Unix:** collect the pid's descendants with `pgrep -P` (repeated for each child), then
  send `kill -TERM` to the agent and all of them in one command. `kill_all` (the quit
  dialog) uses the same tree stop.
*Rejected:* spawning agents in their own process group and killing the group. In the
simple UI a terminal `Ctrl-C` reaches only the foreground group, so scarn would die and
leave its agents running.

### C7. The chat drops a stopped answer
In `ChatSession::say`, `Err(Stopped)` shows the system line
`Stopped. <agent>'s answer was dropped; your message isn't part of the conversation.`
instead of `<agent> failed: …`. As with a failure today, the turn isn't saved and the
kept session id isn't updated. A stopped `/compact` shows
`Compacting stopped, the conversation is unchanged.` The chat stays open and takes the
next message.

### C8. The workflow pauses on a stopped run
- `Engine::invoke`: when `execute` returns `Stopped`, drop the step's kept session (as a
  failure does today), log `<step> stopped by the user: paused`, and return `Paused`,
  with no "The agent failed / Run it again" dialog.
- `Engine::final_check`: if either parallel run returned `Stopped` (`C1` stops both,
  as both are workflow runs), log it and return `Paused` before the "run it again on its
  own" re-invoke.
- `Engine::run` already saves and returns `Outcome::Paused`. The cursor (`st.at`) hasn't
  moved, so `scarn resume` / `/resume <slug>` re-run the stopped step. In chat mode
  `chat_session` prints the existing `Workflow <slug> paused. /resume <slug> continues
  it.`; with `scarn run` the dashboard's Finished panel shows the pause as today.
- The harness steps (profile, triage, environment) run through `invoke` too, so they pause
  the same way.
*Rejected:* asking "Stop the workflow?" first. The user just pressed `Ctrl-C`, a pause is
lossless, and a second press reaches the quit dialog (C3).

## Data
No change. `state.json`, `Pos` and `Workflow` are untouched, so resume and the `migrate`
tests are unaffected. The pause is an ordinary `Paused` outcome; the log gets one line.

## API
- `src/agent.rs` (internal): `pub enum Kind { Chat, Workflow }`; `pub fn kind(label) ->
  Kind` (or `is_chat`); `pub fn stop(kind: Kind)`; `pub struct Stopped` (`Display`
  "stopped by the user", `std::error::Error`); `CHILDREN` holds `(pid, label)`, plus the
  set of pids marked stopped. `kill_all` keeps its signature.
- The dashboard calls the stop through an injectable function (set to `agent::stop` in
  `App::new`), so `App::key` tests can see which kind was asked to stop without real
  processes.
- No CLI, config, step file, workflow YAML or result-schema change. No break.

## Security and validation
Local tool, no auth. `stop` only signals pids scarn spawned itself (from `CHILDREN`) and
their descendants at that moment. A pid that already ended is skipped: `run_full`
removes it from the registry under the lock, and `stop` reads the registry under the same
lock. `pgrep`/`kill` failures are ignored, as `kill_all` does today.

## UI
- Keys: `Ctrl-C` follows C2/C3 in both views. `q` and dialogs unchanged (C4).
- Notes on a stop request (C3), then the outcome lines of C7/C8.
- Footer: the chat-view hint `Ctrl-C quit` becomes `Ctrl-C stop/quit`, and the
  workflow-view hint lists get `Ctrl-C stop/quit` (before `q quit`).
- `/help` (`KEYS_DASHBOARD` in `src/chat.rs`): the `Ctrl-C` lines say it stops the answer
  or step in view (else the other one), and leaves like `/quit` when nothing runs; a
  second press while stopping goes on to leaving.
- README: the chat command table (`/quit` row), the dashboard keys paragraph (`q quits…`,
  "`Ctrl-C` in a dialog pauses") describe the same behaviour in the same words.

## Acceptance criteria
1. Chat view, a chat answer running, no workflow: `Ctrl-C` asks to stop the **chat** kind
   only, sends no `/quit`, opens no quit dialog, and adds the `Stopping <agent>… Ctrl-C
   again to quit.` line (`App::key` test).
2. A chat run that is stopped ends with `agent::Stopped`, and the chat shows
   `Stopped. <agent>'s answer was dropped…` instead of `<agent> failed`, saves no turn,
   and takes the next message; a stopped `/compact` says `Compacting stopped…` (agent
   test with a real long-running command as the agent; chat test for the messages).
3. Workflow view, a workflow agent running: `Ctrl-C` asks to stop the **workflow** kind
   only and adds the `Stopping <step>…` warning (`App::key` test, with and without
   `chat_mode`, i.e. chat and `scarn run`).
4. A runner that returns `Stopped` makes the engine return `Outcome::Paused`, with no
   "The agent failed" dialog in the `FakeUi` sequence, the `stopped by the user: paused`
   log line, the step's session dropped and `st.at` unchanged, so resuming runs the same
   step again (engine test).
5. In the final check, a `Stopped` result from either parallel run gives `Outcome::Paused`
   without re-invoking test or review on its own (engine test).
6. Both kinds running: in the chat view (or with the chat pane open) `Ctrl-C` stops only
   the chat; in the workflow view only the workflow (`App::key` tests per view). `stop`
   of one kind leaves the other kind's pid registered and its process alive (agent test
   with two real child processes).
7. The kind in view is idle and the other is running: `Ctrl-C` stops the other one
   (`App::key` test both ways).
8. A second `Ctrl-C` before the stopped agent's `AgentEnd` doesn't ask to stop it again
   and goes on down the list: to the other kind if it runs, else to leaving (quit dialog,
   or `/quit` for chat) (`App::key` test).
9. Nothing running: an idle chat sends `/quit`; a workflow view with no running agent
   opens the quit dialog; existing `App::key` tests still pass, plus a new idle-case test.
10. `Ctrl-C` in a dialog still sends `Reply::Quit`, and `q` in the workflow view still
    opens the quit dialog (existing tests still pass).
11. On Unix, stopping an agent also ends its children: `run_full` on an agent command
    that starts a child holding stdout (e.g. `sh -c 'sleep 60 & sleep 60'`) returns
    `Stopped` within a few seconds of `stop` (agent test). The Windows `taskkill /T /F`
    command is unchanged (existing `stops_agents_with_the_platform_command`).
12. Every exit path still pairs `keyboard_enhancement(false)` with `ratatui::restore()`
    (review).
13. `/help` (`KEYS_DASHBOARD`), the footer hints and the README describe the new `Ctrl-C`
    behaviour the same way: help and the chat/workflow footers mention `stop` (test), the
    README is checked in review.
14. `cargo test` passes and `cargo clippy --all-targets` has 0 warnings.
