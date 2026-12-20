# oh-my-harness

Working notes for agents and developers on oh-my-harness. Keep them current:
add what you learn, prune what goes stale, compress finished work into the
changelog at the end. The TODO list is the live state of the project.

## Documentation map

| File | For |
|---|---|
| [README.md](README.md) | What oh-my-harness is, install, configuration - for users |
| [PLAN.md](PLAN.md) | Everything still to build, ordered, with the verification each task needs first |
| [CHANGELOG.md](CHANGELOG.md) | What changed, and what it cost to find out |
| `AGENTS.md` (this file) | Project-wide facts, decisions, traps |
| [crates/harness-core/AGENTS.md](crates/harness-core/AGENTS.md) | Event contract, config, locked state |
| [crates/harness-cli/AGENTS.md](crates/harness-cli/AGENTS.md) | The binary: hook roles, status line, install, MCP |
| [skills/AGENTS.md](skills/AGENTS.md) | Which of the 45 harness skills work, which are blocked and on what |
| [DIAGRAMS.md](DIAGRAMS.md) | The same dataflows and codepaths, as mermaid |
| `bootstrap.py` | Build, test, check, regenerate - `python bootstrap.py h` |
| [crates/harness-core/src/handles.rs](crates/harness-core/src/handles.rs) | The project's only FFI, and the measurement that justifies it |

Notes live in `AGENTS.md`, not `CLAUDE.md`: other agent tools read it too, and
`claude plugin validate --strict` rejects a `CLAUDE.md` at a plugin root - it
looks like shipped context but is never loaded for anyone who installs the
plugin. Do not add one. Context meant for plugin users belongs in a skill.

## What oh-my-harness is

A Claude Code plugin whose runtime is one native Rust binary instead of
per-event Node scripts, carrying the skill, agent and command set of
oh-my-claudecode, which is the upstream it was ported from - not a dependency.

The porting reference used to live here as a `_ref/oh-my-claudecode` submodule.
It is gone: the port is finished, and when a parity question comes up the
upstream repository is one clone away. Nothing in the plugin ever read it.

Repository: `ssoj13/oh-my-harness` (private). The checkout's folder name does
not matter and appears nowhere in the plugin.

## Why a native runtime

A hook is a process: event JSON on stdin, verdict JSON on stdout, exit 2 blocks.
Nothing there is JavaScript-specific. `PreToolUse`/`PostToolUse` fire on every
tool call under a 3-5 s budget and the status line on every frame, so process
startup is the cost that matters. Measured: ~58 ms per hook calling the binary
directly, ~91 ms through the `.cmd` launcher (both inflated by the measuring
loop).

## Layout

```
bootstrap.py                     build / test / check / regenerate

.claude-plugin/plugin.json       manifest; points mcpServers at mcp-servers.json
.claude-plugin/marketplace.json  the repository is its own marketplace
.cursor-plugin/plugin.json       Cursor's manifest; points at its own hooks file
plugin.json                      Agent Plugins 1.0 - the portable manifest
mcp.json                         Agent Plugins 1.0 - the portable server entry
mcp_config.json                  Antigravity native plugin MCP config
mcp-servers.json                 MCP config for Claude Code - not .mcp.json
hooks.json                       Antigravity root hooks (`--dialect antigravity`)
hooks/hooks.json                 Claude Code dialect; runs bin/omh with a role
hooks/hooks-cursor.json          the same hooks, Cursor's dialect

bin/omh, bin/omh.cmd             launchers (POSIX incl. git-bash / cmd.exe)
bin/<triple>/                    local release binary (gitignored; built by CI)
crates/harness-core              library: contract, config, state, paths, dialects
crates/harness-cli               the `omh` binary
skills/ agents/ commands/        markdown read by the host, not the binary
LICENSE                          MIT, plus oh-my-claudecode's MIT notice
.omh/                            per-project state, gitignored
```

The ten manifests above are **generated** from one definition in
`crates/harness-cli/src/manifest.rs`; a test fails when a committed copy drifts.
Edit the definition, then `python bootstrap.py m`.

The launchers try, in order: prebuilt `bin/<triple>/`, the copy in
`CLAUDE_PLUGIN_DATA` / `PLUGIN_DATA`, a hand-built `target/release`, and finally
a cargo build cached into `CLAUDE_PLUGIN_DATA` / `PLUGIN_DATA`.

## Dataflow

Three surfaces, one binary, one library. Each surface has its own contract, and
the contracts are not interchangeable. Which surfaces a host gets depends on how
the plugin reached it.

