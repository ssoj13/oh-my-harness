# Port audit, 2026-09-22

**Status: acted on, same day.** The first pass (F1-F8 below) was followed by a second one against
the real upstream, which changed several conclusions. [Resolution](#resolution) at the end records
what was done; what is left is in [PLAN.md](../../PLAN.md), which stays the only list of outstanding
work.

**Question asked:** is the port from oh-my-claudecode complete and correct, and do skills reference
files that do not exist?

**Short answer:** the runtime is healthy and every check it owns passes. The port is *not* a copy -
it is a deliberate rewrite of parts plus eleven new skills, and the registry that describes it
(`skills/AGENTS.md`) has fallen behind. Three concrete dangling references exist; none is a missing
file inside this repository in the sense of a broken `@include`. Most "missing file" hits are paths a
skill *creates* in the user's project.

## How this was checked

Nothing here is inferred from a name. Each row is a command that was run.

| Method | Covered |
|---|---|
| Fresh `git clone --depth 1` of `ssoj13/oh-my-claudecode` into a temp directory | the upstream catalogue: 42 skills, 19 agents, 28 commands |
| Catalogue diff (`comm`) upstream vs `skills/`, `agents/`, `commands/` | what was ported, renamed, added, dropped |
| A path scanner over every `.md` under `skills/`, `agents/`, `commands/` | 72 files; every reference that resolves neither from the file nor from the repo root |
| A cross-reference scanner for `/oh-my-harness:<name>` | every skill invocation a document promises |
| `omh mcp` over a real stdio handshake, `tools/list` | the 31 tools the binary actually serves |
| Every served tool name grepped across skills, agents and commands | tools named but absent, and tools present but never named |
| Frontmatter parse of all 40 `SKILL.md` | `name`, `description`, and whether `name` matches the directory |
| `python bootstrap.py c` | fmt, clippy `-D warnings`, manifest sync, `claude plugin validate --strict` - **all pass** |
| `python bootstrap.py t` | Rust tests plus the bash suites (40 + 12) - **all pass** |
| `python bootstrap.py s` | `omh status` and `omh doctor` - **healthy** (0.4.4, status line installed, 4 guards) |
| Both installed copies under `~/.claude/plugins/cache/oh-my-harness/` | 0.4.3 and 0.4.4 match the working tree skill for skill |

Two first passes produced false results and were corrected before anything was concluded: a path
regex that counted `auth.ts` in prose as a reference, and a tool regex that required a `(` after the
name while skills write names in backticks - which reported 26 of 31 tools as unused. Both were
re-run; the numbers below are from the corrected scans.

## Findings

Ordered by what a user would hit first. Each gives the place, the evidence, and a proposed fix.

### F1. Two agents tell the orchestrator to call a TypeScript function that does not exist

- `agents/executor.md:14`
- `agents/git-master.md:14`

Both say: *"Use the Worker Preamble Protocol (`wrapWithPreamble()` from `src/agents/preamble.ts`)"*.
That is oh-my-claudecode's TypeScript source. This repository is Rust and has neither the file nor the
function - `grep -rn wrapWithPreamble` finds only these two lines.

The concept survived the port in a different form: `skills/team/SKILL.md:431` defines a **worker
preamble** as prose to paste into a teammate's prompt.

**Fix:** point both notes at that preamble in `skills/team/SKILL.md`, or remove the note - an agent
spawned by `team` already receives it. *Effort: S.*

**Look-alikes checked:** `grep` for `.ts`, `.mjs`, `oh-my-claudecode`, `npm run`, `bun` across all
skills and agents. The remaining hits are example paths in a *user's* project (`src/auth/login.ts`),
already recorded as deliberate in the 2026-09-15 audit. None other points at our own runtime.

### F2. `self-improve` reads a session variable this runtime never sets

- `skills/self-improve/scripts/resolve-paths.mjs:152`, `:157`

The fallback reads `process.env.OMC_SESSION_ID`. The same file's header (`:7-11`) says the port
dropped oh-my-claudecode's `OMC_*` variables and resolves state as the Rust runtime does. Nothing in
`crates/` exports `OMC_SESSION_ID` - or any session id - to a child process (`grep` for `SESSION_ID`,
`set_var`, `.env(`). The branch can never fire.

Consequence: unless the skill passes `--session-id` explicitly, runs that share a topic slug are
**not** session-scoped - the collision the code comment says scoping exists to prevent.

**Fix, one of:**
1. Delete the environment fallback and state that session scoping requires `--session-id`. Honest
   and small. *Effort: S.*
2. Have the runtime export the session id (it already has it from hook input -
   `main.rs:703`, `hud.rs:41`) as `OMH_SESSION_ID`, and read that. A feature, not a fix. *Effort: M.*

Renaming the variable to `OMH_SESSION_ID` without (2) would replace one dead branch with another.

**Look-alikes checked:** every shipped script (`find skills -name '*.mjs' -o -name '*.sh' -o -name
'*.py'`, 18 files) grepped for `OMC_` / `omc`. Only this file.

### F3. A skill promises a slash command the host does not expose

- `skills/project-session-manager/SKILL.md:22` - *"alias: `/oh-my-harness:psm`"*
- backed by `aliases: [psm]` in its frontmatter (`:4`)

The catalogue this session received lists `oh-my-harness:project-session-manager` and no `psm`. The
cross-reference scanner found no other dangling `/oh-my-harness:<name>`.

**Not verified:** whether Claude Code honours an `aliases:` frontmatter key at invocation time. The
evidence is only that the host's own catalogue omits it. **First step:** try `/oh-my-harness:psm` in
an interactive session. If it fails, drop the alias line; if it works, note that aliases exist but are
not listed. *Effort: S.*

### F4. The registry's rule about names contradicts what the host shows

- `skills/AGENTS.md:135-136` - *"Frontmatter `name` wins over the directory. `skills/plan/` is invoked
  as `harness-plan`, `skills/review/` as `harness-review`."*

Two skills have a frontmatter name that differs from their directory: `plan` → `harness-plan`,
`review` → `harness-review`. The catalogue this session received lists them as
**`oh-my-harness:plan`** and **`oh-my-harness:review`** - by directory. It also lists
`project-session-manager` by directory rather than by alias (F3), which points the same way.

If the host keys on the directory, then `/oh-my-harness:harness-plan` is not a real command, and the
trap written into the registry sends a reader to the wrong name.

**Fix:** verify interactively which of `/oh-my-harness:plan` and `/oh-my-harness:harness-plan`
resolves, then make the frontmatter `name` equal the directory in both skills and correct the trap.
One name per skill removes the question for good. *Effort: S.*

### F5. The registry's provenance section is out of date

> **Superseded - this finding was wrong.** It compared against `ssoj13/oh-my-claudecode`, a stale
> fork, not against `yeachan-heo/oh-my-claudecode` at the commit the port was taken from (`5281b19`,
> found from the old submodule's history). Against the real upstream every skill here except
> `harness` exists, and none of the "unrecorded" upstream skills in the second table still does.
> The registry was rewritten from the correct diff; see Resolution.

- `skills/AGENTS.md:10`, `:22-29`

It says *"38 skills are ported from oh-my-claudecode ... Written for oh-my-harness: `harness`, `hud`."*
The catalogue diff says otherwise:

| | Count | Skills |
|---|---|---|
| In this repo, absent upstream | 14 | `agent-doc-discipline`, `ask-navigator`, `drydock`, `execute`, `graph`, `harbor`, `harness`, `harness-doctor`, `harness-setup`, `launch`, `loft`, `minimal-code-discipline`, `research`, `review` |
| of which renames of upstream skills | 3 | `harness` ← `omc-reference`, `harness-doctor` ← `omc-doctor`, `harness-setup` ← `omc-setup` |
| of which new | 11 | the rest |
| `hud` | - | **exists upstream**, so it was ported (and later rewritten), not written here |

Upstream skills with no counterpart here, and what probably became of each - **each needs a line in
the registry saying so, because at present a reader cannot tell a drop from an omission**:

| Upstream | Likely fate | Confidence |
|---|---|---|
| `local-build-reminder` | Dropped correctly: reminds to rebuild TypeScript | high |
| `mcp-setup` | Replaced by `omh install` | high - `AGENTS.md` describes the installer |
| `learner` | Replaced by `skillify` (same purpose, "extract a skill from this session") | medium |
| `deep-dive` | Its two stages, `trace` and `deep-interview`, both exist; the pipeline skill does not | medium |
| `ccg` | Claude-Codex-Gemini fan-out; `ask` exists, the composition does not | **unrecorded** |
| `sciomc` | Parallel scientist agents; the `scientist` agent exists, the orchestration does not | **unrecorded** |
| `ultrawork` | Parallel execution; possibly superseded by `team` / `graph` / `launch` | **unrecorded** |
| `ultraqa` | Test-fix loop; possibly superseded by `ralph` + `verify` | **unrecorded** |
| `merge-readiness` | Merge gate; no clear counterpart | **unrecorded** |
| `writer-memory` | Fiction-writing memory; out of scope for a coding harness | **unrecorded** |

**Fix:** rewrite the provenance section from the diff above and add a "Not ported" table that says,
for each upstream skill, dropped / replaced-by / todo. *Effort: S.*

### F6. Three skills are on disk and installed, but were not in this session's catalogue

`agent-doc-discipline`, `ask-navigator`, `loft`.

What was ruled out, by measurement:

- **Frontmatter** - valid in all three, same shape as visible skills.
- **Description length** - 466, 454, 357 characters. The longest description among *visible* skills
  is 568. Not the cause.
- **Installed copy** - both 0.4.3 and 0.4.4 in the plugin cache contain all three.
- **Manifest** - `plugin.json` does not enumerate skills; the host discovers them.

**Cause not established.** It may be the host truncating a long skill list in this session's context
rather than refusing the skills. **First step:** invoke `/oh-my-harness:loft` in an interactive
session. If it loads, this is a presentation limit, not a defect - note it in the registry. *Effort: S.*

### F7. Five MCP tools have no documented path to them

The binary serves 31 tools; each was grepped across skills, agents and commands. Eight are never
mentioned. Three of those - `guard_check`, `note_append`, `recent_files` - are described in the MCP
server's own instructions, which is enough. The other five have **no skill, agent, command or server
instruction** that tells a model when to use them:

| Tool | Expected home |
|---|---|
| `memory_review`, `memory_forget` | `skills/remember/SKILL.md`, which mentions only `memory_save`. `AGENTS.md` advertises this hygiene pair as a feature. |
| `session_run`, `session_list`, `session_kill` | Unclear. `project-session-manager` drives sessions through `psm.sh` and zellij, not these tools - two mechanisms for one job. |

**Fix:** add the memory pair to `remember`; decide whether the `session_*` tools or `psm.sh` is the
one path for sessions, and document or retire the other. *Effort: S + decision.*

### F8. Two skills still describe oh-my-claudecode's install

`harness-setup` and `harness-doctor` - already recorded in `skills/AGENTS.md:122-129` and PLAN 3.1 as
*not applicable*, and still shipped and listed in the catalogue. Not new; restated because it is the
clearest case of "copied, not ported". **Needs the decision PLAN 3.1 is waiting for.**

## What is correct, and was checked

- **Agents:** all 19 upstream agents are present under the same names.
- **Commands:** 28 upstream, 2 here - by design. 17 upstream commands became same-named skills;
  `omc-doctor`, `omc-setup`, `omc-teams`, `psm` became renamed skills; `compact` and `note` remain
  commands. The rest are covered by F5.
- **No skill names a tool the binary does not serve** (qualified `mcp__...omh__<tool>` form, all 72
  documents).
- **`.omc/` leftovers:** none in any skill; the one hit is the registry explaining the rename.
- **Runtime:** check gate green, tests green, `doctor` healthy.
- **The "missing files" the scanner reported** are, on inspection, files a skill writes into the
  user's project - `.omh/*`, `docs/AGENTS.md` from `deepinit`, `docs/standards/*` from `drydock`,
  `scripts/benchmark.py` from `self-improve` - and example paths in prose. Not defects.

## About the "skills that reference missing files" you saw

The file that recorded exactly that - it was `BUG3.md` in this repository's root - is about a
different skills tree: the user-level skills under `~/.agents/skills/` (`exploring-codebases`,
`planning`, `docs-write`, `create-rule`, `debugging`) and two other projects. None of its seven items
concerns oh-my-harness. It is now at
[2026-09-21-external-skill-gaps.md](2026-09-21-external-skill-gaps.md) with a note saying so; those
fixes belong where those skills live.

Within this repository the equivalent defects are F1-F3.

## Consolidation done in this pass

| Before | After |
|---|---|
| `plan1.md` (2026-09-15 bug hunt, mostly "fixed") | [2026-09-15-bug-hunt.md](2026-09-15-bug-hunt.md); its one open table already points into PLAN.md |
| `plan2.md` (one line: gather the payload into one portable directory) | PLAN.md **4.4**; file removed |
| `BUG3.md` (untracked; about another skills tree) | [2026-09-21-external-skill-gaps.md](2026-09-21-external-skill-gaps.md), with a scope note |
| `AGENTS.md:646` linked `plan1.md` | links the moved audit |

The root now holds `PLAN.md` as the only plan, next to `README.md`, `AGENTS.md`, `CHANGELOG.md` and
`DIAGRAMS.md` - the division `AGENTS.md` already prescribes (true / happened / left).

PLAN **3.9** asked for exactly the tool check in F7; it is done by this audit, and can be marked so
once these findings are accepted.

## Proposed order

1. **F1, F2, F3, F5** - four text fixes, each small and self-contained.
2. **F4, F6** - one interactive session answers both: try `/oh-my-harness:plan`,
   `/oh-my-harness:harness-plan`, `/oh-my-harness:psm` and `/oh-my-harness:loft`.
3. **F7** - add the memory pair to `remember`; then the `session_*` decision.
4. **F8** - the PLAN 3.1 decision on the two install skills.
5. The unrecorded rows in F5 - decide, per skill, dropped or todo.

## Resolution

Second pass, 2026-09-22: `yeachan-heo/oh-my-claudecode` cloned to `C:/temp/_ref/`, the port's
baseline identified as `5281b19`, and upstream's changes since (to `9fd35ec`) brought in by
`git merge-file` three-way merge with renames applied to base and theirs alike - so every edit the
port made on its own survived. 9 files merged cleanly, 2 conflicted (`team`, `cancel`); 4 skills
were new. Then every merged and pre-existing line that names a runtime identifier was checked
against `crates/`, the served tool list, and Claude Code's own tools.

### Runtime bugs found and fixed

| Where | Defect | Fix |
|---|---|---|
| `harness-cli/src/main.rs` `continue_active_mode` | A cancel (`state_clear`) landing between the Stop hook's read and its locked update was **undone**: `update` saw no file and the hook wrote its stale copy back with `active: true` | the hook declines when the document is gone (`current?`) |
| `harness-core/src/modes.rs` | Only `update` took `modes.lock`; `write` and `clear` did not, so either could land inside the Stop hook's read-modify-write | one private `lock()`; `write`, `update` and `clear` all take it |
| `modes::Scope::from_session` | `state_*` with a `session_id` meant that session's directory only, but skills that omit `session_id` write the shared file - which the Stop hook continues. A correctly scoped cancel left the mode running | a session id now means `Here`: own state plus the shared file, exactly what that session's Stop hook continues |

Tests added: `update_sees_a_cleared_mode_as_absent`, `a_session_id_scopes_tools_like_the_stop_hook`.

### Skills and agents

| Finding | Outcome |
|---|---|
| F1 `wrapWithPreamble()` | both agents point at the `team` skill's Agent Preamble |
| F2 `OMC_SESSION_ID` | the variable Claude Code actually exports is `CLAUDE_CODE_SESSION_ID` (Bash-tool environment; `session_id` in hook payloads). `resolve-paths.mjs` reads it; autopilot, ralph, self-improve, team and cancel say so |
| F3 `/oh-my-harness:psm` | `aliases:` is ignored by the host; alias removed, `/psm ...` examples spelled out |
| F4 names | `plan` / `review` frontmatter now match their directories; `harness-plan` references fixed in deep-interview and ralplan |
| F5 | withdrawn, see above |
| F6 invisible skills | **cause found**: `disable-model-invocation: true`. Five skills carry it - `architecture-survey`, `ask-navigator`, `harbor`, `intent`, `launch` - so the host hides them from the model and only the user's slash command starts them. Confirmed in a child session: those five are absent from the catalogue, and `/oh-my-harness:architecture-survey` loads when asked for by hand. `agent-doc-discipline` and `loft`, the other two the first audit named, are listed normally |
| F7 memory hygiene | `remember` documents `memory_review` / `memory_forget`. The `session_*` vs `psm.sh` question stays open |
| F8 install skills | both had already been rewritten around the `doctor` tool; the registry now says so |

New in the second pass:

- **Upstream MCP tools that do not exist here** - `lsp_*`, `ast_grep_*`, `python_repl`, `trace_*` -
  in 11 agents and skills. Replaced by Claude Code's `LSP` tool (navigation), the project's own type
  checker (diagnostics; `LSP` has no such operation), Grep, and Bash-run Python. `scientist` was
  rewritten: it forbade running Python through Bash and relied solely on the missing sandbox, so it
  could not work at all.
- **`cancel`** rewritten against the runtime: it cleared `team` with no `session_id` (every
  session), paused autopilot with a partial `state_write` (which replaces - the resume data would
  have been erased), named `swarm`/`ultrapilot`/`pipeline` as stateful modes, told the model to
  delete under `~/.claude/teams/`, and relied on `skill-active` state and a `cancel-signal` file
  nothing reads.
- **`team`**: removed Runtime V2, dynamic scaling, per-role provider routing, the legacy-swarm
  comparison, tmux panes, and CLI workers (Codex/Gemini); the one real channel to another model is
  the `ask` tool, now described as an advisory pass. Six agents' "spin up a CLI worker" became the
  same.
- **`autopilot`**: named workflow profiles (profile hashes verified by a Stop hook, Linux `flock`)
  replaced by a note that they are unavailable here.
- **`deepinit`**: Claude Code now loads nested `AGENTS.md` itself - observed in this session with no
  hook involved - so the skill no longer depends on an injector the port never had.
- **`drydock`**, `launch`, `ask-navigator` pointed at `scripts/shipyard-audit.mjs`, which was never
  ported. Ported into `skills/drydock/scripts/` and verified to run.
- `project-session-manager` told the model to run `omh teleport` in Bash, where `bin/` is not on the
  PATH; it now uses the `teleport` / `worktree_*` tools.
- Four places claimed "no state-directory environment variable"; `OMH_STATE_DIR` exists.

Verified: `bootstrap.py t` (Rust 72 + 132 + 2, bash 40 + 12) and `bootstrap.py c` (fmt, clippy,
manifests, `plugin validate --strict`) pass; the release binary was rebuilt and shipped to
`bin/x86_64-pc-windows-msvc/`. Installed copies will not see the runtime fixes until the version is
bumped (PLAN 3.11).

### After the report: sessions and the version

- **`session_list` could not see PSM's sessions, and `session_kill` could not
  name one.** PSM names them `psm_<alias>_<type>-<id>`, this runtime
  `<project-id>--<name>`, and the listing filtered on its own scheme only - so
  it answered "nothing is running" while PSM's sessions were up.
  `session::address` now passes an addressable name through, and listings report
  PSM's separately, by full name. The split is documented in the skill: the
  tools are the primitive, `psm.sh` is the PR/issue workflow (PLAN 3.12).
- **0.5.0 released** in the manifests and the committed binary, so installed
  copies can pick the runtime fixes up (PLAN 3.11).

