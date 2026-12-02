---
description: Check the criteria only a person could check, with screenshots.
result: firedrill
---
# Step: manual checks

Some criteria can't be proved by an automated test: a screen shows the right thing, a flow
works on the page. Check them the way a person would and bring back screenshots. The user has
allowed you to launch the app for this.

Criteria to check:
{{manual}}

- Launch the app as the profile describes, against a development or test database, never
  production (if that's all that's configured, stop and say so in `asks`).
- Set up the data each criterion needs through the app or the API, as a user would.
- For each criterion: do what a user would, take a screenshot of the result, save it under
  `{{slug_dir}}/screenshots/`, and note what you did and saw.
- Stop everything you started.

One `checks` entry per criterion: `criterion`, `steps`, `screenshot` (path), `ok`, `note`
(what was wrong, if anything).
