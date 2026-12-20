---
name: hud
description: Install, remove, resize or explain the oh-my-harness status line (model, path and branch, context gauge in tokens, rate limits with reset countdown, lines changed, session counters, running agents, continuation mode). Use when the user asks to set up, turn off, resize, fix or understand the HUD or status line, or asks for it bigger, smaller, or in fewer rows.
argument-hint: "[install|uninstall|size [small|medium|large|huge]] [--scope user|project]"
---

# oh-my-harness status line

The status line is rendered by the plugin's Rust binary (`omh hud`). A
plugin cannot register a status line by itself, so it has to be written into a
settings file once - that is what this skill does.

Arguments: `$ARGUMENTS`

## Size

Four sizes. `small` is one row of what you cannot work without - the context
gauge and anything wrong. `medium` is one row with everything on it. `large` is
two rows, `huge` three, each group given its own.

Use the **`hud_size` MCP tool**. Called with no size it cycles to the next one,
which is what "make it bigger" or "toggle it" should do:

```
hud_size()                 cycle: small -> medium -> large -> huge -> small
hud_size(size="huge")      straight to one
hud_size(compact_percent=75, active_compact_percent=40)
```

The change appears on the next frame - the status line re-reads its config every
time it renders - so there is nothing to restart.

**There is no keyboard shortcut for this, and there cannot be.** Claude Code
keybindings map to a fixed set of built-in `namespace:action` values; none of
them runs a command, a skill or a hook. If the user asks for a key, tell them
that plainly and offer this instead.

## Install

Default scope is `user` (every project). Use `--scope project` to try it in the
current project only; that writes `.claude/settings.local.json`, which is not
committed.

The binary is **not** on the Bash tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset
there - both exist only inside a hook process. Get its absolute path from the
`doctor` MCP tool (`runtime.executable`, and `paths.plugin_data`; if
`paths.plugin_data` is `null`, pass `~/.omh` for `--data`) and run that:

```bash
"<runtime.executable>" hud install --scope user --data "<paths.plugin_data or ~/.omh>"
```

What it does, so you can explain it:

1. Copies the binary to `${CLAUDE_PLUGIN_DATA}/bin/<target>/`. That directory
   survives plugin updates, unlike the plugin's own install path, which carries
   the version number. Every session start refreshes the copy, so an update
   reaches the status line without touching settings again.
2. Saves the existing `statusLine`, if any, next to the settings file as
   `<settings>.omh-statusline-backup.json`.
3. Writes `statusLine` pointing at the copy. No other key is changed, and key
   order is preserved.

Then tell the user to **restart Claude Code** - the status line command is read
at startup.

## Uninstall

```bash
"<runtime.executable>" hud uninstall --scope user
```

Restores the saved status line (or removes the key if there was none). It
refuses when the current status line is not oh-my-harness's - the user changed
it since, and that choice wins. Report the refusal; do not work around it.

## Status

Read the `statusLine` key of `~/.claude/settings.json` (user) or
`.claude/settings.local.json` (project), or inspect `status_line` from `doctor`.
It is ours when its command invokes the `omh` binary with the `hud` subcommand
(optionally followed by flags such as `--compact-percent`).

## Reading the line

```
OMH#0.1.0 · Opus 5 xhigh · oh-my-harness · main · ████░░░░░░ 41% · 5h 79% 3h46m wk 9% 4d18h · 3h02m · $3.17 · T:199 A:3 S:2 · ▸Explore x2 · skill:plan · prompt 4m · continue · 3x Bash
```

| Part | Meaning |
|---|---|
| `Opus 5 xhigh think` | model, reasoning effort, extended thinking on |
| `oh-my-harness · main` | repository (or folder) and git branch |
| gauge | context window used; yellow from 60%, red from 85% |
| `5h 79% 3h46m` | rate-limit window used, and time until it resets |
| `3h02m · $3.17` | session duration and cost |
| `T: A: S:` | tool calls, subagents started, skills used - this session |
| `▸Explore x2` | subagents running right now |
| `continue` | continuation mode is on (`.omh/continue.md` exists) |
| `3x Bash` | the same tool has failed the same way three times running |

At 80% context a second line suggests `/compact`. Parts with no data are left
out rather than guessed.

## Terminal cannot draw the gauge

Set ASCII mode, either per project in `.omh/config.json`:

```json
{ "hud": { "ascii": true } }
```

or for every project with the environment variable `HARNESS_HUD_ASCII=1`. The
gauge then renders as `[####------] 40%`.
