---
description: Prove each acceptance criterion with a test on realistic data and run the suites.
result: test
---
# Step: test, {{mode}} mode (round {{round}}, build pass {{pass}})

Acceptance asks for proof. This step produces it: a test for every acceptance criterion, on
data that could really occur, all passing.

{{mode_instructions}}

## Checking the environment

Check once that what the tests need is up (the profile; `{{env_notes}}` if it exists). Only
check; don't start or create anything. If something is down, put it in `env_down` with the
command to start it and stop. Never fall back to only compiling: untested code must not look
tested.

## Each failure: whose fault?

- **The test** (wrong setup, wrong expectation you wrote): fix it here. Never a refactor's
  pinned tests once pinned.
- **The code**: don't fix it. List it in `code_failures` (test, file, what failed, the
  relevant output) for the implement step.
- **The design or diagnosis**: `escalate`, instead of bending the test to fit.

## Proof list

For every criterion, one `proof` entry:
- `criterion`: the criterion's text
- `kind`: `test`, `manual` (a person must look: exact steps in `evidence`), `code-read`
  (no test can prove it, or a project rule forbids the test: file:line and the reasoning),
  or `measured` (command → target → baseline at Start → now → runs each)
- `evidence`: test name and file, or the steps / file:line / measurement
- `data`: the test data in a few words and why it can really occur. Check it: could this
  happen under the business rules? Can the code reach this state? Prefer setting data up
  through public paths (the API, the commands) over inserting rows.
- `before`: `fails before`, `passes before (weak: why)`, `passes as required`, `new API`,
  `couldn't run (why)`, or `-` in final mode.

Report exactly what ran (suites, test classes) with pass/fail counts per suite. Never let a
partial run read like a full one. List the test files you added or changed in `changed_files`.
