# Step: triage

Decide what the request actually needs before any work starts. Telling a bug from a feature
takes looking at the code, not at how the request is worded.

**Request:** {{request}}

## 1. Scan for this request

Find: the code it touches in every layer; the existing tests around it; related things
(similar features, past decisions in the docs, TODOs, `git log` on the files). Use the
knowledge-base section above, if any: earlier designs and decisions, intended behaviour,
known issues, the domain terms the request uses. Mention the pages that bear on the workflow,
route or criteria with their URLs, and any page that contradicts the code. Don't change any
files.

## 2. Pick the workflow, from the code

These are the workflows this project has. Pick the one whose description and "when" fit what
the code shows, not how the request is worded:

{{workflows}}

The usual distinctions: **feature** is new behaviour, or a change that needs decisions (data,
API, access, UI); **bug** is existing behaviour that differs from what was intended (docs,
design, the obvious meaning of the code); **refactor** changes structure, not behaviour;
**small** changes behaviour with no decision open. A reported "bug" may be behaviour nobody
built (a feature); a "small tweak" may cut across layers and need decisions (a feature).

## 3. Propose

The workflow (by name, in `workflow`) and the evidence for it; what it touches (layers and
main files); acceptance criteria, numbered, each provable by a test, or for a goal like "faster", by a measurement
against a baseline (name the command and the target). For a feature it's a first draft the
design refines; for a bug it starts with "<the bugged behaviour> no longer happens" and "the
rest of <area> behaves as before"; for a refactor, "behaviour unchanged" and which behaviour.

Also give `kb_queries`: 2–5 searches (exact service names, identifiers, domain terms) that
would find this area's pages in the team's index for later steps.
