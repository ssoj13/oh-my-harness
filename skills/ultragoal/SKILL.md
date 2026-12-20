---
name: ultragoal
description: Durable multi-story goal tracking that survives session restarts, with a review gate before the run may complete
argument-hint: "<brief or subcommand>"
level: 3
---

# Ultragoal

Track an initiative too large for one sitting: ordered stories, an attempt count
and evidence for each, and a gate that the run cannot finish without.

## Why this exists

Claude Code's own `/goal` is a session-scoped Stop hook. It keeps one session
working until a condition holds, then clears. That is the right primitive for
one sitting and the wrong one for an initiative spanning several, because none
of it survives a restart or a fresh worktree.

Ultragoal stores what `/goal` has no place storing, and leaves `/goal` to do
what it is good at.

## Use when

- The work needs several ordered stories, across more than one session
- Attempts and per-story evidence are worth keeping
- The finish should be gated behind ai-slop-cleaner, verification and code review

## Do not use when

- It is a single change - use `plan`, or `ralph` for a tight loop
- Only a plan is wanted, with no execution - use `plan`

## The tools

Everything here goes through this plugin's MCP server. Do **not** try to run
`omh ultragoal` in a shell: the plugin's `bin/` is not on the Bash tool's
PATH and `CLAUDE_PLUGIN_ROOT` is unset there. (The CLI exists for a person at a
terminal; both call the same code.)

| Step | Tool |
|---|---|
| Break a brief into stories | `ultragoal_create` |
| Start or resume a story | `ultragoal_start` |
| Record an outcome | `ultragoal_checkpoint` |
| Review was not clean | `ultragoal_review_blockers` |
| See where things stand | `ultragoal_status` |
| Find a plan id | `ultragoal_list_plans` |

## Workflow

### 1. Create the plan

Call `ultragoal_create` with a one-line `brief` and `goals` in order, each
`Title::Objective`. Keep the brief to the objective itself - it becomes the text
the user has to type into `/goal`, so the story list does not belong in it.

`claude_goal_mode` is `aggregate` by default: one `/goal` covers the run. Use
`per-story` when each story deserves its own.

**Concurrent sessions:** two sessions in one workspace share `plan.json` and
would overwrite each other's stories. Pass a `plan_id` in that case and thread
the same one through every later call.

### 2. Start a story

Call `ultragoal_start`. With no `goal_id` it carries on with the run - resuming
whatever is active, otherwise starting the first pending story. Resuming does
not spend another attempt.

The result carries `claude_goal`. **Ask the user to type `/goal <that text>`**
and wait for them. Neither you nor the shell can set it; a session goal is set
by the person at the keyboard. Then work the story.

### 3. Checkpoint it

Call `ultragoal_checkpoint` with the `goal_id`, a `status`, and `evidence` that
would convince someone who did not watch you work - tests run, files changed, a
PR number. "Done" is not evidence.

## Execution & Context Hygiene Rules

- **Selective Test Execution (`Narrow -> Broad`)**: While iterating on a story, run ONLY the targeted unit test(s) covering the code you changed (e.g. `cargo test -p <crate> <test_name> --quiet`). Do NOT run the full workspace test suite after every edit; OMH tracks and blocks consecutive unscoped test runs. Reserve the full test suite for the story's final verification gate.
- **Configurable Compaction (`42%` default in active modes)**: Active Ultragoal plans default to a `42%` context compaction threshold (or a plan-specific `compact_percent` passed to `ultragoal_create`). Compact context (`/compact`) at story boundaries once usage reaches this threshold.
- **Verification Oracle (`verify_command`)**: Pass `verify_command` to `ultragoal_create` when a deterministic verification command must pass before a story or session stop is accepted.

### 4. The final story is gated

Completing the last story completes the run, so it requires `quality_gate`
carrying all three of `aiSlopCleaner`, `verification` and `codeReview`. Without
them the call is refused and **nothing is written**.

Run the gates for real before claiming them. Fabricating a gate result defeats
the only mechanism stopping an unreviewed run from being declared finished.

### 5. If review was not clean

Do not complete the story. Call `ultragoal_review_blockers` with the findings:
it marks the story review-blocked and queues a follow-up story carrying them, so
the run stays open until they are addressed.

## What this cannot do

Nothing outside a session can read, set or clear Claude Code's `/goal`. The
`claude_goal` argument on checkpoint records what you were told into the ledger;
it is a note, not an observation, and it does not satisfy any `/goal` guard.

Task: {{ARGUMENTS}}
