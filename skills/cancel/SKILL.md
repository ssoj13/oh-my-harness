---
name: cancel
aliases: [cancel-ralph]
description: Cancel any active OMH mode (autopilot, ralph, ultragoal, team, ralplan, deep-interview, self-improve) and clean up retired legacy state
argument-hint: "[--force] [--all]"
level: 2
---

# Cancel Skill

Intelligent cancellation that detects and cancels the active OMH mode.

**The cancel skill is the standard way to complete and exit any OMH mode.**
When the stop hook continues a mode, its message tells you to run this skill
once the work is genuinely done - clearing the mode's state is what ends the
loop. Retry a failed operation in the same scope and report what remains;
`--force` changes shutdown urgency, never scope. `--all` is the only
cross-session authorization.

## Cancellation Contract

The flags control independent scope and shutdown dimensions:

| Invocation | Scope | Shutdown behavior |
|---|---|---|
| no flags | Current session | Graceful cancellation, including teammate shutdown waits |
| `--force` | Current session | Skip graceful waits; still one scoped state call per mode |
| `--all` | Every session with state, each by its explicit id | Normal cancellation per session, then the unscoped sweep |
| `--force --all` | Every session with state, each by its explicit id | Skip graceful waits per session, then the unscoped sweep |

"Current session" means what this session's Stop hook would continue: its own
state under `.omh/state/sessions/<id>/` **and** the shared files in
`.omh/state/`, where a skill writes when it omits `session_id`. Every `state_*`
tool given a `session_id` acts on exactly that pair.

**Resolve the session id first.** Claude Code puts it in `CLAUDE_CODE_SESSION_ID`,
in the environment of every Bash-tool process:

```bash
echo "$CLAUDE_CODE_SESSION_ID"
```

Hooks receive the same id as the payload's `session_id`. Nothing else carries
it; there is no `OMH_` variable. If it is empty for no flags or `--force`, fail
closed: say so, and do not fall back to an unscoped call - omitting
`session_id` clears **every** session's state, which only `--all` authorizes.

## What It Does

Detects and cancels the modes that keep state:

- **Autopilot**: Stops the workflow while preserving progress for resume.
- **Ralph**: Stops the persistence loop.
- **Ultragoal**: Clears its runtime guard while preserving the durable
  `.omh/ultragoal/` plan and ledger.
- **Team**: Graceful teammate shutdown, then clears Team state; forced paths
  skip the waits. Claude Code 2.1.178+ has no `TeamDelete`.
- **Team + Ralph**: Team is cancelled first, then linked Ralph is cleared in
  the same session; a Team failure retains linked Ralph.
- **Ralplan, Deep Interview**: Clear their state; plan and interview artifacts
  on disk stay.
- **Self-Improve**: Clears state and marks the run `user_stopped` so it can be
  resumed.
- **Legacy Ultrawork / UltraQA**: Removes stale state from an upgraded
  installation only; neither is a live workflow.

`ultrapilot`, `pipeline` and `swarm` are not modes here: they are names that
route to `/oh-my-harness:execute` and keep no state of their own.

## Usage

```text
/oh-my-harness:cancel
/oh-my-harness:cancel --force
/oh-my-harness:cancel --all
/oh-my-harness:cancel --force --all
```

## Critical: Deferred Tool Handling

The state tools (`state_clear`, `state_read`, `state_write`,
`state_list_active`, `state_get_status`) may be deferred by Claude Code. Before
calling any of them, load all of them with `ToolSearch`:

```text
ToolSearch(query="select:mcp__plugin_oh-my-harness_omh__state_clear,mcp__plugin_oh-my-harness_omh__state_read,mcp__plugin_oh-my-harness_omh__state_write,mcp__plugin_oh-my-harness_omh__state_list_active,mcp__plugin_oh-my-harness_omh__state_get_status")
```

