---
description: Turn a feature into a design doc with acceptance criteria the user approves.
result: design
kb: true
---
# Step: design

Turn the feature into a design the user can approve and the later steps can build and prove
against.

**Request:** {{request}}

## 1. Understand before writing

Read the docs for this area, the code the feature touches, the conventions the profile points
to, and the knowledge-base section above, if any: earlier designs, decisions and constraints;
cite the pages a decision builds on or departs from. Then decide what's open. **Questions
whose answers change the design go in `asks`**, each with your opinion, the trade-offs and
your recommendation. If such questions remain and the Decisions don't answer them, return
them now without writing the doc: a design built on a guess costs a whole loop later.

## 2. Write the design doc

Where the profile says design docs go, in the project's style (add to the area's doc if there
is one; otherwise `docs/<area>.md`):

- **Decisions**, each with why, and the alternatives rejected
- **Data**: schema changes and the migration
- **API**: shapes, following the project's conventions; any break called out explicitly
- **Security and validation**: who may do what, what outsiders see, what's checked where
- **UI**: what changes, if there is one; mockups where the project keeps them, otherwise
  described in the doc
- **Acceptance criteria**: refine triage's draft from the state file. Numbered, observable,
  each provable by a test, including the edge cases (access, empty states, invalid input,
  concurrency where it matters). Acceptance checks exactly this list.
