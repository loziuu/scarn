# The workflow thread: questions and gates without popups

Today, when a step returns `asks`, the engine calls `ui::question` once per ask
(`Engine::ask_user`, `src/workflow.rs`). In the dashboard each call is a `Modal`
(`Msg::Ask`, `App::msg` in `src/ui/dashboard.rs`). The modal switches the view to the
workflow, covers the panes, ignores keys for 400 ms, and shows the questions one at a time.
Gates work the same way: `Design: approve?` and `{id}: approve?` are `choose_in`
dialogs, and *Give feedback* then opens a separate `multiline` popup. While a dialog is
open you can't look anything up or talk it through. You can only answer or pause.

This design replaces those popups with a **workflow thread** for each piece of work. It's a
conversation under the agent output. Questions and gates arrive there as **cards**, all of a
step's questions at once, and nothing takes the focus. Anything typed in the thread goes to
a **read-only discussion agent** that can see the open cards and the step's report.
`Alt-1..9`, or accepting the agent's proposal, settles a card. The step then gets the
answer back with the discussion folded in. The thread is saved in the work dir and shown
again by `scarn resume`.

The quit confirm and the startup pickers stay modal. So do all other dialogs that aren't
the engine's (the chat's). The simple UI doesn't change.

The approved mockup is `docs/mockups/workflow-thread.html`. It covers four states:
question arrives, discussing, settling, and a gate card. This doc builds on
`docs/workflows.md` D4 (only explicit gates stop for the user) and on `docs/ctrl-c.md`
C2/C5 (which run Ctrl-C stops, and that a stopped run is `Stopped`). It also keeps the
README rule that agents never talk to the user directly: the discussion agent is a
read-only helper the user talks to, like the chat. The knowledge base was unavailable for
this work, and earlier scarn queries found nothing relevant.

## Decisions

### T1. Every dialog the engine raises is a card; other dialogs stay modal
In the dashboard, these become cards: the `asks` from any step (profile, triage,
environment, entries, final check), the gates (`Triage: approve?`, `Design: approve?`,
`Diagnosis: which fix?`, generic `{id}: approve?`, `Acceptance: … done correctly?` and its
follow-up `Where should it go back to?`), and the engine's other choices (`{id} failed`,
`… limit reached`, `Bigger than its route`, `The agent failed`,
`Couldn't read the step's result`, `The test environment isn't ready`, the environment
`Who gets the test environment running…`, the profile `Generate it?`, the fire-drill
`Manual checks: …?`, and the `Workflow:` picker after *Change the workflow*).

These stay `Modal`/overlays, unchanged: the quit confirm (`Overlay::QuitConfirm`), the
startup pickers in `main.rs` (`The working tree isn't clean`, `Resume which?`,
`Commit the work started from`, `Drop …?`), and the chat's own dialogs in `chat.rs`
(`Leave the chat?`, the `/resume` workflow list, rename, delete).

The rule is simple to state and to check: **if the engine raises the dialog, it's a card;
otherwise it's a modal**. The mockup's note says "Failures and 'limit reached' choices work
the same way", and the user approved it.
*Rejected:* only asks and the two gates as cards. A failure dialog would then still pop up
over the thread mid-discussion, and the engine would need two ways to ask.
*Rejected:* converting `choose`/`confirm` inside the dashboard whenever a workflow is active.
The dashboard can't tell a gate's *feedback* `multiline` from any other, so "revise with
what's said below" (T5) would be impossible.

### T2. One engine API with a default that is today's dialogs
The engine stops calling `ui::question`/`choose_in`/`confirm_in`/`multiline` for these
decisions. Instead it builds `Card`s and calls `ui::settle(&Thread)` until every card of
the open round is settled. `Frontend` gets two new methods with default implementations:

- `thread(&self, &Thread)`: shows the thread. By default it does nothing.
- `settle(&self, &Thread) -> Result<ThreadEvent>`: blocks until the user acts on the open
  round. By default it answers the **first open card** with today's dialog. An `Ask` card
  calls `self.question(step, ask)`. A `Choose` card calls `self.choose(title, body, labels)`.
  A `Confirm` card calls `self.confirm(title, body)`. If the picked option asks for words,
  the default then calls `self.multiline(prompt)`. Each call returns one `Settle` event.

