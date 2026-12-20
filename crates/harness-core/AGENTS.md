<!-- Parent: ../../AGENTS.md -->

# oh-my-harness / crates / harness-core

Keep this file current as the crate changes: what lives where, why, and what
bit us. Project-wide decisions stay in the root AGENTS.md.

## What & Why

The library under every oh-my-harness entry point: the hook event contract,
where the plugin keeps things, and the project's `.omh/` config and state.
It has no I/O policy of its own beyond files - no logging, no async, no CLI -
so the hook roles, the status line and the MCP server can all share one
definition of each concept.

Library root is `src/harness_core.rs` (named root, set in `Cargo.toml`) and
enforces `#![warn(missing_docs)]` (promoted to a hard error by `clippy -D
warnings` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`).

## Callers & Dependencies

- **Callers:** `harness-cli` (`omh hook`, `omh mcp`, `omh hud`, `omh doctor`,
  `omh graph`, `omh session`, `omh teleport`, `omh ultragoal`, `omh notify`,
  `omh hook test`).
- **Dependencies:** `serde` / `serde_json` (event/state wire serialization),
  `regex` (case-insensitive guard and keyword matching), `humantime` (RFC 3339
  second-granularity timestamps), `mem-rs` (project-scoped SQLite memory),
  `anyhow`, and `windows-sys` (`Win32_Foundation` on Windows only for
  `SetHandleInformation` in `handles.rs`).

## How It Works (Modules)

| Module | Owns |
|---|---|
| `harness_core.rs` | `HookInput` (stdin event), `HookOutput` / `HookSpecificOutput` (stdout verdict), `PermissionDecision`, `Dialect`, `EXIT_BLOCK` |
| `paths.rs` | Host plugin env reads (`CLAUDE_*` with `PLUGIN_ROOT` / `PLUGIN_DATA` fallbacks) plus `project`, `state_dir_for`, `project_id`, `user_dir`, `host_triple`, `STATE_DIR_NAME` |
| `handles.rs` | Stopping our own stdio being inherited by children. The crate's only FFI |
| `text.rs` | `slash`, `now`, `slug`, `digest` - one definition each, after they were five, two, three and two |
| `store.rs` | `Config` (keywords, pre-compiled segment-anchored & shell-wrapper-peeling built-in + `extra_*` guards, forbidden tools, Win32 drive-relative normalized file/pin/content guards, hud, continuation) and its `LazyLock` + `REGEX_CACHE` matching; `State` (recent files + bounded 16-session LRU `sessions` map with per-session failure streaks); notes and `continue.md` |
| `leases.rs` | Multi-agent TTL and permanent `"user"` file-ownership leases (`.omh/leases.json` under `leases.lock`) with exact, directory-containment, and 2D-DP segment-glob intersection checks |
| `events.rs` | Self-compacting 64-entry `.omh/hook-events.jsonl` anomaly ring-buffer (`pre-tool-denied`, `stop-blocked`, `hook-panic`, `slow-hook`) |
| `modes.rs` | Per-mode workflow state behind the `state_*` MCP tools, with a locked `update` |
| `memory.rs` | `.omh/memory.db` plus read-only `Visibility::Workspace` federation into `filesystem-mcp-rs` (`~/.filesystem-mcp-rs/memory2.db` / `$FS_MCP_MEMORY_DB`) preserving FTS relevance order |
| `graph.rs` | The DAG descriptor, its policies, and a run that survives being killed |
| `session.rs` | zellij: the argument shapes, what counts as live, and project-scoped names |
| `worktree.rs` | A git worktree per issue, pull request or feature |
| `ultragoal.rs` | Multi-story goals and their ledgers |
| `notify.rs` | Telegram, Discord, Slack and webhooks, and which events reach them |

## Optimizations, Invariants & Traps

- **`HookInput` names only the common fields; the rest go to `extra`.** A strict
  struct turns a new upstream event field into a parse failure, and on
  `PreToolUse` that stalls a tool call. `hook_event_name` carries
  `#[serde(default)]` (populated from `Role::default_event_name()` when omitted
  by the host). Read event-specific fields through the accessors (`prompt`,
  `tool_name`, `command`, `file_path`, `field`), which check `tool_input` first
  and fall back to top-level fields.
- **Accessor field names are verified against captured events**, not the docs:
  `prompt` (docs: `prompt_text`), `tool_response` (docs: `tool_output`).
