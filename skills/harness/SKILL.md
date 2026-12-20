---
name: harness
description: Configure or diagnose the oh-my-harness plugin - project notes injected at session start, prompt keywords, and the command guards that refuse irreversible operations. Use when the user asks why a command was blocked, wants to add or relax a guard, wants text injected on a keyword, or asks what oh-my-harness is doing.
---

# oh-my-harness

A plugin whose hooks are one native Rust binary rather than per-event scripts.
Everything it does is driven by files in the project's `.omh/` directory (or
`$OMH_STATE_DIR/<project-id>/` when centralized).

## Files

| Path | Purpose |
|---|---|
| `.omh/notes.md` | Free-form project notes, injected into context at session start |
| `.omh/continue.md` | While it exists, the session keeps going instead of stopping |
| `.omh/config.json` | Keywords, command/file/content guards, pinned files, and options (optional) |
| `.omh/state.json` | Files touched and session counters, written automatically. Not hand-edited |

All of `.omh/` is project-local and belongs in `.gitignore`.

## When a command is blocked

A refusal reads like this, and comes from `PreToolUse`:

```
git reset discards work irreversibly. Recover the file from a commit instead,
or ask the user to run it themselves.
```

The block is real - the command never ran. Do not retry it, and do not route
around it with a different tool: the guards match on the command line and cover
MCP shell tools as well as the built-in Bash tool. Either do what the reason
suggests, or tell the user which guard fired so they can decide.

Built-in guards, in effect unless `config.json` overrides them:

| Pattern | Why |
|---|---|
| `git reset` | discards work with no way back |
| `git checkout -- <path>` / `git checkout -f` | overwrites uncommitted changes |
| `git restore` (worktree) | overwrites uncommitted working-tree changes |
| `git push --force` | rewrites published history |
| `rm -rf /` | recursive delete of the filesystem root |

## Configuration

`.omh/config.json`, every field optional:

```json
{
  "keywords": [
    {
      "pattern": "\\bdeploy\\b",
      "context": "Deploys go through staging first. Never deploy on a Friday."
    }
  ],
  "guards": [
    { "pattern": "\\bterraform\\s+destroy\\b", "reason": "Ask before destroying infrastructure." }
  ],
  "protected_paths": null,
  "pinned_files": [],
  "content_guards": [],
  "continuation": { "max_iterations": 50, "max_broad_test_streak": 2, "verify_command": null }
}
```

- Patterns are case-insensitive regexes. Escape backslashes for JSON (`\\b`).
- `keywords` inject their `context` when the prompt matches. There are no
  built-in keywords.
- `guards` **replace** the built-in list rather than extending it. To keep the
  built-ins and add your own, restate them. An explicit `[]` disables guarding
  entirely.
- An invalid regex is ignored rather than treated as a match, so a typo cannot
  block every command.

After editing, the next matching event picks the change up; no reload needed.

## Continuation mode

Write what remains to be done into `.omh/continue.md`. Whenever the session
would stop, those instructions come back and it keeps working; deleting the file
ends the mode. It is capped at `continuation.max_iterations` (default 50),
because Claude Code does not bound such a loop itself - past the cap the session
stops and the reason appears in the hook log.

A workflow mode does the same and takes precedence: with
`state_write(mode="ralph", active=true, max_iterations=20)` the session keeps
going until the state is cleared (that is what `/oh-my-harness:cancel` does) or
the ceiling is reached, at which point the mode is switched off. A turn the user
interrupted, or one that ran out of context, is never continued.

## Diagnosing

`omh doctor` prints the plugin's resolved paths and the target it was built
for. To see what a hook actually receives, wire the `capture` role into a hook
and read `.omh/capture/<event>-<pid>.json` - useful when a Claude Code
update changes an event payload.

## What it does not do

It does not read your code, call out to a network, or persist anything outside
the project's `.omh/` directory.
