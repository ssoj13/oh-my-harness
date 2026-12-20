== OH-MY-HARNESS (omh) ==
A project-scoped runtime: guard rails, persistent state, notes, memory, long-running
goals, git worktrees and zellij sessions, all reachable over MCP.

State lives in `.omh/` beside the project's `.git`, or under `$OMH_STATE_DIR/<project-id>/`
when that variable is set — which is how linked worktrees share one state root instead of
losing their state with the worktree.

| Need | Tool |
|------|------|
| Would this shell command, file edit, or tool be refused? | `guard_check` |
| Lock / release / inspect disjoint file ownership across parallel windows or `/swarm` | `lease_claim`, `lease_release`, `lease_list` |
| Project notes injected at session start | `note_append` |
| Durable facts across sessions (federated with `filesystem-mcp-rs`) | `memory_save`, `memory_search`, `memory_review`, `memory_forget` |
| A goal that outlives one session | `ultragoal_create`, `ultragoal_start`, `ultragoal_checkpoint`, `ultragoal_status`, `ultragoal_list_plans`, `ultragoal_review_blockers` |
| An isolated worktree per issue or PR | `teleport`, `worktree_list`, `worktree_remove` |
| Workers running side by side | `session_run`, `session_list`, `session_kill` (zellij) |
| Execution-mode state | `state_read`, `state_write`, `state_clear`, `state_list_active`, `state_get_status` |
| Files this session touched | `recent_files` |
| Reference lookup (Wikipedia) | `wiki_search`, `wiki_read` |
| Outbound notifications | `notify` |
| Status line size & compaction thresholds (Claude Code) | `hud_size` |
| A second opinion from another model (`claude`, `codex`, `gemini`, `antigravity`/`agy`, `grok`, `cursor`) | `ask` |
| Where `omh` and its skills are registered | `status` |
| Is this installation healthy? | `doctor` |

Rules that keep the answers true:

- **Pass `working_directory` when calling from a GUI IDE (Antigravity, Cursor, VS Code, Windsurf).**
  GUI hosts start MCP servers in the application folder rather than the workspace; passing
  `working_directory` routes state, notes, guards and memory to the repository being worked on.
- **Ask `guard_check` before running something destructive, not after.** It returns the
  same verdict the PreToolUse hook would, so a refusal costs one call instead of a
  blocked tool and a retry.
- **State is per project.** Every tool acts on the project owning the working directory
  and does not reach across repositories.
- `session_*` is the exception: zellij sessions are machine-global, so a name already
  taken may belong to another project.
- `doctor` reports; it never creates the state it reports on.