`Simple` and the engine tests' `FakeUi` don't override `settle`, so they make exactly the
same calls in the same order as today. The `workflow::tests` sequences don't change.
*Rejected:* a separate code path in the engine for each frontend. The default keeps one
engine path and leaves the simple UI untouched by construction.

### T3. The engine runs the discussion agent, not the dashboard
`settle` returns `ThreadEvent::Say { round, text }` when the user types in the thread. The
engine appends the message, runs one discussion agent through its injectable `runner`,
appends the reply, saves the thread, and calls `settle` again. So the discussion runs on the
engine thread. That thread is blocked anyway while it waits for answers, and it has the
config, the state and the test runner.
*Rejected:* running it on the dashboard thread, which would block the UI. *Rejected:*
running it on the chat thread, which doesn't exist in `scarn run` and has no access to the
engine's report or state.

### T4. The discussion agent: the chat's agent, read-only, its own session per round
- **Agent:** the one configured for the `chat` step (`cfg.agent_for("chat")`). It's the
  agent the user already chose for talking, and no new config key is needed.
- **Permissions:** always `readonly_args`, whatever the agent's config says. The run has
  `Prepared.readonly = true`.
- **Label:** `r{round}p{pass}-{step}-discuss-{n}` (for example `r1p0-design-discuss-1`).
  That makes it a workflow run (`docs/ctrl-c.md` C1): it shows in the agent pane and
  Ctrl-C stops it.
- **Prompt:** a new harness prompt, `prompts/discuss.md`. It's embedded, added to `EMBEDDED`,
  and can be overridden in `~/.config/scarn/prompts/`. It's wrapped like the other harness
  prompts and gets these variables:
  - `cards`: each open card's number, step, question or title, body and numbered options,
    with the recommendation marked
  - `report`: the asking step's report text, at most 20 000 characters, trimmed from the
    top with a note
  - `report_path`
  - `messages`: the round's discussion so far
  - `message`: the user's new message
  - the usual `state` path, so it can read `state.md`
- **Session:** kept under `discuss:{round id}` in `State::sessions`, so follow-ups continue
  the same conversation. It's dropped when the round closes.
