//! Registering `omh` across 27 coding agents, managing Antigravity `hooks.json`,
//! and materializing curated skills into user skill directories.
//!
//! Claude Code and Codex receive the full plugin via their native plugin
//! managers (`mcp_setup::plugin`); the remaining 25 hosts receive stamped MCP
//! entries, backups, and `docs/mcp_hints.md` context blocks via [`mcp_setup`].
//! For Antigravity, [`run_antigravity_hooks`] gates `~/.gemini/config/hooks.json`
//! (or `<project>/.agents/hooks.json`) behind [`crate::selftest::verify_binary`]
//! and hot-disables via `"enabled": false` on uninstall.
//!
//! In addition, `omh install --skills all` materializes `.omh-managed` copies
//! of the bundled harness skills — including OpenAI Codex `agents/openai.yaml`
//! metadata — across user skill directories (`--skills none` by default so
//! plugin hosts do not duplicate skill entries globally).

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use harness_core::paths;
use mcp_setup::docs::HintDocs;
use mcp_setup::host::HostSpec;
use mcp_setup::plugin::PluginSpec;
use mcp_setup::{Result, SetupError};

/// Registry key: `mcpServers.omh`, and the equivalent under every other client's
/// own key. Stable across versions - changing it orphans existing installs.
///
/// This module owns the project's identity because it is the one that is always
/// compiled: `manifest.rs`, which writes these same facts into ten manifests,
/// is `#[cfg(test)]` and reads them from here. Declared twice they could
/// disagree, and the failure would be quiet - the plugin registering the server
/// under one key while `install` looks for another.
pub const SERVER_KEY: &str = "omh";

/// Plugin and marketplace name, as `.claude-plugin/` declares them.
///
/// Only the manifest generator reads it, and that is `#[cfg(test)]`, so the
/// compiler sees it as dead in a release build. It is not: it is the name a
/// plugin manager installs, and `plugin_spec` below uses it.
pub const NAME: &str = "oh-my-harness";

/// Which subset of `skills/` to materialize into user skill directories during
/// `omh install`, `omh uninstall`, and `omh status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SkillsMode {
    /// Materialize all bundled skills from `skills/`.
    All,
    /// Do not touch user skill directories (default; plugins expose `skills/` directly).
    #[default]
    None,
}

/// `owner/repo`, and the two URLs spelled from it.
///
/// A macro rather than a `const`, because `concat!` needs literals - and the
/// point is that both URLs are *derived*, so a fork or a rename cannot leave
/// the metadata pointing at one repository while the installer clones another.
macro_rules! repo_slug {
    () => {
        "ssoj13/oh-my-harness"
    };
}

/// Where the repository lives and is fetched from.
pub const REPO_HTTPS: &str = concat!("https://github.com/", repo_slug!());

/// What the agent should know about this server, written into its context file
/// (`AGENTS.md` for Codex and Grok, `CLAUDE.md` for Claude Code, and so on).
const HINTS: &str = include_str!("docs/mcp_hints.md");

fn build_host_spec(command: PathBuf) -> HostSpec {
    let install_id = format!("{SERVER_KEY}:{}", env!("CARGO_PKG_VERSION"));
    HostSpec::new(
        SERVER_KEY,
        install_id,
        command.to_string_lossy().into_owned(),
    )
    .with_args(["mcp"])
    .with_docs(HintDocs::new([HINTS.to_string()]))
    .with_plugin(plugin_spec())
}

/// Build the install spec, mirroring the running binary into its durable home
/// and refreshing auxiliary mirrors first.
///
/// The command is deliberately **not** [`HostSpec::from_current_exe`]. That
/// resolves to `~/.cargo/bin` or `PATH`, and this binary is on neither: it ships
/// inside the plugin, under a version-pinned directory that a plugin update
/// replaces wholesale. Pointing another agent there would leave it holding a
/// path that dies on the next update while `status` still says "installed".
/// The binary is mirrored into a stable home instead - see [`stable_command`].
pub fn host_spec_install() -> Result<HostSpec> {
    let command = stable_command()?;
    Ok(build_host_spec(command))
}

/// Build a strictly read-only [`HostSpec`] pointing at the durable binary path
/// without syncing binaries or creating directories on disk.
///
/// Used by `omh status`, `omh uninstall`, and the `status` MCP tool so
/// read-only inspections and uninstalls never write or mirror executables.
pub fn host_spec_readonly() -> Result<HostSpec> {
    let data = paths::plugin_data()
        .or_else(paths::user_dir)
        .ok_or(SetupError::InvalidHome)?;
    Ok(build_host_spec(crate::install::stable_binary(&data)))
}

/// Mirror the running binary into a location that survives plugin updates, and
/// return that path.
///
/// `CLAUDE_PLUGIN_DATA` is the right home when it is set, so a Claude Code
/// install and a Codex install converge on one file. It is only exported to hook
/// processes, though, and `omh install` is run by hand from a terminal - so the
/// fallback is `~/.omh`, owned by us and equally durable.
fn stable_command() -> Result<PathBuf> {
    let data = paths::plugin_data()
        .or_else(paths::user_dir)
        .ok_or(SetupError::InvalidHome)?;
    let primary = crate::install::sync_binary(&data).map_err(|e| SetupError::io(data, e))?;
    sync_auxiliary_binaries();
    Ok(primary)
}

