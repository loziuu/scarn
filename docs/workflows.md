# Steps and workflows

scarn's routes are hard-coded today: `Engine::run` matches on `Next`, every step
returns the `Next` it wants, and `Kind::route`/`Kind::first` (`src/state.rs`) and the
dashboard's `pipeline()` (`src/ui/dashboard.rs`) repeat the same knowledge. This design
splits it into two layers that users can extend:

1. **Steps** (`steps/<name>.md`) say *what* to do: frontmatter for the harness, then the
   prompt, like a `SKILL.md`.
2. **Workflows** (`workflows/<name>.yaml`) say *in what order*: a list of step entries
   with gates and back-edges.

The four routes we have today ship as `feature.yaml`, `bug.yaml`, `refactor.yaml` and
`small.yaml`, and they must behave exactly as the current engine does.

The design comes from the chat that started this work. The user settled three points
there: the final check stays implicit, gates are explicit (`gate: true`), and workflows
can set step options for each use. The knowledge-base hits retrieved for this work are
about other systems (Sesame, code-review-agent), so none of them applies here.

## Decisions

### D1. Two layers, three lookup locations
Steps and workflows are looked up in `<repo>/.scarn/{steps,workflows}/`, then
`~/.config/scarn/{steps,workflows}/` (`$XDG_CONFIG_HOME` honoured, as `config_dir()`
does), then the files shipped in the binary (`include_str!`). The first location that has
the file wins for the whole file. Nothing is merged, the same as prompt overrides today.
*Rejected:* merging frontmatter across layers. It makes it hard to say where a value came
from, and per-use options already cover "change one field".

### D2. The harness owns state handling, through result contracts
A step's `result:` names one of the built-in contracts: `design`, `diagnose`,
`implement`, `test`, `review`, `firedrill` or `generic`. A contract is what today's step
functions do: its JSON schema (the `SCHEMA_*` strings), its result struct (`results.rs`),
how it updates the state (proof, criteria, pending, snapshots, build pass) and what
counts as `fail`. A step file can pick a contract but can't define a new one, so a user's
step can't break the bookkeeping. The contract names are today's step names.
*Rejected:* letting steps declare their own schema. That would give the harness no way
to update proof or criteria from the result.

| contract | fails when | on success | gate dialog (if `gate: true`) |
|---|---|---|---|
| `design` | never (the gate loops on feedback) | sets `design_doc`, `criteria`, clears pending | today's "Design: approve?" |
| `diagnose` | never | sets `diagnosis`, adds the proof line, clears pending | today's "Diagnosis: which fix?" |
| `implement` | never | `build_pass += 1` before it runs, clears pending | generic gate |
| `test` | `code_failures` not empty; `env_down` goes to the environment detour instead | `apply_test` | generic gate |
| `review` | `fixes` not empty | `apply_review` | generic gate |
| `firedrill` | a check is not ok | sets `checked`; skipped as today when there are no manual criteria or the agent lacks `browser` | generic gate |
| `generic` | `status: fail` | clears pending | generic gate |

