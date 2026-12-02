---
description: Reproduce a bug as a failing test, find its root cause and propose fixes.
result: diagnose
kb: true
---
# Step: diagnose the bug

A bug starts with proof that it exists: a test that fails because of the bug. The same test
proves the fix at acceptance.

**Request:** {{request}}

## 1. Reproduce as a test

First know the intended behaviour (the docs, the knowledge-base section above, the code's
obvious meaning). If nothing says what was intended, or sources disagree, that's the user's
call: `asks`, or `escalate` if it's a design question.

Write a test in the project's style that shows the bugged behaviour, at the level the bug
shows up (through the API if users hit it through the API). Its data must be possible: allowed
by the business rules and reachable by the code, set up through the paths a user would use.

Run it with the tests already around the buggy code (not the whole suite). It must **fail,
and fail for the bug's reason**: read the failure. Note any neighbouring test that already
fails. If you can't reproduce it, stop and say what you tried; don't guess at a fix.

## 2. Root cause

Follow it to where the behaviour goes wrong, not where it shows. Why is that code wrong? Check
whether the same mistake exists elsewhere (same pattern, copied code, sibling features). A
design flaw (intended behaviour never decided, decisions that contradict) → `escalate`.

## 3. Fix options

Two where there are two real ones, typically the minimal fix and the fix of the cause, with
trade-offs, what else each touches, and your recommendation. **Don't implement the fix.**