- **Result:** the reply is the report text, with any final ```` ```json ```` block taken
  out. That block can hold `{"proposals": [{"card": 2, "option": null, "answer": "…"}]}`.
  The result is lenient: no block means no proposals. A proposal is dropped if it names an
  unknown or settled card, or an option the card doesn't have.

*Rejected:* using the asking step's own agent and session. Continuing a write-enabled step
session with read-only args would mix that conversation into the step's real session.
*Rejected:* a new `[steps] discuss` key. It's extra config with no clear need, and the user
can still pick the agent through `[steps] chat`.

### T5. How an answer is settled, and what the step gets back
A card settles in one of these ways:

1. **`Alt-N`** picks option N. For an ask, the answer is that option's full text, not "N".
2. **`Alt-Y`** accepts the latest proposal for the selected card: its `answer`, plus its
   `option` for choice cards.
3. **`Alt-E`** opens the input as "Answer for card N". It's pre-filled with the proposal if
   there is one. `Enter` settles the card with that text, and `Esc` cancels. This replaces
   today's "Type my own answer".
4. **An option that asks for words**: *Give feedback and run again*, *Give feedback and
   revise*, *Give feedback and triage again*, *Give feedback and diagnose again*, or
   Acceptance *No* ("What's not okay?"). If the round has discussion, `Alt-N` settles the
   card with the round's discussion transcript as the words. If it has none, the input
   opens as the option's prompt ("What should change?") and `Enter` settles. No multiline
   popup opens.

When an ask round closes, the engine does this:
- It adds one Decision per card, `{question} → {answer}`, with the full answer text, as
  today.
- It adds one feedback line per card, `The user decided: {question} → {answer}`, as today.
- If the round had any discussion, it adds one more feedback line once:
  `The user talked these questions through before deciding:` followed by the transcript.
  The transcript has `you:` and `{agent}:` lines, keeps at most 8 000 characters, and drops
  the oldest first.
- The step runs again as today (`invoke`). `limits.ask_rounds` still applies.

A gate's feedback Decision keeps today's format (`Design feedback: {words}`). When the
words come from the discussion, it records only the user's own messages, joined by ` / `.
The step's feedback gets the full transcript.
*Rejected:* putting the whole discussion into Decisions. `state.md` would bloat for every
later step. The answer text, which the proposal makes complete, is what later steps need.
*Rejected:* plain `y`/`e` keys, as in the mockup. With the focus in the thread, typing
"yes, but…" into an empty box would accept a proposal on the first key. All card actions
use `Alt-`, and plain keys always type. (This is a deliberate change from the mockup. Say
so at the gate if you want plain `y`/`e`.)

### T6. Layout: the thread takes the bottom pane while something is open
- The workflow view's bottom pane shows the thread when either of these is true:
  - the thread has the focus
  - a round is open and the user hasn't switched back to the tabs since it opened
- When the pane shows the thread, the tab keys (`Tab`/`←→` without the thread focus) show
  the tabs again. Decisions is one key away, as in the mockup. A new round shows the thread
  again. The chat pane (`c`) still wins over both, as today.
- `View`, `Focus` and the selected tab don't change when cards arrive (no focus steal). The
  chat view stays the chat view.
- With nothing open, `Ctrl-T` still shows the thread's history. It's read-only then and has
  no input box ("Nothing waits on you.").

### T7. Ctrl-C with cards open pauses, as Ctrl-C in a dialog did
`App::ctrl_c` keeps the order from `docs/ctrl-c.md` C2: the running kind in view, then the
other kind. A running discussion is a workflow run. If nothing runs and a round is open,
Ctrl-C sends `ThreadEvent::Pause`. The engine saves and returns `Outcome::Paused`, and the
`Finished` overlay says "paused", like Ctrl-C in today's dialogs. `q` and every other quit
path still open the quit confirm, unchanged.

A stopped discussion run (`Stopped`) only adds the note "stopped" to the thread. The round
stays open and the workflow doesn't pause. If a discussion run fails, the thread gets the
note "{agent} failed: {error}. Say it again to retry."

### T8. The thread lives in its own file; open questions survive resume
- The thread is saved to `<work dir>/thread.json`, not in `state.json`. Agents don't need it
  (`state.md` already has the Decisions), and `state.json` stays as it is.
- **Writes:** the engine is the only writer. It writes the whole file after each change: a
  round opens, a message, a reply, a settle, or a round closes. It writes a temp file and
  renames it, so a crash leaves the old file or the new one, never half of one.
- **Missing file:** an empty thread, so old work loads as before and needs no migration.
- **Unreadable file:** it's renamed to `thread.json.bad`, the user gets a warning, and the
  work goes on with an empty thread. Resume is never blocked by its history.
- **Resume:** `Engine::run` loads the thread and shows it (`ui::thread`). An **open ask
  round** can belong to the step at the cursor: same step name, and same row/round/pass as
  `st.row_key(st.at)`. If so, `invoke` offers it again *before* running the step. Its
  settled cards and its discussion are kept, and its answers count as one ask round. This
  saves an agent run and keeps the discussion.
- **Other open rounds** on load are closed as *interrupted*, with the note "scarn stopped
  here; this is asked again". These are gates and other choices, whose content belongs to a
  step result that isn't kept. The step runs again and asks again, as today.

*Rejected:* storing the thread in `State`. It would grow `state.json` and its copies sent to
the dashboard on every `ui::state`, and it would need a migration.

### T9. The dashboard keeps no thread state of its own beyond view state
The engine sends the whole `Thread` with `ui::thread`/`settle`. The dashboard renders the
latest one and keeps only these:
- the selected card
- the scroll
- the draft
- the edit mode
- the "sent, waiting" marks

User actions go back on a `Sender<ThreadEvent>`, a second inbox next to the chat's. Each
event carries its round id. The engine drops events for a round that's no longer open, or
for a card that's already settled. After sending a `Settle`, the dashboard marks the card
"settling…" and ignores more picks on it until the next snapshot arrives.

## Data

New module `src/thread.rs`, shared by the engine and the UI:

```rust
/// One piece of work's thread: every round of cards and what was said about them.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Thread { pub version: u32 /* 1 */, pub rounds: Vec<Round> }

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Round {
    pub id: String,          // "r1p0-design-1": unique in the work
    pub step: String,        // "design", "triage", "acceptance", …
    pub row: String,         // st.row_key(st.at) when it opened
    pub round: u32, pub pass: u32,
    pub kind: RoundKind,     // Asks | Choice
    pub opened: String,      // "2026-12-03 14:02"
    pub report: Option<PathBuf>, // the asking step's report, for the discussion
    pub cards: Vec<Card>,
    pub messages: Vec<Message>,
    pub closed: Option<Closed>, // None = open; Settled | Paused | Interrupted
}

