<!-- Parent: ../../AGENTS.md -->

# oh-my-harness / crates / harness-cli

Keep this file current as the crate changes: what lives where, why, and what
bit us. Project-wide decisions stay in the root AGENTS.md.

## What & Why

The `omh` binary - the only executable oh-my-harness ships. Every hook in
`hooks.json`, `hooks/hooks.json` and `hooks/hooks-cursor.json`, the status line,
and the MCP server in `mcp-servers.json` / `mcp.json` / `mcp_config.json` run
this one binary with a different subcommand. Enforces `#![warn(missing_docs)]`
at `src/main.rs` (checked with `--document-private-items -D warnings` in
`bootstrap.py c`).

## Callers & Dependencies

- **Callers:** host hook runners (`Claude Code`, `Codex`, `Cursor`,
  `Antigravity` / `agy`), host MCP stdio clients (27 coding agents), Claude Code
  `statusLine`, `bootstrap.py`, and developers at a terminal.
- **Dependencies:** `harness-core`, `clap`, `serde` / `serde_json`
  (`preserve_order` so `settings.json` edits preserve user key ordering), `rmcp`
  + `tokio` + `schemars` (stdio MCP server only — hooks stay synchronous),
  `mcp-setup-rs` (27-agent installer matrix), `mem-rs` + `uuid`, `ureq`
  (blocking MediaWiki client run inside `spawn_blocking`), `humantime`, and
  `anyhow`.

```
omh hook <role> [--dialect claude|cursor|antigravity]   one event: JSON in, verdict out
omh hook test|disable|enable|log [--clear]              22-check subprocess verifier, disarm & event log
omh lease claim|release|list                            multi-window / /swarm TTL & permanent file leases
omh hud [-c <pct>]       render the status line from the payload on stdin
omh hud compact [pct] [-a <active_pct>]     set/inspect compaction warning thresholds
omh hud install|uninstall --scope user|project [--data <dir>]
omh ask <provider> [--agent-prompt <role>] [-m|--model <id>] [-S|--strip-comments] [--print <p> | words...]
omh mcp                  MCP server on stdio
omh install|uninstall|status [--client <id>] [--scope user|project] [--skills joss|all|none]
omh doctor               print resolved paths and target
omh graph|session|teleport|ultragoal|notify ...   the runtime subcommands
```

`--dialect` picks the verdict shape and is written into each generated hooks
file; see the decision in the project [AGENTS.md](../../AGENTS.md) for why a
wrong shape on Cursor blocks every tool call.

## How It Works (Modules)

| Module | Owns |
|---|---|
| `main.rs` | clap surface, dispatch, and every hook role |
| `hud.rs` | status line: `gather` (fs, env, clock) and pure `compose` |
| `ask.rs` | route a prompt to another model's CLI, save the answer |
| `wiki.rs` | Wikipedia search and plain-text article reads |
| `install.rs` | `statusLine` install/uninstall, `sync_binary` / `sync_binary_to`, `same_content`, backup |
| `mcp.rs` | rmcp server, 34 tools: `guard_check`, `lease_claim`/`lease_release`/`lease_list`, `note_append`, `recent_files`, the five `state_*` tools over `harness_core::modes`, four `memory_*` over `mem-rs` (with read-only federation into `filesystem-mcp-rs`), `wiki_*`, `ask`, `doctor`, `status`, `notify`, `hud_size`, `teleport`/`worktree_*`, `session_*`, `ultragoal_*`. All project-scoped tools accept `working_directory: Option<String>` for GUI hosts, and `HarnessServer` stores `project_dir` explicitly. `install`/`uninstall` are deliberately absent - they rewrite other programs' config and stay CLI-only |
| `setup.rs` | what `omh install` tells `mcp-setup-rs`: registry key, the binary to point at (plus pre- and post-install `sync_auxiliary_binaries` across marketplace/plugin caches), the hint docs, the plugin this ships inside, Antigravity `hooks.json` management (gated by `selftest::verify_binary`, disabling via `"enabled": false`), and `--skills joss\|all\|none` materialized `.omh-managed` skill copies |
| `selftest.rs` | 22-scenario subprocess hook contract verifier (`omh hook test`) enforcing exit codes and strict per-event Antigravity `protojson` field whitelists across `antigravity`, `claude`, and `cursor` dialects |
| `manifest.rs` | the one definition the ten plugin manifests are generated from; `#[cfg(test)]`, because only its own test reads it |
| `docs/mcp_hints.md` | the Markdown `install` writes into each agent's context file |

