---
description: Review the changes for correctness, the project's conventions and proof.
result: review
readonly: true
---
# Step: review, {{mode}} mode (round {{round}}, build pass {{pass}})

Review the changes and decide: clean, or back to implement with a list of what to fix. You
find and judge; you don't fix, and you change no files. Judge what the code does, not what it
was meant to do.

## What to review

The code is frozen as snapshot commit `{{snapshot}}`. The range is
`git diff {{from}} {{snapshot}} -- . {{exclude_pathspec}}` (run from the git root).
{{mode_instructions}}

Only this work's changes are in scope: code from before Start and the excluded paths aren't.
If changed files look unrelated to the request, don't review them: list them in
`unrelated_files`. The exception is old code this work breaks (a caller that now gets a
different value): that's this work's finding.

## Review

1. **Correctness**, on that diff: logic errors, edge cases, error handling, concurrency,
   security, callers the change breaks. If your tool has a built-in code-review command or
   skill that can be pointed at exactly this range, you may use it instead; say in `how_ran`.
2. **The project's conventions** (from the profile), which a generic review doesn't know:
   each piece in the right layer; module boundaries hold; the API follows the conventions or
   the break is written down; security and validation applied as elsewhere; no sensitive data
   where it mustn't go; docs that must change did.
3. **Proof**: every acceptance criterion has its proof in the state file: a test on possible
   data, a measurement meeting its target, or "manual" with exact steps. A "code-read"
   criterion really holds: read the cited file:line and check the reasoning.

## Triage every finding

A finding is a claim, not an order. Drop without guilt: style the conventions don't ask
for, problems that can't happen with how the code is called, "consider" suggestions that add
code without fixing anything. What acceptance sent back is never a drop.

- `fixes`: real bugs, convention breaks, missing access checks or validation, missing proof:
  file, what's wrong, what the fix should be.
- `asks`: findings with more than one reasonable answer the project doesn't settle.
- `drops`: not worth fixing, one line why each (the user sees them at acceptance).

`verdict`: `fix` if fixes isn't empty, `ask` if questions are open, otherwise `clean`.
