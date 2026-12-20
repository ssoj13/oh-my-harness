<!-- Parent: ../AGENTS.md -->

# oh-my-harness / skills

Keep this file current. When a skill starts working because its runtime
dependency landed - or stops working - move it between the tables below.

## What this is

45 harness skills, each a directory with a `SKILL.md` and OpenAI Codex
`agents/openai.yaml` metadata. Claude Code discovers them from this directory
with no manifest entry (`plugin.json` does not list them) and exposes each as
`/oh-my-harness:<directory>`. For non-plugin hosts, `omh install --skills all`
materializes `.omh-managed` copies into user skill directories
(`~/.gemini/.../skills`, `~/.claude/skills`, `~/.cursor/skills`,
`~/.codex/skills`, `~/.agents/skills`); the default is `--skills none` so
plugin hosts do not get duplicate entries. Personal/curated engineering skills
are maintained separately outside this repository.
Each frontmatter `name` matches its directory, so the two can never be confused.

The binary never reads these files. Only a skill's name and description are in
context permanently; the body loads when the skill is invoked. Editing a skill
needs no rebuild - but an install from the marketplace reads Claude Code's
clone, so it needs a push and `claude plugin marketplace update oh-my-harness`.

## Provenance

43 skills come from oh-my-claudecode (MIT), ported at upstream `5281b19`. The
port renamed `oh-my-claudecode` to `oh-my-harness`, `.omc/` to `.omh/`, the
`omc-` prefix to `harness-`, and `OMC` to `OMH`, which is why `OMH` appears
throughout the ported text.