- **`file_path()` reads `file_path`, `path`, `Path`, then `TargetFile`.** Built-in `Write`/`Edit`
  use `file_path`, MCP filesystem tools use `path`, and Antigravity file tools
  use `Path` or `TargetFile`. `target_paths()` filters strictly to mutating file
  tools (unwrapping `call_mcp_tool` up to depth 4) so read-only calls never trip
  protected/pinned file guards or pollute `recent_files`.
- **`command()` covers Bash, Antigravity `run_command` (`CommandLine`), and MCP shell tools alike**, including the ones that
  pass a program and an argument list separately: `{"command":"git",
  "args":["reset","--hard"]}` is folded back into one line before matching.
  Reading only `command` let exactly that walk past the guard.
- **The verdict has a dialect.** Claude Code and Codex read `hookSpecificOutput`;
  Cursor reads a flat object (`permission` / `additional_context` /
  `followup_message`) and *blocks the action* on a shape it cannot parse;
  Antigravity unmarshals `protojson` (`{"decision":"allow"|"deny"}` required on
  `PreToolUse`, `injectSteps` on `SessionStart`/`PreInvocation`,
  `{"decision":"continue"}` on `Stop`, `{}` on silent non-`PreToolUse` roles,
  always a single JSON object on stdout with exit 0 via `finish_hook_stdout_for`).
  `HookOutput::render` translates (and drops `additional_context` on events
  where the target host defines no context field); `set_dialect` fixes it once
  per process from the command line, never from the environment.
- **Output is camelCase on the wire, `continue` is a keyword.** Tests pin both,
  and absent fields must not serialize as `null`.

## Config (`.omh/config.json`)

- Missing or malformed config is the default config, never an error: a stray
  comma must not block tool calls.
- `guards: None` means built-ins, `Some([])` means base guarding off, and
  `extra_guards` / `extra_protected_paths` / `extra_forbidden_tools` extend
  rather than replace the active base set.
- `matches_pattern` caches compiled regexes in a bounded process-wide map
  (built-ins pre-compiled via `LazyLock`), treating an invalid regex as no match.
- `Config::guard_for`, `Config::file_guard_for`, and `Config::tool_guard_for`
  are the single answers to "is this command / file / tool refused", shared by
  the `pre-tool` hook and the `guard_check` MCP tool.

## State (`.omh/state.json`)

- **Write only through `State::update`.** It takes an exclusive lock on
  `state.lock` (`std::fs::File::lock`), then loads, applies, saves. Hooks of a
  parallel tool batch run concurrently; without the lock increments are lost.
  `save` is private for that reason.
- `State::load` needs no lock: `save` replaces the file by rename, so readers
  see a whole old or new version.
- `fs::rename` replaces an existing file on Windows too. Do not reintroduce a
  remove-then-rename fallback - it leaves a window with no file.
- `State::sessions` stores up to `MAX_TRACKED_SESSIONS` (16) concurrent
  `SessionStats` entries keyed by `session_id` (each owning its own
  `continuations`, `broad_test_streak`, `tools_since_refresh`, and
  `last_failure`) with monotonic `last_active_seq` LRU eviction so parallel IDE
  windows never wipe each other's counters.
- `running` agents are paired by `agent_id` and capped at 32, because a missed
  `SubagentStop` would otherwise leave an entry forever.

## Mode state (`modes.rs`)

Backs the `state_*` MCP tools that `ralph`, `team`, `cancel` and
`deep-interview` call. Layout matches oh-my-claudecode, because its skill text
names these paths:

```text
.omh/state/<mode>-state.json                     shared
.omh/state/sessions/<session>/<mode>-state.json  session-scoped
```

- **`write` replaces the document, never merges.** A skill writes the whole
  picture each time; merging would resurrect fields it dropped on purpose.
  Named tool parameters win over keys in the free-form `state` map.
- **`Scope` says which files an operation touches:** `Shared`, `Session(id)`,
  `Here(id)` (shared plus that session), `Everywhere`. It replaced an
  `Option<&str>` that hid three intentions behind one value - the `Stop` hook
  passed its session id, got "that session only", could not see shared state and
  silently continued nothing. `Scope::from_session` gives the `state_*` tools
  the same view as `Stop`: an id means `Here`, its absence means everywhere.
  It used to mean `Session`, so a cancel that passed its session id missed the
  shared file where skills write by default, and the next `Stop` resumed the
  mode that had just been cancelled.
- **Every mutation takes `modes.lock`** - `write`, `update` and `clear`. An
  unlocked `clear` could land between the `Stop` hook's read and its write, and
  `update` would then hand the hook "no document"; the hook must decline on
  that, never write its stale copy back.
