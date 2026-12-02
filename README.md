# scarn

The `/gangbang` workflow as a standalone harness: profile → triage → design or
diagnosis → build loop (implement → test → review) → final check → manual checks →
acceptance. You can plug **any coding agent CLI** into **any step**: Claude Code,
Codex, Copilot, aider, and so on.

It's also a chat: plain `scarn` opens a conversation with the agent of your choice,
and `/run` hands that conversation to the workflow.

```sh
cargo install --path .
scarn                              # chat; /run <request> starts the workflow from it
scarn chat --agent codex           # chat with a specific agent
scarn --ui simple run "…"          # line-by-line instead of the dashboard
scarn doctor                       # git, config, agents on PATH, knowledge base
scarn run "archived items should leave the default list"
scarn resume [slug]                # continue after a pause or a crash
scarn list | scarn drop <slug>
scarn kb "refund retry policy"     # what the harness would retrieve
scarn config [--prompt review.md]
```

## Chat

`scarn` (or `scarn chat --agent <name>`) talks to `[steps] chat`, or to
`default_agent` if that isn't set. It works outside a git repo too; `/run` needs one.

| command | what it does |
|---|---|
| `/run <request>` | start the workflow. The conversation so far goes into its `state.md` ("From the chat that started this"), so steps treat what you agreed as your decisions |
| `/resume [slug]` | continue unfinished work |
| `/agent [name]` | list the agents, or switch. The new agent hears what it missed |
| `/kb <query>` | attach knowledge-base results to your next message |
| `/kb on` / `/kb off` | search the knowledge base for every message (off by default) |
| `/compact [focus]` | the agent summarizes the conversation and the summary replaces it, so every agent starts a new session from it. `focus` names what to keep most. The full transcript is kept on disk |
| `/clear` (or `/new`) | clear the window and forget the conversation. The next message starts fresh, in a new chat directory |
| `/help`, `/quit` | `/quit` (or Ctrl-C in the dashboard) asks whether to save the conversation, discard it, or stay |

Agents with a `resume` setting keep their own session between messages. For Claude
that's `--resume {session_id}`, so each turn sends only the new message. Agents
without one get the conversation replayed, capped at about 40k characters. Each
conversation is saved under `~/.scarn/work/<project>/chats/<time>/`; when you
leave you can discard it instead, which deletes that folder.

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
review flag that?" without it touching the tree. When a step asks you something, the
dashboard switches to the workflow. Keys typed in the first moment after a dialog opens
are ignored, so text meant for the chat can't answer it. In the simple interface there
is only one stdin, so the chat waits until the workflow ends.

## Two interfaces

- **Dashboard** (`--ui dashboard`, the default on a terminal) is a full-screen view:
  - the pipeline, with the current step and the pass number
  - the agent's live output (Claude's tool calls as they happen, and two panes side by
    side during the parallel final check)
  - tabs for the Log, Criteria & proof, Decisions, Knowledge sources and the raw State
  - a header with the running cost and a clock

  Questions and gates open as dialogs over the main panes, so the pipeline stays
  visible. Keys: `Tab`/`←→` or `1`–`5` switch tabs, `f` switches focus, `↑↓ PgUp PgDn`
  scroll, `End` follows the output again, and `q` quits (it stops the running agent,
  and `scarn resume` re-runs the interrupted step). In a dialog: `↑↓` and `Enter`, or
  a number. In a text field: `Enter` (multi-line: `Ctrl-S`) submits. `Ctrl-C` in a
  dialog pauses.
- **Simple** (`--ui simple`, the default when stdin or stdout isn't a terminal) prints
  line by line and reads numbered answers, so it works in scripts and CI.
  `SCARN_UI=simple` sets it permanently.

Both can be configured in `[ui]` (see `scarn.example.toml`):
- for the dashboard: the sidebar width, how much space goes to agent output versus the
  tabs, which tab it opens on, the accent colour, whether to show the cost, and how much
  agent activity to stream
- for the simple interface: full output, only the last lines, or none, and colours on
  or off

`[ui]` merges key by key across the global and repo configs. `--ui` and `SCARN_UI`
override `ui.mode`. Mistyped keys and bad values are refused when scarn starts.

## How it splits the work

**The harness (code) owns** everything that must be exact:

- the route for each kind of request
- the build loop and its limits (3 passes a round, 3 rounds)
- the human gates (✋ triage, design or diagnosis, acceptance)
- git: the Start commit, snapshot commits, excluded paths, review ranges, the
  "before" worktree
- the state file
- the knowledge-base lookups
- the acceptance summary

**Agents own** the judgement: classifying the request, designing, diagnosing,
implementing, writing tests and reviewing.

- **Talking to the user:** agents never do. A step that needs a decision returns
  `asks`. scarn asks you, records the answer in Decisions and runs the step again.
- **Prompts:** each step's prompt is `prompts/common.md` plus `prompts/<step>.md`,
  rendered with the work's paths and state. To change a prompt, put your own copy
  in `~/.config/scarn/prompts/`.
- **Result protocol:** the agent's final message is the report and ends with a
  ` ```json ` block. That works with any CLI that prints its answer. Reports,
  prompts and results are kept in `~/.scarn/work/<project>/<slug>/`.
- **Final check:** test and review run as two agent processes in parallel.
  Review always runs read-only, so it judges the code, not the author's reasoning.

## Knowledge base

scarn queries [raggamuffin](../raggamuffin)'s `POST /search` (hybrid search over
Qdrant across Confluence and Bitbucket) with the request text and the search
terms triage proposes. It injects the best hits into the prompts of the steps
named in `kb.steps` (triage, design and diagnose by default), up to `kb.max_chars`.
Every step sees the list of sources in `state.md`. Because the harness does the
retrieval, agents that can't use MCP get the same context. Agents tagged `kb-mcp`
are also told they can search further themselves. If the knowledge base is down,
scarn logs one line and carries on.

Use `kb.filters` (`space`, `repo`) to keep hits on the project. Without filters,
the whole index is fair game.

## Configuration

See `scarn.example.toml`. The presets for `codex` and `copilot` have not been run
here (those CLIs weren't installed): check their flags with `scarn doctor` and a
first run.

## Not yet ported from the skill

- On `resume`, scarn doesn't detect edits made while it wasn't running. It re-runs
  the interrupted step.
- Firedrill re-checks every manual criterion, not only those whose code changed.
- scarn only checks that test and review didn't fail. It doesn't verify that the
  tree stayed frozen while they ran.
