# Usage and cost per agent type

Status: design. Extends what `agent.rs` (`Usage`), `state.rs` (`spent`), `report.rs`
and `ui/mod.rs` (`spend`) do today for Claude only.

## Problem

scarn shows what a run spent as `$cost · tokens`, but only Claude reports it
(`--output-format stream-json`, `total_cost_usd`). Copilot runs count as $0 and
0 tokens. Copilot bills in **AI credits** (AIC), not dollars, so its figure can't
share a `$` field with Claude's. One work often mixes agents (Claude builds,
Copilot reviews), so the totals must keep the units apart.

## Decisions

1. **How an agent reports usage is per agent type**, a new `AgentConfig` key
   `usage`: `"none"` | `"claude-stream"` | `"copilot-file"`. Default when absent:
   `claude-stream` if `output = "claude-stream-json"`, else `none`, so existing
   configs behave as today. *Why:* output format (how the report is read) and usage
   source are independent; Copilot's text output stays as is. *Rejected:* a new
   `OutputFormat` variant (couples two concerns; Copilot has no stream format
   that carries usage); one global unit setting (the request is per agent).
2. **The unit follows the format, not a free setting**: `claude-stream` is USD,
   `copilot-file` is AI credits. *Why:* the number's meaning is fixed by the
   source; letting users relabel it would misreport. *Rejected:* a
   `cost_unit` key.
3. **`Usage` keeps USD and credits in separate fields** (`cost: f64` stays USD;
   new `credits: f64`). `add` sums each. Tokens stay shared. *Why:* mixed works
   can't be summed into one number honestly. *Rejected:* converting AIC to $
   (price changes, plan-dependent); a single `f64` plus unit tag (can't sum
   mixed agents).
4. **Copilot usage comes from `--usage-output-file <file>`** (Copilot CLI 1.0.119):
   the copilot preset gets `--usage-output-file {usage_file}` in `args` (and
   `readonly_args` inherits via fallback to `args`). New placeholder `{usage_file}`
   = `<out_file>.usage.json` in the work's reports dir. *Why:* documented,
   written also for `-p`/`--silent`, no need to switch to `--output-format json`
   (which would change the report parsing). *Rejected:* parsing stderr exit
   summary (unstable, absent with `--silent`).
5. **Fields read from the usage file** (verified against a real run):
   `totalNanoAiu / 1e9` → credits; `tokenDetails.{input,cache_read,cache_write,output}.tokenCount`
   → tokens (top level; `modelMetrics.*.usage.inputTokens` includes cache and
   would double count). `aiCreditsStatus` other than `"complete"` marks the
   figure partial (shown with a trailing `+`; see UI). Missing file/fields →
   `None`, never an error: usage is informational and must not fail a run.
   `totalPremiumRequestCost` is ignored (legacy billing; out of scope).
6. **Copilot runs are per-run files, so no resume accounting is needed**: each
   run writes its own file (Copilot has no `resume` preset here), so `spent()`
   sums files directly.
7. **`state.spent()` also reads `reports/*.usage.json`**, next to the existing
   `*.stream.jsonl`, so `scarn list`, `/work` and details cover Copilot after a
   resume or restart. Files that are not valid usage JSON add nothing.
8. **Display**: one formatter in `ui/mod.rs` renders a `Usage`:
   `$0.42` (USD only), `12.4 AIC` (credits only), `$0.42 + 12.4 AIC` (both),
   then ` · 1.2M tok`. Zero of both with zero tokens shows `$0.00 · 0 tok` as
   today. All text surfaces (`simple` finish line, `scarn list`, `/work` rows and
   details, chat info) use it. The `chat_info(.., cost: f64)` trait method
   takes a `Usage` instead of the bare `f64`, so chat sessions with Copilot
   show credits.

## Data

No schema change to `state.md`. New artifact per Copilot run:
`<work dir>/reports/<name>.usage.json`, the file Copilot writes, kept as is.
No migration: old works have none and count as before.