/// Refresh auxiliary binary locations so terminal invocations (`~/.cargo/bin/omh`),
/// Claude Code's `statusLine` copy (`~/.claude/plugins/data/...`), and cached
/// plugin binaries (`~/.claude/plugins/cache/...`, `~/.codex/plugins/cache/...`)
/// never lag behind `omh install`. Best-effort: an unwritable or absent directory
/// is ignored.
pub fn sync_auxiliary_binaries() {
    #[cfg(windows)]
    const BIN: &str = concat!(env!("CARGO_BIN_NAME"), ".exe");
    #[cfg(not(windows))]
    const BIN: &str = env!("CARGO_BIN_NAME");

    if let Some(claude) = paths::claude_config_dir() {
        let claude_data = claude
            .join("plugins")
            .join("data")
            .join("oh-my-harness-oh-my-harness");
        if claude_data.is_dir() {
            let _ = crate::install::sync_binary(&claude_data);
        }
        let claude_mkt = claude
            .join("plugins")
            .join("marketplaces")
            .join("oh-my-harness");
        if claude_mkt.is_dir() {
            let _ = crate::install::sync_binary(&claude_mkt);
        }
        let claude_cache = claude
            .join("plugins")
            .join("cache")
            .join("oh-my-harness")
            .join("oh-my-harness");
        if let Ok(entries) = fs::read_dir(&claude_cache) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    let _ = crate::install::sync_binary(&entry.path());
                }
            }
        }
    }

    if let Some(home) = env::home_dir() {
        let codex_cache = home
            .join(".codex")
            .join("plugins")
            .join("cache")
            .join("oh-my-harness")
            .join("oh-my-harness");
        if let Ok(entries) = fs::read_dir(&codex_cache) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    let _ = crate::install::sync_binary(&entry.path());
                }
            }
        }

        for agy_root in [
            "config",
            "antigravity",
            "antigravity-cli",
            "antigravity-ide",
        ] {
            let agy_plugin = home
                .join(".gemini")
                .join(agy_root)
                .join("plugins")
                .join("oh-my-harness");
            if agy_plugin.is_dir() {
                let _ = crate::install::sync_binary(&agy_plugin);
            }
        }
    }

    let cargo_bin = env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
        .map(|cargo| cargo.join("bin"));
    if let Some(bin_dir) = cargo_bin.filter(|dir| dir.is_dir()) {
        let _ = crate::install::sync_binary_to(&bin_dir.join(BIN));
    }
}

/// The plugin this runtime ships inside.
///
/// A host with a plugin manager gets the whole plugin rather than a lone MCP
/// entry: hooks, skills, agents and commands come with it, and the guard becomes
/// an actual refusal instead of a tool the model may forget to call. Writing an
/// MCP entry as well would register the same server twice and show the model
/// every tool twice, so the plugin channel replaces it rather than joining it.
///
/// Fetched over HTTPS so anonymous clones and CI work without SSH keys.
fn plugin_spec() -> PluginSpec {
    PluginSpec {
        name: NAME.to_string(),
        marketplace: NAME.to_string(),
        source: format!("{REPO_HTTPS}.git"),
    }
}

/// Regex matching mutating shell and file tools for Antigravity's `PreToolUse` hook.
pub const ANTIGRAVITY_PRE_TOOL_MATCHER: &str = "(.*[_:/-])?(run_command|bash|session_run|notebook_edit|write_file|write_to_file|edit_file|edit_lines|bulk_edits|replace_file_content|multi_replace_file_content|move_file|copy_file|delete_file|delete_path|write_binary|patch_binary|file_touch|extract_archive|create_archive|http_download|http_download_batch|s3_get|s3_get_batch|blob_append|extract_symbols|call_mcp_tool|CallMcpTool|callmcptool)";

/// Build the `"oh-my-harness"` lifecycle hook entry for Antigravity's `hooks.json`.
///
/// Shared by `manifest.rs` (`"./bin/omh"` for plugin checkouts) and `omh install`
/// (`"~/.omh/bin/<triple>/omh"` for direct user/project registration) so both
/// channels enforce the exact same events, matchers, and timeouts.
pub fn antigravity_hook_entry(bin_expr: &str) -> serde_json::Value {
    let flat_cmd = |role: &str, timeout: u64| {
        serde_json::json!([{
            "type": "command",
            "command": format!("{bin_expr} hook --dialect antigravity {role}"),
            "timeout": timeout,
        }])
    };
    let grouped_cmd = |matcher: &str, role: &str, timeout: u64| {
        serde_json::json!([{
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": format!("{bin_expr} hook --dialect antigravity {role}"),
                "timeout": timeout,
            }],
        }])
    };

    serde_json::json!({
        "SessionStart": flat_cmd("session-start", 10),
        "PreInvocation": flat_cmd("user-prompt", 10),
        "PreToolUse": grouped_cmd(ANTIGRAVITY_PRE_TOOL_MATCHER, "pre-tool", 5),
        "PostToolUse": grouped_cmd("*", "post-tool", 5),
        "Stop": flat_cmd("stop", 5),
    })
}

fn format_antigravity_bin_expr(command_path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home
        && !h.to_string_lossy().chars().any(char::is_whitespace)
        && let Ok(rel) = command_path.strip_prefix(h)
    {
        let rel_slash = harness_core::text::slash(rel);
        if !rel_slash.is_empty() && !rel_slash.chars().any(char::is_whitespace) {
            return format!("~/{rel_slash}");
        }
    }
    let full = harness_core::text::slash(command_path);
    if full.chars().any(char::is_whitespace) {
        format!("\"{full}\"")
    } else {
        full
    }
}