## Hook roles (`main.rs`)

| Role | Event | Does |
|---|---|---|
| `session-start` | `SessionStart` | inject notes, federated workspace memory, active foreign file leases, and recent files on resume; re-sync the status line binary |
| `user-prompt` | `UserPromptSubmit` | record prompt time; inject keyword context and deduplicated 3-strike failure-loop advisories |
| `pre-tool` | `PreToolUse` | refuse guarded commands, forbidden tools (`extract_symbols`), file-guard matches, tampered pinned files, sibling/user file-lease conflicts, and excessive unscoped test streaks - logs to `hook-events.jsonl`, emits dialect verdict (`exit 2` on Claude/Cursor, `{"decision":"deny"}` on Antigravity) |
| `post-tool` | `PostToolUse` | count the call and skills, track edited files (`target_paths`), refresh owner lease TTLs, clear failure streaks, nudge on broad test runs, refresh `notes.md` periodically, and emit compaction directives |
| `post-tool-failure` | `PostToolUseFailure` | count identical per-session failures; at three, instruct targeted testing and advisor escalation (`ask --strip-comments`) |
| `stop` | `Stop` | continue the highest-priority active mode, else `.omh/continue.md`, both capped; enforce `verify_pinned_files` and `run_oracle` (`verify_command`) before allowing stop |
| `pre-compact` | `PreCompact` | restate notes, federated workspace memory, active foreign file leases, continuation, and edited files |
| `subagent-start` / `subagent-stop` | `SubagentStart` / `SubagentStop` | running agents by `agent_id` |
| `session-end` | `SessionEnd` | clear unresolved per-session failure streak and release the session's TTL file leases (without creating `.omh/` when absent) |
| `capture` | any | dump the raw event to `.omh/capture/`; diagnostic, never shipped |

## Optimizations, Invariants & Traps

- **stdout is the protocol.** For hooks it is the JSON verdict, for `mcp` the
  transport, for `hud` the rendered line. Diagnostics go to stderr, and `mcp`
  initializes no logging at all.
- **Hooks never fail loudly.** Unreadable input or unwritable state means
  silence and exit 0. Exit 2 only from `pre-tool`, deliberately.
- **`hud install` / `uninstall` are the opposite:** a person runs them, so
  errors go to stderr with a nonzero exit.
- **Hooks are synchronous.** Tokio is built only inside `serve_mcp`; an async
  runtime per tool call would undo the point of a native binary.
- **The status line spawns nothing.** The branch comes from `.git/HEAD`, not
  `git`. It renders on every frame.
- **No LTO.** Latency here is process startup; LTO only slowed builds.
- **`additionalContext` on `Stop` resumes the session** (verified - see the Stop
  table in the root AGENTS.md), and Claude Code does not bound that loop, so the
  cap in `stop` is the only thing that does. To *end* a continuation the hook
  must emit nothing at all and explain itself on stderr.
- **`stop` sees `Scope::Here`** - shared state plus its own session, never
  another session's. Passing a bare session id would hide the shared file, which
  is where skills write by default; that bug is why `modes::Scope` exists.
- At its ceiling a mode is written back as `active: false`, not just skipped,
  so it cannot fire again on every later turn of the session.
- **Antigravity `PreToolUse` requires `{"decision":"allow"}` — `{}` denies.**
  Silent `SessionStart`, `PreInvocation`, `PostToolUse`, and `Stop` hooks accept
  `{}`, whereas Antigravity unmarshals `{}` on `PreToolUse` to `decision == ""`
  and blocks the tool (`tool call denied by pre-tool hook`). `run_hook` wraps
  every role in `catch_unwind` + `finish_hook_stdout_for`, honours
  `OMH_HOOKS_DISABLED=1` / `~/.omh/hooks.disabled` (`omh hook disable|enable`),
  and `setup::run_antigravity_hooks` refuses to write `hooks.json` unless
  `selftest::verify_binary` passes all 22 subprocess checks.
