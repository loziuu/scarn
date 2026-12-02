---
description: Build what was approved, or fix exactly what the last step sent back.
result: implement
---
# Step: implement (round {{round}}, build pass {{pass}})

Build what was approved, nothing more. Kind: **{{kind}}**.

What to build: for a feature, the design doc named in the state file; for a bug, the
diagnosis and the chosen fix in Decisions; for a refactor or small change, the acceptance
criteria. On a later pass, fix **exactly** what "What to address" above lists.

## How

- Find the existing code closest to this change and follow its shape: layers, file layout,
  naming, error handling, tests. New code should read like the code around it.
- Respect the profile's layers of abstraction.
- Apply the project's security and validation the same way its other features do. A change
  that skips them isn't done, however well it works.
- Schema changes go through the project's migration mechanism.
- Update the docs the profile says must change with the code.
- **Bug:** make the reproducing test pass with the chosen fix; never change that test to make
  it pass (if it's wrong, say so in `asks`). **Refactor:** behaviour stays; the pinned tests
  must pass unchanged.
- Don't add what wasn't asked for: no extra endpoints, options or side refactors. Mention them.
- Before finishing, make sure everything builds and type-checks (the profile's commands).

Report what changed, by file, and why.
