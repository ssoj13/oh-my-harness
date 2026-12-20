# oh-my-harness - plan

What is left to build, in the order it should be built. This is the single
source for outstanding work: `AGENTS.md` and `skills/AGENTS.md` link here
instead of keeping their own lists.

Every estimate and contract below was read out of the oh-my-claudecode sources
or verified in a session, and says which. Those sources were a `_ref/` submodule
while the port was in progress; it has been removed, so a claim marked as read
from upstream is now checked against a fresh clone. Where something is still unverified,
the task says so and verifying it is the first step - do not implement from a
summary of the docs; two such summaries have already been wrong in this project.

## How to work a task

1. Do the **Verify first** step, if there is one, and record what it showed.
2. Implement in the crate the notes point to.
3. `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo build --release`, copy `omh.exe` into `bin/x86_64-pc-windows-msvc/`.
4. Prove it live in a child session: `claude -p "..." --plugin-dir <checkout>`
   (or interactively where `-p` cannot reach, noted per task).
5. Move affected skills between the tables in `skills/AGENTS.md`, add a line to
   the changelog in `AGENTS.md`, tick the task here.

## Where things stand

Done and verified: all hook events across three dialects (`claude`, `cursor`,
`antigravity`), ten generated manifests from `crates/harness-cli/src/manifest.rs`,
command/file/pin/content guards across built-in and MCP tools, status line
(captured live and rebuilt with 4 panel sizes and `install`/`uninstall`), MCP
server with 34 tools (every project-scoped tool accepting `working_directory`
for GUI hosts), `omh ask` across 6 providers (`claude`, `codex`, `gemini`,
`antigravity`/`agy`, `grok`, `cursor`) with `-m`/`--model` and `--strip-comments`,
`graph`, `session`, `teleport`, `ultragoal`, `notify`, `wiki`, `mem-rs` memory,
installation across 27 coding agents, prebuilt binaries under `bin/`
(Windows x64 current; macOS arm64 and Linux x64 stale until CI releases run),
and 45 harness skills (personal engineering skills live in a separate private
repository).

A correction worth keeping visible: `autoresearch` and `deep-interview` were
first listed as needing a `harness autoresearch` subcommand. Both skills in fact
call that CLI hard-deprecated and forbid using it; the grep had matched the
prohibition. **Do not build `harness autoresearch`.**

---

## Completed runtime phases (0–2, 5–8)

Historical implementation narratives live in [CHANGELOG.md](CHANGELOG.md) and
architecture invariants in [AGENTS.md](AGENTS.md); only completed verification
gates are summarized below so `PLAN.md` focuses on open work.

| Phase | Milestone | Status |
|---|---|---|
| **0.1** | Bounded `Stop` continuation loop (`continuation.max_iterations`, default 50; `additionalContext` / dialect-specific resume) | `[x]` DONE |
| **0.2** | Interactive Claude Code status line capture and 4-size (`small`, `medium`, `large`, `huge`) grouped panel | `[x]` DONE |
| **1.1** | Five `state_*` MCP tools over `.omh/state/` (`modes.rs`, locked `Scope` updates) | `[x]` DONE |
| **1.2** | Priority-ordered mode-aware `Stop` continuation (`ralph > autopilot > team > ralplan > ultragoal`) | `[x]` DONE |
| **1.3 / 2.2** | Native agent-team `team` & `cancel` workflows without legacy tmux orphan scans | `[x]` DONE |
| **2.1** | `omh ask` across 6 providers (`claude`, `codex`, `gemini`, `antigravity`/`agy`, `grok`, `cursor`) with `-m`/`--model` and `--strip-comments` | `[x]` DONE |
| **2.3** | Crash-recoverable `omh graph validate\|run\|status\|resume` with SHA-256 hash-chained `journal.jsonl` | `[x]` DONE |
| **Memory / Wiki** | `mem-rs` project SQLite store (`memory_*`, hygiene review, `PreCompact` injection) and MediaWiki `wiki_search` / `wiki_read` | `[x]` DONE |
| **5.1–5.8** | 27-agent `mcp-setup-rs` installer (incl. Antigravity), materialized `.omh-managed` skills + Codex `agents/openai.yaml`, `working_directory` across GUI-host MCP tools, Cursor hook dialect, and `.old` rename-aside binary mirror sync | `[x]` DONE |
| **6.1–6.4** | Pre-flight file/path/SHA-256-pin/content guards across built-in & MCP tools, deterministic `verify_command` Oracle gate in `Stop` and `ultragoal`, periodic `notes.md` refresh + `42%` active compaction + Selective Test Discipline (`broad_test_streak`), and zero-trust `ask` critic mode | `[x]` DONE |
| **7.1–7.4** | Native `--dialect antigravity` hooks + 10 generated manifests, managed `~/.gemini/config/hooks.json` & `.agents/hooks.json` gated by `omh hook test` + `omh hook disable\|enable`, and full `#![warn(missing_docs)]` enforcement | `[x]` DONE |
| **8.1–8.5** | 16-session LRU multi-window `State::sessions` isolation, segment-anchored + shell-peeling command/tool/Win32-drive guards + `LazyLock`/`REGEX_CACHE`, enforced TTL & `"user"` file leases (`omh lease`, MCP `lease_*` -> 34 tools), 64-entry `.omh/hook-events.jsonl` (`omh hook log`), and read-only federated `filesystem-mcp-rs` memory bridge (`22/22` `omh hook test` checks) | `[x]` DONE |