```
   Claude Code        Codex          Cursor      Antigravity        23 others
        │               │               │             │                 │
   .claude-plugin/ ─────┘        .cursor-plugin/ mcp_config.json +  mcp.json entry +
   (Codex reads it too)          + plugin.json   ~/.gemini/config/  skill links
        │                         (Agent Plugins) hooks.json +      (`omh install`)
        │                               │        skill links            │
        v                               v             v                 v
  ┌───────────────────────────────────────────────────────────────┐
  │                        one binary: omh                        │
  └───────────────────────────────────────────────────────────────┘
        │                        │                        │
  event JSON on stdin      JSON-RPC on stdio       payload on stdin
  hooks.json (Antigravity) mcp-servers.json        (Claude Code only)
  hooks/hooks.json         mcp.json / mcp_config.json
  hooks/hooks-cursor.json
        │                        │                        │
        v                        v                        v
  omh hook <role>           omh mcp                  omh hud
  10 roles                  34 tools                 status line
  --dialect claude|cursor|antigravity
        │                        │                        │
  verdict JSON on stdout     tool results           one line on stdout
  or exit 2 to block             │                        │
        └────────────────────────┼────────────────────────┘
                                 v
                          ┌─────────────┐
                          │ harness-core│   contract · config · state · leases
                          └──────┬──────┘   events · paths · text · modes · memory
                                 v                     dialects
                      paths::state_dir_for(project)
                                 │
                  ┌──────────────┴───────────────┐
            OMH_STATE_DIR unset            OMH_STATE_DIR set
                  │                              │
           <project>/.omh          <root>/<name>-<digest8>
                                   (shared by every worktree
                                    of the same repository)
```

The hook verdict forks by dialect on the way out, and only there - everything
before it is one codepath:

```
  HookOutput::permission(...) / ::context(...)
                 │
                 v
       HookOutput::render(dialect)
                 │
     ┌───────────┼───────────────┐
  Claude       Cursor       Antigravity
     │            │              │
 {"hookSpecific  {"permission": {"decision":"allow"|"deny"} (PreToolUse) /
   Output": ...}  "deny", ...}  {"injectSteps":...} /
     │            │             {"decision":"continue"} / {}
     └───┬────────┘             (exit 0, always valid protojson)
         v
   exit 2 blocks
```

**Why a skill cannot just run the binary.** The plugin's `bin/` is never added
to the Bash tool's PATH, and `CLAUDE_PLUGIN_ROOT` is unset there - both exist
only inside the hook process. Measured, not assumed. So anything a skill needs
has to be an MCP tool; the CLI is for a person at a terminal. Every feature is
therefore reachable twice over one implementation.

## Codepath: the Stop hook

The only loop in the system, and the one place a bug runs up a bill.

```
 Stop event
     │
     ├─ unarguable ending? (context limit, user cancelled) ──────► stop
     │
     ├─ a workflow mode is active?
     │     │
     │     ├─ re-read under modes.lock, iteration + 1, write it back
     │     │      │
     │     │      ├─ file gone or active = false ───────────────► stop
     │     │      │   (cancelled while the hook ran; writing the
     │     │      │    earlier copy back would resurrect the mode)
     │     │      │
     │     │      ├─ write failed ──────────────────────────────► stop
     │     │      │   (the cap lives on disk; without it the
     │     │      │    counter never advances and the session
     │     │      │    never ends — main.rs, continue_active_mode)
     │     │      │
     │     │      ├─ iteration > cap ─► active = false ─────────► stop
     │     │      └─ otherwise ────────────────────────────────► continue
     │
     └─ continue.md exists?
           ├─ no ──► reset the counter ──────────────────────────► stop
           ├─ over the cap ──────────────────────────────────────► stop
           └─ otherwise ─────────────────────────────────────────► continue
```

Claude Code does **not** end this loop by itself. `stop_hook_active` is set from
the second Stop onward, but the session keeps going for as long as the hook
keeps answering. The cap is the only bound - which is why a failed write to it
has to stop the loop rather than be ignored.

## Codepath: a guarded command

```
 Bash tool ─┐
            ├─► PreToolUse ─► Config::guard_for ─┬─ match ──► deny + reason, exit 2
 MCP shell ─┘                        ▲           └─ no match ► proceed
                                     │
                    guard_check tool ─┘  (the same answer, asked in advance)
```

One function answers both. Two implementations of "is this allowed" would
eventually disagree, and the one that disagreed quietly would be the guard.

See [DIAGRAMS.md](DIAGRAMS.md) for these as mermaid, plus the graph runtime and
the module graph.

## Codepath: `omh install` picks a channel

One command, two very different outcomes, decided per client. The fork is in
`host::install`, which every client already funnels through - neither the JSON
nor the TOML engine grew a branch for this.

