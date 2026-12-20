//! The plugin manifests, generated from one definition.
//!
//! The same plugin has to describe itself to several hosts, and each wants its
//! own file: `.claude-plugin/` for Claude Code (which Codex also reads), the
//! Agent Plugins standard manifest at the root for Antigravity, Cursor and
//! anything else conforming to it, root `hooks.json` and `mcp_config.json` for
//! Antigravity's native loader, and `.cursor-plugin/` for the parts of Cursor
//! the standard deliberately leaves out. Ten files, one plugin, and nothing
//! that reads all of them - which is exactly how the version in one drifts from
//! the version in another and nobody notices for months.
//!
//! So they are generated. The definition below is the only place any of it is
//! written down, `VERSION` comes from `Cargo.toml`, and a test fails when a
//! committed file stops matching what this module produces. The files stay
//! committed rather than built, because a host clones the repository and reads
//! them directly - there is no build step between the clone and the read.
//!
//! Regenerate with `UPDATE_MANIFESTS=1 cargo test -p harness-cli manifest`.
//!
//! # Why hooks are written twice
//!
//! Hooks are not part of Agent Plugins v1 - the standard covers skills and MCP
//! servers and explicitly leaves hooks to converge later. Claude Code and Cursor
//! therefore disagree on event names, on the entry shape, and on the verdict the
//! hook writes back, so each gets its own file and its own `--dialect` flag. See
//! [`harness_core::Dialect`] for what the verdict difference costs if ignored.

use serde_json::{Value, json};

// Identity comes from `setup.rs`, the module that is always compiled. Declaring
// it here as well is how the manifests and the installer would come to disagree.
use crate::setup::{NAME, REPO_HTTPS as REPOSITORY, SERVER_KEY};

const DISPLAY_NAME: &str = NAME;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const AUTHOR: &str = "ssoj13";
const LICENSE: &str = "MIT";
const DESCRIPTION: &str = "Claude Code plugin with a native Rust runtime: hooks as a single \
                           compiled binary instead of per-event Node scripts.";
const SHORT_DESCRIPTION: &str = "Native Rust runtime for Claude Code plugins.";
const KEYWORDS: [&str; 5] = ["claude-code", "plugin", "rust", "hooks", "orchestration"];

/// One hook role, in every dialect that has a name for it.
struct Hook {
    /// Subcommand of `omh hook`.
    role: &'static str,
    /// Claude Code's event name. Codex uses the same ones.
    claude: &'static str,
    /// Cursor's name for the same event, or `None` when it has none - the hook
    /// is then simply absent from Cursor's file rather than guessed at.
    cursor: Option<&'static str>,
    /// Claude matcher. Cursor's entries carry no matcher.
    matcher: &'static str,
    timeout: u64,
    /// Shown in Claude Code's UI while the hook runs.
    status: Option<&'static str>,
    /// Fire and forget: nothing waits for the verdict.
    detached: bool,
}

/// Every hook this plugin installs.
///
/// `UserPromptSubmit` maps to Cursor's `beforeSubmitPrompt`, whose documented
/// output has no context field - so it is registered there, but anything it
/// wants to inject is dropped by the renderer rather than mis-encoded.
const HOOKS: [Hook; 10] = [
    Hook {
        role: "session-start",
        claude: "SessionStart",
        cursor: Some("sessionStart"),
        matcher: "*",
        timeout: 10,
        status: Some("Loading project notes"),
        detached: false,
    },
    Hook {
        role: "user-prompt",
        claude: "UserPromptSubmit",
        cursor: Some("beforeSubmitPrompt"),
        matcher: "*",
        timeout: 10,
        status: None,
        detached: false,
    },
    Hook {
        role: "pre-tool",
        claude: "PreToolUse",
        cursor: Some("preToolUse"),
        matcher: "Bash|Write|Edit|MultiEdit|NotebookEdit|CallMcpTool|mcp__.*__(run_command|session_run|write_file|edit_file|edit_lines|bulk_edits|move_file|copy_file|delete_path|write_binary|patch_binary|file_touch|extract_archive|create_archive|http_download|http_download_batch|s3_get|s3_get_batch|blob_append|extract_symbols|call_mcp_tool|CallMcpTool)",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "post-tool",
        claude: "PostToolUse",
        cursor: Some("postToolUse"),
        matcher: "*",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "post-tool-failure",
        claude: "PostToolUseFailure",
        cursor: Some("postToolUseFailure"),
        matcher: "*",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "subagent-start",
        claude: "SubagentStart",
        cursor: Some("subagentStart"),
        matcher: "*",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "subagent-stop",
        claude: "SubagentStop",
        cursor: Some("subagentStop"),
        matcher: "*",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "pre-compact",
        claude: "PreCompact",
        cursor: Some("preCompact"),
        matcher: "*",
        timeout: 10,
        status: Some("Preserving project context"),
        detached: false,
    },
    Hook {
        role: "stop",
        claude: "Stop",
        cursor: Some("stop"),
        matcher: "*",
        timeout: 5,
        status: None,
        detached: false,
    },
    Hook {
        role: "session-end",
        claude: "SessionEnd",
        cursor: Some("sessionEnd"),
        matcher: "*",
        timeout: 10,
        status: None,
        detached: true,
    },
];