- **Reading `Everywhere` aggregates** shared plus every session - how `cancel`
  finds state left by a session that died.
- **`active` orders by [`PRIORITY`]**, innermost mode first, so the `Stop` hook
  continues a `ralph` loop rather than the `team` run around it, and the choice
  never depends on directory order.
- **Modes are an open set,** not an enum: the skills name retired modes
  (`ultrawork`, `ultraqa`) that `cancel` sweeps. Both mode and session id are
  validated as a single safe path segment instead, since both reach the
  filesystem from a model following a skill.
- A mode already ending in `-state` does not get the suffix twice.
- Session-scoped state owned by another session is refused; a malformed
  document reads as absent rather than stalling a workflow; writes are staged
  and renamed, like `State::save`.

## Sessions (`session.rs`)

zellij's sessions are machine-global; everything else here is per project, so a
name is qualified - `<project-id>--<name>` - and listings filter on that.

- **The PSM skill names its own sessions** `psm_<alias>_<type>-<id>`, a
  translation its `sessions.json` registry has used since it drove tmux. Two
  schemes therefore coexist: `address` passes an already-addressable name
  (ours, or one of PSM's) straight through, and listings report PSM's
  separately by full name. Before that, `session_list` answered "nothing is
  running" while PSM's sessions were up, and `session_kill` could not name one.
- `create_args` and friends return argv rather than running it, so the exact
  flags are covered by tests.

## Memory (`memory.rs`)

Thin: the store is [`mem-rs`](https://github.com/ssoj13/mem-rs), extracted from
`filesystem-mcp-rs` - which still runs its own copy of that code, not the crate.
This module supplies only what is local - the database at `.omh/memory.db`, and
a scope whose `workspace_id` is the project's own path, so two checkouts of one
repository keep their memories apart.

- Opened with `EnforceVisibility`: without it the levels mean nothing and a
  session-scoped record leaks into every later session.
- The session-start hook injects `workspace` records only. Everything else is
  found on purpose with `memory_search`, because each injected record is paid
  for out of every future session's context window.

- **Config::guard_for and Config::file_guard_for are the single answers** to
  "is this command refused" and "is this file write/edit/move/delete/stage
  refused", shared by the `pre-tool` hook and the `guard_check` MCP tool.
- **Built-in protected paths (`default_protected_paths`)** protect
  `.omh/config.json`, `.omh/hooks*`, `.claude-plugin/hooks*`, and
  `hooks/hooks(-cursor)?.json` unless explicitly overridden by
  `protected_paths: []`.
- **SHA-256 pinned files (`pinned_files`)** block direct file-tool mutations and
  are verified against on-disk contents via pure-Rust FIPS 180-4 `sha256_file`
  (`Config::verify_pinned_files`) during `PreToolUse`, `Stop`, and
  `ultragoal::checkpoint`.
- **`HookInput::effective_tool`, `target_paths`, and `written_texts`** unwrap
  `call_mcp_tool` proxy invocations, extract both `source` and `destination` on
  `move_file`/`copy_file`, combine `path` + `filePattern` on `bulk_edits`, parse
  both native and LLM-stringified JSON `edits` arrays, decode `ContentRef`
  (`inline` and `base64`), and inspect `blob_append` (`text` and `dataBase64`)
  so Content Plane staging cannot bypass `content_guards`.
- **Oracle runner (`store::run_oracle`)** seals standard handles before spawning
  (`handles::seal_std_handles`), drains stdout/stderr on background reader
  threads so pipe buffers cannot deadlock, enforces `verify_timeout_secs`, and
  returns the last 4096 bytes on a UTF-8 character boundary.
- **Selective test classifiers (`is_broad_test_command` / `is_targeted_test_command`)**
  distinguish unscoped full-suite test runs from targeted test filters across
  `cargo test`, `cargo nextest run`, `bootstrap.py test`/`check`, and `pytest`.
- **Early compaction threshold (`effective_compact_percent`)** defaults to
  `80.0%` in normal interactive sessions and `42.0%` when an iterative mode or
  `ultragoal` is active (overridable via `HARNESS_COMPACT_PERCENT`,
  `continuation.compact_percent`, or `hud.compact_percent` /
  `hud.active_compact_percent`).

## Tests

`cargo test -p harness-core`. Notable: 8 threads x 25 locked updates must total
exactly 200; unknown event fields must parse; wire names are pinned; SHA-256
matches FIPS 180-4 vectors; file/path/pin/content guards and oracle gates are
pinned by unit tests.