```
  omh install [--client <id>] [--scope user|project] [--skills all|none]
            │
            v
  setup::host_spec_install()       crates/harness-cli/src/setup.rs
            │
            ├─ command:  ~/.omh/bin/<triple>/omh   (mirrored; survives updates;
            │            also syncs ~/.cargo/bin/omh and Claude statusLine data)
            ├─ docs:     docs/mcp_hints.md          (written into AGENTS.md / GEMINI.md)
            └─ plugin:   oh-my-harness@oh-my-harness via ssh
            │
            v
  mcp_setup::host::install(ctx, client, scope, spec)
            │
            v
  plugin::applies(client.id(), scope, spec.plugin)
            │
     ┌──────┴────────────────────────────┐
  Some(cli)                            None
  claude | codex                  the other 25 (incl. Antigravity,
  and scope == User               Cursor), or any project-scoped request
     │                                   │
     v                                   v
  `<prog> plugin marketplace add`   write the MCP entry into the
  `<prog> plugin add <p>@<m>`       client's own config file,
     │                              back it up first, stamp it with
     │                              env.MCP_SETUP_INSTALL_ID,
     │                              record a manifest
     v                                   │
  bounded: killed after 10 min           v
  ownership proven by the host      ownership proven by the stamp
  (`plugin list`), not by us        `uninstall` removes only ours
                                         │
                                         └─► Antigravity: `setup::run_antigravity_hooks`
                                             verifies `omh hook test` (22-check subprocess
                                             interlock), then writes `"oh-my-harness"` into
                                             `~/.gemini/config/hooks.json` (or `.agents/hooks.json`);
                                             `uninstall` / `omh hook disable` sets `"enabled": false`
                                             so live windows hot-disable without restart
```

Why the plugin channel *replaces* rather than joins the MCP entry: Claude Code
already gets the server from the plugin manifest, so writing an entry too would
register it twice and show the model every tool twice. This is also why there is
no "skip this client" flag - the first design had one, and it turned out to be a
symptom, not a fix.

Project scope never takes the plugin channel: both managers install for the
user, and reporting a project-scoped plugin install would be a lie.

## Event schema - verified against captured events, not the docs

Captured with `omh hook capture` in child sessions. The published reference
marks several fields as inferred and gets two wrong.

| Event | Real fields | Docs claimed |
|---|---|---|
| `SessionStart` | `source` (`startup`/`resume`/`clear`/`fork`); no `permission_mode` | ok |
| `UserPromptSubmit` | **`prompt`** | `prompt_text` - wrong |
| `PreToolUse` | `tool_name`, `tool_input`, `tool_use_id` | ok |
| `PostToolUse` | **`tool_response`**, `duration_ms` | `tool_output` - wrong |
| `SubagentStart` | `agent_id`, `agent_type` | |
| `SubagentStop` | `agent_id`, `agent_type`, `last_assistant_message`, `background_tasks` | |

| Tool | Relevant `tool_input` | Notes |
|---|---|---|
| `Bash` | `command`, `description` | |
| `Write` / `Edit` | `file_path`, platform separators | `tool_response` is an object |
| `mcp__*__write_file` | **`path`** | `tool_response` is a JSON **string** |
| `mcp__*__run_command` | `command`, same as Bash | |
| `Agent` | `subagent_type`, `prompt` | `tool_response.agentId` matches `agent_id` |
| `Skill` | `skill` | from the tool's schema, not yet captured |

**Consequence:** the same operation through an MCP server has a different tool
name and sometimes a different field. A guard watching only `Bash` waves
`git reset` through `mcp__filesystem-mcp-rs__run_command`. Matchers in
`hooks.json` cover both; blocking was verified on both paths.

**Not capturable in `claude -p`:** the status line is never invoked, and the
task tools (`TaskCreate` etc.) do not exist, so `TaskCreated`/`TaskCompleted`
are unseen. Capture those in an interactive session before relying on them.
`Stop` does fire under `-p`, with `stop_hook_active` and
`last_assistant_message`.

### `Stop`: what actually resumes a session

The docs and oh-my-claudecode disagree here, so it was settled by experiment -
five scratch plugins, each blocking once, asked to say one word:

| Hook answer | Session continued? |
|---|---|
| `hookSpecificOutput.additionalContext` | **yes** |
| top-level `{"decision":"block","reason":...}` | yes |
| top-level `{"continue":false,"decision":"block",...}` - oh-my-claudecode's shape | **no**, and the reply was suppressed entirely |
| `hookSpecificOutput.decision: "block"` | no, ignored |

So `additionalContext` - what the `stop` role already emitted - is correct, and
`continue: false` is actively harmful: it ends the turn *and* swallows the
output.