const HOOKS_DESCRIPTION: &str = "oh-my-harness hooks. Every entry calls the same Rust binary and \
    is distinguished by its role argument. Matchers cover MCP tools as well as the built-ins: a \
    rule that only watched Bash or Write would miss the same operation performed through an MCP \
    server.";

fn author() -> Value {
    json!({ "name": AUTHOR })
}

/// `.claude-plugin/plugin.json` - what Claude Code installed.
fn claude_plugin() -> Value {
    json!({
        "name": NAME,
        "displayName": DISPLAY_NAME,
        "version": VERSION,
        "description": DESCRIPTION,
        "author": author(),
        "license": LICENSE,
        "mcpServers": "./mcp-servers.json",
        "keywords": KEYWORDS,
    })
}

/// `.claude-plugin/marketplace.json` - what is on offer.
fn claude_marketplace() -> Value {
    json!({
        "$schema": "https://anthropic.com/claude-code/marketplace.schema.json",
        "name": NAME,
        "description": SHORT_DESCRIPTION,
        "owner": author(),
        "version": VERSION,
        "plugins": [{
            "name": NAME,
            "description": "Hooks compiled into a single Rust binary: no per-event process startup, no Node dependency.",
            "version": VERSION,
            "author": author(),
            "source": "./",
            "category": "productivity",
            "tags": ["rust", "hooks", "runtime"],
        }],
    })
}

/// `mcp-servers.json` - the server, as Claude Code's manifest points at it.
fn claude_mcp() -> Value {
    json!({
        "mcpServers": {
            SERVER_KEY: {
                "command": "${CLAUDE_PLUGIN_ROOT}/bin/omh",
                "args": ["mcp"],
            },
        },
    })
}

/// `hooks/hooks.json` - Claude Code's dialect. Codex reads this file too.
fn claude_hooks() -> Value {
    let mut events = serde_json::Map::new();
    for hook in &HOOKS {
        let mut entry = serde_json::Map::new();
        entry.insert("type".into(), "command".into());
        entry.insert(
            "command".into(),
            format!("\"${{CLAUDE_PLUGIN_ROOT}}/bin/omh\" hook {}", hook.role).into(),
        );
        entry.insert("timeout".into(), hook.timeout.into());
        if let Some(status) = hook.status {
            entry.insert("statusMessage".into(), status.into());
        }
        if hook.detached {
            entry.insert("async".into(), true.into());
        }
        events.insert(
            hook.claude.to_string(),
            json!([{ "matcher": hook.matcher, "hooks": [Value::Object(entry)] }]),
        );
    }
    json!({ "description": HOOKS_DESCRIPTION, "hooks": Value::Object(events) })
}

/// `hooks/hooks-cursor.json` - Cursor's dialect.
///
/// Flat entries, camelCase events, plugin-relative command, and `--dialect
/// cursor` so the binary answers in the shape Cursor parses. Its permission
/// hooks block the action on a verdict they cannot read, so that flag is not
/// decoration.
fn cursor_hooks() -> Value {
    let mut events = serde_json::Map::new();
    for hook in &HOOKS {
        let Some(name) = hook.cursor else { continue };
        events.insert(
            name.to_string(),
            json!([{
                "command": format!("./bin/omh hook --dialect cursor {}", hook.role),
                "timeout": hook.timeout,
            }]),
        );
    }
    json!({ "version": 1, "hooks": Value::Object(events) })
}

/// `.cursor-plugin/plugin.json` - Cursor's own manifest, pointing at the parts
/// the Agent Plugins standard does not cover.
fn cursor_plugin() -> Value {
    json!({
        "name": NAME,
        "displayName": DISPLAY_NAME,
        "version": VERSION,
        "description": DESCRIPTION,
        "author": author(),
        "license": LICENSE,
        "repository": REPOSITORY,
        "keywords": KEYWORDS,
        "skills": "./skills/",
        "hooks": "./hooks/hooks-cursor.json",
    })
}

/// `plugin.json` - the Agent Plugins 1.0 manifest.
///
/// The schema is closed: only the fields it names may appear at the root, and
/// anything host-specific belongs under `extensions` keyed by reverse domain.
/// Hooks are not expressible here at all, by design of the standard.
fn agent_plugin() -> Value {
    json!({
        "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
        "name": NAME,
        "version": VERSION,
        "description": DESCRIPTION,
        "author": author(),
        "homepage": REPOSITORY,
        "repository": REPOSITORY,
        "license": LICENSE,
        "keywords": KEYWORDS,
    })
}

