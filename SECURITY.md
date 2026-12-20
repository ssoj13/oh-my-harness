# Security Policy

## Reporting a vulnerability

If you discover a security issue (for example, a command/file guard bypass, hook fail-closed denial bug, path traversal, or unintended command execution via `omh ask`), please **do not** open a public issue.

Instead, report it privately via GitHub Security Advisories on this repository with:

- Affected component (hook dialect, guard rule, MCP tool, or CLI subcommand)
- Minimal reproduction input (e.g., stdin event JSON or MCP arguments)
- Expected vs. actual behavior
- Operating system and `omh` version

## Scope notes

- `omh ask` invokes external CLIs with approval prompts bypassed when `ask.enabled` is `true` in `.omh/config.json`. All providers except Claude are disabled by default for this reason.
- Built-in command and file guards are defense-in-depth rails for coding agents, not an OS sandbox.
- Hooks run locally with the permissions of the host coding agent.