**Claude Code does not stop the loop.** `stop_hook_active` is `true` from the
second Stop onward, but the session kept continuing for as long as the hook
kept answering (five iterations, ended only by the probe). Any continuation
feature must carry its own ceiling - `continuation.max_iterations`, default 50.

Re-capture after a Claude Code update with a scratch plugin whose hooks run
`omh hook capture`, via `claude -p "..." --plugin-dir <that plugin>`, from a
scratch working directory so the project's own state is untouched.

## Decision: hooks are `type: "command"`, not `type: "mcp_tool"`

Routing hooks through the already-running MCP server would save a process
start. Rejected for four reasons, each checked against the hooks reference:

1. **`mcp_tool` receives only explicitly named fields** (`${path}`), never the
   whole event - every field enumerated in `hooks.json`, and new upstream
   fields silently never arrive.
2. **It cannot block** - no exit-code-2 equivalent. The guard relies on exit 2.
3. **`SessionStart` never fires over MCP** - servers are not up at launch.
   Session-start notes would simply stop.
4. **A disconnected server fails open** - the wrong direction for a guard.

`statusLine` accepts a command only, so the status line is a process anyway.
The split: hooks and status line are processes; MCP carries tools the model
calls on purpose (`guard_check`, `note_append`, `recent_files`, `state_*`).

The `state_*` tools are the clearest case for that split: a workflow asks for
its state deliberately, and a server that is down fails the skill loudly instead
of silently dropping a guard.

## Decision: status line installed into settings, binary mirrored to data dir

A plugin cannot declare `statusLine` - a plugin's `settings.json` accepts only
`agent` and `subagentStatusLine`. So `omh hud install` writes it into user
or project settings (`/oh-my-harness:hud`). The installed plugin lives under
`plugins/cache/oh-my-harness/oh-my-harness/<version>/`, which breaks on update;
the binary is mirrored into `CLAUDE_PLUGIN_DATA`
(`plugins/data/oh-my-harness-oh-my-harness/`, observed on disk, survives
updates) and `session-start` re-syncs it. oh-my-claudecode instead ships a Node
shim that scans the cache for the newest version on every render. Details and
safety rules: [crates/harness-cli/AGENTS.md](crates/harness-cli/AGENTS.md).

## Decision: one definition for ten manifests

The same plugin describes itself to Claude Code, to Cursor, to Antigravity and
to the Agent Plugins standard, and each wants its own file. Nothing reads all of
them, which is exactly how the version in one drifts from the version in another
and nobody notices for months - the pre-existing `tests/version.rs` was written
after that had already happened once across three files.

So they are generated from `crates/harness-cli/src/manifest.rs`, `VERSION` comes
from `Cargo.toml`, and a test fails on drift. They stay **committed** rather than
built: a host clones the repository and reads them directly, with no build step
in between. Regenerate with `UPDATE_MANIFESTS=1 cargo test -p harness-cli
manifest`, which is what `bootstrap.py m` runs.

The module is `#[cfg(test)]`: nothing in the running binary reads it, and a
`pub` module that only tests use is dead code the compiler is right to complain
about.

## Decision: the hook verdict has a dialect, passed in rather than detected

The hook *protocol* is the same everywhere - JSON on stdin, verdict on stdout,
exit 2 blocks. The verdict's *shape* is not. Claude Code and Codex read
`hookSpecificOutput`; Cursor reads a flat object with `permission` and
`additional_context`.

This is not cosmetic. Cursor documents that a permission hook answering with
JSON it cannot parse **blocks the action** - so a Claude-shaped verdict there
would refuse every single tool call, and the failure would look like the guard
having gone mad rather than like an encoding bug.

The dialect is a `--dialect` flag, written into each generated hooks file. It is
not detected from environment variables at run time: the host that will read the
answer is already known when the command line is generated, and a detector would
be one more thing to be wrong in a process that has 5 seconds and no way to
report its own confusion. `harness_core::set_dialect` fixes it once per process,
because every verdict in one process must agree and threading a parameter
through ten functions that have no other reason to know about it buys nothing.

Cursor's `beforeSubmitPrompt` and `preCompact` have no documented context field,
so context offered there is **dropped** by the renderer rather than mis-encoded,
while `stop` / `subagentStop` emit `followup_message`. Silence is a correct
answer; a guess is not.

**Two live Antigravity hook traps (verified & locked by `omh hook test`).**