If `state_clear` is unavailable or fails, retry the same scoped operation and
report the failure. The fallback below is only an emergency escape from a
stop-hook loop for a non-force, non-`--all` cancellation. It removes files
only for an explicitly identified current session, plus the shared file.

**WARNING:** Do NOT use this fallback for `autopilot`, which must be paused
rather than deleted to keep its resume data. For `team` the fallback is fine
once the teammates are down: deleting the state file is all a team cancel does.

```bash
# Emergency fallback: remove state files directly when state_clear is unusable.
# Claude Code exports CLAUDE_CODE_SESSION_ID; the shorter spellings do not exist.
SESSION_ID="${CLAUDE_CODE_SESSION_ID:-}"
MODE="ralplan"   # <-- replace with the target mode

# The state root, resolved via the `doctor` MCP tool (`<paths.state_dir>/state`)
# whenever `OMH_STATE_DIR` is set (its directory name carries a `-<digest8>`
# suffix computed by `paths::project_id`), or `<repo>/.omh/state` otherwise.
if [ -n "${OMH_STATE_DIR:-}" ]; then
  COMMON="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)"
  PROJECT="$(dirname "${COMMON:-$PWD}")"
  SLUG="$(basename "$PROJECT" | tr '[:upper:]' '[:lower:]' | sed 's/[^a-z0-9._-]/-/g')"
  MATCH="$(ls -d "$OMH_STATE_DIR/${SLUG}"-????????/state 2>/dev/null | head -n 1)"
  STATE="${MATCH:-$OMH_STATE_DIR/$SLUG/state}"
else
  REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || printf '%s' "$PWD")"
  STATE="$REPO_ROOT/.omh/state"
fi

[ -d "$STATE" ] || { echo "no state directory at $STATE" >&2; exit 1; }
[ -n "$SESSION_ID" ] || { echo "no session id; refusing an unscoped delete" >&2; exit 1; }

# This session's own state and the shared file - what this session's Stop hook
# continues. Never another session's.
rm -f "$STATE/sessions/$SESSION_ID/${MODE}-state.json" "$STATE/${MODE}-state.json"
```

## Procedure

The cancel skill is executed by the LLM, not as a bash script.

### 1. Parse Arguments

Parse exact flags independently; unknown or near-match arguments do nothing.
`--force` and `--all` select exactly one row of the contract above.

### 2. Find What Is Active

- Current session: `state_list_active(session_id)`.
- `--all`: `state_list_active(all=true)`. Every returned state carries its
  `session_id` (`null` for the shared file); group by it and handle each
  session in turn, always passing that id explicitly.

No active modes: report "No active OMH modes detected." and stop. With `--all`
still run the unscoped sweep in step 4, because inactive leftovers are what it
is for.

### 3. Cancel In Dependency Order

Per session, innermost-dependency first:

#### Autopilot

Autopilot is paused, not deleted, so it can resume.

1. `state_read(mode="autopilot", session_id)` and keep the whole document.
2. `state_write(mode="autopilot", session_id, active=false, state=<that whole
   document>)`. **`state_write` replaces the document**, so writing only
   `active=false` would erase the phase, spec and plan that resume needs. If
   this write fails, stop: do not touch linked state.
3. Only after the pause is written: if `state_read(mode="ralph", session_id)`
   finds state, `state_clear(mode="ralph", session_id)`.
4. `state_clear(mode="ultraqa", session_id)` for any retired leftover.
5. Report every dependent clear failure; the paused autopilot stays resumable.

With `--force`, the same order applies: the primary first, and dependent
cleanup only if it succeeded.

#### Ralph (but not Autopilot)

`state_clear(mode="ralph", session_id)`

#### Team

1. `state_read(mode="team", session_id)` to find the team and its teammates.
2. Unless `--force`: ask each named teammate to shut down through the active
   messaging surface and wait briefly (about 15 s per member); record the
   unresponsive ones.
