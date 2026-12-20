# Changelog

Notable changes to `oh-my-harness`, organized by release.

## 0.1.0 — Initial public release

- **Multi-host native Rust runtime (`omh`):** single compiled binary dispatching
  hooks, status line, MCP server (34 tools), CLI workflows, and multi-agent
  installation — replacing per-event Node scripts with zero Node runtime
  dependency.
- **Three hook dialects (`claude`, `cursor`, `antigravity`):** generated from
  one definition in `crates/harness-cli/src/manifest.rs` across 10 plugin/hook
  manifests, including managed Antigravity `hooks.json` registration gated by
  the 22-check `omh hook test` subprocess verifier and `omh hook disable|enable`
  emergency disarm switch.
- **Hardened guards & multi-window safety:** segment-anchored command guards
  (with shell-wrapper peeling and structured `args` folding), protected paths,
  SHA-256 pinned files, forbidden-tool guards (`extract_symbols`), TTL and
  permanent `"user"` file-ownership leases (`omh lease` / `lease_*`),
  16-session LRU `State::sessions` isolation, and a 64-entry
  `.omh/hook-events.jsonl` anomaly ring-buffer (`omh hook log`).
- **Status line (`omh hud`):** four panel sizes (`small`, `medium`, `large`,
  `huge`), token-aware context gauge, rate-limit windows, cache-miss alerts,
  clickable git-URL path mode, configurable compaction threshold, and safe
  `install`/`uninstall` with backup preservation.
- **Workflow & utility runtimes:** mode-aware bounded `Stop` continuation
  (`ralph`, `autopilot`, `team`, `ralplan`, `ultragoal`) with optional
  `verify_command` Oracle gate, `omh ask` across 6 providers (`claude`, `codex`,
  `gemini`, `antigravity`/`agy`, `grok`, `cursor`), crash-recoverable
  `omh graph` DAG pipelines, `omh teleport` git worktrees, `omh session`
  (zellij), `omh notify`, MediaWiki `wiki_search`/`wiki_read`, and SQLite
  project memory via `mem-rs` (with optional read-only federation from
  `filesystem-mcp-rs`).
- **27-agent installer (`mcp-setup-rs`):** registers MCP entries (and native
  plugins for Claude Code / Codex) with install-id ownership markers, config
  backups, safe uninstall, and `--skills all|none` materialization of the 45
  bundled harness skills (with Codex `agents/openai.yaml` metadata).
- **CI/CD & open-source packaging:** removed committed prebuilt binaries from
  git in favor of GitHub Releases (`release.yml` for Linux x64, macOS arm64/x64,
  and Windows x64 with `SHA256SUMS.txt`), added cross-platform CI (`ci.yml`),
  workspace-wide `#![warn(missing_docs)]` and `cargo doc` gates, HTTPS
  dependencies, and `CONTRIBUTING.md` / `SECURITY.md` / `CODE_OF_CONDUCT.md`.