1. **`PreToolUse` requires `{"decision":"allow"}` — `{}` is treated as deny.**
   `SessionStart`, `PreInvocation`, `PostToolUse`, and `Stop` accept `{}` as a
   no-op, whereas Antigravity's `PreToolUseOutput` treats `{}` (`decision == ""`)
   as a hard denial (`tool call denied by pre-tool hook`). `finish_hook_stdout_for`
   and both `bin/omh*` fail-open paths emit `{"decision":"allow"}` on
   `PreToolUse`, `run_hook` wraps every role in `catch_unwind` (failing open on
   panic) plus an emergency `OMH_HOOKS_DISABLED=1` / `~/.omh/hooks.disabled`
   disarm switch (`omh hook disable` / `omh hook enable`), and `omh install`
   refuses to write `hooks.json` unless `omh hook test` passes all 22 subprocess
   checks first.
2. **Deleting `hooks.json` does not unload cached hooks in open Antigravity
   windows; `"enabled": false` does.** Antigravity's file watcher ignores
   `ENOENT` after deletion and keeps the last-loaded hook entry active in memory,
   so `omh uninstall` and `omh hook disable` write
   `"oh-my-harness": {"enabled": false}` instead of unlinking the file.

## Decision: a plugin, not an MCP entry, where the host has a plugin manager

Codex and Cursor both grew plugin systems, and Codex reads Claude Code plugin
repositories directly - `~/.codex/plugins/cache/<marketplace>/<plugin>/<version>/`
mirrors Claude Code's own layout, and `[hooks.state."<plugin>@<marketplace>:hooks/hooks.json:stop:0:0"]`
in its `config.toml` shows it loading plugin hooks.

So `omh install` hands those hosts the whole plugin and does **not** also write
an MCP entry: writing both registers the same server twice and shows the model
every tool twice. That also removed the need for a "skip this client" flag,
which was the first design.

Writing Codex's hooks by hand was the other candidate and is worse than it
looks: its trust model pins each hook by sha256 **at a positional address**
(`<file>:<event>:<group>:<hook>`), so removing an array element silently
re-points somebody else's trust entry at a different hook. The plugin channel
avoids touching that file at all.

