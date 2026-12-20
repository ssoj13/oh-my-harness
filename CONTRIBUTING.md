# Contributing

Thanks for your interest in contributing to `oh-my-harness`.

## Development setup

Requirements:

- Rust toolchain supporting edition 2024 (`rustup update stable`)
- C compiler (required to build `libsqlite3-sys` via `mem-rs`)
- Python 3 (for `bootstrap.py`)
- Optional: `bash` (to run the shell test suites under `skills/`)

```sh
python bootstrap.py b   # build release binary and update local bin/<triple>/
python bootstrap.py t   # run cargo test + bash skill suites
python bootstrap.py c   # fmt, clippy -D warnings, cargo doc, manifests, omh hook test
```

## Key invariants

- **Generated manifests:** Do not hand-edit the 10 manifest/hook files at the repo root, `.claude-plugin/`, `.cursor-plugin/`, or `hooks/`. Edit `crates/harness-cli/src/manifest.rs` and run `python bootstrap.py m`.
- **Single source of truth for guards:** Command/file guards run in `harness-core` and are shared by both hooks (`PreToolUse`) and the `guard_check` MCP tool.
- **Antigravity hook contract:** `PreToolUse` must emit `{"decision":"allow"}` (never `{}`) on allow, and `omh hook test` must pass before shipping changes.
- **Rustdocs:** Public items are gated by `#![warn(missing_docs)]` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.

## Pull requests

1. Keep changes focused and well-scoped.
2. Add or update unit tests for behavioral changes.
3. Run `python bootstrap.py c` and `python bootstrap.py t` before opening a PR.
4. Explain *why* the change is needed and include the exact verification commands you ran.
