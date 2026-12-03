# scarn init

`scarn init` writes a starting configuration to `~/.config/scarn/config.toml`
(`$XDG_CONFIG_HOME/scarn/config.toml` when that is set), so users have a file to edit
instead of copying `scarn.example.toml` by hand.

The user settled the two open points before this design (see the work's Decisions):
the file holds the built-in defaults, the same text `scarn config` prints when no config
file exists; and an existing file is an error, with no `--force`. The knowledge-base hits
retrieved for this work are about other systems (Sesame, code-review-agent, Gradle and
tsconfig files), so none of them applies here.

## Decisions

### I1. The file is the built-in defaults, rendered the way `scarn config` renders them (decided by the user)
`scarn init` writes `toml::to_string_pretty(&Config::builtin())`: the presets for
`claude`, `codex` and `copilot`, `default_agent = "claude"`, `[kb]`, `[limits]` and
`[ui]` with their defaults. It's generated at run time from the same structs, so it
can't drift from what scarn actually uses, and it's byte-for-byte what `scarn config`
prints when there's no config file (checked by hand at 62e1a6f: that output loads back
and prints the same text again).
*Rejected:* copying `scarn.example.toml`. It isn't the defaults: it adds
`capabilities = ["kb-mcp"]` to claude and replaces the implicit `default` knowledge base
with `[kb.sources.team]`. *Rejected:* an embedded static file. It would be a second copy
of the defaults to keep in sync.
*Consequence, accepted:* an `[agents.<name>]` table replaces the preset wholesale, and
`[kb]`/`[limits]` replace whole tables (config.rs module doc), so the written file pins
today's presets and limits. Later changes to the built-in presets won't reach a user who
ran `scarn init` until they edit or delete those tables. The README says so.

### I2. An existing file is an error (decided by the user)
If `config.toml` already exists, `scarn init` fails with a message naming the file and
leaves it untouched. There's no `--force`. The file is opened with `create_new`
(`O_EXCL`), so the check and the write are one step: two `scarn init`s at once can't
both write, and a file that appears between a check and a write isn't overwritten.
*Rejected:* overwriting, `--force`, or a warning with exit 0.

### I3. Only the user config, and nothing is read
`scarn init` writes only the user-level file. It ignores `-C`, needs no git repository,
and doesn't load any config file, so a broken `<repo>/.scarn/config.toml` doesn't stop
it. A per-repo `scarn init --repo` was not asked for and is left out.

### I4. Small refactor in `config.rs` so it's testable without touching the real home
Tests share one temp home per run (`config::home()` under `cfg(test)`), so a test must
never write `config_dir()/config.toml`: it would change what every other test loads.
- `Config::builtin() -> Config`: the defaults, moved out of `Config::load`.
- `Config::load_files(files: &[PathBuf]) -> Result<Config>`: the layering and
  validation, moved out of `Config::load`, which now calls it with
  `[config_dir()/config.toml, <root>/.scarn/config.toml]`. Behaviour unchanged.
- `config::default_toml() -> Result<String>`: `toml::to_string_pretty(&Config::builtin())`.
- `config::init(dir: &Path) -> Result<PathBuf>`: creates `dir` and missing parents,
  writes `dir/config.toml` with `create_new`, returns its path. If the write fails after
  the file was created, it removes the partial file so a retry isn't refused.
- `config_dir_from(xdg: Option<OsString>, home: &Path) -> PathBuf`: the path rule,
  pure. `config_dir()` calls it with `$XDG_CONFIG_HOME` outside tests (inside tests it
  keeps ignoring the variable, as today). The rule itself is unchanged, including that a
  set-but-empty `XDG_CONFIG_HOME` is used as is.

## Data
No schema change. No migration. The file written is an ordinary `config.toml` in the
existing format (`FileConfig`, `deny_unknown_fields`).

## API (CLI)
New subcommand, no flags of its own:

```
scarn init
    Write the default configuration to ~/.config/scarn/config.toml.
```

- Success: creates the directory if needed, writes the file, prints
  `Wrote <path>. Edit it, or see scarn.example.toml for every key.` and exits 0.
- File exists: prints `error: <path> already exists; scarn init leaves it as it is.
  Edit it, or remove it and run scarn init again.` (through the usual `error:` path in
  `main`) and exits 1.
- Can't create the directory or the file (permissions, a regular file where the
  directory should be): `error:` naming the path and the OS error, exit 1, no file left
  behind.
- `scarn init --force` is rejected by clap (unknown argument).

No existing command changes. `scarn config` prints exactly what it did before.

## Security and validation
- Local tool, no auth. The file is created with the process umask, like any file the
  user writes. It holds no secrets.
- Never overwrites: `create_new`. Never follows into the repo: only `config_dir()`.
- The written text is validated in tests (it must load through `Config::load_files`,
  which runs the `FileConfig` parse, `UiConfig::validate` and `KbConfig::validate`).

## UI
No dashboard change. One line of output on success (above). `scarn --help` lists
`init`. README: `scarn init` in the command list at the top, and the Configuration
section says `scarn init` writes the defaults (what `scarn config` shows with no file),
that it never overwrites, and that the written agent presets and `[kb]`/`[limits]`
tables are pinned (I1), with `scarn.example.toml` still the reference for every key.

## Acceptance criteria

1. `config::init(dir)` on a temp dir whose parents don't exist creates them, writes
   `dir/config.toml` and returns that path. (unit test)
2. The written file is byte-for-byte `config::default_toml()`, and `default_toml()` is
   byte-for-byte what `scarn config` renders with no config files
   (`toml::to_string_pretty(&Config::load_files(&[])?)`). (unit test)
3. The written file loads with `Config::load_files(&[path])` without error (`FileConfig`
   parse, `UiConfig::validate`, `KbConfig::validate`), lists the path in `loaded_from`,
   and renders back to the same text. (unit test)
4. `config_dir_from(Some(x), home)` is `x/scarn`; `config_dir_from(None, home)` is
   `home/.config/scarn`; outside tests `config_dir()` uses it with `$XDG_CONFIG_HOME`.
   (unit test of the pure function, without setting `HOME` or `XDG_CONFIG_HOME`; the
   wiring by review)
5. When `dir/config.toml` already exists (including a file that isn't valid TOML),
   `config::init(dir)` returns an error whose message contains the full path and
   "already exists", and the file is byte-for-byte unchanged. (unit test)
6. When the target directory can't be created (a regular file sits at its path),
   `config::init` returns an error naming the path and leaves no `config.toml`
   behind. (unit test)
7. `scarn init` writes to `config_dir()/config.toml`, prints the path, exits 0 on
   success and 1 with the `error:` line on failure; it works outside a git repository
   and doesn't read any config file, so an invalid `<repo>/.scarn/config.toml` doesn't
   stop it. (review of `main.rs`; manual run with a temp `XDG_CONFIG_HOME`)
8. `scarn init --force` is rejected as an unknown argument. (review, or a
   `Cli::try_parse_from` unit test)
9. `Config::load` behaves as before: existing `config::` tests pass unchanged and
   `scarn config` output with no config files is unchanged. (unit tests)
10. `scarn --help` lists `init`; README.md documents it in the command list and in the
    Configuration section, including that it never overwrites and pins the presets.
    (review)
11. `cargo test` passes and `cargo clippy --all-targets` reports 0 warnings.
