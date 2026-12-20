//! Self-diagnosis: what the runtime resolved, and what looks wrong.
//!
//! # Why this is a module rather than a shell script
//!
//! The `harness-doctor` skill used to run four Node one-liners that reached
//! into `~/.claude/plugins/cache` and re-derived paths the runtime already
//! knows. They were inherited from the JavaScript original and were wrong
//! here: they guessed at a layout this plugin does not control, and they could
//! not see `.omh/` state at all.
//!
//! Worse, a skill cannot run `omh` in the first place. The plugin's `bin/`
//! is not placed on the Bash tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset
//! there - both exist only inside the hook process. The one channel a skill
//! *can* reach is this plugin's MCP server, so the diagnosis has to be a tool.
//!
//! [`report_for`] is therefore the single source of truth: `omh doctor` prints
//! it and the `doctor` MCP tool returns the same value, inspecting resolved
//! paths, binary mirror freshness, Claude/Codex plugin & Antigravity hook
//! registration, `.omh/config.json`, multi-session `state.json`, active file
//! leases, recent `.omh/hook-events.jsonl` anomalies, workflow modes, and local
//! plus federated `filesystem-mcp-rs` memory health without mutating disk.

use std::fs;
use std::path::{Path, PathBuf};

use harness_core::store::{Config, State, continuation_file, notes_file};
use harness_core::text::slash;
use harness_core::{events, leases, memory, modes, paths};
use serde_json::{Value, json};

use crate::install;

/// Everything the runtime can determine about its own installation.
///
/// Never fails. A check that cannot be answered reports itself as unknown
/// rather than aborting the report, because the reason to run `doctor` at all
/// is usually that something is already broken.
#[cfg(test)]
fn report(state_dir: &Path) -> Value {
    let project = state_dir.parent().unwrap_or(state_dir);
    report_for(project, state_dir)
}

/// Project-aware diagnosis for callers that hold both the project directory and
/// its resolved `state_dir` (which is outside the project when `OMH_STATE_DIR`
/// is set).
pub fn report_for(project: &Path, state_dir: &Path) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "target": paths::host_triple(),
        "runtime": runtime(),
        "paths": resolved_paths(project, state_dir),
        "installed_versions": installed_versions(),
        "status_line": status_line(project),
        "antigravity_hooks": crate::setup::antigravity_hooks_report(project),
        "hooks_disabled": crate::hooks_globally_disabled(),
        "config": config(state_dir),
        "state": state(state_dir),
        "memory": memory_report(state_dir),
        "leases": active_leases(state_dir),
        "recent_hook_events": recent_hook_events(state_dir),
        "modes": active_modes(state_dir),
    })
}

/// Which copy of the binary is answering, and whether the stable mirror matches.
///
/// The launcher picks between a prebuilt binary, the `CLAUDE_PLUGIN_DATA`
/// cache, and a developer's `target/release`. When a fix appears not to have
/// taken effect, a stale copy winning that race is the usual cause, so the
/// path and whether the durable mirror matches it are stated outright.
fn runtime() -> Value {
    match std::env::current_exe() {
        Ok(exe) => {
            let stable = paths::plugin_data()
                .or_else(paths::user_dir)
                .map(|data| install::stable_binary(&data));
            let stable_current = stable
                .as_ref()
                .filter(|path| path.is_file())
                .map(|path| install::same_content(&exe, path));
            json!({
                "executable": slash(&exe),
                "stable_binary": optional(stable),
                "stable_current": stable_current,
            })
        }
        Err(error) => json!({ "executable": null, "error": error.to_string() }),
    }
}

fn resolved_paths(project: &Path, state_dir: &Path) -> Value {
    let omh_state_dir = std::env::var_os("OMH_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    json!({
        "plugin_root": optional(paths::plugin_root()),
        "plugin_data": optional(paths::plugin_data()),
        "project_dir": slash(project),
        "claude_project_dir": optional(paths::project_dir()),
        "omh_state_dir": optional(omh_state_dir),
        "claude_config": optional(paths::claude_config_dir()),
        "state_dir": slash(state_dir),
        "state_dir_exists": state_dir.is_dir(),
        "notes_file": present(&notes_file(state_dir)),
        "continuation_file": present(&continuation_file(state_dir)),
    })
}

