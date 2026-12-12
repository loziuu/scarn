# scarn

The `/gangbang` workflow as a standalone harness: profile → triage → design or
diagnosis → build loop (implement → test → review) → final check → manual checks →
acceptance. You can plug **any coding agent CLI** into **any step**: Claude Code,
Codex, Copilot, pi, aider, and so on. The steps and their order are files you can
override or add to: see [Steps and workflows](#steps-and-workflows).

It's also a chat: plain `scarn` opens a conversation with the agent of your choice,
and `/run` hands that conversation to the workflow.

```sh
cargo install --path .
scarn init                         # write the default config to ~/.config/scarn/config.toml
scarn                              # chat; /run <request> starts the workflow from it
scarn chat --agent codex           # chat with a specific agent
scarn --ui simple                  # line-by-line chat instead of the dashboard
scarn doctor                       # git, config, agents on PATH, knowledge base
scarn list | scarn drop <slug>     # list shows each work's cost and tokens
scarn rename <slug> <new name>     # then, in the chat: /resume <new-slug>
scarn kb "refund retry policy"     # what the harness would retrieve
scarn mem "cursor pagination"      # this project's earlier chat turns, best match first
scarn mem --chats | --chat <id> [--turns A-B] | --sql "<select>"   # list, read one, query read-only
scarn tools [name]                 # the tools agents are told about (see Tools)
scarn tools run <name> [args…]     # run a tool from .scarn/tools/
scarn config [--prompt triage.md | --step review | --workflow bug]
```

## Chat

`scarn` (or `scarn chat --agent <name>`) talks to `[steps] chat`, or to
`default_agent` if that isn't set. It works outside a git repo too; `/run` needs one.

| command | what it does |
|---|---|
| `/run <request>` | start the workflow. The conversation so far goes into its `state.md` ("From the chat that started this"), so steps treat what you agreed as your decisions |
| `/resume [slug]` | continue unfinished work |
| `/work` | the workflows page: every workflow, newest first, with its status, cost and tokens, and the project's total. Pick one to see its details and resume, rename or delete it (also `/workflows`, `/w`). Cost comes from the Claude and pi runs' saved streams (USD) and Copilot's usage files (AI credits), so agents that don't report usage count as $0. While a workflow runs, the list is printed and the actions wait until it's done or paused |
| `/list` | this project's work, as `scarn list` shows it (also `/ls`) |
| `/doctor` | check git, config, agents, workflows and the knowledge base, as `scarn doctor` does |
| `/agent [name]` | list the agents, or switch. The new agent hears what it missed |
| `/kb <query>` | attach knowledge-base results to your next message |
| `/kb on` / `/kb off` | turn the knowledge base on or off for this project: writes `[kb] enabled` in `.scarn/config.toml`. On, agents can search it with `scarn kb`; off, they can't and no step gets retrieved text |
| `/compact [focus]` | the agent summarizes the conversation and the summary replaces it, so every agent starts a new session from it. `focus` names what to keep most. The full conversation stays in `~/.scarn/scarn.db` |
| `/clear` (or `/new`) | clear the window and forget the conversation. The next message starts fresh, in a new chat directory |
| `/chats [n]` | this project's earlier chats, the latest first, `n` per page (10 by default, up to 100), with `Next page`/`Previous page`. Each shows when it was last used, how many messages it has and its first message. Pick one (Enter) to resume it: its messages come back (from the last `/compact` summary on), the next message is stored with it, in its folder, and agents with a `resume` setting pick up their own session. The chat you were in stays stored. While a workflow runs, the first page is printed and resuming waits until it's done or paused |
| `/help`, `/quit` | `/quit` (or Ctrl-C in the dashboard when nothing runs) asks whether to save the conversation, discard it, or stay |

Agents with a `resume` setting keep their own session between messages. For Claude
that's `--resume {session_id}`, so each turn sends only the new message. Agents
without one get the conversation replayed, capped at about 40k characters.

Chats are stored in one SQLite database for all projects, `~/.scarn/scarn.db`,
which holds three tables:
- `chats`: one row per conversation, with its project and folder.
- `turns`: every message in order, with the time and what each answer cost. A
  `/compact` adds the summary after the turns it replaced and keeps those turns.
- `agent_sessions`: which agent session ids (for example Claude's) ran in which chat.

Each chat also has a folder, `~/.scarn/work/<project>/chats/<time>/`, which keeps the
agents' prompts, outputs and memory. A chat gets its row with its first answer. When
you leave, you can discard the chat instead of saving it, which deletes the row and
the folder. If the database can't be opened, the chat still works, but its turns are
only in the prompt and output files. `/chats` lists this project's stored chats and
resumes the one you pick; discarding a resumed chat when you leave deletes all of it,
also what was said before you resumed it. Each answer's turn also keeps the id of the
agent session that gave it, so a resumed chat can resume that session.

In the dashboard chat, `Enter` sends and `Shift-Enter` starts a new line. Shift-Enter
needs a terminal that tells it apart from Enter (kitty, WezTerm, foot, Ghostty); in
others, such as GNOME Terminal or tmux without `extended-keys`, it sends like Enter.
A multi-line paste (or dictation that arrives as a paste) lands in the Message box at
the cursor, line breaks included, and waits for your `Enter`; it doesn't send at the
first line break. A paste into a dialog's typed answer or the workflow thread works the
same way, and a paste where no text box has the focus is ignored.
`Ctrl-Backspace` is delete word: in the chat it deletes the word before the cursor, in
the workflow thread and dialogs the last word. In terminals without the kitty keyboard
protocol (the same ones) Ctrl-Backspace doesn't delete a word: it arrives as plain
Backspace or as Ctrl-H, depending on the terminal. `Shift-Backspace` deletes one
character, like Backspace.
The chat's Message box has a cursor: `←`/`→` move it one character, `Ctrl-←`/`Ctrl-→`
one word, and `↑`/`↓` one line (the lines as drawn, so a long wrapped line counts as
several). Typing, `Backspace` and `Delete` work at the cursor. On the first line `↑`,
and on the last line `↓`, recall the prompts sent before in this session, the way a
shell does (`↓` past the newest gives back what you were typing); `PgUp`/`PgDn`, `End`
and the wheel scroll the conversation.

**Speech input.** With a `[speech]` section in the config (see *Configuration*),
`Ctrl-R` (or the `key` you set) in the dashboard chat's Message box records you, turns
the recording into text and puts it in the box, replacing what was there. It never
sends: read it, fix a misheard word and press `Enter`. While it runs, the box's title
says `● recording` or `… transcribing` and the box can't be edited; `Ctrl-R` again
stops the recording and keeps what was said, and `Esc` cancels and leaves the box empty
(in the chat pane, that `Esc` doesn't close the pane). Text you had typed goes to the
prompt history first, so `↑` brings it back. Failures and "Nothing was heard." show in
the conversation. Without `[speech]`, `Ctrl-R` says how to turn it on. It works only
in the chat view and the chat pane, not in the workflow thread, dialogs or
`--ui simple`.

**Agent memory.** An agent can keep its own memory, outside what scarn sends it.
Claude Code's auto memory is one example. An agent's `chat_args` are added to every
chat turn, with `{chat_dir}` replaced by the conversation's directory. Claude's preset
uses them to point its memory at `<chat dir>/memory`:

```toml
chat_args = ["--settings", '{"autoMemoryDirectory":"{chat_dir}/memory"}']
```

So each conversation remembers on its own: `/clear` starts with an empty memory, and
your own Claude sessions in that repo never see what a scarn chat saved. Set
`chat_args = []` to let the chat share Claude's normal project memory.

**While a workflow runs**, the dashboard keeps the chat open. Press `c` for a chat pane
under the agent output (`Esc` closes it), or `Ctrl-W` to switch between the full chat
and the workflow. The chat agent runs **read-only** then, with `readonly_args`, and is
told which work is running and where its `state.md` is. So you can ask "why did the
review flag that?" without it touching the tree. When a step asks you something, it
lands in the [workflow thread](#the-workflow-thread) and nothing takes the focus:
`Ctrl-T` goes there. In the simple interface there is only one stdin, so the chat waits
until the workflow ends. In the chat view, `Ctrl-S` hides the Session pane on the left
so the chat takes the whole width (again shows it).

## Two interfaces

- **Dashboard** (`--ui dashboard`, the default on a terminal) is a full-screen view:
  - the pipeline, with the current step and the pass number
  - the agent's live output (Claude's tool calls as they happen, and two panes side by
    side during the parallel final check)
  - tabs for Criteria & proof, Decisions, Knowledge sources and the State; the State
    tab starts with the engine's messages (step titles, warnings, gate panels), newest
    first, and step titles and warnings also flash in the footer
  - a header with the running cost, the tokens used and a clock

  The workflow's questions and gates arrive as cards in the
  [workflow thread](#the-workflow-thread), in the bottom pane; nothing pops up. Keys: `Tab`/`←→` or `1`–`4` switch tabs, `f` moves focus (agent output →
  tabs → pipeline), `↑↓ PgUp PgDn` scroll, `End` follows the output again, and `q`
  quits (it stops the running agent, and `/resume` re-runs the interrupted step).
  `Ctrl-C` stops what's running first: the chat's answer or the workflow's step,
  whichever is in view, else the other one. A stopped answer is dropped and the chat
  goes on; a stopped step pauses the workflow, and `/resume` runs it
  again. Pressed again while stopping, or with nothing running, `Ctrl-C` leaves like
  `q` (or `/quit` in an idle chat). With the workflow waiting on you and nothing
  running, `Ctrl-C` pauses the work instead.
  The few dialogs left (leaving, and the pickers when scarn starts): `↑↓` and `Enter`,
  or a number. In a text field: `Enter` (multi-line: `Ctrl-S`) submits. `Ctrl-C` in a
  dialog pauses.

  Any step that already ran can be read again. With the pipeline focused, `↑↓` (or
  `k`/`j`) pick a row, and the agent area shows that row's newest run instead of the
  live output; a click on a row does the same. `[` and `]` go to the row's older and
  newer runs (earlier passes, retries, rounds; the row shows `2/3`), and `i` switches
  between the run's output and the prompt it was given (in the live view, `i` pins the
  live run). A step that starts meanwhile doesn't pull you away: `● review is
  running` shows on the pane's border. `Esc` or `End` goes back to live. Runs of this
  session show from memory; after `/resume`, earlier runs are read back from the
  work dir (the saved stream, else the report). The Log tab is gone: the pipeline's
  history replaces it.

  The mouse works inside the panes. Drag to select text: the selection stays inside
  the pane where you started, and releasing the button copies it to the clipboard
  (`copied N lines` shows in the footer). Click a pane to focus it, and use the wheel
  to scroll the pane under the pointer. A pane whose text doesn't fit shows a
  scrollbar on its right border. A click on a pipeline row picks it (see
  above); the pipeline doesn't select or scroll. The copy uses the terminal's OSC 52 escape, so
  it also works over SSH. In tmux, set `set -g set-clipboard on` first. For the
  terminal's own selection, hold Shift (Option in iTerm2) while you drag, or set
  `mouse = false` under `[ui.dashboard]`, for example in macOS Terminal.app, which has
  no OSC 52. Without the mouse, a terminal that turns the wheel into arrow keys walks
  the prompt history when you scroll over the chat; use `PgUp`/`PgDn` there.
- **Simple** (`--ui simple`, the default when stdin or stdout isn't a terminal) prints
  line by line and reads numbered answers, so it works in scripts and CI.
  `SCARN_UI=simple` sets it permanently.

Both can be configured in `[ui]` (see `scarn.example.toml`):
- for the dashboard: the sidebar width, how much space goes to agent output versus the
  tabs, which tab it opens on (`proof` by default; the old `log` still works and opens
  `proof`), the colour theme (`everforest` by default, or the warm `scarn`) and accent colour, whether to show the cost, how much
  agent activity to stream, and whether it handles the mouse (`mouse = false` gives
  the terminal's own selection and wheel back)
- for the simple interface: full output, only the last lines, or none, and colours on
  or off

`[ui]` merges key by key across the global and repo configs. `--ui` and `SCARN_UI`
override `ui.mode`. Mistyped keys and bad values are refused when scarn starts.

### The workflow thread

Each piece of work has a thread in the dashboard. Everything the workflow needs from you
lands there as a card: a step's questions (all of them at once), the gates
(`Design: approve?`, acceptance) and the other choices (a failed step, a limit reached).
While a card is open, the header, the pipeline row and the footer turn sand, and the
bottom pane shows the thread. Nothing takes the focus: you can keep reading the output,
the tabs or the chat. `Tab`/`←→` bring the tabs back, and a new card shows the thread
again.

- `Ctrl-T` goes to the thread from anywhere (again, or `Esc`, goes back to the output).
- `Alt-1`..`Alt-9` answer the selected card with that option; `Tab`/`Shift-Tab` move
  between the open cards. A question settles with the option's full text, not its number.
- Anything you type and send with `Enter` goes to a **read-only discussion agent**: the
  chat's agent (`[steps] chat`), run with `readonly_args` whatever its config says. It
  sees the open cards, the asking step's report and what was said so far, and it can
  propose an answer for a card: `Alt-Y` accepts it, `Alt-E` lets you write your own
  answer (pre-filled with the proposal).
- An option that needs your words (*Give feedback and revise*, acceptance's *No*) takes
  what was said in the thread when there is something, else asks for the words in the
  thread's input box.
- When the questions are settled, the step runs again with the answers, plus the
  discussion's transcript if there was one. Decisions keep only the answers.
- `Ctrl-C` with nothing running pauses the work; with the discussion agent answering, it
  stops only that answer.

The thread is saved as `thread.json` in the work's folder and shown again by
`/resume`. Questions left open when scarn stopped are offered again, with what was
said about them, before the step runs again. The simple interface asks the same
questions as plain prompts, one at a time.

## How it splits the work

**The harness (code) owns** everything that must be exact:

- the route: the chosen workflow's entries, in order
- the loops back and their limits (3 times per `on_fail` per round by default, 3 rounds)
- the human gates (✋ triage, entries with `gate: true`, acceptance)
- git: the Start commit, snapshot commits, excluded paths, review ranges, the
  "before" worktree
- the state file
- the knowledge-base lookups
- the acceptance summary

**Agents own** the judgement: classifying the request, designing, diagnosing,
implementing, writing tests and reviewing.

- **Talking to the user:** agents never do. A step that needs a decision returns
  `asks`. scarn asks you, records the answer in Decisions and runs the step again.
- **Prompts:** each step's prompt is `prompts/common.md` wrapped around the step
  file's body, rendered with the work's paths and state. To change a workflow step's
  prompt, copy its step file (see below). The harness's own prompts (`common`,
  `profile`, `triage`, `environment`, `chat`, `compact`) are overridden by a copy in
  `~/.config/scarn/prompts/`.
- **Result protocol:** the agent's final message is the report and ends with a
  ` ```json ` block. That works with any CLI that prints its answer. Reports,
  prompts and results are kept in `~/.scarn/work/<project>/<slug>/`.
- **Fresh sessions, except implement:** every step starts a new agent session and
  learns what came before from the files. Implement is the exception: with an agent
  that has a `resume` setting (Claude), each build pass continues the previous pass's
  session, so it doesn't read the code again. It's told to re-read what test and review
  may have changed. The session is forgotten when a new round starts, when an `on_max`
  choice goes back to an earlier entry, and when the work switches workflow. If it's
  gone (expired, say), the pass starts a new one.
- **Final check:** test and review run as two agent processes in parallel.
  Review always runs read-only, so it judges the code, not the author's reasoning.

## Steps and workflows

Two kinds of files decide what scarn does:

- **Steps** (`steps/<name>.md`) say *what* to do: YAML frontmatter for the harness,
  then the prompt.
- **Workflows** (`workflows/<name>.yaml`) say *in what order*: a list of step entries
  with gates and loops back.

scarn ships the steps `design`, `diagnose`, `implement`, `test`, `review` and
`firedrill`, and the workflows `feature`, `bug`, `refactor` and `small`.

**Lookup order.** Both are looked up in `<repo>/.scarn/steps|workflows/`, then
`~/.config/scarn/steps|workflows/` (`$XDG_CONFIG_HOME` is honoured), then the
shipped files. The first location that has the file wins for the whole file, nothing
is merged. To change a shipped one, copy it and edit the copy:

```sh
scarn config --step review > .scarn/steps/review.md        # where it came from goes to stderr
scarn config --workflow bug > ~/.config/scarn/workflows/bug.yaml
```

**A step file:**

```markdown
---
description: Review the build loop's changes for correctness and conventions.   # required
result: review          # required: design | diagnose | implement | test | review | firedrill | generic
readonly: true          # optional, default false
kb: false               # optional: inject the knowledge-base text, default false
agent: codex            # optional
mode: pass              # optional, for test (area | pin) and review (pass)
---
# Step: review, {{mode}} mode (round {{round}}, build pass {{pass}})
…
```

`name:` is optional and must match the file name. The body gets the same
`{{variables}}` as before (`request`, `round`, `pass`, `mode`, `mode_instructions`,
`snapshot`, `from`, …). `result` picks how scarn reads the step's result and keeps
the state (proof, criteria, review ranges). A step can reuse a built-in contract, so
your own `code_review.md` with `result: review` is handled like the shipped review.
`generic` is for anything else: the step returns `"status": "pass" | "fail"` and, on
fail, `notes` for the step it goes back to. Any other status counts as a result that
doesn't parse.

**A workflow file:**

```yaml
description: Something that used to work, or should work, doesn't.   # required
when: The request describes wrong behaviour, an error or a regression.   # optional, for triage
steps:
  - diagnose:
      gate: true            # ✋ ask before going on
  - implement               # a plain entry: run it, then go to the next one
  - test:
      on_fail: implement    # a failure goes back there…
      max: 3                # …at most 3 times a round (default: [limits] passes)
      on_max: ask           # then ask | stop | continue
  - review:
      on_fail: implement
      agent: codex          # per-use options: agent, readonly, kb, mode
  - firedrill:
      on_fail: implement
  - acceptance              # optional, and only as the last entry
```

- **Entries** are a step name, or a step name with options: `id`, `gate`,
  `on_fail`, `max`, `on_max`, `agent`, `readonly`, `kb`, `mode`. A step used twice
  needs an `id:` on one of them (refactor's `test: {id: pin, mode: pin}`), and
  `on_fail` names ids.
- **Gates** are explicit: only `gate: true` stops for approval. Design and diagnose
  have their own dialogs. Other steps show their summary and report, with *Approve*,
  *Give feedback and run again* or *Pause*. Without a gate, design approves on its
  own and diagnose takes the recommended fix. Triage and acceptance always stop.
- **Limits** are counted per edge (`test → implement`) per round. When one is
  reached, `on_max: ask` offers *Allow N more*, *Accept as is and go on*, *Back to*
  each gated entry before it, or *Pause*. `stop` pauses, and `resume` asks then.
  `continue` goes on. A failed step without `on_fail` asks *Run it again*, *Go on
  anyway* or *Pause*. A new acceptance round starts every count again.
- **Options** resolve in this order, the last one set wins: the step's frontmatter,
  then `[steps]` in the config, then the workflow entry. Review always runs
  read-only, whatever sets `readonly: false`.
- **scarn adds the rest itself:** profile and triage first, the environment check
  after triage when there's a test entry (and whenever a test reports something
  down), the **final check** right after the last `test`/`review` entry (both run
  once more in parallel, on everything since Start, with that entry's options), and
  acceptance last. `profile`, `triage`, `environment`, `final` and `acceptance` can't
  be used as entry names.
- **Triage** gets every workflow that loads, with its `description` and `when`, and
  picks one. You can change it at the triage gate. Workflows that don't load are left
  out with a warning. An escalation offers to switch to any other workflow.
- **The chosen workflow is frozen** in the work's state, so `resume` follows the same
  route even if the file changed. Step prompts are read each time a step runs, so
  edits to them take effect right away.

`scarn doctor` lists every workflow with its route and reports problems: steps
without a file, unknown result contracts, `on_fail` targets outside the workflow,
agents that aren't in `[agents]`, `readonly: false` on a review step, and old prompt
overrides.

**What changed from earlier versions:**
- `~/.config/scarn/prompts/{design,diagnose,implement,test,review,firedrill}.md` are
  no longer read. Move them to `~/.config/scarn/steps/` and add the frontmatter
  (`scarn config --step <name>` shows it). `scarn doctor` points them out.
- Triage returns `workflow` instead of `kind`.
- `[kb] steps` is unset by default: the step frontmatter decides (design and diagnose
  have `kb: true`, and triage is on).
- The pass limit is counted per edge, not as one count of build passes per round.
- Unfinished work saved by an older scarn moves to the matching shipped workflow
  when you resume it.

## Knowledge base

scarn queries every knowledge base configured in `[kb.sources.<name>]` with the
request text and the search terms triage proposes, and merges the hits, best first.
Each source has a `type`; the only one so far is `raggamuffin`, whose
[`POST /search`](../raggamuffin) does hybrid search over Qdrant across Confluence and
Bitbucket. Without `[kb.sources]`, `kb.url` and `kb.filters` describe a single
raggamuffin, as before. scarn injects the best hits into the prompts of the steps with
`kb: true` (triage, design and diagnose by default; `kb.steps` overrides it with a
list), up to `kb.max_chars`.
Every step sees the list of sources in `state.md`. Because the harness does the
retrieval, agents that can't use MCP get the same context. Agents tagged `kb-mcp`
are also told they can search further themselves. If a knowledge base is down,
scarn logs one line, uses the others and carries on. `scarn doctor` checks each one.

Use a source's `filters` (`space`, `repo`) to keep hits on the project. Without
filters, the whole index is fair game. `top_k` and `min_score` can be set per source.

## Tools

Every agent scarn runs is told which tools it has: each workflow step's prompt and
the chat's first prompt get a "Tools scarn provides" list, one line per tool. A
resumed chat turn gets one line naming them, in case the agent compacted its own
conversation. `scarn tools` prints the same list, and `scarn tools <name>` one tool's
details. Only tools that work now are listed: `scarn kb` is there when at least one
knowledge base is enabled, `scarn mem` once the project has a stored chat.

`scarn mem "<query>"` searches every stored turn of the project's chats (yours, the
agents' answers and compaction summaries) through a full-text index (SQLite FTS5) in
`~/.scarn/scarn.db`. Any of the words may match; words are stemmed and diacritics
ignored. It prints the best `-n` turns (5) ranked by BM25, each under a header with its
score, time, chat, turn number and who said it, then a one-line snippet of the
best-matching part (up to 48 tokens, matches in `«»`). `-n` must be at least 1.
`--full` prints each turn whole instead of a snippet.
Other projects' chats are never searched. To search for words that start with a dash,
put `--` before them: `scarn mem -- --nocapture`.

Three flags read the same chats another way, one at a time:

- `scarn mem --chats` lists every chat of the project, the latest first: its id, the
  last turn's time, how many turns it has and its first message.
- `scarn mem --chat <id>` prints one chat's turns, whole, in order. `--turns <range>`
  prints only some of them: `N`, `A-B` or `A-` (to the end), e.g. `--turns 4-8` to read
  around a search hit in turn 6. It ends with which turns of how many it showed.
- `scarn mem --sql "<select>"` runs one read-only SQLite query (`SELECT`, `WITH …
  SELECT` or `VALUES`) and prints each row as `column: value` lines, at most 200 rows.
  It runs against an in-memory copy of this project's `chats`, `turns` and
  `agent_sessions` (plus `turns_fts`, the full-text index), never against
  `scarn.db` itself. The copy is made through a read-only attachment that is detached
  before the query is prepared, and the query also runs with `query_only` on, no
  attachments allowed, an authorizer that only allows reads, one statement only, and a
  10-second limit. `scarn tools mem` prints the tables.

Your own tools are markdown files, one per tool, looked up in `<repo>/.scarn/tools/`
first, then `~/.config/scarn/tools/` (`$XDG_CONFIG_HOME/scarn/tools/`). The file name
is the tool's name (lowercase letters, digits, `-` and `_`; not `kb`, `mem` or `run`). A repo
tool wins over one of yours with the same name. Only `*.md` files directly in the
folder count, so scripts can live next to them.

```markdown
---
description: Query the dev database (a read-only replica). Use it to check what data looks like.
run: ./db-query.sh            # or a list: [python3, ./db.py, --replica]
usage: '"<sql>"'              # optional: the arguments, as the agent should type them
readonly: true                # optional, default false
---
Runs one SQL statement against the dev replica and prints the rows as TSV.
Example: scarn tools run db "select count(*) from users"
```

`description` and `run` are required; other keys are an error. The body is shown by
`scarn tools <name>`, never put in a prompt. A file that can't be used is skipped
with a warning (`scarn tools` prints it, `scarn doctor` lists it), and the other tools
still work.

Agents run a tool with `scarn tools run <name> [args…]`. scarn runs `run` as given,
with no shell, and appends the agent's arguments unchanged. A program starting with
`./` or `../` is found next to the tool file; anything else on `PATH`. The tool runs
in the git root with `SCARN_TOOL_DIR` set to its file's folder, and scarn exits with
its exit code.

**Read-only runs** (review, triage, the chat while a workflow runs, the thread's
discussion agent) get `SCARN_READONLY=1`. Their prompts list only `readonly: true`
tools, `scarn tools` lists only those, and `scarn tools run` refuses the others
(exit code 2). This guards against mistakes; it isn't a sandbox. The Claude preset's
`readonly_args` allow `Bash(scarn tools:*)`, `Bash(scarn kb:*)` and `Bash(scarn mem:*)`;
a config written by `scarn init` before that needs them added by hand.

pi has no per-command permissions, so the pi preset's `readonly_args` allow only the
`read`, `grep`, `find`, `ls` and `bash` tools (`--tools`, no MCP) and load scarn's bash
gate with `-e {pi_readonly}`. scarn writes the gate to `~/.scarn/agents/pi-readonly.ts`
when a run needs it (and rewrites it if it was changed). It blocks every `bash` call
except `git`, `scarn tools|kb|mem` and `cd`, piped into `head`, `tail`, `grep`, `wc`,
`sort` or `uniq` at most, with no `>`/`<` redirects (`2>/dev/null` and `2>&1` aside),
backticks or `$(…)`. Like the rest, it guards against mistakes; it isn't a sandbox.

## Configuration

`scarn init` writes the defaults to `~/.config/scarn/config.toml`
(`$XDG_CONFIG_HOME/scarn/config.toml` when that is set): the same text `scarn config`
shows when there's no config file. It never overwrites: if the file exists, it stops
with an error and leaves it as it is. The written file pins today's agent presets and
the `[kb]` and `[limits]` tables, because a table in your config replaces the built-in
one. Later changes to those defaults won't reach you until you edit or delete those
tables.

`scarn.example.toml` documents every key. The presets for `codex` and `copilot` have not been run
here (those CLIs weren't installed): check their flags with `scarn doctor` and a
first run. The `pi` preset was run here with pi 1.9.1: `pi --mode json`, the prompt on
stdin (`output = "pi-json"`), resuming with `--session <id>`. pi uses its own model and
provider settings; add `--model` to `args` to pick one.

**Usage and cost** are per agent type, set by the agent's `usage` key: `claude-stream`
(USD, read from the stream; the default for `output = "claude-stream-json"`),
`pi-stream` (USD and tokens, summed over the run's messages in pi's stream; the default
for `output = "pi-json"`), `copilot-file` (AI credits, `AIC`, read from the file Copilot writes for
`--usage-output-file {usage_file}`) or `none`. pi's `$` is pi's own estimate from its
model price table: with a subscription provider it may differ from what you're billed.
`{usage_file}` expands to
`<report>.usage.json` in the work's `reports/`. The two units are never converted: a work
that used both shows `$0.42 + 12.4 AIC`, and `12.4+ AIC` when Copilot flagged its figure
as incomplete. Missing or unreadable usage never fails a run. `scarn doctor` flags
`usage = "copilot-file"` without `{usage_file}` in the args, and a stream source without
its stream (`usage = "pi-stream"` without `output = "pi-json"`, `usage = "claude-stream"`
without `output = "claude-stream-json"`).

**Speech input** is set in `[speech]`; without it, it's off. scarn records nothing
itself: it runs your commands, as argv lists without a shell.

```toml
[speech]
key = "ctrl-r"        # ctrl-<letter>, alt-<letter>, ctrl-alt-<letter> or f1–f12
output = "whole"      # "stream" (default) or "whole"
record = ["sox", "-q", "-d", "-r", "16000", "-c", "1", "-b", "16", "{wav}",
          "silence", "1", "0.1", "1%", "1", "2.0", "1%"]
transcribe = ["whisper-cli", "-m", "/path/to/ggml-base.en.bin", "-f", "{wav}", "-nt", "-np"]
```

- `record` (optional) writes the microphone to `{wav}`, a fresh
  `scarn-speech-<pid>-<n>.wav` in the temp directory, and should stop by itself (on
  silence, or a time limit like ffmpeg's `-t 30`). `Ctrl-R` stops it early; then
  `transcribe` runs on `{wav}` and prints the text. It gets 120 s.
- Without `record`, `transcribe` records and transcribes by itself (a streaming tool,
  or a wrapper script such as `ffmpeg … | transcriber`) and has no time limit; `Ctrl-R`
  stops it and keeps the text so far.
- `output = "stream"`: each stdout line is the whole transcript so far and replaces the
  box. `output = "whole"`: all of stdout, once the command exits, joined into one line.
  `whisper-cli` prints one line per segment, so it needs `"whole"`.
- Lines that are only a marker like `[BLANK_AUDIO]` are dropped, and the text is trimmed.
- The WAV is deleted after every run; leftovers older than 5 minutes (after a crash)
  are deleted when the next recording starts.
- The config is checked when scarn starts: a missing or empty `transcribe`, an empty
  `record`, `{wav}` where nothing writes it or nothing reads it, an unknown `output` or
  key, and a key scarn already uses (`ctrl-c`, `ctrl-t`, `ctrl-w`, `ctrl-s`, and
  `ctrl-h/i/j/m`, which terminals send as Backspace, Tab and Enter) are refused.
- A `[speech]` in the repo's config replaces the global one wholesale.

`scarn.example.toml` has a recorder for macOS (sox), Linux and Windows (ffmpeg).

## Windows

Windows support is best effort: scarn is built to compile there, keeps its work
under `%USERPROFILE%\.scarn` when `HOME` isn't set, and stops agents with
`taskkill`, but it isn't tested on Windows. Known gaps:

- The dashboard's keyboard and mouse setup (kitty keyboard flags, mouse capture)
  is untested in Windows terminals; use `--ui simple` if it misbehaves.
- Bracketed paste isn't available on Windows, so a paste arrives as typed keys: a
  newline in a pasted text still sends the message at that point.
- The agent lookup (`scarn doctor`, the chat's agent switch) matches the exact
  file name and doesn't add `.exe` or `.cmd`, so an agent named without its
  extension shows as not on PATH. Name the agent's command with its extension
  in the config, e.g. `command = "claude.exe"`, `command = "codex.cmd"` or
  `command = "pi.cmd"` (plain `pi` finds pi's POSIX launcher, which Windows can't run).
- Some tests run a Unix `true` command as a stand-in agent, so `cargo test`
  doesn't fully pass on Windows. The speech input tests use `sh` the same way.
- Speech input's recorder examples in `scarn.example.toml` (ffmpeg with `dshow`) are
  untested on Windows, and so is stopping a recording there (`taskkill /T /F`).

## Not yet ported from the skill

- On `resume`, scarn doesn't detect edits made while it wasn't running. It re-runs
  the interrupted step.
- Firedrill re-checks every manual criterion, not only those whose code changed.
- scarn only checks that test and review didn't fail. It doesn't verify that the
  tree stayed frozen while they ran.