fn resolve_antigravity_hook_binary(command: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = command.trim();
    let bin_token = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split_once('"')?.0
    } else {
        trimmed.split_whitespace().next()?
    };
    if let Some(rel) = bin_token.strip_prefix("~/") {
        Some(home?.join(rel))
    } else {
        Some(PathBuf::from(bin_token))
    }
}

fn targets_antigravity(clients: &[String]) -> bool {
    clients.is_empty()
        || clients
            .iter()
            .any(|c| c.eq_ignore_ascii_case("antigravity") || c.eq_ignore_ascii_case("agy"))
}

fn project_antigravity_hooks_path(project_root: &Path) -> PathBuf {
    let singular = project_root.join(".agent");
    let plural = project_root.join(".agents");
    if singular.is_dir() && !plural.is_dir() {
        singular.join("hooks.json")
    } else {
        plural.join("hooks.json")
    }
}

fn target_antigravity_hooks_path(
    scope: mcp_setup::cli::ScopeArg,
    project: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    match scope {
        mcp_setup::cli::ScopeArg::User => {
            let h = home?;
            h.join(".gemini")
                .is_dir()
                .then(|| h.join(".gemini").join("config").join("hooks.json"))
        }
        mcp_setup::cli::ScopeArg::Project => {
            let root = match project {
                Some(p) => p.to_path_buf(),
                None => env::current_dir().ok()?,
            };
            Some(project_antigravity_hooks_path(&root))
        }
    }
}

fn load_hooks_map(path: &Path) -> io::Result<serde_json::Map<String, serde_json::Value>> {
    match fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(serde_json::Map::new()),
        Ok(raw) => serde_json::from_str(&raw).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed {}: {err}", path.display()),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(err) => Err(err),
    }
}

fn write_hooks_map_atomic(
    path: &Path,
    map: &serde_json::Map<String, serde_json::Value>,
) -> io::Result<bool> {
    let mut rendered = serde_json::to_string_pretty(map).map_err(io::Error::other)?;
    rendered.push('\n');
    if let Ok(existing) = fs::read_to_string(path)
        && existing.replace("\r\n", "\n") == rendered
    {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    fs::write(&tmp, rendered.as_bytes())?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(true)
}

fn install_antigravity_hooks_at(hooks_path: &Path, bin_expr: &str) -> io::Result<bool> {
    let mut map = load_hooks_map(hooks_path)?;
    map.insert(NAME.to_string(), antigravity_hook_entry(bin_expr));
    write_hooks_map_atomic(hooks_path, &map)
}

/// Disable `"oh-my-harness"` in Antigravity's `hooks.json`.
///
/// Writes `"oh-my-harness": { "enabled": false }` rather than deleting the file
/// or removing the key: Antigravity's live file watcher ignores file deletion
/// and keeps the last-loaded hook entry cached in open windows until it sees
/// `"enabled": false` on disk.
fn uninstall_antigravity_hooks_at(hooks_path: &Path) -> io::Result<bool> {
    if !hooks_path.is_file() {
        return Ok(false);
    }
    let mut map = load_hooks_map(hooks_path)?;
    let Some(existing) = map.get(NAME) else {
        return Ok(false);
    };
    if existing.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
        return Ok(false);
    }
    map.insert(NAME.to_string(), serde_json::json!({ "enabled": false }));
    let _ = write_hooks_map_atomic(hooks_path, &map)?;
    Ok(true)
}

fn inspect_antigravity_hooks_at(
    hooks_path: &Path,
    home: Option<&Path>,
    current_exe: Option<&Path>,
) -> serde_json::Value {
    let Ok(map) = load_hooks_map(hooks_path) else {
        return serde_json::json!({
            "path": harness_core::text::slash(hooks_path),
            "installed": false,
            "parses": false,
        });
    };
    let Some(entry) = map.get(NAME) else {
        return serde_json::json!({
            "path": harness_core::text::slash(hooks_path),
            "installed": false,
            "parses": true,
        });
    };
    let enabled = entry.get("enabled").and_then(serde_json::Value::as_bool) != Some(false);
    let command = entry
        .get("SessionStart")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|h| h.get("command"))
        .and_then(serde_json::Value::as_str);
    let bin_path = command.and_then(|cmd| resolve_antigravity_hook_binary(cmd, home));
    let binary_exists = bin_path.as_ref().map(|p| p.is_file());
    let binary_current = match (&bin_path, current_exe) {
        (Some(p), Some(exe)) if p.is_file() => Some(crate::install::same_content(exe, p)),
        _ => None,
    };

    serde_json::json!({
        "path": harness_core::text::slash(hooks_path),
        "installed": enabled,
        "parses": true,
        "command": command,
        "binary_exists": binary_exists,
        "binary_current": binary_current,
    })
}

/// Toggle the `"oh-my-harness"` entry inside `~/.gemini/config/hooks.json` when
/// that file already contains our key (used by `omh hook disable` / `enable`).
pub fn set_user_antigravity_hooks_enabled(enable: bool) -> io::Result<Option<PathBuf>> {
    let Some(home) = env::home_dir() else {
        return Ok(None);
    };
    let hooks_path = home.join(".gemini").join("config").join("hooks.json");
    if !hooks_path.is_file() {
        return Ok(None);
    }
    let map = load_hooks_map(&hooks_path)?;
    if !map.contains_key(NAME) {
        return Ok(None);
    }
    if enable {
        let data = paths::plugin_data().unwrap_or_else(|| home.join(".omh"));
        let bin = crate::install::stable_binary(&data);
        if let Err(err) = crate::selftest::verify_binary(&bin) {
            return Err(io::Error::other(format!(
                "refusing to enable Antigravity hooks — selftest failed: {err}"
            )));
        }
        let bin_expr = format_antigravity_bin_expr(&bin, Some(&home));
        let _ = install_antigravity_hooks_at(&hooks_path, &bin_expr)?;
    } else {
        let _ = uninstall_antigravity_hooks_at(&hooks_path)?;
    }
    Ok(Some(hooks_path))
}