pub struct Card {
    pub n: usize,                // 1-based within the round
    pub kind: CardKind,          // Ask(Ask) | Choose | Confirm
    pub title: String,           // "design asks", "Design: approve?"
    pub body: String,
    pub options: Vec<Opt>,
    pub recommended: Option<usize>,
    pub settled: Option<Settled>,
}
pub struct Opt { pub label: String, pub value: String, pub words: Option<String> /* prompt when it needs the user's words */, pub pause: bool }
pub struct Settled { pub pick: Option<usize>, pub text: String, pub how: How /* Pick | Proposal | Own | Discussion */, pub at: String }
pub struct Message { pub who: Who /* You | Agent(name) | Note */, pub text: String, pub at: String, pub proposals: Vec<Proposal> }
pub struct Proposal { pub card: usize, pub option: Option<usize>, pub answer: String }

pub enum ThreadEvent {
    Settle { round: String, card: usize, pick: Option<usize>, text: String, how: How },
    Say { round: String, text: String },
    Pause,
}
```

- An `Ask` card's options are built the way `Modal::new` builds them today. If the
  recommendation isn't one of the options, it's listed first as "(recommended)". Each
  `value` is the option's text.
- A `Confirm` card has the options `Yes` and `No`. Acceptance's `No` has
  `words: "What's not okay?"`.
- In the default `settle` (T2), `pick` maps back to the index `choose` returned, and
  `confirm`'s bool maps to `Yes`/`No`. The engine code after the dialog keeps working on the
  index and text, through one helper:
  `Engine::decide(&mut self, step, Card) -> Result<(usize, String)>` for a single-card round.
  `ask_user` opens a multi-card `Asks` round.
- **Files:** `<work dir>/thread.json` is new; `thread.json.bad` appears only after a read
  error. `state.json` doesn't change, so there's no migration.

## API

There's no network API. Here's what changes on the internal and file surfaces:

- **`Frontend` trait** (`src/ui/mod.rs`): `+ fn thread(&self, &Thread)` and
  `+ fn settle(&self, &Thread) -> Result<ThreadEvent>`, both with defaults (T2). There are
  matching free functions `ui::thread`/`ui::settle`. `question` stays: the default `settle`
  and the simple UI use it. The engine no longer calls `ui::question`, `ui::choose*`,
  `ui::confirm*` or `ui::multiline` directly. Only `main.rs` and `chat.rs` still do.
- **Dashboard messages:** `+ Msg::Thread(Box<Thread>)`. `Dashboard` gets a
  `thread_inbox: Mutex<Receiver<ThreadEvent>>`, and `App` gets a `thread_tx`.
  `Dashboard::settle` = send the snapshot, then `recv()` one event. If the channel is
  closed, it returns `Paused`, the way `request` does today.
- **Harness prompt:** `+ prompts/discuss.md` (T4), in `EMBEDDED`.
- **Result:** `+ DiscussResult { proposals: Vec<Proposal> }` in `results.rs`, parsed with
  `results::parse`. It's lenient and every field has a default. It isn't a step contract.
- **Config:** no change. The discussion uses `[steps] chat`.
- **On disk:** `+ thread.json` in the work dir.
- **Breaks:** none for users. `Frontend` is internal. Old work dirs load with an empty
  thread. Step files and workflows don't change, and neither does any `SCHEMA_*`.

## Security and validation

- **Permissions:** the discussion agent always runs with `readonly_args`, enforced in the
  engine (`Req::readonly()`), not by config, the same rule as review and triage
  (profile "Security"). It can read the repo and the work dir, and it can't edit anything.
- **What leaves the machine:** the discussion prompt holds the open cards, the step's
  report (capped at 20 000 characters), the round's messages and the user's message. That's
  the same kind of data the step's own agent already gets, sent to the agent the user
  configured for chat. Nothing else is sent anywhere.
- **Proposals:** they're checked by the engine. The card must exist and be open, and the
  option must be in range. Invalid proposals are dropped, so an agent can't settle a card.
  Only a key press from the user settles one.
- **Events:** checked by the engine. A round that isn't open, an unknown card, a settled
  card, or an option out of range is ignored. A stale or duplicated key can't answer twice.
- **Display:** agent text in the thread goes through `strip_ansi`, as agent lines do today.
  The prompt is rendered in a single pass, so report or message text can't inject
  `{{placeholders}}`.
- **Reading `thread.json`:** it's lenient (`#[serde(default)]`). An unreadable file goes to
  `.bad` (T8). It's the user's own local file, with no auth involved.