Upstream kept moving. On 2026-09-22 its changes up to `9fd35ec` were brought in
by a three-way merge (base `5281b19`, so the port's own edits survived), which
also added `architecture-survey`, `diagram`, `intent` and
`minimal-prose-discipline`. Conflicts and merged text were then checked against
this runtime line by line - see
[../docs/audits/2026-09-22-port-audit.md](../docs/audits/2026-09-22-port-audit.md).

Rewritten for this runtime rather than ported: `hud`, `harness-setup`,
`harness-doctor`. Written for oh-my-harness: `harness`.

## Status, verified by grepping each SKILL.md for its dependencies

### Work as they are (42)

| Skill | Purpose |
|---|---|
| `harness` | Configure notes, keywords and command guards |
| `hud` | Install, remove or explain the status line |
| `agent-doc-discipline` | Discipline for documents agents consume |
| `ai-slop-cleaner` | Deletion-first cleanup of AI-generated code |
| `architecture-survey` | Ranked deepening candidates from the module graph |
| `ask` | Put a question to another model's CLI and keep the answer |
| `ask-navigator` | Chart an unclear effort into decision tickets |
| `autopilot` | Autonomous run from idea to working code |
| `autoresearch` | Evaluator-driven improvement loop |
| `cancel` | Stop an active mode and clear its state |
| `debug` | Diagnose from logs, traces and focused reproduction |
| `deep-interview` | Socratic interview with ambiguity gating |
| `deepinit` | Hierarchical AGENTS.md documentation for a codebase |
| `diagram` | The smallest visual that carries structure prose cannot |
| `drydock` | Set up the shared agent environment in a repo; ships `scripts/shipyard-audit.mjs` (needs `node`) |
| `execute` | Carry an approved task through to verified code |
| `external-context` | Parallel documentation lookup via agents |
| `graph` | Run or validate a DAG of steps through `omh graph` |
| `harbor` | Intake of external issues and PRs |
| `harness-doctor` | Diagnose an installation through the `doctor` tool |
| `harness-setup` | Configure the optional parts: status line, config, agent teams |
| `intent` | Turn a non-engineer's problem report into an intent document |
| `launch` | Spec, vertical-slice tickets, governed delivery |
| `loft` | Settle a design question with a throwaway artifact |
| `minimal-code-discipline` | Shortest correct diff, reuse before writing |
| `minimal-prose-discipline` | Compact prose to a human, with a protected core |
| `plan` | Strategic planning, optionally via interview |
| `ralph` | Loop until the task is done, with a verification pass |
| `ralplan` | Consensus planning gate before execution |
| `release` | Release assistant driven by the repo's own rules |
| `remember` | Decide what knowledge belongs in durable memory |
| `research` | Grounded, sourced investigation |
| `review` | Defects, risk and simplification before shipping |
| `skill` | Manage local skills |
| `skillify` | Turn a session workflow into a skill draft |
| `team` | N coordinated agents on a shared task list |
| `trace` | Competing tracer hypotheses in team mode |
| `ultragoal` | Durable multi-goal workflow with a ledger |
| `ultrawork` | Parallel execution workflow across independent subtasks |
| `verify` | Confirm a change works before claiming it |
| `visual-verdict` | Screenshot-to-reference QA verdict |
| `wiki` | Persistent markdown knowledge base |

**Five are user-invoked only:** `architecture-survey`, `ask-navigator`,
`harbor`, `intent` and `launch` carry `disable-model-invocation: true`, so
Claude Code keeps them out of the model's skill catalogue and only a person
typing `/oh-my-harness:<name>` can start them. Verified in a child session on
2026-09-22: those five are absent from the listing, and
`/oh-my-harness:architecture-survey` still loads its body when asked for by
hand. This is upstream's intent - each of them commits to a long workflow that
should begin with a decision - not a defect, and it is what the earlier audit
saw as skills "missing from the catalogue".

"Work" means they reference nothing oh-my-harness lacks. It does not mean each
has been exercised end to end - PLAN.md 0.4 covers that.

`ask`, and the optional `--architect codex` / `--critic=codex` passes in `plan`
and `ralph`, need **`ask.enabled` in `.omh/config.json`** for any provider
but Claude. Reaching one runs its CLI with approval prompts bypassed, which is
the only way it answers with no terminal attached, so it is off until asked for.

### Need external tools, bundled with the skill (3)

| Skill | Requires |
|---|---|
| `self-improve` | `node` and `python` for its own `scripts/` |
| `project-session-manager` | `bash`, optional `zellij`, its own `psm.sh` and `lib/` |
| `configure-notifications` | none - the runtime sends, via the `notify` tool |

### Blocked on a missing runtime piece (0)

Nothing. `graph` was the last one and `omh graph run|validate` is built, so
every skill here resolves to something that exists. A skill reaches it through
the `doctor` tool's `runtime.executable`, never through the Bash tool - `bin/`
is not on that PATH.

The runtime the modes needed:

- **`state_*` MCP tools** (PLAN 1.1) - `state_read`, `state_write`,
  `state_clear`, `state_list_active`, `state_get_status`, with
  oh-my-claudecode's parameter names and file layout.
- **`omh ask`** (PLAN 2.1) - routes a prompt to claude, codex, gemini,
  antigravity, grok or cursor, each with the command line that CLI needs, and
  saves the answer under `.omh/artifacts/ask/`.
- **Native agent teams** (PLAN 2.2) - teammates are Claude Code agents spawned
  with the Agent tool, coordinating over a shared task list. No tmux, no worker
  daemons, nothing outliving the session. The skills' references to that older
  machinery were removed rather than reimplemented; there is deliberately no
  autonomous non-Claude worker, since nothing here would supervise its edits.
- **Mode-aware continuation** (PLAN 1.2) - the `Stop` hook continues the
  highest-priority mode whose state says `active: true`, counting `iteration`
  against the mode's own `max_iterations`, disabling it at the ceiling, and
  never continuing a mode owned by another session or a turn the user cancelled.

A skill that wants to keep running therefore writes
`state_write(mode=..., active=true, max_iterations=N)` and stops by clearing
that state - which is exactly what `cancel` does.

**`harness autoresearch` is not on this list on purpose.** Both `autoresearch`
and `deep-interview` call that CLI hard-deprecated and forbid using it; an
earlier grep matched the prohibition and mistook it for a dependency. Do not
build it.

## Traps

- **A skill existing is not evidence it works.** The broken table is the
  honest state; check it before recommending a skill.
- **The directory is the name.** Claude Code lists a plugin skill as
  `oh-my-harness:<directory>`; this file once claimed the frontmatter `name`
  won, and two skills carried `harness-plan` / `harness-review` while every
  caller that followed them invoked a skill that does not exist. Keep the two
  identical.
- **A skill missing from the catalogue may be hidden on purpose.**
  `disable-model-invocation: true` hides it from the model while leaving the
  slash command working. Check the frontmatter before investigating further -
  three sessions were spent on "invisible skills" that were doing as they were
  told.
- **`aliases:` does nothing.** Claude Code ignores that frontmatter key, so an
  alias such as `/oh-my-harness:psm` never existed. Do not document one.
- **oh-my-claudecode's tools are not ours.** Its skills and agents called
  `lsp_*`, `ast_grep_*`, `python_repl`, `trace_*` from its own MCP server. None
  exist here: navigation is Claude Code's `LSP` tool (no diagnostics operation -
  run the project's type checker), structural search is Grep. After merging
  upstream text, grep for those names.
- **Session identity is `CLAUDE_CODE_SESSION_ID`** in the Bash-tool
  environment, `session_id` in a hook payload. `OMC_SESSION_ID`,
  `OMH_SESSION_ID` and `CLAUDE_SESSION_ID` do not exist; upstream text keeps
  reintroducing them.
- **Commands mirror skills.** Several entries in `../commands/` are thin
  dispatchers into a skill here. The `hud` command was removed when the skill
  was rewritten, to avoid two components with one name.

## Outstanding work

In [../PLAN.md](../PLAN.md), with the verification each task needs first. Do not
keep a second list here - move skills between the tables above as tasks land.