The generic gate shows the summary and the report path and offers *Approve*, *Give
feedback and run again* or *Pause*. Without `gate: true`, `design` approves on its own
and `diagnose` takes the option named in `recommendation` (the first option if none
matches). A failure turns into `pending` lines (`Test failure: …`, `file: problem → fix`,
`Manual check failed: …`, or a generic step's `notes`), and the step the failure jumps
to gets them as feedback, as today.

### D3. Built-in steps stay code
`profile`, `triage`, `environment`, the final check and `acceptance` aren't step files.
Their prompts stay in `prompts/` (`common.md`, `profile.md`, `triage.md`,
`environment.md`, `chat.md`, `compact.md`) with the existing `~/.config/scarn/prompts/`
override. The six workflow step prompts move to `steps/` and get frontmatter.
`profile`, `triage`, `environment`, `final` and `acceptance` are reserved: a workflow
entry can't use them.

### D4. Explicit gates only (decided by the user)
Only entries with `gate: true` stop for approval. Triage and acceptance always stop.
The shipped `feature.yaml` sets `gate: true` on `design` and `bug.yaml` sets it on
`diagnose`.

### D5. Implicit final check (decided by the user)
The final check is never written in the YAML. It runs as soon as the cursor moves past
the workflow's **last** entry with a `test` or `review` contract. It runs that test
entry (mode `final`) and that review entry (mode `final`, from Start) in parallel, each
with its resolved per-use options (agent, readonly, kb). The re-run, environment and
failure handling stay the same as in `final_check` today. If either one fails, it jumps
to that entry's `on_fail`. If both fail with different targets, it jumps to whichever
target comes first in the workflow. A workflow with no `test` and no `review` entry
skips the final check. It's the last test/review entry because refactor has two test
entries (`pin` and `test`), and the final check is about the build loop's one.

### D6. Transitions
- A plain entry (`- implement`): on pass, go to the next entry.
- `on_fail: <entry id>` jumps back (or forward) to that entry. The target must be in
  the same workflow. This is checked at load.
- `max` limits how often one edge (*from entry → to entry*) is taken in a round. If
  `max` is not set, the default is `[limits] passes` (3).
- When the limit is reached, `on_max` applies:
  - `ask` (the default) offers *Allow N more* (N = `max`), *Accept as is and go on*,
    *Back to `<step>`* for each gated entry earlier in the workflow (this keeps today's
    "back to the design / diagnosis"), and *Pause*.
  - `continue` goes on to the next entry and logs it.
  - `stop` pauses the work with a message. On resume, scarn asks as with `ask`.
- A step that fails and has no `on_fail` asks the user: *Run it again*, *Go on anyway*
  or *Pause*.
- `asks` always goes to the user and then re-runs the same step. That's
  today's `invoke` behaviour, and there's nothing to configure.
- `escalate` offers *Switch to `<workflow>`* for every other workflow found (`feature`
  first), *Carry on as is* or *Pause*. Switching keeps the work's state, and the new
  workflow starts at its first entry. It's today's "switch to the feature route",
  generalised.
- Loop counters reset when acceptance sends the work back (a new round), the same
  as `pass_limit_from` today.

*Departure from today:* the pass limit is counted per edge, not as one count of
implement runs per round. With the defaults, a run that alternates test and review
failures can now go back to implement more than 3 times in a round before scarn asks.
The chat proposed counting per edge, and the user's own example (`max: 3` on review)
assumes it.

### D7. Per-use options, last one wins (decided by the user)
`agent`, `readonly`, `kb` and `mode` resolve in this order: step frontmatter → `[steps]`
in config → the workflow entry. Agent names still resolve through `[agents]`. The
`review` contract always runs read-only, whatever is set: it's a deliberate rule in the
profile, and `scarn doctor` warns when something sets `readonly: false` on it.
`[kb] steps`, when set, is the config layer for `kb`. Its default changes from a fixed
list to *unset*, which means the frontmatter decides. The shipped frontmatter sets
`kb: true` on design and diagnose, and triage stays on by default, so nothing changes.

### D8. Modes and duplicate steps
`mode` picks the harness-written `{{mode_instructions}}`. For `test` it's `area`
(the default) or `pin`. For `review` it's `pass`. `final` is reserved for the final
check. The other contracts take no mode, and setting one is a load error. A step used
twice in a workflow needs `id:` on one of the entries. `on_fail` and counters refer to
ids, and an entry's id defaults to its step name. Refactor's pin step is therefore
`- test: {id: pin, mode: pin, on_fail: pin}`, with no copy of the test prompt.
*Rejected:* a shipped `pin.md` copy of `test.md`. Two copies of a prompt drift apart.

### D9. Triage picks a workflow
Triage's prompt gets `{{workflows}}`, a list of every workflow that loads cleanly, each
with its name, `description` and `when`. It returns `workflow` (a name) instead of
`kind`. The triage gate shows the workflow and its route, and *Change the workflow*
lists the names. If the returned name isn't one of them, the user picks one. Workflows
that fail to load are left out, with one warning naming the file. The chosen workflow
is resolved (D10) and saved in the state. The `{{kind}}` prompt variable stays and now
holds the workflow name.

### D10. The resolved workflow is frozen in the state; step bodies stay live
When triage is approved (or on an escalation switch), scarn stores the workflow's
entries and their resolved options in `state.json`. Resume uses that copy even if the
YAML file changes later. Step *bodies* (prompts) are read each time a step runs, so
editing a prompt mid-work takes effect, as `~/.config/scarn/prompts/` edits do today.
If a step file is missing on resume, scarn stops with an error naming the step and
where it looked.
*Rejected:* freezing the bodies too. That would make prompt tuning during a run
impossible and keep about 20 KB of prompts in every state file.

### D11. Old state.json files are migrated on load
Unfinished work saved before this change has `kind` and `next`. On load, scarn resolves
the shipped workflow for that kind (`feature`, `bug`, `refactor`, `small`, through the
normal lookup) and maps the old position to a cursor:

| `next` / `after_env` | cursor |
|---|---|
| Profile, Triage, Environment, Final, Acceptance, Done | the same built-in position |
| Design, Diagnose, Implement, FireDrill | the entry `design`, `diagnose`, `implement`, `firedrill` |
| Pin | the entry `pin` |
| TestArea | the entry `test` |
| ReviewPass | the entry `review` |

If `kind` is unset, `next` has to be Profile or Triage. If the workflow lacks the
entry, loading fails with an error naming the slug and the missing entry. Loop counters
start at 0. The old fields are read but never written again.
*Rejected:* refusing old work. That would lose work in progress, possibly this very one.

### D12. YAML through `serde_yaml_ng`
`serde_yaml` is archived. `serde_yaml_ng` is a maintained fork with the same API.
Frontmatter is the YAML between a leading `---` line and the next `---` line. All
structs use `deny_unknown_fields`, and every parse error is wrapped with the file's
path.

### D13. Environment and acceptance are placed by the harness
`environment` runs after triage when the workflow has a `test` entry, so it runs for all
four shipped workflows, as today. It also runs as a detour whenever a `test` result
reports `env_down`, and returns to the entry (or final check) that reported it.
`acceptance` always ends the workflow. Writing `- acceptance` as the last entry is
allowed for readability and anywhere else is an error. Acceptance's *Where should it
go back to?* lists the workflow's entries instead of the fixed five.

## Data

There's no database. These are the on-disk changes.

**New files shipped in the repo, embedded in the binary:**
- `steps/{design,diagnose,implement,test,review,firedrill}.md`: the current
  `prompts/*.md` bodies with frontmatter added. They're removed from `prompts/`.
- `workflows/{feature,bug,refactor,small}.yaml`.

**`state.json` (`State`)**: removed fields `kind`, `next`, `after_env` and
`pass_limit_from`. They're still deserialized for D11.

```rust
pub workflow: Option<Workflow>,      // resolved, frozen (D10)
pub at: Pos,                         // cursor
pub after_env: Option<Pos>,
pub loops: BTreeMap<String, u32>,    // "from→to" → times taken this round
pub loop_allowance: BTreeMap<String, u32>, // extra iterations the user allowed

#[serde(rename_all = "snake_case")]
pub enum Pos { Profile, Triage, Environment, Entry(usize), Final, Acceptance, Done }
```

`Workflow { name, description, when, source: PathBuf, entries: Vec<Entry> }`, and
`Entry { id, step, contract, gate, on_fail: Option<String>, max: u32, on_max, agent,
readonly, kb, mode }` with every option already resolved (D7). The index in `Pos::Entry`
stays stable because the workflow is frozen.

`state.md`: `- Kind:` becomes `- Workflow: <name>`, `- Route:` is rendered from the
entries (for example `design ✋ → implement → test ↺ implement → review ↺ implement →
final check → firedrill → ✋ acceptance`), and `- Next:` shows the entry id.

**Config**: `[steps]` is now keyed by step name (`String`), so custom steps can be set
too. A value is either an agent name (today's form) or a table:

```toml
[steps]
review = "codex"
[steps.code_review]
agent = "claude"
readonly = true
kb = true
```

`[kb] steps` becomes a list of step names, unset by default (D7).

## Formats ("API")

### Step file

```markdown
---
name: review            # optional; must equal the file stem if given
description: Review the build loop's changes for correctness and conventions.
result: review          # design | diagnose | implement | test | review | firedrill | generic
readonly: true          # optional, default false
kb: false               # optional, default false
agent: codex            # optional
mode: pass              # optional, contract-dependent (D8)
---
# Step: review, {{mode}} mode (round {{round}}, build pass {{pass}})
…
```

`description` and `result` are required. The body is rendered with today's variables
(`common_vars` plus `mode`, `mode_instructions`, `feedback`, `schema`, and the
contract's own variables such as `snapshot` and `from`) and wrapped by `common.md`.

The `generic` contract's schema:

```json
{"summary": "", "asks": [], "escalate": null,
 "status": "pass | fail",
 "notes": ["for fail: what is wrong, for the step it goes back to"]}
```

If `status` is anything else, it's the same as a block that doesn't parse ("Run it
again / Pause").

### Workflow file

```yaml
name: bug               # optional; must equal the file stem if given
description: Something that used to work, or should work, doesn't.
when: The request describes wrong behaviour, an error or a regression.   # optional
steps:
  - diagnose:
      gate: true
  - implement
  - test:
      on_fail: implement
  - review:
      on_fail: implement
  - firedrill:
      on_fail: implement
```

The entry options are `id`, `gate`, `on_fail`, `max` (≥ 1), `on_max` (`ask | stop |
continue`), `agent`, `readonly`, `kb` and `mode`. Each entry is a plain string or a
one-key map. The shipped files are:

- `feature`: `design {gate}` → `implement` → `test {on_fail: implement}` →
  `review {on_fail: implement}` → `firedrill {on_fail: implement}`
- `bug`: the same with `diagnose {gate}` first
- `refactor`: `test {id: pin, mode: pin, on_fail: pin}` → `implement` → `test` →
  `review` → `firedrill` (with the same `on_fail`s)
- `small`: `implement` → `test` → `review` → `firedrill` (with the same `on_fail`s)

The final check falls between `review` and `firedrill` (D5), and acceptance comes last
(D13). That's today's order.

### Triage result
`kind` is replaced by `"workflow": "one of the names listed above"`. The other fields
stay the same.

### CLI
- `scarn doctor` gets a `workflows` section (see below).
- `scarn config --step <name>` and `scarn config --workflow <name>` print the resolved
  file and the path it came from, so users can copy and edit it. `--prompt` stays for
  the built-in prompts.
- `scarn list` and `resume` show the workflow name and entry id instead of the kind and
  `Next`.

**Breaks** (scarn is a local tool with no other consumers, but the README says so):
`~/.config/scarn/prompts/{design,diagnose,implement,test,review,firedrill}.md` overrides
are no longer read, and `scarn doctor` points them to `steps/` with the frontmatter they
need. The triage schema's `kind` becomes `workflow`. `[kb] steps` defaults to unset.

## Validation and checks

Loading a workflow (`workflow::load`) fails, with the file's path in the message, on:
YAML or frontmatter that doesn't parse, an unknown key, a missing `description` or
`result`, a `name` that doesn't match the file, an unknown contract, an entry naming a
step with no file in any location, a reserved name used as an entry, duplicate ids, an
`on_fail` target outside the workflow, `max: 0`, an unknown `on_max`, a `mode` that the
contract doesn't take, or `acceptance` that isn't last.

`scarn doctor` runs one check function, `workflow::check(cfg, root) -> Vec<Problem>`,
over every discovered workflow and step file and prints all problems instead of
stopping at the first. Besides the load errors above, it also reports agents named in
frontmatter, `[steps]` or entries that aren't in `[agents]`, `readonly: false` on a
review step, and legacy prompt overrides (above).

## Security

scarn is a local tool with no auth. Repo-level files under `.scarn/steps/` and
`.scarn/workflows/` get the same trust as `.scarn/config.toml` already does. That file
can already define agent commands, so a step file adds no new power. A step can only
choose agents that are configured, can't weaken review's read-only rule (D7), and can't
change how proof or criteria are kept (D2). Step bodies are rendered in a single pass,
so retrieved KB text still can't inject placeholders. scarn still never commits.

## UI

- **Triage gate:** shows `Workflow: <name>  (<what triage returned>)` and `Route: …`.
  *Change the kind* becomes *Change the workflow*, which lists the names with their
  descriptions.
- **Dashboard pipeline:** built from the frozen workflow. The rows are profile, triage ✋,
  environment (if it runs), then one row per entry (✋ when gated), then *final check*
  (if it runs) after the last test/review entry, then acceptance ✋. When an entry jumps
  back to an earlier one (self-loops don't count), the entries from that target to the
  furthest source are indented under a `build loop · pass N` row. That reproduces
  today's sidebar, except that labels are entry ids (`pin` instead of `pin tests`,
  `firedrill` instead of `manual checks`). Before triage, the sidebar shows profile,
  triage and acceptance.
- **Limit dialog:** titled `<from> → <to>: limit reached`, with the options from D6 and
  today's "what keeps coming back" body.
- **Gates and other engine dialogs in the dashboard:** since `docs/workflow-thread.md`,
  every dialog the engine raises (asks, gates, limit, failure and escalation choices) is
  a card in the workflow thread, not a popup. The simple UI still shows them as dialogs.
- **Simple UI:** no change beyond the texts above.

## Acceptance criteria

1. The shipped `workflows/{feature,bug,refactor,small}.yaml` reproduce today's routes.
   Engine tests with a fake UI and scripted agent results check the exact step sequence
   for each workflow against sequences recorded from the current engine: the happy path;
   design/diagnose gated (and no other entry gated); a test failure and a review fix
   going back to implement; the final check running test and review in parallel
   between review and firedrill; a final-check failure going back to implement; a
   firedrill failure going back to implement; `env_down` from area test and from the
   final check detouring through environment and returning; refactor's pin failure
   re-running pin; and an acceptance rejection going back to the chosen entry with the
   round incremented.
2. A step file in `<repo>/.scarn/steps/` is used over `~/.config/scarn/steps/`, which
   is used over the shipped one, and the rendered prompt is that file's body wrapped by
   `common.md`. A unit test with temp directories (HOME/XDG pointed at a temp dir)
   checks this.
3. Workflow files resolve in the same order (repo, then global, then shipped), and a
   name present in several layers appears once in discovery. A unit test with temp
   directories checks this.
4. Step frontmatter and workflow YAML parse with every option (`id`, `gate`, `on_fail`,
   `max`, `on_max: ask|stop|continue`, `agent`, `readonly`, `kb`, `mode`). Each load
   error listed under *Validation* gives an error naming the file. Unit tests cover
   these.
5. Per-use options resolve as step frontmatter, then `[steps]` config (string or
   table), then the workflow entry, the last one winning, and a review step is
   read-only even when something sets `readonly: false`. A unit test on the resolver
   checks this.
6. `on_fail` follows an edge at most `max` times per round (default `[limits]
   passes`), then applies `on_max`. With `ask`, the user can allow more iterations
   (the edge runs `max` more times), accept (the next entry runs), go back to an
   earlier gated entry, or pause. `continue` goes on, `stop` pauses, and a new round
   resets the counters. Engine tests with a fake UI cover each of these.
7. Only entries with `gate: true` stop for approval. A `design` entry without a gate
   approves on its own, and acceptance always stops. An engine test checks this.
8. A custom step with `result: generic` runs in a user workflow. `pass` moves on,
   `fail` jumps to `on_fail` with its `notes` as the target's feedback, `fail` without
   `on_fail` asks *run again / go on / pause*, `asks` are put to the user and the step
   runs again, and an unknown `status` gives the parse-error dialog. An engine test
   checks this.
9. The final check runs the workflow's last `test` and `review` entries in parallel
   with their per-use options, right after the later of the two. It's skipped when the
   workflow has neither, and when both fail it jumps to the earlier `on_fail` target.
   An engine test checks this.
10. Triage's rendered prompt lists the name, description and `when` of every workflow
    that loads cleanly, and leaves out broken ones. The returned `workflow` name is used
    if known, otherwise the user picks. *Change the workflow* switches it, and the
    resolved workflow is saved in the state. Tests on the rendered prompt and on the
    result handling check this.
11. Resume uses the workflow frozen in `state.json` even after its YAML changed. An old
    `state.json` with `kind`/`next`/`after_env` loads into the matching shipped workflow
    and cursor (D11 table), and an unmappable one fails with an error naming the slug
    and the entry. Tests cover this.
12. `workflow::check` reports unknown steps (no file in any location), unknown result
    contracts, `on_fail` targets outside the workflow, missing step files, agents that
    aren't configured, `readonly: false` on review, and legacy prompt overrides.
    `scarn doctor` prints them. Unit tests on the check function cover this.
13. `scarn config --step <name>` and `--workflow <name>` print the resolved file and
    its source path. A unit test on the lookup they use checks this.
14. `cargo test` passes and `cargo clippy --all-targets` shows 0 warnings. `README.md`
    documents steps, workflows, lookup order, options and the breaks, and
    `scarn.example.toml` documents the `[steps]` table form and `[kb] steps`.