- **Deleting Antigravity `hooks.json` does not unload cached hooks in open
  windows; `"enabled": false` does.** Antigravity's watcher ignores `ENOENT` on
  file removal, so `omh uninstall` and `omh hook disable` write
  `"oh-my-harness": {"enabled": false}` to hot-disable in live sessions.

## Asking another provider (`ask.rs`)

**Every command line comes from oh-my-claudecode's `run-provider-advisor.js`,**
which records them as verified against real CLI versions. Do not "tidy" them: a
wrong flag is a silent empty answer, not an error. The same applies to which
providers read the prompt from stdin - antigravity's `-p` requires its value as
the next token, grok's stdin carries ACP JSON-RPC and cursor's is interactive
input, so those three never pipe - and to claude, whose parser reads a leading
`-` as an option, so dash-leading, long or multiline prompts are piped instead.

- **The approval-bypass flags are deliberate and load-bearing:** a CLI that
  stops to ask hangs forever with no terminal attached. They also let the
  invoked agent use its tools unattended, so `ask.enabled` gates every provider
  but Claude and defaults to false.
- stdout and stderr are merged: some of these CLIs put the answer on stderr, and
  all of them put diagnostics there.
- stdin is `null` when nothing is piped, never inherited - an idle CLI must not
  read the caller's terminal.
- The 300 s timeout ends with a kill, because these CLIs hang rather than exit.

## Status line install (`install.rs`)

A plugin cannot declare `statusLine`, so `install` writes it into user or
project settings. The installed plugin's path contains its version, so the
binary is mirrored to `CLAUDE_PLUGIN_DATA/bin/<triple>/` - which survives
updates, and which `session-start` re-syncs - and `statusLine` points there.

- Rename-based replacement: Windows will not overwrite a running `.exe`, and
  both the status line and long-lived `omh mcp` servers hold the executable open.
  `sync_binary_to` appends suffixes onto the full filename (`<name>.old`,
  `<name>.<idx>.old`, staged `<name>.<pid>.new`) and sweeps only unlocked
  `<name>.old` / `<name>.<N>.old` siblings of that target binary so unrelated
  `.old` files in shared folders like `~/.cargo/bin` are never touched.
- `setup.rs` splits `host_spec_readonly()` (used by `status` and `uninstall`,
  which never create directories or sync binaries) from `host_spec_install()`,
  and manages Antigravity's `hooks.json` (`~/.gemini/config/hooks.json` in user
  scope, `<project>/.agents/hooks.json` in project scope) under the
  `"oh-my-harness"` key using the same [`setup::antigravity_hook_entry`]
  definition `manifest.rs` uses for root `hooks.json` — giving Antigravity live
  `PreToolUse`/`PostToolUse`/`SessionStart`/`PreInvocation`/`Stop` hooks without
  duplicate MCP server registration.
- `omh install` / `uninstall` / `status` accept `--skills all|none` (default
  `none`). `--skills all` materializes the 45 bundled harness skills into user
  skill directories (`~/.gemini/.../skills`, `~/.claude/skills`,
  `~/.cursor/skills`, `~/.codex/skills`, `~/.agents/skills`) while leaving
  third-party skills untouched. Personal engineering skills live separately
  outside this repository.
- Backup of the previous `statusLine` is written only when it is not already
  ours; otherwise a reinstall would overwrite the user's original with a copy of
  us.
- `uninstall` refuses when the current status line is not ours.
- Unparseable settings are an error, never rewritten. `serde_json` has
  `preserve_order` so the user's key order survives.

## Tests

`cargo test -p harness-cli`. The install tests run the full install, reinstall
and uninstall cycle against a scratch settings file, including key order and
refusal on a foreign status line; they work in temporary directories, never in
real settings. HUD tests build a `Snapshot` by hand, so none of them reads the
filesystem or the clock - except the git-branch check, which expects this
repository to be a git checkout.

`python bootstrap.py b` builds `target/release/omh.exe`, copies it to
`../../bin/x86_64-pc-windows-msvc/`, and syncs all local mirrors (`~/.omh/bin/<triple>/`,
`~/.cargo/bin/`, and `~/.claude/plugins/data/oh-my-harness-oh-my-harness/bin/<triple>/`),
renaming locked running binaries aside to `.old`.