/// Report Antigravity hook installation status across user (`~/.gemini/config/hooks.json`)
/// and project (`.agents/hooks.json`) scopes for `omh doctor`.
pub fn antigravity_hooks_report(project: &Path) -> serde_json::Value {
    let home = env::home_dir();
    let exe = env::current_exe().ok();
    let mut scopes = Vec::new();
    if let Some(ref h) = home {
        let user_path = h.join(".gemini").join("config").join("hooks.json");
        let mut rep = inspect_antigravity_hooks_at(&user_path, Some(h), exe.as_deref());
        if let Some(obj) = rep.as_object_mut() {
            obj.insert("scope".to_string(), serde_json::Value::from("user"));
        }
        scopes.push(rep);
    }
    let proj_path = project_antigravity_hooks_path(project);
    let mut proj_rep = inspect_antigravity_hooks_at(&proj_path, home.as_deref(), exe.as_deref());
    if let Some(obj) = proj_rep.as_object_mut() {
        obj.insert("scope".to_string(), serde_json::Value::from("project"));
    }
    scopes.push(proj_rep);
    serde_json::Value::Array(scopes)
}

/// Manage Antigravity's `hooks.json` (`~/.gemini/config/hooks.json` in user scope,
/// `<project>/.agents/hooks.json` in project scope) alongside `mcp_config.json`
/// so Antigravity receives `PreToolUse`, `PostToolUse`, `SessionStart`,
/// `PreInvocation`, and `Stop` lifecycle hooks without duplicate MCP registration.
pub fn run_antigravity_hooks(
    action: &mcp_setup::cli::SetupCommand,
    spec: &HostSpec,
    as_json: bool,
) -> bool {
    let target = match action {
        mcp_setup::cli::SetupCommand::Install(args) => &args.target,
        mcp_setup::cli::SetupCommand::Uninstall(target)
        | mcp_setup::cli::SetupCommand::Status(target) => target,
    };
    if !targets_antigravity(&target.clients) {
        return true;
    }
    if as_json && matches!(action, mcp_setup::cli::SetupCommand::Status(_)) {
        return true;
    }
    let home = env::home_dir();
    let Some(hooks_path) =
        target_antigravity_hooks_path(target.scope, target.project.as_deref(), home.as_deref())
    else {
        return true;
    };

    match action {
        mcp_setup::cli::SetupCommand::Install(_) => {
            let bin_path = Path::new(&spec.command);
            if let Err(err) = crate::selftest::verify_binary(bin_path) {
                eprintln!(
                    "omh antigravity hooks: REFUSED pre-install selftest failed for {}: {err}",
                    bin_path.display()
                );
                return false;
            }
            let bin_expr = format_antigravity_bin_expr(bin_path, home.as_deref());
            match install_antigravity_hooks_at(&hooks_path, &bin_expr) {
                Ok(changed) => {
                    if !as_json {
                        let label = if changed { "ok" } else { "unchanged" };
                        println!(
                            "\nAntigravity hooks: [{label}] {}",
                            harness_core::text::slash(&hooks_path)
                        );
                    }
                    true
                }
                Err(err) => {
                    eprintln!("omh antigravity hooks: {err}");
                    false
                }
            }
        }
        mcp_setup::cli::SetupCommand::Uninstall(_) => {
            match uninstall_antigravity_hooks_at(&hooks_path) {
                Ok(removed) => {
                    if !as_json {
                        let label = if removed { "removed" } else { "not installed" };
                        println!(
                            "\nAntigravity hooks: [{label}] {}",
                            harness_core::text::slash(&hooks_path)
                        );
                    }
                    true
                }
                Err(err) => {
                    eprintln!("omh antigravity hooks: {err}");
                    false
                }
            }
        }
        mcp_setup::cli::SetupCommand::Status(_) => {
            let exe = env::current_exe().ok();
            let rep = inspect_antigravity_hooks_at(&hooks_path, home.as_deref(), exe.as_deref());
            if !as_json {
                let state = if rep["parses"] == false {
                    "malformed"
                } else if rep["installed"] == true {
                    "installed"
                } else {
                    "not installed"
                };
                println!(
                    "\nAntigravity hooks: [{state}] {}",
                    harness_core::text::slash(&hooks_path)
                );
            }
            rep["parses"] != false
        }
    }
}

