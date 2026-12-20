# oh-my-harness

A [Claude Code](https://code.claude.com) plugin whose runtime is a single native
Rust binary instead of a folder of Node scripts - and which also installs into
Antigravity, Codex, Cursor and twenty-three other agents.

It carries the full component set of
[oh-my-claudecode](https://github.com/Yeachan-Heo/oh-my-claudecode) - skills,
agents and commands - and reimplements the part that actually executes: hooks,
status line and MCP server.

## Why a native runtime

A Claude Code hook is just a process: the event arrives as JSON on stdin, the
verdict leaves as JSON on stdout, and exit code 2 blocks the action. Nothing
about that is JavaScript-specific. It matters because `PreToolUse` and
`PostToolUse` fire on every tool call, and the status line on every frame, so
the cost that dominates is starting a process - not what the process computes.

- **One binary, dispatched by subcommand** - not one script per event.
- **No Node dependency.** Release binaries ship via GitHub Releases (and
  launchers build once with cargo if no local binary is present).
- **Fails safe.** A hook that cannot read its input stays silent and exits 0,
  so a broken hook never takes the session down. Exit 2 is reserved for a
  deliberate refusal.

## What it does

### Hooks

| Event | Behaviour |
|---|---|
| `SessionStart` | Injects `.omh/notes.md`, workspace + `filesystem-mcp-rs` federated memories, active sibling/user file leases, and recently edited files on resume |
| `UserPromptSubmit` | Injects context for keywords you define |
| `PreToolUse` | Refuses irreversible commands (`git reset`, `git checkout --`, `git restore`, `git clean -f`, `git stash drop/clear`, `git branch -D`, force push, `rm -rf /`, killing `bun`, WSL `System32\bash.exe`), forbidden tools (`extract_symbols`), protected/pinned files, and sibling file-lease conflicts — through Bash **and** MCP tools |
| `PostToolUse` | Tracks edited files and per-session tool/skill counts |
| `PostToolUseFailure` | Speaks up when the same call fails the same way three times running |
| `Stop` | Keeps working while a workflow mode is active or `.omh/continue.md` exists, up to a capped number of iterations |
| `PreCompact` | Restates notes, federated workspace memories, active sibling/user file leases, continuation, and edited files before compaction |
| `SubagentStart` / `SubagentStop` | Tracks running teammates for the status line |
| `SessionEnd` | Releases the session's TTL file leases and clears state that should not outlive the session |

The guard reads the command as the host actually sends it. A tool that passes
`{"command": "git", "args": ["reset", "--hard"]}` instead of one string is
folded back together before matching, because the split form used to walk
straight past.

### Status line

```
Opus 5 · medium · think │ oh-my-harness ▸ main ▸ crates/harness-cli │ ▕██████░░░░▏ 589k / 1M · 410k free │ 5h 0% 4h21m · wk 32% 6h41m │ +1535 -28 · up 1d4h · T:199 A:1
```

Read left to right, most urgent first: **what you are talking to**, **where you
are**, **how much room is left**, **how long until you are cut off**, **what has
been done**, and anything **wrong**. Those are the groups, separated by the
heavier bar; facts inside a group are separated by a dot.

Colour carries exactly two meanings. An accent - the model, the project, the
branch - answers *where am I*, and never changes colour, so a glance finds it in
the same place every time. The green-yellow-red ramp answers *how much is left*
and is used only for things that can run out: context, rate limits, a failure
streak. Everything else is dim.

**A segment appears only when it says something.** The directory shows up when
it is not the project root, and not when it would merely repeat the project name
beside it. The prompt cache is silent while it is doing its job and speaks when
it is about to go cold or is already missing often. At 80% context a second line
suggests `/compact`.

**The context gauge counts tokens, not just percent.** 41% free of a 200k window
and of a 1M window are different situations, and a bare percentage cannot tell
you which one you are in.

**Cost is off by default.** Claude Code reports what the session would have cost
at API rates whether or not anybody is paying it - there is no field
distinguishing a subscription from an API key - so on a subscription it answers
a question nobody asked, while the rate-limit windows answer the one they did.
The line shows lines changed instead. Turn the figure on with
`"hud": { "cost": true }`.

**Four sizes**, because a panel is worth screen only when it earns it:

```
omh hud size          small -> medium -> large -> huge -> small
omh hud size huge     straight to one
```

From inside a session the same thing is the `hud_size` MCP tool, which is what
`/oh-my-harness:hud` uses - there is no keyboard shortcut and there cannot be,
because Claude Code keybindings map to a fixed set of built-in actions and none
of them runs a command.

`small` is a single row of what you cannot work without - context and anything
wrong. `medium` is one row with everything. `large` is two rows, `huge` three,
each group given its own. The change takes effect on the next frame: the line
re-reads its config every time it renders. It is a command rather than a
keystroke because Claude Code keybindings map to a fixed set of built-in
actions and cannot run one.

**The path can be a URL.** With `"hud": { "path": "url" }` the first group
becomes the address of the directory you are in, on the branch you are on:

```
https://github.com/ssoj13/oh-my-harness/tree/main/crates/harness-cli
```

Every part of it comes from what Claude Code reports - host, owner, repository -
plus the branch, so it is the real address rather than a guess. Most terminals
make it clickable. `"path"` also takes `"full"` (the default), `"short"` (the
last two components) and `"name"` (the project name alone).

It reads the git branch from `.git/HEAD` instead of spawning git. An ASCII mode
exists for terminals without block characters.

Claude Code only. No other host has a status line to register.

### MCP server

34 tools. Under Claude Code they appear as `mcp__plugin_oh-my-harness_omh__*`;
installed directly into another agent, as `mcp__omh__*`.

| Tool | Purpose |
|---|---|
| `guard_check` | Ask whether a command, tool, file edit, or lease would be refused before running it |
| `lease_claim` / `lease_release` / `lease_list` | TTL file-ownership leases (`.omh/leases.json`) enforcing disjoint edits across parallel windows and `/swarm` |
| `note_append` | Record something that must outlive the conversation |
| `recent_files` | What previous sessions edited |
| `state_read` / `state_write` / `state_clear` / `state_list_active` / `state_get_status` | Per-mode state for long-running workflows: how `ralph`, `team` and friends survive across turns, and how cancelling one works |
| `memory_save` / `memory_search` / `memory_forget` / `memory_review` | This project's memory (with read-only federation into `filesystem-mcp-rs`'s `memory2.db`) - see below |
| `wiki_search` / `wiki_read` | Wikipedia, as plain text |
| `ask` | Put a question to another model's CLI and keep the answer |
| `doctor` | Diagnose this installation: paths, versions, config, memory, active modes |
| `status` | Where the runtime is registered across every agent it knows - the same answer `omh status` gives |
| `notify` | Send to Telegram, Discord, Slack or a webhook |
| `hud_size` | Resize the status line panel, or cycle to the next size |
| `teleport` / `worktree_list` / `worktree_remove` | A git worktree per issue, pull request or feature |
| `session_run` / `session_list` / `session_kill` | zellij sessions, for workers running side by side - named per project, so two checkouts cannot share one |
| `ultragoal_*` | A multi-story goal that outlives one session |

Everything a skill can reach, it reaches through MCP. That is not a style
choice: `bin/` is not on the Bash tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset
there, so a skill cannot run the binary at all. Each feature is therefore
reachable twice - as a CLI subcommand and as an MCP tool - over one
implementation in `harness-core`.

`install` and `uninstall` are the deliberate exception. They rewrite *other
programs'* configuration files, which is not something an agent should be able
to do to itself mid-conversation; they stay CLI-only. `status`, which only
reports what those two did, is a tool - it is how an agent inside Codex or
Cursor can tell whether it is installed there at all.

### Memory

What one session learns, the next one should not have to rediscover.
`memory_save` records a typed entry - a fact, a decision and its reasoning, an
episode - and `memory_search` finds it later.

```
memory_save(item_type="decision", title="SQLite for memory",
            text="Chose SQLite over flat files: search and scoping are needed.")
```

Records carry a visibility level. `workspace` ones - the default - are injected
at the start of every future session in this project and again before a
compaction, so put there what the next session must know without asking;
`session` and `topic` ones are found on purpose with `memory_search`.

A memory nobody prunes stops being worth reading, so it can be kept:
`memory_review` reports records nothing has touched in months, duplicate titles,
entries too long to inject, and what every session now pays to load the
workspace level; `memory_forget` removes what that turns up. Forgetting is soft -
the record stops answering, the row stays, so what was once believed can still
be audited.

The store is [mem-rs](https://github.com/ssoj13/mem-rs), a crate rather than a
fourth implementation, and the database is `.omh/memory.db` - one writable
memory per project. On reads (`SessionStart`, `PreCompact`, and
`memory_search`), `omh` also federates read-only `workspace`-visible entries
from `filesystem-mcp-rs`'s SQLite database (`~/.filesystem-mcp-rs/memory2.db`
or `$FS_MCP_MEMORY_DB`) matching the repository path or basename, so durable
ADRs and traps written through `filesystem-mcp-rs` arrive automatically without
cross-process write contention.

### Wikipedia

`wiki_search` finds articles, `wiki_read` returns one as plain text - the lead
section by default, the whole thing on request, in any language edition. World
knowledge, deliberately separate from the project memory above.

### Asking another model

```
omh ask codex --agent-prompt critic "Is there a simpler way to do this?"
```

Routes a prompt to `claude`, `codex`, `gemini`, `antigravity` (`agy`), `grok` or
`cursor-agent`, each with the command line that CLI actually needs, and saves
the answer under `.omh/artifacts/ask/`. Used by the `ask` skill and by the
optional external reviewer in `plan` and `ralph`.

**Every provider but Claude is off by default.** They have to be invoked with
their approval prompts bypassed - the only way a CLI answers with no terminal
attached - which means the invoked agent can use its tools unattended. Turn it
on deliberately:

```json
{ "ask": { "enabled": true } }
```

### Skills, agents, commands

45 skills and 19 agents - 44 from oh-my-claudecode and one written here -
adapted to oh-my-harness's namespace and state directory. Most are plain
prompts and work as they are; those that needed a runtime now have one.
Two commands remain - the other nineteen were empty dispatchers to same-named
skills, and one of them with an empty `description` stopped the whole commands
directory from loading.
[skills/AGENTS.md](skills/AGENTS.md) lists exactly which skill does what.

## Hosts

The plugin format has stopped being Claude Code's alone, so this runs in more
than one place - but not identically everywhere, and the differences are worth
knowing before you install.

| Host | How it arrives | Hooks | Skills | MCP | Status line | Verified |
|---|---|---|---|---|---|---|
| Claude Code | plugin | yes | yes (plugin + `~/.claude/skills`) | yes | yes | yes |
| Codex | plugin (it reads Claude Code plugin repositories) | yes | yes (plugin + `~/.codex/skills`) | yes | - | yes |
| Antigravity (`agy`) | `omh install` (`mcp_config.json` + `~/.gemini/config/hooks.json` + skills) or native plugin (`plugin.json` / `hooks.json`) | yes (`~/.gemini/config/hooks.json` or `.agents/hooks.json`, `--dialect antigravity`) | yes (`~/.gemini/.../skills`) | yes | - | yes |
| Cursor | MCP entry + global skill links (+ `.cursor-plugin/` manifest) | yes (via plugin) | yes (`~/.cursor/skills`) | yes | - | yes (MCP + skills) |
| 23 others | MCP entry (+ `~/.agents/skills`) | - | yes (`~/.agents/skills`) | yes | - | per agent |

**Why the plugin channel wins where it exists.** An MCP entry registers a
server and nothing else. A plugin brings the hooks with it, and the hooks are
what make the guard a *refusal* rather than a tool the model may forget to call.
So on a host with a plugin manager, `omh install` hands over the whole plugin
and does **not** also write an MCP entry - writing both would register the same
server twice and show the model every tool twice.

**Why hooks are declared per host dialect.** The Agent Plugins 1.0 standard covers skills
and MCP servers and deliberately leaves hooks out until the formats converge.
Claude Code, Cursor and Antigravity disagree on event names, on the entry shape, and on the
verdict a hook writes back - Cursor documents that a permission hook answering
in a shape it cannot parse **blocks the action**, and Antigravity unmarshals
`protojson` on exit 0. Each host therefore gets its own hooks file (`hooks/hooks.json`,
`hooks/hooks-cursor.json`, and root `hooks.json`), carrying `--dialect`, decided
when the file is generated rather than guessed from environment variables at run time.

**What is not portable.** The status line is Claude Code's alone. So are agents
and commands - like hooks, they are outside the v1 standard.

## Install

### Claude Code

The repository is its own marketplace:

```
claude plugin marketplace add ssoj13/oh-my-harness
claude plugin install oh-my-harness@oh-my-harness
```

Add `--scope project` to both to install for one project only. To try it for a
single session without installing anything:

```
claude --plugin-dir <path to this repository>
```

### Everywhere else

```
omh install                    # register in every detected agent (--skills none by default)
omh install --skills all       # also materialize all 45 bundled skills into user skill directories
omh install --client codex     # just one; repeat the flag for several
omh status                     # where it is registered
omh uninstall
```

`status` asks each host rather than guessing from a file, so a plugin manager
that cannot be reached reports **not detected** - never "not installed", which
would turn a slow network into a confident wrong answer. Every such call is time
limited, generously (45s to ask, 10 minutes to install, since that clones a
repository), because a diagnostic must be bounded even when someone else's
service is not.

Twenty-seven agents are known - Antigravity, Claude Code and Desktop, Codex,
Grok, Gemini CLI, Qwen Code, GitHub Copilot CLI, Mistral Vibe, OpenCode, Kilo
CLI, Augment Code, Amazon Q, Amp, Crush, Cursor, VS Code, Zed, Windsurf, Trae,
Kiro, JetBrains Junie, Cline, Roo Code, Kilo Code, Continue, Warp - each with
its own config file, dialect and context file. An agent you do
not have is skipped, never created. The matrix itself lives in
[mcp-setup-rs](https://github.com/ssoj13/mcp-setup-rs), shared with the other
MCP servers in this family.

Installs are precise, not hopeful: every entry carries an install id, a manifest
is kept under `~/.mcp-setup/manifests/`, the config file is backed up before
being touched, and `uninstall` removes only what proves to be ours - a
hand-written entry under the same key is reported as a conflict, never silently
replaced. The binary is mirrored into `~/.omh/bin/<triple>/` first, because the
copy inside the plugin lives under a version-pinned path that the next plugin
update replaces.

### Status line

A plugin cannot register a status line on its own, so it is enabled once, from
inside a session:

```
/oh-my-harness:hud install
```

or directly:

```
omh hud install --scope user --data <plugin data dir>
omh hud uninstall --scope user
```

`install` copies the binary into the plugin's data directory - which survives
plugin updates, unlike the versioned install path - saves your current
`statusLine`, and points `statusLine` at the copy. `uninstall` puts the old one
back. Restart Claude Code after either.

## Command line

One binary. Every subcommand except `hook`, `hud` and `mcp` is also an MCP tool,
which is how a skill reaches it.

| Command | What it does |
|---|---|
| `omh hook <role>` | Handle one hook event (`--dialect claude\|cursor\|antigravity`), inspect `.omh/hook-events.jsonl` via `omh hook log [--clear]`, run `omh hook test` (22-check subprocess contract verifier), or disarm/re-arm hooks immediately via `omh hook disable\|enable` |
| `omh lease claim\|release\|list` | Claim, release, or list TTL/permanent file-ownership leases across parallel windows and `/swarm` |
| `omh hud [install\|uninstall\|size\|compact]` | Render the status line, manage its registration, or change its size/compaction thresholds |
| `omh mcp` | Serve over MCP on stdio. Started by the client, not by you |
| `omh install\|uninstall\|status` | Register this runtime in coding agents |
| `omh doctor` | What the runtime can see: paths, versions, config, memory, modes |
| `omh ask <provider>` | Put a prompt to another model's CLI |
| `omh graph run\|validate` | A deterministic DAG pipeline that survives being killed |
| `omh session create\|run\|list\|kill\|delete` | zellij sessions for workers side by side |
| `omh teleport <ref>` | A git worktree per issue, pull request or feature |
| `omh ultragoal <action>` | A multi-story goal that outlives one session |
| `omh notify <title>` | Send to the configured channels, or test them |

## Configuration

Everything lives in the project's `.omh/` directory, which belongs in
`.gitignore`.

Set **`OMH_STATE_DIR`** to keep it elsewhere instead, at
`<OMH_STATE_DIR>/<project>-<digest>`. Every git worktree of the same repository
then shares one state directory, which is what you want once `teleport` starts
making a worktree per task: notes and memory describe the project, not the
checkout, and a worktree's `.omh/` would otherwise be deleted along with it.
The repository is identified through `git rev-parse --git-common-dir`, so this
costs one git call - and only when the variable is set.

| File | Purpose |
|---|---|
| `notes.md` | Free-form notes injected at session start |
| `continue.md` | While it exists, the session keeps going; delete it to stop |
| | A workflow mode with `active: true` does the same, and takes precedence |
| | Both bounded - by the mode's `max_iterations`, else `continuation.max_iterations` (default 50). Claude Code does not stop such a loop by itself |
| `config.json` | Keywords, guards and status line options (optional) |
| `state.json` | Written by the hooks (isolated counters across up to 16 concurrent sessions); not hand-edited |
| `leases.json` | Active multi-agent TTL and permanent user file-ownership leases |
| `hook-events.jsonl` | Bounded 64-entry ring-buffer of recent hook denials, stop-blocks, panics, and slow hooks |
| `state/<mode>-state.json` | Per-mode workflow state, shared or under `state/sessions/<id>/` |
| `artifacts/ask/` | Answers from `omh ask` |
| `graph-runs/<run>/` | A graph's journal, projection and fingerprint |
| `ultragoal/` | Durable multi-story plans and their ledgers |
| `memory.db` | This project's memory (SQLite); written through `memory_save` |

```json
{
  "keywords": [
    { "pattern": "\\bdeploy\\b", "context": "Deploys go through staging first." }
  ],
  "extra_guards": [
    { "pattern": "\\bterraform\\s+destroy\\b", "reason": "Ask before destroying infrastructure." }
  ],
  "hud": { "ascii": false, "cost": false, "size": "large", "path": "full" },
  "continuation": { "max_iterations": 50 },
  "ask": { "enabled": false }
}
```

Patterns are case-insensitive regexes. `extra_guards` and `extra_protected_paths`
**extend** the built-in defaults; setting `guards` **replaces** the base list
(and an explicit `[]` turns built-in guarding off). Likewise,
`forbidden_tools: []` turns off the default `extract_symbols` tool guard if you
do not need it. An invalid pattern is ignored rather than treated as a match, so
a typo cannot block every command.

Note that the default command guards are opinionated safety rails: in addition
to destructive git commands and `rm -rf /`, they also block killing `bun`
processes and invoking WSL's `System32\bash.exe`. Override `"guards"` in
`.omh/config.json` if those rules do not fit your workflow.

## Layout

```
bootstrap.py           build, test, check, regenerate - start here

.claude-plugin/        Claude Code manifests; Codex reads these too
.cursor-plugin/        Cursor's own manifest
plugin.json  mcp.json  Agent Plugins 1.0 - the portable pair
mcp_config.json        Antigravity native plugin MCP config
mcp-servers.json       MCP config for Claude Code (deliberately not .mcp.json)
hooks.json             Antigravity root hooks (`--dialect antigravity`)
hooks/hooks.json       Claude Code dialect; every entry calls bin/omh with a role
hooks/hooks-cursor.json  the same hooks in Cursor's dialect

bin/omh[.cmd]          launchers: local/cached binary, then cargo build
bin/<target>/          local release binary (gitignored; CI builds releases)
crates/harness-core    hook I/O contract, config, state, paths, dialects
crates/harness-cli     the `omh` binary
skills/ agents/ commands/
```

**The ten manifests are generated**, not written. One definition in
`crates/harness-cli/src/manifest.rs` produces all of them, and a test fails when
a committed copy drifts. Editing one by hand will be reverted by the next
regeneration - edit the definition instead.

## Development

```
python bootstrap.py b     build --release, ship into bin/<triple>/, and sync local mirrors
python bootstrap.py t     cargo tests + the bash suites under skills/
python bootstrap.py c     fmt + clippy + cargo doc + manifest sync + omh hook test + plugin validate
python bootstrap.py m     regenerate the manifests
python bootstrap.py i     omh install across detected coding agents + skills
python bootstrap.py s     omh status + omh doctor
```

Stdlib-only Python, no install step. `python bootstrap.py h` lists the rest.

Two traps it exists to close. A source checkout has no prebuilt binary under
`bin/<triple>/` until `python bootstrap.py b` runs (or a release artifact is
installed) - so a plain `cargo build` does not update the binary launchers and
local mirrors look for; `b` does both. And `cargo test` will not run the bash
suites under `skills/`, nor validate the plugin; `t` and `c` do.

Installed from the marketplace, the plugin runs from Claude Code's clone, not
from your checkout: local edits take effect after a push and
`claude plugin marketplace update oh-my-harness`. Use `--plugin-dir` while
iterating.

[CHANGELOG.md](CHANGELOG.md) records what changed and what it cost to find out.
[AGENTS.md](AGENTS.md) holds the working notes: the hook event schema verified
against real payloads (the published reference gets two field names wrong),
design decisions with their reasoning, and the traps already hit.
[DIAGRAMS.md](DIAGRAMS.md) has the same dataflows as mermaid.

## Status

Done: all hook events, status line with install, MCP server with 34 tools (all
project-scoped tools accepting `working_directory` for GUI IDEs), the ported
component set (45 harness skills, 19 agents, 2 commands), `graph`, `session`,
`teleport`, `ultragoal` and `notify`, installation into twenty-seven agents
(including native Antigravity/`agy` hooks, MCP, and `omh ask antigravity`),
and the plugin channel for Claude Code and Codex.

Verified on a live Codex: `codex plugin add` installs this repository, the
binary runs cleanly once built/installed, and the plugin reports as
`installed, enabled`.

Not yet: `.github/workflows/release.yml` builds binaries for Linux x64, macOS
arm64/x64, and Windows x64 on `v*` tags (source checkouts build with cargo on
first run or `python bootstrap.py b`). Cursor is written for but unverified -
its manifest and hooks file exist, and the event names and verdict shape come
from its documentation, but nothing has run against a live Cursor.

[PLAN.md](PLAN.md) has the full list in the order it should be built.

## License

MIT. `skills/`, `agents/` and `commands/` derive from oh-my-claudecode, also
MIT; see [LICENSE](LICENSE).