---

## Open items — Phase 0 (interactive verification)

### 0.3 Todo progress in the status line

**Problem.** oh-my-claudecode shows todo progress by default; we do not, because
`TaskCreated` / `TaskCompleted` could not be captured - the task tools do not
exist under `-p`.

**Verify first** in the same interactive session as 0.2: wire `capture` to both
events, create and complete a task, read the payloads.

**Then** count created/completed per session in `SessionStats`, render
`todo 2/5`, add both hooks to `hooks.json`.

**Done when** the count moves live as tasks are created and completed.

### 0.4 The "work as they are" skills are only statically checked

**Problem.** 26 skills are classified as working because they reference
nothing oh-my-harness lacks. None has been run.

**Do.** For each, a child session that invokes it with a minimal input and
stops after its first real step. Record pass / fail / reason in a table in
`skills/AGENTS.md`; demote failures to the blocked table with the actual cause.

**Done when** every one has a recorded result.

### 0.5 `Skill` tool input is taken from the schema

`post-tool` reads `tool_input.skill`, taken from the Skill tool's schema rather
than a captured event. Capture one (any child session invoking a skill) and
confirm, or fix the accessor. Fold into 0.4.

---

## Open items — Phase 3 (cleanup and decisions)

| # | Item | Needs |
|---|---|---|
| 3.4 | Global status line on this machine: `/oh-my-harness:hud install`, replacing `omc-hud.mjs` with a backup | user go-ahead |
| 3.5 | Commands that only dispatch to a same-named skill (`ask`, `debug`, `remember`, ...): check whether the pairs collide, delete the redundant half | verify |
| 3.8 | `notes.md` vs memory: keep both (hand-edited file plus searchable store), or fold notes into memory | decision |
| 3.10 | Upstream drift: re-run the three-way merge (base = the last merged upstream commit, now `9fd35ec`) and audit merged text for dead identifiers - session variables, upstream tool names, TS paths | recurring |

## Phase 4 - distribution

| # | Item |
|---|---|
| 4.1 | Release binaries for `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`, and `x86_64-pc-windows-msvc` built by `.github/workflows/release.yml` on `v*` tags (prebuilt binaries are no longer committed under `bin/`). `libsqlite3-sys` (via `rusqlite` in `mem-rs`) compiles SQLite from source, so native CI runners build each target directly. |
| 4.2 | CI building all triples and attaching them to releases - deferred at the user's request |
| 4.3 | Test the POSIX launcher on real macOS and Linux, not only git-bash |
| 4.4 | Gather everything the plugin ships - `skills/`, `agents/`, `commands/`, `bin/`, hooks, manifests - into one portable directory, so the payload is a single tree rather than several at the repository root. Moved here from `plan2.md` (2026-09-22), which held only this line |

---

## Order at a glance

```
0.1–0.2 Stop & live HUD ──────────────────── DONE
0.3 todo progress (interactive capture) ──┬─ open
0.4–0.5 skill smoke & Skill payload ──────┘
        │
1.x mode state & Stop ────────────────────── DONE
2.x ask (6 providers) · team · graph ─────── DONE
5.x Antigravity MCP + skill install (27/45) ── DONE
6.x Oracle & anti-cheat file/pin guards ──── DONE
7.x Antigravity hooks + /bughunt3 + docs ─── DONE
8.x Multi-window · leases · hook log · mem ─ DONE
        │
3.x remaining cleanup  ─  4.x Linux/Intel-Mac prebuilts  ─  GUI contract (below)
```
---

## GUI contract and egui guidance — 2026-11-07

**OUT OF SCOPE FOR THIS REPOSITORY.** Framework-specific studio UI / `egui`
skills live outside `oh-my-harness`.
