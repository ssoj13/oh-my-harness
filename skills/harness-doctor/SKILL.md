---
name: harness-doctor
description: Diagnose an oh-my-harness installation - which binary answers, what it resolved, and what is misconfigured
level: 3
---

# Doctor

Diagnose this oh-my-harness installation and report what is wrong, with the
fix for each finding.

## How to gather the facts

Call the **`doctor` MCP tool** (and the **`status` MCP tool** when checking
registration across Antigravity, Codex, Cursor, Claude Code and the other 23
hosts) from this plugin's server.

Do **not** try to run `omh doctor` in a shell. The plugin's `bin/` is not
added to the Bash tool's PATH and `CLAUDE_PLUGIN_ROOT` / `PLUGIN_ROOT` are unset
there - they exist only inside hook processes. The MCP tool is the only way a
skill can reach the runtime, and it returns exactly what the CLI would print.

In GUI hosts (Antigravity, Cursor, VS Code, Windsurf), pass `working_directory`
pointing at the current repository root.

## Reading the report

Work down the list. Report every finding with its severity, then the fixes.

### `runtime.executable`

Which copy of the binary answered. Three are possible, and the launcher prefers
them in this order: the prebuilt binary under the plugin's `bin/<triple>/`, the
cached copy under `CLAUDE_PLUGIN_DATA`, then a developer's `target/release`.

- A `target/release` path on a machine that is not doing plugin development:
  **WARN** - a source checkout is shadowing the installed plugin. Whatever is
  being edited elsewhere has no effect until this copy is rebuilt.

### `installed_versions`

Copies of the plugin in Claude Code's own cache.

- `installs` empty: **INFO** - the plugin is loaded from a source directory
  (`--plugin-dir`) rather than installed. Expected during development.
- More than one version under a marketplace: **WARN** - stale cache. Harmless,
  but the old directories can be removed.
- More than one marketplace offering `oh-my-harness`: **WARN** - the plugin is
  installed twice and hooks may fire twice. Remove one.

### `paths`

- `project_dir` null: **INFO** in Antigravity, Cursor, Codex and other non-Claude
  hosts (where `CLAUDE_PROJECT_DIR` does not exist and `working_directory` is
  used); **WARN** only inside a Claude Code hook if `CLAUDE_PROJECT_DIR` is
  unexpectedly unset.
- `state_dir_exists` false: **INFO** - nothing has written state yet. Normal in
  a project where the plugin has not run.
- `notes_file.exists` false: **INFO** - no project notes; session start has
  nothing to inject.

### `status_line`

One entry per Claude Code settings scope (`omh hud` is Claude Code only; skip
this section on Antigravity, Codex, and Cursor). A project-scope status line
silently overrides the user one, which is why both are reported.

- No scope with `installed: true`: **INFO** - the HUD is not installed. Offer
  `omh hud install`, which the **user** runs in their terminal - a skill
  cannot, for the PATH reason above.
- A scope with `installed: false` and a non-null `command`: **INFO** - another
  tool owns the status line there. Installing ours backs it up first.

### `antigravity_hooks` and `hooks_disabled`

- `hooks_disabled: true`: **WARN** - hooks have been disarmed globally via
  `omh hook disable` (`~/.omh/hooks.disabled` or `OMH_HOOKS_DISABLED=1`), so all
  guards fail open until the user runs `omh hook enable`.
- `antigravity_hooks[*].parses: false`: **CRITICAL** - `~/.gemini/config/hooks.json`
  or `.agents/hooks.json` has a JSON syntax error.
- `antigravity_hooks[*].binary_current: false` or `binary_exists: false`:
  **WARN** - refresh via `omh install --client antigravity`.

### `config`

- `parses` false: **CRITICAL** - `.omh/config.json` is malformed, so every
  setting in it is silently ignored and the runtime is on defaults. This is the
  single most misleading failure the plugin has: everything works, just not the
  way the user configured it. Read the file, name the syntax error, offer to fix.
- `guards` 0: **WARN** - guarding is disabled by an explicit empty `guards`
  list. Intentional if the user wrote it; worth confirming.
- `guards_customized` false: **INFO** - running the built-in guard set.

### `memory`

- `exists` false: **INFO** - nothing has been remembered in this project yet.
  The database is created on the first `memory_save`; `doctor` deliberately
  does not create one.
- `opens` false: **CRITICAL** - the memory database cannot be opened, so
  `memory_save` and the session-start recall will fail. Report `error`
  verbatim. Usually a database written by an incompatible build; moving it
  aside lets a fresh one be created, at the cost of its contents.

### `modes`

- Any entry with `active: true` that the user did not start: **WARN** - a
  leftover active mode keeps making the session continue past its Stop hook.
  Clear it with the `state_clear` MCP tool, or `/oh-my-harness:cancel`.

### `state`

- `failure_streak` at or above 3: **INFO** - the same tool failure is
  repeating; the runtime is already flagging it in the HUD.

## Reporting

Give the user a short list, most severe first:

```
CRITICAL  config.json does not parse - every setting is being ignored
WARN      two cached versions (0.1.0, 0.0.9) - hooks may fire twice
INFO      HUD not installed
```

Then the fixes, in the order they should be applied. Offer to make the ones
that are file edits; name the ones only the user can run in their terminal.

If everything is clean, say so in one line and stop. Do not pad a healthy
report with advice.
