# oh-my-harness

[![CI](https://github.com/ssoj13/oh-my-harness/actions/workflows/ci.yml/badge.svg)](https://github.com/ssoj13/oh-my-harness/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/ssoj13/oh-my-harness)](https://github.com/ssoj13/oh-my-harness/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**A unified native Rust add-on for AI coding agents — hooks, MCP tools, skills, and a status line in one binary.**

## Why this exists

I used [oh-my-claudecode](https://github.com/Yeachan-Heo/oh-my-claudecode) for a long time and loved its workflow commands and skills, but wanted the exact same toolkit everywhere I code — not just Claude Code, but also **Codex**, **Antigravity**, **Grok Build**, **Cursor**, and other agents.

`oh-my-harness` is an attempt to build that unified add-on: it keeps the core workflow layer (45 skills, 19 agents, 2 commands) and reimplements the runtime as a single compiled Rust binary (`omh`) with no Node.js dependency.

```text
Opus 5 · medium · think │ oh-my-harness ▸ main ▸ crates/harness-cli │ ▕██████░░░░▏ 589k / 1M · 410k free │ 5h 0% 4h21m · wk 32% 6h41m │ +1535 -28 · up 1d4h · T:199 A:1
```

## Highlights

- **Fast, fail-safe hooks:** one compiled binary dispatches `claude`, `cursor`, and `antigravity` hook dialects; broken inputs exit cleanly instead of wedging a session (`omh hook test` checks 22 contracts).
- **Guard rails & file leases:** blocks destructive git commands, protected harness configs, SHA-256 pinned files, and sibling-agent lease conflicts across both shell and MCP tools.
- **34-tool MCP server:** project notes, SQLite memory ([`mem-rs`](https://github.com/ssoj13/mem-rs)), workflow state, multi-model `ask`, DAG `graph`, worktrees (`teleport`), zellij sessions, Wikipedia lookup, notifications, and diagnostics.
- **27-agent installer:** registers MCP entries (and native plugins for Claude Code / Codex) with install-id ownership markers, backups, and clean uninstall via [`mcp-setup-rs`](https://github.com/ssoj13/mcp-setup-rs).
- **Status line (`omh hud`):** four panel sizes (`small` / `medium` / `large` / `huge`), token-aware context gauge, rate-limit windows, cache warnings, and clickable git URLs (Claude Code).

## Quick start

### Option 1: Plugin install (zero setup — auto-downloads binary)

On first run, the `bin/omh` launcher automatically downloads the matching release archive from GitHub Releases, verifies it against `SHA256SUMS.txt`, and caches it in `PLUGIN_DATA` / `~/.omh/bin/<triple>/` — no Rust or Node.js required.

**Claude Code:**

```sh
claude plugin marketplace add ssoj13/oh-my-harness
claude plugin install oh-my-harness@oh-my-harness
```

Optional — enable the status line inside a session:

```text
/oh-my-harness:hud install
```

Set `OMH_NO_DOWNLOAD=1` to disable automatic release downloads (falls back to a local build via `cargo` if available).

### Option 2: Prebuilt binary (Grok Build, Antigravity, Cursor, and other agents)

Download the archive for your platform from [GitHub Releases](https://github.com/ssoj13/oh-my-harness/releases/latest) (`SHA256SUMS.txt` included), extract `omh` onto your `PATH`, and run:

| Platform | Asset |
|---|---|
| Linux x64 | `omh-x86_64-unknown-linux-gnu.tar.gz` |
| macOS arm64 | `omh-aarch64-apple-darwin.tar.gz` |
| macOS x64 | `omh-x86_64-apple-darwin.tar.gz` |
| Windows x64 | `omh-x86_64-pc-windows-msvc.zip` |

```sh
omh install                 # register in every detected agent (--skills none)
omh install --skills all    # also copy all 45 bundled skills into user dirs
omh install --client grok   # target specific host(s)
omh status                  # inspect registrations
```

### Option 3: Build from source

Requires Rust (edition 2024), a C compiler (for bundled SQLite), and Python 3:

```sh
git clone https://github.com/ssoj13/oh-my-harness.git
cd oh-my-harness
python bootstrap.py b       # build release binary into bin/<triple>/
python bootstrap.py i       # run `omh install`
```

## Supported hosts

| Host | Delivery | Hooks | Skills | MCP | Status line |
|---|---|:-:|:-:|:-:|:-:|
| Claude Code | Plugin | ✅ | ✅ | ✅ | ✅ |
| Codex | Plugin | ✅ | ✅ | ✅ | — |
| Antigravity (`agy`) | `omh install` / plugin | ✅ | ✅ | ✅ | — |
| Cursor | `omh install` / plugin | via plugin* | ✅ | ✅ | — |
| Grok Build & 22 others | `omh install` | — | ✅ | ✅ | — |

<sub>* Cursor manifest and hook dialect are implemented from docs, not yet verified against a live Cursor session. Full list of 27 hosts: [`mcp-setup-rs`](https://github.com/ssoj13/mcp-setup-rs#supported-clients).</sub>

## CLI reference

Most commands are also exposed as MCP tools so skills can call them without `bin/` on `PATH`.

| Command | Description |
|---|---|
| `omh hook <role\|log\|test\|disable\|enable>` | Run a hook (`--dialect claude\|cursor\|antigravity`), inspect event log, run 22-check selftest, or disarm hooks |
| `omh hud [install\|uninstall\|size\|compact]` | Render or configure the Claude Code status line |
| `omh mcp` | Serve 34 tools over MCP stdio |
| `omh install \| uninstall \| status` | Register, remove, or inspect `omh` across 27 coding agents |
| `omh lease claim \| release \| list` | Coordinate TTL or permanent file-ownership leases |
| `omh ask <provider>` | Query `claude`, `codex`, `gemini`, `antigravity`, `grok`, or `cursor` CLI |
| `omh graph run \| validate` | Execute crash-recoverable DAG workflows |
| `omh teleport <ref>` | Manage a git worktree per issue, PR, or feature |
| `omh session create\|run\|list\|kill\|delete` | Manage zellij sessions for parallel workers |
| `omh ultragoal <action>` | Track multi-story goals across sessions |
| `omh notify <title>` | Send notifications (Telegram, Discord, Slack, webhook) |
| `omh doctor [--json]` | Diagnose paths, versions, config, memory, and active modes |

## Configuration

Project state lives in `.omh/` (gitignored). Set `OMH_STATE_DIR` to share one state root across git worktrees.

```json
{
  "keywords": [
    { "pattern": "\\bdeploy\\b", "context": "Deploys go through staging first." }
  ],
  "extra_guards": [
    { "pattern": "\\bterraform\\s+destroy\\b", "reason": "Ask before destroying infrastructure." }
  ],
  "hud": { "ascii": false, "cost": false, "size": "medium", "path": "full" },
  "continuation": { "max_iterations": 50 },
  "ask": { "enabled": false }
}
```

- **Guards:** `extra_guards` / `extra_protected_paths` extend built-in defaults; `guards: []` replaces/disables them (defaults also block killing `bun` and invoking WSL `System32\bash.exe`). `forbidden_tools: []` disables the default `extract_symbols` guard.
- **Memory:** `.omh/memory.db` (SQLite via `mem-rs`). Read-only federation from `filesystem-mcp-rs` (`$FS_MCP_MEMORY_DB` or `~/.filesystem-mcp-rs/memory2.db`) activates automatically if present.
- **External CLIs:** every `omh ask` provider except `claude` is off until `"ask": { "enabled": true }` because unattended CLI calls bypass approval prompts.

## Documentation

| File | Purpose |
|---|---|
| [AGENTS.md](AGENTS.md) | Architecture, verified hook schemas, design decisions, and traps |
| [DIAGRAMS.md](DIAGRAMS.md) | Mermaid diagrams of runtime dataflows |
| [skills/AGENTS.md](skills/AGENTS.md) | Status and provenance of all 45 bundled skills |
| [PLAN.md](PLAN.md) | Remaining roadmap and open verification items |
| [CHANGELOG.md](CHANGELOG.md) | Release history |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Local dev setup, invariants, and PR workflow |
| [SECURITY.md](SECURITY.md) | Vulnerability reporting and trust boundaries |

## License

MIT — see [LICENSE](LICENSE). `skills/`, `agents/`, and `commands/` derive from [oh-my-claudecode](https://github.com/Yeachan-Heo/oh-my-claudecode) (MIT).