The matrix lives in [mcp-setup-rs](https://github.com/ssoj13/mcp-setup-rs) - by
git, not vendored: unlike `filesystem-mcp-rs` this repository is not published to
crates.io, so a git dependency is allowed and forking the sources would be pure
cost.

## Decision: one FFI call, and why it had to be one

`handles::seal_std_handles` calls `SetHandleInformation` to clear
`HANDLE_FLAG_INHERIT` on this process's own stdin, stdout and stderr, once,
before anything is spawned. It is the only FFI in the project and the only
`unsafe` outside a test.

The alternative was not "write it in safe Rust" - there is no std API that says
"this handle is mine". The alternatives were to keep a bug that wedged the MCP
transport, or to drop `session_*` on Windows. Both were worse.

What was tried first, and measured failing: redirecting the spawned child's own
stdio to files (the leak is not through `STARTUPINFO`), and `DETACHED_PROCESS`
(it removes the console, not the handle). See [CHANGELOG.md](CHANGELOG.md) for
the reproduction, which needs none of this code.

Safe to do globally because nothing here asks a child to *inherit* our stdio:
every spawn passes a pipe, a file or null, and those handles are created
inheritable in their own right. Clearing the flag on our three takes nothing
away - it only stops them travelling where they were never meant to go.

## Decision: memory is a shared crate, not a fourth implementation

`mem-rs` (github.com/ssoj13/mem-rs) holds the typed, scoped memory store -
records with a type (`fact`, `decision`, `episode`, ...), a visibility level
(`session`/`topic`/`workspace`), relations and search. It was extracted from
`filesystem-mcp-rs/src/tools/memory_v2`, where it grew and was proven.

**The sharing is one-sided, and four documents claimed otherwise until
2026-09-17.** `filesystem-mcp-rs` never switched to the crate: it still carries
its own copy at `src/tools/memory_v2/sqlite.rs`, with its own `rusqlite`
dependency. Two copies of one store exist, and only this project consumes the
extracted crate. Anything written here about a store "shared with
`filesystem-mcp-rs`" describes an intention, not the build.

- **By git, not by path.** The plugin is installed by cloning this repository;
  a path to a sibling checkout would not exist on the cloning machine.
- **The crate is the store only** - no MCP, no transport. Each consumer keeps
  its own surface, which is why `filesystem-mcp-rs` keeps its `mcp_args.rs`.
- **Our tools are `memory_save` / `memory_search`, not `mem_*`.** Both servers
  can be connected at once, and two memories answering to the same tool names
  would leave a model guessing which to write to. Theirs is machine-wide; ours
  is one project, in `.omh/memory.db`.
- **Cost:** bundled SQLite took the binary from 2.2 MB to 8 MB and adds a C
  compiler to the cargo-fallback path. Worth it for search and scoping; worth
  remembering if the fallback ever has to work on a bare machine.
- **Ordering trap.** `ORDER BY created_at DESC` compares RFC3339 *text*, and
  `time` emits a variable number of fractional digits, so `"...:00.5Z"` sorts
  before `"...:00Z"` - `.` is 0x2E, `Z` is 0x5A. Newest-first is occasionally
  wrong. Fixing it means a fixed-width sort key, not a different `ORDER BY`.
- Two changes went back upstream, both filling gaps rather than adding ideas:
  an empty search query now **lists** a scope (nothing else could answer "what
  is remembered here" - `get_summary` returns a single `summary` record), and
  records can be **forgotten** (`deleted_at` and its `WHERE` clause already
  existed in the schema; nothing could ever set it).

## Decision: the C dependency stays - investigated and closed

`libsqlite3-sys` is the only C in the tree, reached through `rusqlite` in
`mem-rs`. Cross-compiling for targets without a committed prebuilt binary wants
a C toolchain. A port to a pure-Rust store was
investigated on 2026-09-17 and **closed deliberately**. Do not reopen it
without being asked; the two obvious candidates both fail, and for a reason
that is easy to miss.

**Three separate processes open the same memory database** - the MCP server
(`harness-cli/src/mcp.rs`), the `SessionStart` hook (`harness-cli/src/main.rs`)
and `omh doctor` (`harness-cli/src/doctor.rs`). Multi-process access is not a
nicety here, it is the contract. SQLite in WAL mode provides it; the
alternatives do not.

- **redb** takes an OS lock at `Database::open` and hands the second process
  `DatabaseError::DatabaseAlreadyOpen`. It *fails* where we need it to *queue*.
  Usable only behind our own advisory lock with open-per-operation.
- **turso** - SQLite rewritten in Rust, so the SQL and the file format would
  both survive untouched - lists "Multi-process WAL coordination via the
  `.tshm` sidecar" under its **experimental** features. The single property we
  depend on is its least-proven one.

Worth noting what would have gone wrong quietly: `main.rs` opens the store with
`memory::open(state_dir).ok()?`, so a lock error would be swallowed and
`SessionStart` would simply inject nothing, with nothing anywhere saying so.

### What oh-my-claudecode's wiki had that memory did not

Worth reading before assuming a skill is superseded - this one nearly was.
Its `wiki` is not just markdown files: three lifecycle hooks, a `wiki_lint`
health check (stale, orphaned, oversized, contradictory pages) and a weighted
query. Two of those ideas were real gaps here and were ported onto memory:

- **Hygiene.** `memory_review` reports stale records, duplicate titles,
  oversized entries and the injection budget; `memory_forget` acts on them.
  Without it a memory only grows, and every session pays for the rot.
  Deliberately no "orphan" check: nothing here creates relations automatically,
  so it would flag everything.
- **Surviving compaction.** `PreCompact` now injects memory as well as notes,
  and asks for anything learned to be recorded *before* the context goes.
  Auto-capturing instead would fill memory with noise - a hook cannot judge
  what mattered, so it asks.

The `wiki` skill itself became Wikipedia lookup (`wiki_search`, `wiki_read`),
which is what the name should have meant: world knowledge, against the
MediaWiki API, checked on live responses including what a missing article looks
like (a `-1` page id, not an error).

## Traps

- **stdout is the protocol** for hooks, the MCP transport and the status line.
  Launchers send diagnostics and the whole cargo build to stderr.
- **Exec form breaks the launcher.** `args` in `hooks.json` skips the shell, so
  PATHEXT never maps `bin/omh` to `omh.cmd`. Use shell form. cmd.exe
  resolves the extensionless path even with forward slashes (verified).
- **The POSIX launcher also runs on Windows.** Claude Code's Bash tool is
  git-bash (`uname -s` = `MSYS_NT-*` / `MINGW64_NT-*`); unmapped, that became
  triple `x86_64-unknown` and missed the prebuilt binary. Mapped now, `.exe`
  suffix included; verified with `sh -x`.
- **`CLAUDE_PLUGIN_ROOT` is replaced on update; `CLAUDE_PLUGIN_DATA` is not.**
- **No `.mcp.json` at the repository root.** Claude Code also reads it as
  project config, where `${CLAUDE_PLUGIN_ROOT}` is undefined: the server starts
  twice and the project copy dies with `CONNECTION_CLOSED`.
- **`claude plugin details` reports `MCP servers (0)`** while the server runs -
  it seems to count only a default `.mcp.json`. Trust a live session.
- **`.gitattributes` pins `bin/omh` to LF.** With CRLF its shebang becomes
  `#!/bin/sh\r` and every hook on macOS/Linux fails to start.
- **A hook must never fail loudly;** exit 2 is only for a deliberate refusal.
- **To *end* a continuation, emit nothing.** Explaining the stop through
  `additionalContext` would continue the very session being ended; the reason
  goes to stderr, which reaches the hook log.
  Crate-level traps (lock, rename, `extra` fields, regex fail-open) are in the
  crate notes.
- **Checking exit codes through a pipe needs `PIPESTATUS`.** `cargo ... | tail`
  reports tail's success; a failing clippy once looked green that way.
- **Never prove ownership with a substring.** `is_ours` recognised the status
  line by `command.contains("harness")`, so renaming the binary to `omh` quietly
  disconnected `uninstall` from what `install` had written. Its own test caught
  it. Prove ownership with a stamp we wrote, or by asking whoever owns the thing.
- **`Command::output()` waits for EOF, not for exit.** A CLI that leaves a
  background process holding the write end of the pipe hangs the caller after
  the command itself has finished. Hit with zellij, then again with the plugin
  managers. Redirect to temp *files* instead - a file has no such end.
- **A host updates by version number, not by commit.** `claude plugin update`
  answers "already at the latest version" for a plugin whose manifest still says
  `0.1.0`, however many commits have landed under it - and the installed copy
  goes on running the previous binary, hooks and MCP server included, with
  nothing saying so. Eleven commits were invisible that way. Bump the version in
  `Cargo.toml` (the manifests are generated from it), then
  `claude plugin marketplace update` and `claude plugin update`. `omh doctor`
  says when the installed copies are all older than the binary answering.
- **Our stdout can leave with a child and never come back.** `CreateProcess`
  with `bInheritHandles = TRUE` - how Rust spawns - hands a child *every*
  inheritable handle, not only the three in `STARTUPINFO`. A child that leaves a
  background process running passes ours on, and the stream never ends for
  whoever is reading it. Sealed once at startup in `handles::seal_std_handles`;
  redirecting the child's own stdio does not help, and neither does
  `DETACHED_PROCESS` - both were tried and measured.
- **Bound every call into someone else's CLI.** `codex plugin list` contacts a
  remote catalog and takes about ten seconds; unbounded, `status` could block
  forever on a service we do not run.
- **A verdict in the wrong dialect is worse than no verdict.** Cursor documents
  that a permission hook answering with JSON it cannot parse *blocks the
  action* - a Claude-shaped answer there refuses every tool call, and looks like
  the guard having gone mad.
- **Codex pins hooks by hash at a positional address**
  (`<file>:<event>:<group>:<hook>` in `[hooks.state]`). Editing its hooks file
  re-points somebody else's trust entry at a different hook. Do not write it;
  install the plugin and let Codex manage its own file.
- **GUI hosts (`Antigravity`, `Cursor`, `VS Code`, `Windsurf`) start MCP servers
  in the application binary directory**, not in the workspace root. Every
  project-scoped MCP tool therefore accepts `working_directory`, `HarnessServer`
  stores `project_dir` explicitly (rather than deriving `state_dir.parent()`,
  which breaks when `OMH_STATE_DIR` is set), and `docs/mcp_hints.md` instructs
  agents in GUI IDEs to pass `working_directory`.
- **Locked Windows binaries during rebuild/install.** Running `omh mcp` servers
  and status-line processes hold `omh.exe` open on Windows. Both `install::sync_binary_to`
  and `bootstrap.py`'s `ship()` rename a locked binary aside to `.old` (or
  `.old<pid>` when `.old` is still held by an earlier daemon) before placing the
  new binary, keeping all 8 local copies (`target/release`, `bin/<triple>`,
  `~/.omh/bin/<triple>`, `~/.cargo/bin`, `~/.claude/plugins/data/...`,
  `~/.claude/plugins/marketplaces/...`, `~/.claude/plugins/cache/...`, and
  `~/.codex/plugins/cache/...`, re-synced after `mcp_setup::cli::run` on
  `omh install`) byte-identical.

## Configuration (`.omh/`)

| File | Purpose |
|---|---|
| `notes.md`, `notes.lock` | Free-form notes injected at session start, periodic refreshes, and before compaction |
| `continue.md` | While present, `Stop` re-injects it (continuation mode, bounded by `continuation.max_iterations`) |
| `config.json`, `config.lock` | `keywords`, `guards` / `extra_guards`, `protected_paths` / `extra_protected_paths`, `forbidden_tools` / `extra_forbidden_tools`, `pinned_files`, `content_guards`, `hud`, `continuation`, `ask` |
| `state.json`, `state.lock` | Locked hook state across up to 16 concurrent sessions (`State::sessions` LRU); not hand-edited |
| `leases.json`, `leases.lock` | Multi-agent TTL and permanent `"user"` file-ownership leases |
| `hook-events.jsonl`, `events.lock` | Bounded 64-entry ring-buffer of hook denials, `Stop` blocks, panics, and slow hooks (`omh hook log`) |
| `state/<mode>-state.json`, `modes.lock` | Per-mode workflow state (shared or under `state/sessions/<id>/`) |
| `memory.db` | Project SQLite memory (`mem-rs`), federated read-only with `~/.filesystem-mcp-rs/memory2.db` |
| `graph-runs/`, `ultragoal/`, `artifacts/ask/` | Durable DAG journals, multi-story plans/ledgers, and saved `omh ask` responses |
| `capture/` | Raw events from the diagnostic `capture` role |

## Installing

1. **One session, nothing written** - used by every live check:
   `claude --plugin-dir <path to your oh-my-harness checkout>`
2. **From the remote** (preferred - settings record the repo, not a path):
   ```
   claude plugin marketplace add ssoj13/oh-my-harness --scope project
   claude plugin install oh-my-harness@oh-my-harness --scope project -y
   ```
   Verified against the private repo: the clone goes over SSH, and the committed
   binary runs without a build.
3. **From a local directory:** `marketplace add <absolute path>`; a bare `.` is
   rejected, and the path is stored absolute, so `.claude/` is gitignored.

Installed from a marketplace, oh-my-harness runs from Claude Code's clone, not
this checkout: edits need a push plus
`claude plugin marketplace update oh-my-harness`. Iterate with `--plugin-dir`.

- `plugin uninstall` refuses while enabled at project scope; removing the
  marketplace disables it, or `claude plugin disable ... --scope local`.
- Project scope is project scope: a session started elsewhere does not see
  the plugin, which is not an install failure.

**Other hosts.** This used to say that no other agent reads `.claude-plugin/`.
That is no longer true and the correction matters: Codex reads Claude Code
plugin repositories directly, and Cursor reads the Agent Plugins manifest at the
repository root. `omh install` covers all of it - the plugin channel for the
two hosts that use a plugin manager (Claude Code, Codex), a plain MCP entry plus
linked skills for the other twenty-five (including Antigravity and Cursor).
See the decision above, and the host table in [README.md](README.md) for what
each one actually gets.

The MCP server needs none of it: it is a plain stdio server that finds `.omh/`
through `CLAUDE_PROJECT_DIR` or its working directory, and it was verified to
run with every `CLAUDE_*` variable unset.

## Verification

```
python bootstrap.py t        cargo tests + the bash suites under skills/
python bootstrap.py c        fmt + clippy + cargo doc (--document-private-items, -D warnings) + manifest sync + omh hook test (22 checks) + claude/agy plugin validate
python bootstrap.py b        build --release AND ship it into bin/<triple>/ + all local mirrors
```

The script exists because three of those are easy to forget and silent when
missed: the committed binary is what a cloned plugin runs, `cargo test` does not
touch the bash suites, and plugin validation lives outside cargo. The raw
commands still work if you prefer them.

Live checks run in child sessions so they cannot disturb the working one:
`claude -p "<prompt>" --plugin-dir <checkout> --settings <file with permissions.allow>`.
MCP tools need `mcp__plugin_oh-my-harness_omh__*` allowed.

## Outstanding work

In [PLAN.md](PLAN.md). Keep it the only list: this file records what is true
about the project, the plan records what is left to do.

For orientation: the runtime is `omh`, enforces `#![warn(missing_docs)]` across
both crates, installs across twenty-seven coding agents (including Antigravity
`hooks.json` gated by the 22-check `omh hook test` interlock), ships 45 harness
skills with Codex `openai.yaml` metadata, isolates concurrent IDE windows via
`State::sessions` and TTL file leases (`omh lease` / `lease_*`), and federates
read-only workspace memory from `filesystem-mcp-rs`. What remains open in
[PLAN.md](PLAN.md): interactive `TaskCreated`/`TaskCompleted` HUD capture (0.3),
end-to-end smoke runs across every prompt-only skill (0.4), live hook
verification inside Cursor, and cutting the first tagged release via CI (4.1).
Historical audit notes live under [docs/audits/](docs/audits/).

## Changelog

Moved to [CHANGELOG.md](CHANGELOG.md). One journal: this file records what is
*true* about the project, the changelog what happened to it, and PLAN.md what is
left. Keeping a second history here is how two of them start disagreeing.

## Reference: oh-my-claudecode, for scale

| Layer | Size |
|---|---|
| `src/**/*.ts` | 193k lines / 595 files |
| `scripts/*.mjs` (hooks) | 20k lines / 59 files |
| `skills` + `agents` + `commands` | 12.8k lines of markdown |

Most of the value is the markdown layer, which is language-agnostic; the
runtime is what gets reimplemented.
