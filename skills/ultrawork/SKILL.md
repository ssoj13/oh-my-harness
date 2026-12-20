---
name: ultrawork
description: High-throughput parallel execution mode with selective test discipline and early context compaction
argument-hint: "<task description>"
level: 3
---

# Ultrawork

Drive multi-unit implementation waves with parallel subagent delegation, strict
verification gates, selective test execution, and proactive context hygiene.

## Execution Rules

1. **Parallel Disjoint Delegation**:
   - Partition work into independent micro-units with non-overlapping write sets.
   - Fire independent subagents simultaneously; never serialize independent tasks.
2. **Selective Test Execution (`Narrow -> Broad`)**:
   - During iteration on a module, run ONLY the targeted unit test(s) for the modified code (e.g. `cargo test -p <crate> <test_name> --quiet`).
   - Never run the full workspace test suite in an inner edit loop; OMH tracks `broad_test_streak` and blocks repeated unscoped test runs in `PreToolUse`.
   - Run the full workspace test suite and `cargo clippy --workspace --all-targets -- -D warnings` once at the final wave completion gate.
3. **Configurable Compaction (`42%` default in active modes)**:
   - While an autonomous mode is active, OMH lowers the context compaction warning threshold to `42%` by default (configurable via `omh hud compact [percent] --active <pct>` or `mcp__omh__hud_size`).
   - When context reaches the active threshold, checkpoint state and run `/compact` at the current unit boundary before starting the next wave.
4. **Zero-Trust Verification & Escalation**:
   - On 3-strike tool failures or adversarial review gates, escalate via `mcp__omh__ask` (`role: "critic"`, `strip_comments: true`) so inline comments cannot bias the reviewer.

Task: {{ARGUMENTS}}