## UI

The approved mockup is `docs/mockups/workflow-thread.html`. In terminal terms, colours
come from `theme.rs`: sand is `WARN`, green is `OK`, and the accent is `ACCENT`.

- **Header:** while a round is open, the second line ends with a sand badge,
  `⏸ waiting on you · {step} asks {n}` for an ask round or `⏸ waiting on you · {title}` for
  a choice (`Design: approve?`). The chat view's header shows the same badge.
- **Pipeline:** the row the round belongs to turns sand, with `◆ {step} · {n} asks` or
  `· approve?`. Below the rows, a short `thread` block shows `● {n} open` (sand) or
  `no open questions` (muted), and `{m} messages`. In the chat view, the Session sidebar
  shows `◆ waiting on you · Ctrl-T`.
- **Thread pane** (bottom pane, T6):
  - The title is ` Workflow thread · {slug} · {n} open `. The border is sand while
    something is open and unfocused, and the accent when focused.
  - Each round starts with a muted divider, `── {step} · r{round}p{pass} ──`.
  - An open card has a sand `▍` bar, a header `◆ {title} · {k} of {n} · {time}`, then the
    question or body (wrapped) and the numbered options. The recommended option gets a sand
    number chip and `recommended`. The selected card's header is on a `CHIP` background.
  - A settled card has a green bar, `✓ settled · {title} · {k} of {n}`, and
    `→ {full answer text}`.
  - Messages show `you · {time}` (accent) and `{agent} · read-only · {time}` (info), with
    the text rendered like chat answers (`markdown_rows`). A proposal shows under its reply
    as `Settle {n} on: {answer}   Alt-Y accept  Alt-E edit`. Notes are soft `·` lines.
  - While the discussion runs, there's a spinner line with its last few tool lines, like the
    chat.
  - The input box at the bottom shows the placeholder `Ask about it, or pick an answer…`.
    In edit mode its title is ` Answer for card {n} ` or the option's prompt (` What should
    change? `). While the agent answers, the hint is ` {agent} is answering… `.
- **Footer:**
  - With the thread focused: `Enter send`, `Shift-Enter new line`, `Alt-1..9 answer`,
    `Tab next card`, `Alt-Y accept`, `Alt-E own answer`, `Esc output`, `Ctrl-C pause`.
  - Otherwise, while a round is open, the usual hints plus `Ctrl-T thread`.
  - On the right, in sand: `◆ {step} waits on {n} answers`, or `◆ {step} waits for
    approval`.
  - Notices (`self.notice`) still take the right side while they last.
- **Keys:**

  | Key | Where | Does |
  |---|---|---|
  | `Ctrl-T` | workflow view, chat pane, chat view | focus the thread (closes the chat pane, switches to the workflow view); again or `Esc` → back to the agent output |
  | `Enter` / `Shift-Enter` | thread | send to the discussion agent (only with a round open; held with a note while it answers) / new line |
  | `Tab` / `Shift-Tab` | thread | next / previous open card |
  | `Alt-1..9` | workflow view | answer the selected card with that option (T5). No such option → a notice, nothing sent |
  | `Alt-Y` | workflow view | accept the selected card's latest proposal |
  | `Alt-E` | workflow view | write your own answer for the selected card |
  | `PgUp PgDn End`, `↑↓` | thread | scroll |
  | `Ctrl-C` | anywhere, no modal | stop what runs (C2), else pause if a round is open (T7), else as today |

- **Unchanged:** the `Modal` code and its keys (still used by `main.rs`/`chat.rs`), the quit
  confirm, the `Finished` overlay, and the simple UI.
- **Text to update:**
  - `KEYS_DASHBOARD` in `chat.rs`. Drop "A workflow question switches to the workflow…" and
    add the thread keys.
  - The README dashboard paragraphs ("dashboard switches to the workflow", "Questions and
    gates open as dialogs", "In a dialog…"), plus a short "Workflow thread" section: what
    the discussion agent sees, that it's read-only and uses `[steps] chat`, and that
    `thread.json` is kept and restored.
  - `docs/workflows.md` UI section, where it mentions gate dialogs.
  - The footers.

## Acceptance criteria

1. In the dashboard, when a step returns two or more asks, they arrive as cards in the
   thread pane in one update. No `Overlay::Modal` opens, and `view`, `focus` and `tab` stay
   as they were (the bottom pane shows the thread). (TestBackend render + `App` state test)
2. While a round is open, the header badge, the round's pipeline row, the `thread` block
   under the pipeline and the footer's right side show the workflow waiting, with the
   open-card count. They show `approve?` or the card title for a gate. All of them go away
   once the round is settled. (render test)
3. `Ctrl-T` focuses the thread from the workflow view, the chat pane and the chat view.
   `Tab`/`Shift-Tab` move between open cards and skip settled ones. `Alt-N` sends
   `Settle { pick: N-1, text: <that option's full text> }` for the selected card. `Alt-N`
   past the last option sends nothing and shows a notice. (key test reading the thread
   event receiver)
4. Text sent in the thread with a round open makes the engine run one discussion agent with
   `Prepared.readonly == true`, label `…-discuss-N` and the `chat` step's agent. Its prompt
   contains every open card's question and options, the step's report text and the
   message. Its reply (without the JSON block) is added to the thread and saved. `Enter`
   while it's still answering sends nothing and shows a note. (engine test with a scripted
   runner and a scripted thread frontend + dashboard key test)