3. `state_clear(mode="team", session_id)`.
4. If the team state had `linked_ralph: true`, or ralph state has `linked_team: true`:
   `state_clear(mode="ralph", session_id)`. Skip this when step 3 failed.

**No orphan scan.** Teammates are Claude Code agents whose lifetime the session
owns; there are no worker processes outliving it for a sweep to find. Never kill
processes by name in the hope of tidying up - other sessions on this machine
look the same from the outside.

**Structured Cancel Report:**
```text
Team "{team_name}" cancelled:
  - Members signaled: N
  - Responses received: M
  - Unresponsive: K (list names if any)
  - OMH state cleared: yes/no
```

#### Ultragoal

`state_clear(mode="ultragoal", session_id)`. The durable
`.omh/ultragoal/{brief.md,goals.json,ledger.jsonl}` artifacts are preserved.

#### Ralplan, Deep Interview

`state_clear(mode="ralplan", session_id)` / `state_clear(mode="deep-interview", session_id)`.

#### Self-Improve

1. `state_clear(mode="self-improve", session_id)`.
2. Set `status: "user_stopped"` in `<self-improve-root>/state/agent-settings.json`
   (new runs live under `.omh/self-improve/topics/<topic-slug>/`; a flat
   `.omh/self-improve/` is a legacy single-track run). `iteration_state` stays
   for resume.

#### Legacy Ultrawork / UltraQA

`state_clear(mode="ultrawork", session_id)` and
`state_clear(mode="ultraqa", session_id)`; never reactivate or route them.

### 4. `--all` Only: The Unscoped Sweep

After every session was handled by its own id, clear each mode that still has
state anywhere with `state_clear(mode=...)` and **no** `session_id`. That
removes the shared file and every session's copy - state left behind by
sessions that ended. This is the only step that may omit `session_id`.

## Messages Reference

| Mode | Success Message |
|------|-----------------|
| Autopilot | "Autopilot cancelled at phase: {phase}. Progress preserved for resume." |
| Ralph | "Ralph cancelled. Persistent mode deactivated." |
| Ultragoal | "Ultragoal cancelled. Runtime guard released; durable plan/ledger preserved." |
| Team | "Team cancelled. Teammates shut down and state cleared." |
| Ralplan | "Ralplan cancelled. Planning session ended." |
| Self-Improve | "Self-improve stopped at iteration {N}. Resume by running it again." |
| Legacy Ultrawork / UltraQA | "Retired {mode} state removed." |
| `--all` | "All OMH modes cleared in every session. You are free to start fresh." |
| None | "No active OMH modes detected." |

## What Gets Preserved

| Mode | State Preserved | Resume Command |
|------|-----------------|----------------|
| Autopilot | Yes (phase, files, spec, plan, verdicts) | `/oh-my-harness:autopilot` |
| Ralph | No | N/A |
| Ultragoal | Yes (durable plan/ledger under `.omh/ultragoal/`) | `/oh-my-harness:ultragoal`, or the `ultragoal_start` tool |
| Team | Handoffs under `.omh/handoffs/` | N/A |
| Ralplan | Plan files under `.omh/plans/` | N/A |
| Self-Improve | Yes (`iteration_state`, `user_stopped`) | `/oh-my-harness:self-improve` |

## No worker daemons to clean up

oh-my-claudecode ran teammates as CLI processes in tmux panes, so cancelling one
meant hunting heartbeat files, a shadow registry and stray tmux sessions.
oh-my-harness has none of that: a teammate is a Claude Code agent, and clearing
the mode state ends the run.

If you find instructions anywhere telling you to kill `harness-team-*` tmux
sessions, to delete `.omh/state/team-bridge/`, or to remove anything under
`~/.claude/teams/` or `~/.claude/tasks/`, they are describing that older design
- do not act on them. `~/.claude/` belongs to Claude Code. Killing processes by
name pattern is especially wrong here: other sessions on the machine look
identical from the outside.