/// Versions of this plugin sitting in Claude Code's plugin cache.
///
/// More than one is normal right after an update and harmless; none means the
/// plugin is loaded from a source checkout via `--plugin-dir` rather than
/// installed, which changes where a fix has to be applied.
/// Whether every installed copy is older than the binary answering.
///
/// `false` when nothing is installed at all: that is not staleness, it is a
/// checkout nobody has installed from, and saying otherwise would cry wolf on
/// every developer machine.
fn is_stale(installs: &[Value], current: &str) -> bool {
    !installs.is_empty()
        && !installs.iter().any(|install| {
            install["versions"]
                .as_array()
                .is_some_and(|versions| versions.iter().any(|version| version == current))
        })
}

fn scan_plugin_cache(cache: &Path) -> Vec<Value> {
    let Ok(marketplaces) = fs::read_dir(cache) else {
        return Vec::new();
    };

    let mut installs = Vec::new();
    for marketplace in marketplaces.flatten() {
        let dir = marketplace.path().join("oh-my-harness");
        let Ok(versions) = fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<String> = versions
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        if !found.is_empty() {
            installs.push(json!({
                "marketplace": marketplace.file_name().to_string_lossy(),
                "versions": found,
            }));
        }
    }
    installs
}

fn scan_antigravity_plugins(home: &Path, current_exe: Option<&Path>) -> Vec<Value> {
    let mut found = Vec::new();
    for root_name in [
        "config",
        "antigravity",
        "antigravity-cli",
        "antigravity-ide",
    ] {
        let dir = home
            .join(".gemini")
            .join(root_name)
            .join("plugins")
            .join("oh-my-harness");
        if !dir.is_dir() {
            continue;
        }
        let version = [
            dir.join("plugin.json"),
            dir.join(".claude-plugin").join("plugin.json"),
        ]
        .into_iter()
        .find_map(|manifest| {
            let raw = fs::read_to_string(manifest).ok()?;
            let doc: Value = serde_json::from_str(&raw).ok()?;
            doc.get("version")?.as_str().map(str::to_string)
        });
        let bin = install::stable_binary(&dir);
        let binary_exists = bin.is_file();
        let binary_current = current_exe
            .filter(|_| binary_exists)
            .map(|exe| install::same_content(exe, &bin));
        found.push(json!({
            "root": root_name,
            "path": slash(&dir),
            "version": version,
            "binary_exists": binary_exists,
            "binary_current": binary_current,
        }));
    }
    found
}

fn other_hosts_versions() -> (Value, bool) {
    let Some(home) = std::env::home_dir() else {
        return (
            json!({
                "codex": { "known": false, "installs": [] },
                "antigravity": [],
            }),
            false,
        );
    };

    let current = env!("CARGO_PKG_VERSION");
    let current_exe = std::env::current_exe().ok();

    let codex_cache = home.join(".codex").join("plugins").join("cache");
    let codex_installs = scan_plugin_cache(&codex_cache);
    let codex_stale = is_stale(&codex_installs, current);

    let antigravity = scan_antigravity_plugins(&home, current_exe.as_deref());
    let agy_stale = !antigravity.is_empty()
        && !antigravity
            .iter()
            .any(|entry| entry["version"].as_str() == Some(current));

    (
        json!({
            "codex": {
                "known": true,
                "cache": slash(&codex_cache),
                "installs": codex_installs,
                "stale": codex_stale,
            },
            "antigravity": antigravity,
        }),
        codex_stale || agy_stale,
    )
}

fn installed_versions() -> Value {
    let current = env!("CARGO_PKG_VERSION");
    let (other_hosts, other_stale) = other_hosts_versions();

    let Some(config) = paths::claude_config_dir() else {
        return json!({
            "known": false,
            "reason": "cannot locate the Claude config directory",
            "running": current,
            "stale": other_stale,
            "other_hosts": other_hosts,
        });
    };

    let cache = config.join("plugins").join("cache");
    let installs = scan_plugin_cache(&cache);

    // Whether any installed copy is as new as this binary.
    //
    // The host decides whether to update by comparing *version numbers*, not
    // commits, so a plugin that has moved on under the same number reads as
    // "already at the latest version" and keeps running the old binary - hooks,
    // MCP server and all - with nothing anywhere saying so. This is the one
    // place that can notice, because it is the only one holding both figures.
    let stale = is_stale(&installs, current) || other_stale;

    json!({
        "known": true,
        "cache": slash(&cache),
        "installs": installs,
        "running": current,
        "stale": stale,
        "other_hosts": other_hosts,
    })
}