Config (documented in `scarn.example.toml`, README agents section):

```toml
[agents.copilot]
args = ["-p", "{prompt}", "--allow-all-tools", "--add-dir", "{cwd}", "--add-dir", "{config_dir}", "--add-dir", "{scarn_dir}", "--usage-output-file", "{usage_file}"]
usage = "copilot-file"   # "none" | "claude-stream" | "copilot-file"
```

A user config that overrides the copilot agent without `--usage-output-file` and
with `usage = "copilot-file"` just yields no usage (decision 5); `scarn doctor`
reports that mismatch as a problem. `usage = "copilot-file"` without
`{usage_file}` in args is the check. `{usage_file}` is only replaced when
`usage = "copilot-file"`.

## API

No server API. CLI/config surface only: new `usage` agent key (mistyped values
refused at load like other keys), new `{usage_file}` placeholder, `RunOutput.usage`
now filled for Copilot, `Usage.credits` field, `ui::chat_info` signature.
No breaking change for existing configs.

## Security and validation

- Usage file path is scarn-generated inside the work dir; nothing user-supplied.
- Parsed leniently with serde_json `Value`; negative/non-numeric values count as 0.
- Missing/corrupt file never fails a run and never hides the report.
- Config validation: unknown `usage` value refused; `doctor` flags
  `copilot-file` without `{usage_file}`.

## UI

Text surfaces change as in decision 8. Example list row:
`fix-login  done  gangbang  $1.20 + 14.0 AIC  1.2M tok  2026-12-03`.
Partial credits: `14.0+ AIC`.
The dashboard header (`ui/dashboard.rs`, the `show_cost` counter and `Msg::AgentEnd`
rendering) must use the same formatter. That file holds the user's own edits in this
work and is off limits to the build step: the one-line change there is listed as
a follow-up for the user; criterion 13 covers it once they allow it.

## Acceptance criteria

1. A Copilot run's usage file (`totalNanoAiu = 2064920000`, token counts 4/19487/7461/4)
   parses to credits ≈ 2.06492, input 4, cache read 19487, cache write 7461, output 4,
   cost (USD) 0.
2. A usage file with `aiCreditsStatus` ≠ `"complete"` is flagged partial.
3. A missing, empty or malformed usage file gives no usage and the run still
   succeeds with its report.
4. `run_full` for an agent with `usage = "copilot-file"` replaces `{usage_file}`
   with `<out_file>.usage.json`, and `RunOutput.usage` carries the parsed credits.
5. The shipped copilot preset has `usage = "copilot-file"` and
   `--usage-output-file {usage_file}`; the claude preset keeps USD via `claude-stream`;
   codex has `none`.
6. A config with `output = "claude-stream-json"` and no `usage` key still reports USD
   (default); an unknown `usage` value is refused at load.
7. `defs::check`/`scarn doctor` reports `usage = "copilot-file"` without `{usage_file}`
   in args.
8. `Usage::add` sums USD, credits and tokens separately; a Claude + Copilot total
   keeps both.
9. `State::spent()` sums `*.stream.jsonl` (USD) and `*.usage.json` (credits) in the
   work's reports; unrelated files add nothing; works with neither give default.
10. Formatter: USD-only → `$0.42 · …`; credits-only → `12.4 AIC · …`; both →
    `$0.42 + 12.4 AIC · …`; nothing → `$0.00 · 0 tok`; partial → `12.4+ AIC`.
11. `scarn list`, `/work` rows and details show the formatted spend, mixed
    Claude+Copilot work shows both units.
12. Simple UI's agent-finished line and chat info show Copilot credits after a Copilot
    run; a Claude run still shows `$` exactly as before.
13. (Needs the user's go-ahead on `dashboard.rs`) Dashboard header and chat footer use
    the same formatter and honour `show_cost`.
14. `scarn.example.toml` and README document the `usage` key, `{usage_file}` and the
    units.
15. Existing Claude usage tests (resumed run counts only own spend, error runs) still pass.
