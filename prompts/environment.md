# Step: test environment

Tests only prove something if they actually run. Make sure what they need is up.
Who sets it up: **{{who}}**.

## 1. Work out what's needed

From the profile's "Running and testing" (and `{{env_notes}}` if it exists), list what the
test suites need, each with a read-only check: services (databases, containers, queues:
`pg_isready`, `podman ps -a`, `docker ps -a`, a port check), config (env files and variables
the tests read), dependencies (toolchains, installed packages). Run the checks.

## 2. Get it running

- If the user sets it up: only check. Report what's missing with the exact command for each.
- If you set it up: start what already exists (a stopped container, an installed service, the
  project's own dev scripts) freely. **Create nothing**: a new container, volume or database,
  pulling an image, writing an env file, installing packages. List exactly what you'd create
  and why in `asks` instead. Check again after starting things.

Never point tests at what looks like production; if that's all there is, say so in `asks`.

Record what's needed, the checks and the commands that worked in `{{env_notes}}`, so the next
run starts there. Set `ok` only if everything the tests need is up now.