5. A reply with `proposals` shows each valid proposal under it. Proposals for unknown or
   settled cards, or out-of-range options, are dropped. `Alt-Y` settles the selected card
   with the proposal's answer, and the settled card renders `→ <full answer text>`.
   `Alt-E` opens the input as "Answer for card N" (pre-filled with the proposal), `Enter`
   settles with the typed text, and `Esc` cancels without settling. (engine + key + render
   tests)
6. When the last card of an ask round settles, Decisions get one `question → answer` per
   card, with the answer text and not its number. The step runs again with
   `The user decided: …` per card, plus one transcript line if the round had any
   discussion. Without discussion, the feedback is exactly today's. (engine test)
7. Every engine dialog listed in T1 is a card in the dashboard, and no `Request::Multiline`
   or other `Msg::Ask` is sent during a run. On a gate, picking an option that asks for
   words uses the round's discussion as the feedback when there is any (the Decision holds
   the user's own messages). Otherwise it opens the input with the option's prompt. *Pause*
   pauses the work. (engine tests with a scripted thread frontend + dashboard test)
8. With a round open and no agent running, `Ctrl-C` pauses the work (`Outcome::Paused`,
   with the round left open in `thread.json`). With a discussion running, `Ctrl-C` stops
   only that run: the thread gets a "stopped" note, the round stays open and the workflow
   doesn't pause. (key test with `record_stops` + engine test)
9. The thread is written to `<work dir>/thread.json` after every change and loads back
   equal (round trip). On resume, the thread is shown. An open ask round for the step at
   the cursor is offered again with its settled cards and messages kept, and the step's
   agent doesn't run before it's settled. Other open rounds are closed as interrupted, with
   a note. A missing `thread.json` gives an empty thread. An unreadable one is renamed to
   `thread.json.bad`, the user gets a warning, and the work goes on. `state.json` is
   unchanged and old work dirs resume. (thread + engine tests)
10. The quit confirm, the `main.rs` startup pickers and the `chat.rs` dialogs are still
    modals, and their existing tests pass unchanged.
11. The simple UI and `FakeUi` make the same dialog calls in the same order as before.
    Every existing `workflow::tests` sequence passes unchanged.
12. The README, `docs/workflows.md`, the footer hints and `/help` (`KEYS_DASHBOARD`)
    describe the thread and its keys (`Ctrl-T`, `Tab`, `Alt-1..9`, `Alt-Y`, `Alt-E`, `Ctrl-C`
    pause). None of them says the dashboard switches to the workflow for questions.
    `prompts/discuss.md` is in `EMBEDDED`. (pinning tests on footers and help,
    `prompt::tests::all_templates_embedded`)
13. `cargo test` passes and `cargo clippy --all-targets` reports 0 warnings.