/// Extract the binary path from a `statusLine.command` string (`"<path>" hud [args...]` or `<path> hud [args...]`).
fn binary_from_command(command: &str) -> Option<PathBuf> {
    install::parse_hud_command(command)
}

/// Whether either settings file points its status line at this runtime.
///
/// Both scopes are reported rather than just the first hit: a project-level
/// `settings.local.json` silently wins over the user one, and "I installed it
/// and see someone else's status line" is exactly that shadowing.
fn status_line(project: &Path) -> Value {
    let current_exe = std::env::current_exe().ok();

    let scopes = [
        ("user", install::Scope::User),
        ("project", install::Scope::Project),
    ];

    let reports: Vec<Value> = scopes
        .into_iter()
        .map(|(name, scope)| {
            let Ok(path) = install::settings_path(scope, project) else {
                return json!({ "scope": name, "settings": null });
            };
            let value: Option<Value> = fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok());

            match value.as_ref().and_then(|root| root.get("statusLine")) {
                Some(status) => {
                    let installed = install::is_ours(status);
                    let command = status.get("command").and_then(Value::as_str);
                    let bin = command.and_then(binary_from_command);
                    let binary_exists = bin.as_ref().map(|b| b.is_file());
                    let binary_current = bin.as_ref().and_then(|b| {
                        current_exe
                            .as_ref()
                            .filter(|_| b.is_file())
                            .map(|exe| install::same_content(exe, b))
                    });
                    json!({
                        "scope": name,
                        "settings": slash(&path),
                        "installed": installed,
                        "command": command,
                        "binary_exists": binary_exists,
                        "binary_current": binary_current,
                    })
                }
                None => json!({
                    "scope": name,
                    "settings": slash(&path),
                    "installed": false,
                    "command": Value::Null,
                }),
            }
        })
        .collect();

    json!(reports)
}

/// Configuration as it will actually be applied.
///
/// Reports the effective values, not the file's contents: a malformed
/// `config.json` loads as defaults by design, and only the effective view makes
/// that visible.
fn config(state_dir: &Path) -> Value {
    let path = state_dir.join("config.json");
    let parses = match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str::<Config>(&raw).is_ok(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    };
    let config = Config::load(state_dir);

    json!({
        "file": slash(&path),
        "exists": path.is_file(),
        "parses": parses,
        "guards": config.effective_guards().len(),
        "guards_customized": config.guards.is_some(),
        "extra_guards": config.extra_guards.len(),
        "protected_paths": config.effective_protected_paths().len(),
        "extra_protected_paths": config.extra_protected_paths.len(),
        "forbidden_tools": config.effective_forbidden_tools().len(),
        "keywords": config.keywords.len(),
        "ask_enabled": config.ask.enabled,
        "hud_ascii": config.hud.ascii,
        "max_continuations": config.continuation.max_iterations,
    })
}

fn state(state_dir: &Path) -> Value {
    let state = State::load(state_dir);
    let latest = state.latest_session();
    json!({
        "tracked_sessions": state.sessions.len(),
        "recent_files": state.recent_files.len(),
        "failure_streak": latest.and_then(|s| s.last_failure.as_ref().map(|failure| failure.count)),
        "continuations": latest.map_or(0, |s| s.continuations),
    })
}

