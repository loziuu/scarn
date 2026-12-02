# Step: project profile ({{mode}})

Every later step designs, builds and tests in the project's own way, so that way is written
down in a profile: `{{profile_target}}`.

{{mode_instructions}}

## Analyzing the project

Read before concluding: agent instruction files (`CLAUDE.md`, `AGENTS.md`, `.github/copilot-instructions.md`),
READMEs, docs folders, package and build files, CI config, migrations or schema, a couple of
complete features end to end (from the entry point down to storage), and the tests. Where the
project already documents something, the profile **points to it** and summarizes in a line or
two rather than copying it. Write down what you find, not what's usual for the stack; if
something isn't there (no auth, no validation layer), say so.

Sections, each with file paths as evidence:

```markdown
# Project profile
Generated <date> from <commit>. Updated after each finished piece of work.

## Stack
## Running and testing
How to run it; every test suite with its command; services the tests need and how to check
and start them; linters, type checks, formatters; how long the full run takes; which tests
cover which area (module → test dirs, with the command to run just those).
## Architecture
## Layers of abstraction
## API
## Validation
## Security
## Data
## Docs and design
Where design docs and UI mockups go; which docs must change with the code.
## Rules
Project rules a change must respect, and things that look wrong but are deliberate.
## Knowledge base
Filters that fit this project in the team's index (Confluence `space` keys, `repo` names), and
terms that find its pages; "None" if unknown.
```

Keep it readable in a minute or two: a map of the project, not a manual. Write the file at
`{{profile_target}}`.