/// Emit machine-readable JSON for `omh status --json`, keeping stdout free of
/// plain-text tables and skill status banners.
///
/// Returns `Ok(true)` when every inspected host is clean, or `Ok(false)` when
/// at least one target failed or has a broken registration.
pub fn run_status_json(
    target: &mcp_setup::cli::TargetArgs,
    base: &HostSpec,
    skills_mode: SkillsMode,
) -> std::result::Result<bool, Box<dyn std::error::Error>> {
    let ctx = mcp_setup::types::SetupContext::from_user_dirs()?;
    let mut spec = base.clone();
    if let Some(key) = &target.server_key {
        spec.server_key = key.clone();
    }
    if let Some(id) = &target.install_id {
        spec.install_id = id.clone();
    }

    let (scope, scope_name) = match target.scope {
        mcp_setup::cli::ScopeArg::User => (mcp_setup::types::Scope::User, "user"),
        mcp_setup::cli::ScopeArg::Project => {
            let root = match &target.project {
                Some(p) => p.clone(),
                None => env::current_dir()?,
            };
            (mcp_setup::types::Scope::Project(root), "project")
        }
    };

    let clients: Vec<&'static dyn mcp_setup::McpClient> = if target.clients.is_empty() {
        mcp_setup::clients::all()
    } else {
        let mut selected = Vec::new();
        for name in &target.clients {
            let client = mcp_setup::clients::by_id(name)
                .ok_or_else(|| SetupError::UnknownClient(name.clone()))?;
            if !selected
                .iter()
                .any(|c: &&'static dyn mcp_setup::McpClient| c.id() == client.id())
            {
                selected.push(client);
            }
        }
        selected
    };

    let mut all_ok = true;
    let mut rows = Vec::new();
    for client in clients {
        match mcp_setup::host::status(&ctx, client, &scope, &spec) {
            Ok(report) => {
                if report.host_detected
                    && report.installed
                    && report.command_resolves == Some(false)
                {
                    all_ok = false;
                }
                rows.push(serde_json::json!({
                    "client": client.id(),
                    "report": report,
                }));
            }
            Err(SetupError::HostNotDetected { hint, .. }) => {
                rows.push(serde_json::json!({
                    "client": client.id(),
                    "skipped": hint,
                }));
            }
            Err(SetupError::UnsupportedScope { scope, .. }) => {
                rows.push(serde_json::json!({
                    "client": client.id(),
                    "skipped": format!("no {scope}-scope config"),
                }));
            }
            Err(error) => {
                all_ok = false;
                rows.push(serde_json::json!({
                    "client": client.id(),
                    "error": error.to_string(),
                }));
            }
        }
    }

    let home = env::home_dir();
    let agy_hooks_json = if targets_antigravity(&target.clients)
        && let Some(hooks_path) =
            target_antigravity_hooks_path(target.scope, target.project.as_deref(), home.as_deref())
    {
        let exe = env::current_exe().ok();
        let rep = inspect_antigravity_hooks_at(&hooks_path, home.as_deref(), exe.as_deref());
        if rep["parses"] == false {
            all_ok = false;
        }
        Some(rep)
    } else {
        None
    };

    let skills_json = if target.scope == mcp_setup::cli::ScopeArg::User
        && skills_mode != SkillsMode::None
        && let Some(ref home) = home
    {
        let data = paths::plugin_data().unwrap_or_else(|| home.join(".omh"));
        resolve_skills_source(&data, false)
            .map(|skills_src| skills_status_json(home, &skills_src, skills_mode))
    } else {
        None
    };

    let payload = serde_json::json!({
        "scope": scope_name,
        "clients": rows,
        "antigravity_hooks": agy_hooks_json,
        "skills": skills_json,
    });
    println!("{payload:#}");
    Ok(all_ok)
}

fn skills_status_json(home: &Path, skills_src: &Path, mode: SkillsMode) -> serde_json::Value {
    let selected = selected_skill_names(skills_src, mode);
    let label = match mode {
        SkillsMode::All => "all",
        SkillsMode::None => "none",
    };
    let containers: Vec<serde_json::Value> = skill_containers(home)
        .into_iter()
        .map(|container| {
            let present = selected
                .iter()
                .filter(|n| container.join(n).join("SKILL.md").is_file())
                .count();
            serde_json::json!({
                "path": harness_core::text::slash(&container),
                "kind": if is_dir_link(&container) { "folder-link" } else { "materialized" },
                "present": present,
                "expected": selected.len(),
            })
        })
        .collect();
    serde_json::json!({
        "mode": label,
        "source": harness_core::text::slash(skills_src),
        "expected": selected.len(),
        "containers": containers,
    })
}

/// Execute the skill-linking step corresponding to `action` when running in user scope.
pub fn run_skills(action: &mcp_setup::cli::SetupCommand, mode: SkillsMode, as_json: bool) {
    if mode == SkillsMode::None {
        return;
    }
    if as_json && matches!(action, mcp_setup::cli::SetupCommand::Status(_)) {
        return;
    }
    let scope = match action {
        mcp_setup::cli::SetupCommand::Install(args) => args.target.scope,
        mcp_setup::cli::SetupCommand::Uninstall(target)
        | mcp_setup::cli::SetupCommand::Status(target) => target.scope,
    };
    if scope != mcp_setup::cli::ScopeArg::User {
        return;
    }
    let Some(home) = env::home_dir() else {
        eprintln!("omh skills: cannot determine home directory");
        return;
    };
    let data = paths::plugin_data().unwrap_or_else(|| home.join(".omh"));
    let mirror_cache = matches!(action, mcp_setup::cli::SetupCommand::Install(_));
    let Some(skills_src) = resolve_skills_source(&data, mirror_cache) else {
        eprintln!("omh skills: could not locate a `skills/` directory to link");
        return;
    };

    match action {
        mcp_setup::cli::SetupCommand::Install(_) => {
            if let Err(err) = install_skills_in(&home, &skills_src, mode) {
                eprintln!("omh skills: {err}");
            }
        }
        mcp_setup::cli::SetupCommand::Uninstall(_) => {
            if let Err(err) = uninstall_skills_in(&home, &skills_src, mode) {
                eprintln!("omh skills: {err}");
            }
        }
        mcp_setup::cli::SetupCommand::Status(_) => {
            status_skills_in(&home, &skills_src, mode);
        }
    }
}

