---
name: remember
description: Review reusable project knowledge and decide what belongs in project memory, the session-start notes, or durable docs
---

# Remember

Use this skill when the user wants to preserve or organize useful knowledge discovered during a session.

## Goal
Promote durable, reusable knowledge into the right memory surface instead of leaving it buried in chat history.

## Memory surfaces
- **Project memory** — durable team/project knowledge, searchable
- **Session-start notes** (`.omh/notes.md`) — the few lines every session must read first
- **Session-scoped memory** — a note for the rest of this session only (`memory_save` with `visibility: session` and this session's `session_id`)
- **Docs / AGENTS / CLAUDE files** — durable instructions and conventions when they truly belong there

## Workflow
1. Gather the relevant session findings.
2. Classify each item:
   - durable project fact
   - temporary working note
   - operator preference or instruction
   - duplicate / stale / conflicting information
3. Propose the best destination for each item.
4. Write or update only the appropriate memory surface.
5. Call out duplicates or conflicts that should be cleaned up.

## Where things go

| Surface | For | How |
|---|---|---|
| Project memory | Durable knowledge: a fact about the project, a decision and its reasoning, an episode worth not repeating | `memory_save`, usually `visibility: workspace` |
| `.omh/notes.md` | The few lines every future session must read first | `/oh-my-harness:note`, or edit the file |
| Durable docs (`AGENTS.md`, README) | Anything a human reads without an agent | edit the file |

Both memory and the notes file are injected at the start of every session, so
each entry is paid for out of every future session's context. Memory holds more
because only workspace-level records are injected and the rest is found with
`memory_search`; the notes file has no such escape, so keep it short.

Use `memory_search` before storing: the thing may already be recorded, and a
second copy that drifts from the first is worse than neither.

## Hygiene

Memory only grows unless someone prunes it, and every session pays for the rot.
When asked to tidy up, or when a search turns up conflicting records:

1. `memory_review` reports stale records, duplicate titles, oversized entries
   and how much of the injection budget is used.
2. Decide per record: keep, rewrite (`memory_save` the corrected version), or
   drop.
3. `memory_forget` with the ids of the records to drop. Confirm with the user
   before forgetting anything they did not ask to remove.

## Rules
- Do not dump everything into one store.
- Keep entries concise and actionable.
- Record a decision with its reasoning, not just its outcome - the reasoning is
  what a later session cannot reconstruct.
- If something is uncertain, mark it as uncertain rather than storing it as fact.

## Output
- What was stored
- Where it was stored
- Any duplicates/conflicts found