/// `mcp.json` - the Agent Plugins 1.0 server declaration.
///
/// `command` is plugin-relative and `cwd` is the plugin root, which the standard
/// specifies; no `CLAUDE_*` variable appears, so a host that has never heard of
/// Claude Code can still launch it. The extensionless name relies on the host
/// resolving it the way a shell would - the same hybrid-launcher trick `bin/omh`
/// and `bin/omh.cmd` already depend on.
fn agent_mcp() -> Value {
    json!({
        "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
        "mcpServers": {
            SERVER_KEY: {
                "type": "stdio",
                "command": "./bin/omh",
                "args": ["mcp"],
                "cwd": "${PLUGIN_ROOT}",
            },
        },
    })
}

/// `hooks.json` - Antigravity's root lifecycle hooks (`--dialect antigravity`).
///
/// Antigravity loads hooks strictly from `hooks.json` at the plugin root:
/// top-level keys name hook groups, tool events (`PreToolUse`, `PostToolUse`)
/// wrap handlers in `{ matcher, hooks }`, and lifecycle events (`SessionStart`,
/// `PreInvocation`, `Stop`) take flat handler arrays.
fn antigravity_hooks() -> Value {
    json!({
        NAME: crate::setup::antigravity_hook_entry("./bin/omh")
    })
}

/// `mcp_config.json` - Antigravity's native plugin MCP server config.
///
/// Paired with `mcp.json` so Antigravity loads `omh` whether the Agent Plugins
/// 1.0 flag (`enable-agent-plugins-spec`) is on or off.
fn antigravity_mcp() -> Value {
    json!({
        "mcpServers": {
            SERVER_KEY: {
                "command": "./bin/omh",
                "args": ["mcp"],
            },
        },
    })
}

/// Every generated file, as a repository-relative path and its exact contents.
pub fn files() -> Vec<(&'static str, String)> {
    [
        (".claude-plugin/plugin.json", claude_plugin()),
        (".claude-plugin/marketplace.json", claude_marketplace()),
        ("mcp-servers.json", claude_mcp()),
        ("hooks/hooks.json", claude_hooks()),
        (".cursor-plugin/plugin.json", cursor_plugin()),
        ("hooks/hooks-cursor.json", cursor_hooks()),
        ("plugin.json", agent_plugin()),
        ("mcp.json", agent_mcp()),
        ("hooks.json", antigravity_hooks()),
        ("mcp_config.json", antigravity_mcp()),
    ]
    .into_iter()
    .map(|(path, value)| {
        let mut text = serde_json::to_string_pretty(&value).expect("manifests are plain data");
        text.push('\n');
        (path, text)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the crate lives two directories below the repository root")
            .to_path_buf()
    }

    /// The committed manifests are what this module produces.
    ///
    /// With `UPDATE_MANIFESTS=1` the test rewrites them instead of failing,
    /// which is how they are regenerated after an edit to the definition.
    #[test]
    fn committed_manifests_match_the_definition() {
        let root = repo_root();
        let updating = std::env::var_os("UPDATE_MANIFESTS").is_some();
        let mut stale: Vec<String> = Vec::new();

        for (path, expected) in super::files() {
            let full = root.join(path);
            if updating {
                if let Some(parent) = full.parent() {
                    std::fs::create_dir_all(parent).expect("manifest directory is writable");
                }
                std::fs::write(&full, &expected).expect("manifest is writable");
                continue;
            }
            match std::fs::read_to_string(&full) {
                Ok(found) if found.replace("\r\n", "\n") == expected => {}
                Ok(_) => stale.push(path.to_string()),
                Err(error) => stale.push(format!("{path} ({error})")),
            }
        }

        assert!(
            stale.is_empty(),
            "these manifests disagree with manifest.rs:\n  {}\n\n\
             Edit the definition, then regenerate: \
             UPDATE_MANIFESTS=1 cargo test -p harness-cli manifest",
            stale.join("\n  ")
        );
    }

    /// Every hook role in the manifests is a subcommand the binary answers to.
    /// A typo here would install a hook that fails silently on every event.
    ///
    /// Asked of the parser rather than of `--help` output: the parser is what
    /// actually decides, and matching help text would pass on a role that
    /// merely appears in a description somewhere.
    #[test]
    fn every_hook_role_is_a_real_subcommand() {
        use clap::CommandFactory;

        let cli = crate::Cli::command();
        let hook = cli
            .get_subcommands()
            .find(|sub| sub.get_name() == "hook")
            .expect("the CLI has a `hook` subcommand");
        let roles: Vec<&str> = hook.get_subcommands().map(|sub| sub.get_name()).collect();

        for entry in &super::HOOKS {
            assert!(
                roles.contains(&entry.role),
                "`omh hook {}` is in the manifests but not in the CLI; it answers to {roles:?}",
                entry.role
            );
        }
    }
}
