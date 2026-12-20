---
name: graph
description: Deterministic DAG pipelines with a journal, so a run survives being killed and resumes where it stopped
argument-hint: "<descriptor.json | describe the pipeline>"
aliases: []
level: 4
---

# Graph

Run a pipeline described as a JSON DAG. Every transition is committed to an
append-only journal, so killing the process and running the same command again
carries on from where it stopped.

## Use when

- The steps have real dependencies and are worth repeating exactly
- The work must survive interruption
- An auditable record of what ran, and when, is worth having

Not for exploratory work - use the conversation, or `team`. Not for anything
that needs to re-plan mid-run: a graph is fixed once it starts.

## How to run it

```text
<omh> graph validate <descriptor.json>
<omh> graph run <descriptor.json> [--runs-root <dir>]
```

This is the one part of the plugin that is a separate process on purpose: crash
recovery only means something if the runner can be killed, and that needs a real
process rather than a loop inside a turn.

**Finding the binary.** `omh` is not on the Bash tool's PATH by default - the
plugin's `bin/` never reaches it. Call the **`doctor` MCP tool** first and take
`runtime.executable`, which is the absolute path of the binary answering for
this installation. Then run *that* path through the Bash tool:

```text
<runtime.executable> graph run .omh/graphs/<name>.json
```

Do not guess the path and do not write a bare `omh` unless verified - if it is
not on PATH, the failure looks like the graph never existed.

Progress streams as `[run]`, `[node]`, `[ok]`, `[fail]`, `[join]`, `[done]`.

Exit codes are normative:

| Code | Meaning |
|---|---|
| 0 | Every node succeeded |
| 1 | A node failed; the graph cannot continue |
| 19 | Another runner is working on this run right now |
| 20 | The journal's hash chain does not verify - it has been edited |
| 21 | The descriptor changed since this run started |
| 70 | Unreadable descriptor, or an unmapped failure |

## Workflow

1. **Given a descriptor** → go to step 3.
2. **Given a description** → author the descriptor, write it to
   `.omh/graphs/<name>.json`, and **show it to the user before running it**.
   Command nodes are arbitrary shell with the authority of this process.
3. **If it contains a `human-approval` node**, do not run it through the Bash
   tool: there is no interactive stdin there, and the node fails closed to
   denied. Ask the user to run it themselves:

   ```text
   ! omh graph run <file>
   ```

   In their session `omh` may not be on PATH either; give them the absolute
   path from `doctor` if the bare name fails.

   The `!` prefix runs it in their session with a live terminal.
4. Run it, and relay the progress lines.
5. **To resume after a crash, run the same command again.** Nothing needs
   cleaning up first: a lock left by a process that is no longer running is
   taken over automatically.

## Descriptor

```json
{
  "descriptor_version": 1,
  "run_id": "unique-per-pipeline",
  "revision_id": "rev-1",
  "goal": "one line",
  "nodes": [
    { "id": "build", "kind": "command", "title": "Build",
      "timeout_ms": 60000, "max_attempts": 2,
      "effect_policy": { "policy": "side_effect_free" },
      "command": "npm run build" },
    { "id": "review", "kind": "agent", "title": "Read the diff",
      "timeout_ms": 300000, "instructions": "Summarise what changed under src/." },
    { "id": "gate", "kind": "human-approval", "title": "Deploy?",
      "prompt": "Deploy to production?" }
  ],
  "edges": [
    { "id": "e1", "kind": "fixed", "from": "build", "to": "review" },
    { "id": "e2", "kind": "fixed", "from": "review", "to": "gate" }
  ],
  "entry_node_ids": ["build"],
  "concurrency_limit": 2
}
```

`run_id` identifies the run. **Rerunning the same `run_id` resumes; it does not
restart.** For a fresh start, use a new one.

Edge kinds: `fixed` releases its target when the source succeeds. `fan_out`
releases several targets from one source. `join` waits for every source. A node
with more than one incoming edge always waits for all of them.

`conditional` and `back_edge` need an executor that emits a route, and the
built-in executors never do. A descriptor using one is refused at validation
with `route_required`, rather than guessing a branch halfway through a run.

## What the node kinds do

**`command`** runs a shell line in the project directory. It receives
`GRAPH_RUN_ID`, `GRAPH_NODE_ID` and `GRAPH_ATTEMPT`, and an allowlisted
environment - PATH, HOME, TEMP, locale, user identity - **not** the host's
secrets. It is not sandboxed otherwise: only run descriptors you trust.

**`agent`** runs a read-only Claude pass, restricted to `Read`, `Glob` and
`Grep`. Anything that changes files belongs in a command node, where the
descriptor states outright what will happen.

**`human-approval`** asks on the terminal and **fails closed**: no terminal
means denied. A graph run from a script cannot approve its own deployment.

## Recovery, precisely

The guarantee is **at-least-once**, not exactly-once.

A node that finished and was journalled never runs again. A node killed
*between* its side effect and its journal append **does** run again on resume,
because nothing recorded that it finished. Write commands that tolerate this.

For `"policy": "idempotent"`, the command is given `GRAPH_IDEMPOTENCY_KEY`
before it starts, so it can dedupe its own effect. `"reconcile"` is rejected:
it needs an external reconciliation authority that this runtime does not have.

## Files

Under `.omh/graph-runs/<run_id>/`:

- `journal.jsonl` - the committed transitions, each hashed onto the one before
- `state.json` - the current projection, for reading at a glance
- `fingerprint.txt` - what the descriptor looked like when the run started
- `run.lock` - the current runner's pid, while one is working

Do not edit the journal. An edited one breaks the chain and the run is refused
(exit 20) rather than resumed, because resuming from rewritten history would
skip work the graph believes is done.

Task: {{ARGUMENTS}}
