---
name: harness-setup
description: Check an oh-my-harness installation and configure the optional parts - status line, config file, agent teams
level: 2
---

# Setup

Bring an oh-my-harness installation to a working, configured state.

Most of it needs no setup at all. Installing the plugin registers its hooks and
its MCP server; nothing has to be injected into `CLAUDE.md` and there is no
separate package to install. This skill covers what is genuinely optional: the
status line, the config file, and agent teams.

**Execute the steps. Do not restate them back to the user.**

## Step 1: Check what is already there

Call the **`doctor` MCP tool** and **`status` MCP tool** from this plugin's
server (passing `working_directory` when running inside a GUI IDE such as
Antigravity or Cursor). They report the paths the runtime resolved, which hosts
(`antigravity`, `claude`, `codex`, `cursor`, ...) have `omh` and the 22 curated
skills installed, whether the config parses, and whether the memory database
opens.

Do not try to run `omh` in a shell: the plugin's `bin/` is not on the Bash
tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset there. The MCP tool is the only
channel a skill has to the runtime.

Report anything the tool flags as CRITICAL before going further - a config that
does not parse means every setting below is being silently ignored. The
`harness-doctor` skill has the full reading guide.

## Step 2: Status line (Claude Code only)

Skip this step on Antigravity (`agy`), Codex, or Cursor - only Claude Code
exposes a configurable `statusLine`. If running in Claude Code and `status_line`
shows no scope with `installed: true`, ask whether the user wants the
oh-my-harness HUD: context gauge, active mode, running agents, and a
failure-streak warning.

Installing it is a **command the user runs in their own terminal** - a skill
cannot reach the binary:

```text
omh hud install            # ~/.claude/settings.json, every project
omh hud install --scope project   # this checkout only
```

It backs up whatever status line was there first, and `omh hud uninstall`
puts it back. If another tool already owns the status line, say whose it is
before offering to replace it.

## Step 3: Config file

`.omh/config.json` is optional; the runtime has working defaults. Offer to
create it only if the user wants to change something. The keys:

```json
{
  "hud": { "ascii": false },
  "continuation": { "max_iterations": 50 },
  "ask": { "enabled": false },
  "keywords": [],
  "guards": null
}
```

| Key | Meaning |
|---|---|
| `hud.ascii` | Draw the gauge with `[####----]` instead of block characters, for fonts that lack them |
| `continuation.max_iterations` | How many times a workflow mode may keep the session going before it is allowed to stop |
| `ask.enabled` | Whether providers other than Claude (`antigravity`/`agy`, `codex`, `gemini`, `grok`, `cursor`) may be reached by the `ask` tool. Off by default: reaching one runs that agent's CLI with its approval prompts bypassed |
| `keywords` | Prompt words that pull extra instructions into context |
| `guards` | `null` uses the built-in destructive-command guards; an explicit list replaces them; `[]` disables guarding |

Note that `.omh/config.json` is protected by `PreToolUse` (`protected_paths`) so
autonomous runs cannot weaken their own guards or iteration caps. Check
`guard_check` first; when the active host's `PreToolUse` hook guards `.omh/config.json`,
give the user the exact JSON snippet to save themselves instead of retrying a
blocked write. **Warn before setting `ask.enabled`** - explain what it grants
and let the user decide.

Unknown keys are ignored by the runtime, so a prompt-level setting such as
`companyContext` (see `docs/company-context-interface.md`) shares this file.

## Step 4: Multi-agent orchestration (host-specific)

- **Antigravity (`agy` / Antigravity IDE / Antigravity 2.0)**: Native `/swarm`
  works out of the box (pair with `/sysgo` or `/mastermind` for optimal
  `Carbon` / `Neon` / `Hydrogen` model tiering). Native `omh` installation runs
  via `omh install --client antigravity` (writing `mcpServers.omh` into
  `~/.gemini/config/mcp_config.json`, granting `mcp(omh/*)`, registering
  `oh-my-harness` lifecycle hooks in `~/.gemini/config/hooks.json` without
  duplicating the MCP server, and linking the 22 curated skills) or as a native
  plugin (`agy plugin install`).
- **Claude Code**: The `team` skill runs native Claude Code agent teams, which
  are behind an experimental flag. Check whether it is already on:

```text
CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS
```

If it is unset and the user wants teams, add it to the `env` block of
`~/.claude/settings.json` (or `$CLAUDE_CONFIG_DIR/settings.json`):

```json
{
  "env": {
    "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS": "1"
  }
}
```

Note that `.claude/settings.json` (and `.claude/settings.local.json`) is also
protected by `PreToolUse` (`protected_paths`). Read the file first and check
`guard_check`; if guarded, show the user the merged `env` snippet to add
themselves rather than overwriting or bypassing the guard. Every other key in
there is the user's.

The setting takes effect on the next Claude Code start.

## Step 5: Report

Say what was found and what changed, in a few lines. Name anything that needs a
restart or a command the user must run themselves.

If nothing needed doing, say so and stop.