/// Whether the local and bridged `filesystem-mcp-rs` memory databases open.
///
/// Opening is the check that matters: the store is SQLite, and a database left
/// by an incompatible build fails here rather than halfway through a session.
///
/// Absent databases are reported, never created.
fn memory_report(state_dir: &Path) -> Value {
    let database = memory::database(state_dir);
    let ext_report = match memory::external_fs_mcp_database_path() {
        Some(ext_path) => match memory::open_existing(&ext_path) {
            None => json!({ "database": slash(&ext_path), "exists": false }),
            Some(Ok(_)) => json!({ "database": slash(&ext_path), "exists": true, "opens": true }),
            Some(Err(err)) => json!({
                "database": slash(&ext_path),
                "exists": true,
                "opens": false,
                "error": err.to_string(),
            }),
        },
        None => Value::Null,
    };

    if !database.is_file() {
        return json!({
            "database": slash(&database),
            "exists": false,
            "external_fs_mcp": ext_report,
        });
    }

    match memory::open_existing(&database) {
        Some(Ok(_)) => json!({
            "database": slash(&database),
            "exists": true,
            "opens": true,
            "external_fs_mcp": ext_report,
        }),
        Some(Err(error)) => json!({
            "database": slash(&database),
            "exists": true,
            "opens": false,
            "error": error.to_string(),
            "external_fs_mcp": ext_report,
        }),
        None => json!({
            "database": slash(&database),
            "exists": false,
            "external_fs_mcp": ext_report,
        }),
    }
}

fn active_leases(state_dir: &Path) -> Value {
    let now = leases::now_unix_secs();
    let entries: Vec<Value> = leases::list_at(state_dir, now)
        .into_iter()
        .map(|l| l.to_json_at(now))
        .collect();
    json!(entries)
}

fn recent_hook_events(state_dir: &Path) -> Value {
    serde_json::to_value(events::recent(state_dir, 5)).unwrap_or_else(|_| json!([]))
}

/// Modes with saved state, and whether any is still running.
///
/// [`modes::Scope::Everywhere`] deliberately: a leftover active mode in another
/// session's file is what makes a later session refuse to stop, and scoping the
/// check to one session would hide precisely that.
fn active_modes(state_dir: &Path) -> Value {
    let Ok(modes) = modes::list(state_dir, modes::Scope::Everywhere) else {
        return json!([]);
    };

    let reports: Vec<Value> = modes
        .into_iter()
        .map(|(mode, states)| {
            json!({
                "mode": mode,
                "active": states.iter().any(modes::ModeState::is_active),
            })
        })
        .collect();

    json!(reports)
}

fn optional(path: Option<PathBuf>) -> Value {
    match path {
        Some(path) => Value::String(slash(&path)),
        None => Value::Null,
    }
}