/// Locate the canonical `skills/` directory.
///
/// Prefers the active plugin/repository (`CLAUDE_PLUGIN_ROOT`, current working
/// directory, or ancestors of the running `omh` executable), then falls back to
/// `<data>/skills` (`~/.omh/skills`). When installing from a versioned
/// `plugins/cache/` directory (`mirror_cache == true`), mirrors `skills/` into
/// `<data>/skills` so directory copies survive plugin cache pruning.
fn resolve_skills_source(data: &Path, mirror_cache: bool) -> Option<PathBuf> {
    let plugin_root = paths::plugin_root();
    let cwd = env::current_dir().ok();
    let exe = env::current_exe().ok();
    resolve_skills_source_with(
        plugin_root.as_deref(),
        cwd.as_deref(),
        exe.as_deref(),
        data,
        mirror_cache,
    )
}

fn resolve_skills_source_with(
    plugin_root: Option<&Path>,
    cwd: Option<&Path>,
    exe: Option<&Path>,
    data: &Path,
    mirror_cache: bool,
) -> Option<PathBuf> {
    let data_skills = data.join("skills");
    let data_skills_canon = fs::canonicalize(&data_skills).ok();
    let is_data_skills = |candidate: &Path| -> bool {
        if candidate == data_skills {
            return true;
        }
        match (&data_skills_canon, fs::canonicalize(candidate).ok()) {
            (Some(a), Some(b)) => *a == b,
            _ => false,
        }
    };

    let mut candidates = Vec::new();
    if let Some(root) = plugin_root {
        let dir = root.join("skills");
        if !is_data_skills(&dir) {
            candidates.push(dir);
        }
    }
    if let Some(cwd) = cwd {
        let dir = cwd.join("skills");
        if !is_data_skills(&dir) {
            candidates.push(dir);
        }
    }
    if let Some(exe) = exe {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let dir = ancestor.join("skills");
            if !is_data_skills(&dir) {
                candidates.push(dir);
            }
        }
    }
    candidates.push(data_skills.clone());

    let found = candidates
        .into_iter()
        .find(|dir| dir.join("harness").join("SKILL.md").is_file())?;

    let lossy = found.to_string_lossy();
    if mirror_cache
        && (lossy.contains("plugins/cache/") || lossy.contains(r"plugins\cache\"))
        && !is_data_skills(&found)
        && copy_skills_tree(&found, &data_skills).is_ok()
    {
        return Some(data_skills);
    }
    Some(found)
}

fn copy_skills_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() && path.join("SKILL.md").is_file() {
            let target = dst.join(entry.file_name());
            copy_dir_recursive(&path, &target)?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn selected_skill_names(skills_src: &Path, mode: SkillsMode) -> Vec<String> {
    match mode {
        SkillsMode::None => Vec::new(),
        SkillsMode::All => {
            let Ok(entries) = fs::read_dir(skills_src) else {
                return Vec::new();
            };
            let mut names: Vec<String> = entries
                .filter_map(std::result::Result::ok)
                .filter(|e| e.path().is_dir() && e.path().join("SKILL.md").is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }
}

/// Target skill containers under the user's home directory.
fn skill_containers(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        home.join(".gemini").join("config").join("skills"),
        home.join(".claude").join("skills"),
        home.join(".cursor").join("skills"),
        home.join(".agents").join("skills"),
        home.join(".codex").join("skills"),
    ];
    for extra in ["antigravity-cli", "antigravity-ide", "antigravity"] {
        let parent = home.join(".gemini").join(extra);
        if parent.is_dir() {
            dirs.push(parent.join("skills"));
        }
    }
    dirs
}

const OMH_MANAGED_MARKER: &str = ".omh-managed";

fn is_dir_link(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn remove_dir_link(path: &Path) -> io::Result<()> {
    if !is_dir_link(path) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        fs::remove_dir(path).or_else(|_| fs::remove_file(path))
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    }
}

fn is_omh_managed_skill(path: &Path) -> bool {
    is_dir_link(path) || path.join(OMH_MANAGED_MARKER).is_file()
}

fn remove_skill_entry(path: &Path) -> io::Result<()> {
    if is_dir_link(path) {
        remove_dir_link(path)
    } else if path.is_dir() {
        fs::remove_dir_all(path)
    } else if path.exists() {
        fs::remove_file(path)
    } else {
        Ok(())
    }
}

fn install_skill_dir(src: &Path, dst: &Path) -> io::Result<bool> {
    if is_dir_link(dst) {
        remove_dir_link(dst)?;
    } else if dst.is_dir() {
        let is_ours = dst.join(OMH_MANAGED_MARKER).is_file();
        if !is_ours && dst.join("SKILL.md").is_file() {
            // Preserve pre-existing unmanaged user/third-party skills that
            // happen to share a generic name (e.g. `plan`, `review`, `debug`).
            return Ok(false);
        }
        fs::remove_dir_all(dst)?;
    }
    copy_dir_recursive(src, dst)?;
    fs::write(dst.join(OMH_MANAGED_MARKER), "oh-my-harness\n")?;
    Ok(true)
}

pub fn install_skills_in(home: &Path, skills_src: &Path, mode: SkillsMode) -> io::Result<()> {
    let selected = selected_skill_names(skills_src, mode);
    if selected.is_empty() {
        return Ok(());
    }
    let mode_name = match mode {
        SkillsMode::All => "all",
        SkillsMode::None => "none",
    };
    println!(
        "\nSkills ({mode_name} ({}), source: {}):",
        selected.len(),
        harness_core::text::slash(skills_src)
    );

    for container in skill_containers(home) {
        // Upgrade legacy folder-level links/junctions to real directories so
        // non-following scanners and sandboxed agents see physical files.
        if is_dir_link(&container) {
            remove_dir_link(&container)?;
        }

        fs::create_dir_all(&container)?;

        let mut installed = 0usize;
        for name in &selected {
            let dst = container.join(name);
            let src = skills_src.join(name);
            if install_skill_dir(&src, &dst)? && dst.join("SKILL.md").is_file() {
                installed += 1;
            }
        }
        println!(
            "  [materialized {:2}/{:2}] {}",
            installed,
            selected.len(),
            harness_core::text::slash(&container)
        );
    }
    Ok(())
}

pub fn uninstall_skills_in(home: &Path, skills_src: &Path, mode: SkillsMode) -> io::Result<()> {
    let names = selected_skill_names(skills_src, mode);
    println!("\nSkills uninstall:");
    for container in skill_containers(home) {
        if is_dir_link(&container) {
            remove_dir_link(&container)?;
            println!(
                "  [removed folder-link] {}",
                harness_core::text::slash(&container)
            );
            continue;
        }
        if !container.is_dir() {
            continue;
        }
        let mut removed = 0usize;
        for name in &names {
            let entry = container.join(name);
            if is_omh_managed_skill(&entry) {
                remove_skill_entry(&entry)?;
                removed += 1;
            }
        }
        println!(
            "  [removed {:2} skills]  {}",
            removed,
            harness_core::text::slash(&container)
        );
    }
    Ok(())
}

pub fn status_skills_in(home: &Path, skills_src: &Path, mode: SkillsMode) {
    let selected = selected_skill_names(skills_src, mode);
    let label = match mode {
        SkillsMode::All => "all",
        SkillsMode::None => "none",
    };
    println!(
        "\nSkills status (--skills {label}, {} expected):",
        selected.len()
    );
    for container in skill_containers(home) {
        let present = selected
            .iter()
            .filter(|n| container.join(n).join("SKILL.md").is_file())
            .count();
        let kind = if is_dir_link(&container) {
            "folder-link "
        } else {
            "materialized"
        };
        println!(
            "  [{kind} {:2}/{:2}] {}",
            present,
            selected.len(),
            harness_core::text::slash(&container)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_install_and_uninstall_roundtrip_preserves_third_party_skills() {
        let tmp = env::temp_dir().join(format!("omh-skills-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        let src = tmp.join("skills");

        for name in ["harness", "autopilot"] {
            let dir = src.join(name);
            let agents_dir = dir.join("agents");
            fs::create_dir_all(&agents_dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
            fs::write(
                agents_dir.join("openai.yaml"),
                format!("interface:\n  display_name: \"{name}\"\n"),
            )
            .unwrap();
        }

        // Pre-populate a third-party skill directory in ~/.claude/skills/foreign.
        let foreign = home
            .join(".claude")
            .join("skills")
            .join("foreign-third-party");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("SKILL.md"), "---\nname: foreign\n---\n").unwrap();

        // Pre-existing unmanaged skill sharing a generic name (`autopilot`) is
        // never clobbered or hijacked by `--skills all`.
        let custom_autopilot = home.join(".claude").join("skills").join("autopilot");
        fs::create_dir_all(&custom_autopilot).unwrap();
        fs::write(custom_autopilot.join("SKILL.md"), "user custom autopilot\n").unwrap();

        // `None` is a no-op.
        install_skills_in(&home, &src, SkillsMode::None).unwrap();
        assert!(!home.join(".claude").join("skills").join("harness").exists());

        install_skills_in(&home, &src, SkillsMode::All).unwrap();
        let harness_dst = home.join(".claude").join("skills").join("harness");
        assert!(harness_dst.join("SKILL.md").is_file());
        assert!(harness_dst.join("agents").join("openai.yaml").is_file());
        assert!(harness_dst.join(OMH_MANAGED_MARKER).is_file());
        assert!(!is_dir_link(&harness_dst));
        assert!(foreign.join("SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(custom_autopilot.join("SKILL.md")).unwrap(),
            "user custom autopilot\n"
        );
        assert!(!custom_autopilot.join(OMH_MANAGED_MARKER).is_file());

        uninstall_skills_in(&home, &src, SkillsMode::All).unwrap();
        assert!(!home.join(".claude").join("skills").join("harness").exists());
        assert!(foreign.join("SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(custom_autopilot.join("SKILL.md")).unwrap(),
            "user custom autopilot\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_skills_source_prefers_active_checkout_over_data_mirror() {
        let tmp = env::temp_dir().join(format!("omh-skills-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let data = tmp.join("data");
        let empty_cwd = tmp.join("unrelated-cwd");
        let empty_exe = tmp.join("unrelated-bin").join("omh");

        let stale = data.join("skills").join("harness");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&empty_cwd).unwrap();
        fs::write(stale.join("SKILL.md"), "---\nname: harness\n---\nstale\n").unwrap();

        let fallback =
            resolve_skills_source_with(None, Some(&empty_cwd), Some(&empty_exe), &data, false)
                .expect("resolved fallback skills source");
        assert_eq!(fallback, data.join("skills"));

        let checkout = tmp.join("checkout");
        let checkout_harness = checkout.join("skills").join("harness");
        fs::create_dir_all(&checkout_harness).unwrap();
        fs::write(
            checkout_harness.join("SKILL.md"),
            "---\nname: harness\n---\ncheckout\n",
        )
        .unwrap();

        let from_cwd =
            resolve_skills_source_with(None, Some(&checkout), Some(&empty_exe), &data, false)
                .expect("resolved checkout skills");
        assert_eq!(from_cwd, checkout.join("skills"));

        let plugin_dir = tmp.join("plugin-root");
        let plugin_harness = plugin_dir.join("skills").join("harness");
        fs::create_dir_all(&plugin_harness).unwrap();
        fs::write(
            plugin_harness.join("SKILL.md"),
            "---\nname: harness\n---\nplugin\n",
        )
        .unwrap();

        let from_plugin = resolve_skills_source_with(
            Some(&plugin_dir),
            Some(&checkout),
            Some(&empty_exe),
            &data,
            false,
        )
        .expect("resolved plugin_root skills");
        assert_eq!(from_plugin, plugin_dir.join("skills"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn all_skills_in_repository_have_frontmatter_and_codex_openai_yaml() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let skills_dir = repo_root.join("skills");

        let all_skills = selected_skill_names(&skills_dir, SkillsMode::All);
        assert!(
            all_skills.len() >= 45,
            "expected at least 45 skills in repository, found {}",
            all_skills.len()
        );

        for skill in &all_skills {
            let dir = skills_dir.join(skill);
            let md = dir.join("SKILL.md");
            let content = fs::read_to_string(&md).unwrap();
            assert!(
                content.contains("name:"),
                "skill {skill:?} lacks frontmatter name field"
            );
            assert!(
                content.contains("description:"),
                "skill {skill:?} lacks frontmatter description field"
            );

            let openai_yaml = dir.join("agents").join("openai.yaml");
            assert!(
                openai_yaml.is_file(),
                "skill {skill:?} is missing Codex metadata at {}",
                openai_yaml.display()
            );
            let yaml_content = fs::read_to_string(&openai_yaml).unwrap();
            assert!(
                yaml_content.contains("display_name:")
                    && yaml_content.contains("short_description:")
                    && yaml_content.contains("default_prompt:")
                    && yaml_content.contains("allow_implicit_invocation: true"),
                "skill {skill:?} has incomplete agents/openai.yaml"
            );
        }
    }

    #[test]
    fn antigravity_hooks_install_idempotency_preserve_foreign_and_uninstall_roundtrip() {
        let tmp = env::temp_dir().join(format!(
            "omh_agy_hooks_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let hooks_path = tmp.join("hooks.json");
        let bin_file = tmp.join("bin").join("omh.exe");
        fs::create_dir_all(bin_file.parent().unwrap()).unwrap();
        fs::write(&bin_file, b"fake-omh").unwrap();

        // Pre-existing user hook must survive install and uninstall untouched.
        fs::write(
            &hooks_path,
            r#"{"user-linter":{"PostToolUse":[{"matcher":"run_command","hooks":[{"command":"./lint.sh"}]}]}}"#,
        )
        .unwrap();

        let bin_expr = format_antigravity_bin_expr(&bin_file, Some(&tmp));
        assert_eq!(bin_expr, "~/bin/omh.exe");

        assert!(install_antigravity_hooks_at(&hooks_path, &bin_expr).unwrap());
        // Second install is idempotent (no rewrite).
        assert!(!install_antigravity_hooks_at(&hooks_path, &bin_expr).unwrap());

        let rep = inspect_antigravity_hooks_at(&hooks_path, Some(&tmp), Some(&bin_file));
        assert_eq!(rep["installed"], true);
        assert_eq!(rep["binary_exists"], true);
        assert_eq!(rep["binary_current"], true);

        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(parsed.contains_key("user-linter"));
        assert!(parsed.contains_key(NAME));

        // Uninstall sets `"enabled": false` (so live Antigravity windows
        // hot-disable the hook immediately) and leaves `user-linter` intact.
        assert!(uninstall_antigravity_hooks_at(&hooks_path).unwrap());
        assert!(!uninstall_antigravity_hooks_at(&hooks_path).unwrap());
        let after_rep = inspect_antigravity_hooks_at(&hooks_path, Some(&tmp), Some(&bin_file));
        assert_eq!(after_rep["installed"], false);
        let after: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(after.contains_key("user-linter"));
        assert_eq!(after[NAME]["enabled"], false);

        // Reinstalling re-enables the full hook definition cleanly.
        assert!(install_antigravity_hooks_at(&hooks_path, &bin_expr).unwrap());
        assert_eq!(
            inspect_antigravity_hooks_at(&hooks_path, Some(&tmp), Some(&bin_file))["installed"],
            true
        );

        // Malformed non-empty `hooks.json` is never overwritten.
        let broken = "{ not valid json ";
        fs::write(&hooks_path, broken).unwrap();
        assert!(install_antigravity_hooks_at(&hooks_path, &bin_expr).is_err());
        assert_eq!(fs::read_to_string(&hooks_path).unwrap(), broken);

        let _ = fs::remove_dir_all(&tmp);
    }
}
