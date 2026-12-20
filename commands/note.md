---
description: Append a line to the project notes that oh-my-harness injects at session start.
argument-hint: "<what to remember>"
---

# Note

Append the user's text to `.omh/notes.md` in the current project, creating
the file if it does not exist.

Text to append:

```text
$ARGUMENTS
```

## How

1. Read `.omh/notes.md` if it exists, so you append rather than replace.
2. Add the text as a single `- ` bullet under a `## Notes` heading, creating the
   heading only if the file has none.
3. Write the file back.

If `$ARGUMENTS` is empty, do not write anything: show the current contents of
`.omh/notes.md` instead, or say that there are no notes yet.

## Why it matters

This file is injected into context at the start of every session, so it is the
place for things that must survive the conversation: a decision and its reason,
a constraint that is not obvious from the code, a trap someone already hit.
Keep it short - it is paid for out of the context window of every future
session. Facts the repository already records do not belong here.