fn present(path: &Path) -> Value {
    json!({ "path": slash(path), "exists": path.is_file() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report must survive a project that has never run the plugin - that
    /// is the state a first-time user runs `doctor` in - and must leave it
    /// untouched. An earlier version opened the memory store here, which
    /// created the database and the `.omh` directory around it.
    #[test]
    fn reports_on_an_untouched_directory_without_creating_one() {
        let dir = std::env::temp_dir().join("harness-doctor-empty");
        fs::remove_dir_all(&dir).ok();

        let report = report(&dir);

        assert_eq!(report["paths"]["state_dir_exists"], false);
        assert_eq!(report["config"]["exists"], false);
        assert_eq!(report["config"]["parses"], true);
        assert!(report["config"]["guards"].as_u64().unwrap() > 0);
        assert_eq!(report["memory"]["exists"], false);
        assert_eq!(report["leases"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            report["recent_hook_events"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(report["modes"].as_array().map(Vec::len), Some(0));
        assert!(
            !dir.exists(),
            "doctor created state in a project that had none"
        );
    }

    /// A `config.json` that does not parse loads as defaults, and the report has
    /// to say so - otherwise the user sees working defaults and never learns
    /// their settings are being ignored.
    #[test]
    fn malformed_config_is_reported_as_not_parsing() {
        let dir = std::env::temp_dir().join("harness-doctor-badconfig");
        let state = dir.join(paths::STATE_DIR_NAME);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("config.json"), "{ not json").unwrap();

        let report = config(&state);

        assert_eq!(report["exists"], true);
        assert_eq!(report["parses"], false);
        assert_eq!(report["ask_enabled"], false);

        fs::remove_dir_all(&dir).ok();
    }

    fn install(versions: &[&str]) -> Value {
        json!({ "marketplace": "oh-my-harness", "versions": versions })
    }

    /// The case that cost a day: eleven commits shipped under one version
    /// number, so the host saw nothing to update and kept the old binary.
    #[test]
    fn an_install_that_never_moved_reads_as_stale() {
        assert!(is_stale(&[install(&["0.1.0"])], "0.2.0"));
    }

    #[test]
    fn the_running_version_being_installed_is_not_stale() {
        assert!(!is_stale(&[install(&["0.1.0", "0.2.0"])], "0.2.0"));
        assert!(!is_stale(&[install(&["0.2.0"])], "0.2.0"));
    }

    /// A checkout nobody installed from is not stale, and must not be nagged.
    #[test]
    fn nothing_installed_is_not_stale() {
        assert!(!is_stale(&[], "0.2.0"));
    }

    /// Two marketplaces, one of them current, is current.
    #[test]
    fn any_install_being_current_is_enough() {
        let installs = [install(&["0.1.0"]), install(&["0.2.0"])];
        assert!(!is_stale(&installs, "0.2.0"));
    }

    #[test]
    fn extracts_binary_path_from_quoted_status_line_command() {
        assert_eq!(
            binary_from_command(r#""C:/Users/me/.omh/bin/x86_64-pc-windows-msvc/omh.exe" hud"#),
            Some(PathBuf::from(
                "C:/Users/me/.omh/bin/x86_64-pc-windows-msvc/omh.exe"
            ))
        );
        assert_eq!(
            binary_from_command(
                r#""C:/Users/me/.omh/bin/x86_64-pc-windows-msvc/omh.exe" hud --compact-percent 42"#
            ),
            Some(PathBuf::from(
                "C:/Users/me/.omh/bin/x86_64-pc-windows-msvc/omh.exe"
            ))
        );
        assert_eq!(
            binary_from_command("/usr/local/bin/omh hud"),
            Some(PathBuf::from("/usr/local/bin/omh"))
        );
        assert_eq!(
            binary_from_command("/usr/local/bin/omh hud --ascii"),
            Some(PathBuf::from("/usr/local/bin/omh"))
        );
        assert_eq!(binary_from_command("other-tool"), None);
        assert_eq!(binary_from_command("other-hud"), None);
    }

    #[test]
    fn report_for_uses_explicit_project_for_status_line_when_state_is_centralized() {
        let tmp = std::env::temp_dir().join("harness-doctor-centralized");
        let _ = fs::remove_dir_all(&tmp);
        let project = tmp.join("repo");
        let state = tmp.join("central-state").join("repo-12345678");
        let claude_dir = project.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let exe = std::env::current_exe().unwrap();
        let settings = json!({
            "statusLine": {
                "type": "command",
                "command": format!("\"{}\" hud", slash(&exe))
            }
        });
        fs::write(
            claude_dir.join("settings.local.json"),
            serde_json::to_string(&settings).unwrap(),
        )
        .unwrap();

        let rep = report_for(&project, &state);
        assert_eq!(rep["paths"]["project_dir"], slash(&project));
        assert_eq!(rep["paths"]["state_dir"], slash(&state));
        let scopes = rep["status_line"].as_array().unwrap();
        let proj_scope = scopes.iter().find(|s| s["scope"] == "project").unwrap();
        assert_eq!(proj_scope["installed"], true);
        assert_eq!(proj_scope["binary_exists"], true);
        assert_eq!(proj_scope["binary_current"], true);

        // Verify Codex cache & Antigravity plugin scanners on a synthetic home tree.
        let fake_home = tmp.join("home");
        let codex_cache = fake_home.join(".codex").join("plugins").join("cache");
        let codex_ver = codex_cache
            .join("oh-my-harness")
            .join("oh-my-harness")
            .join("0.1.0");
        fs::create_dir_all(&codex_ver).unwrap();
        let codex_found = scan_plugin_cache(&codex_cache);
        assert_eq!(codex_found.len(), 1);
        assert_eq!(codex_found[0]["versions"], json!(["0.1.0"]));

        let agy_dir = fake_home
            .join(".gemini")
            .join("antigravity")
            .join("plugins")
            .join("oh-my-harness");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::write(agy_dir.join("plugin.json"), r#"{"version":"0.1.0"}"#).unwrap();
        let agy_found = scan_antigravity_plugins(&fake_home, Some(&exe));
        assert_eq!(agy_found.len(), 1);
        assert_eq!(agy_found[0]["root"], "antigravity");
        assert_eq!(agy_found[0]["version"], "0.1.0");

        let _ = fs::remove_dir_all(&tmp);
    }
}
