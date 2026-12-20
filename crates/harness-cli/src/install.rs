//! Status line installation.
//!
//! A plugin cannot declare `statusLine` - Claude Code accepts only `agent` and
//! `subagentStatusLine` from a plugin's settings - so the status line has to be
//! written into the user's or the project's own settings file. Two problems
//! follow, and this module owns both:
//!
//! 1. **A path that survives updates.** The installed plugin lives under
//!    `plugins/cache/<marketplace>/<plugin>/<version>/`, so a path into it goes
//!    stale on every update. The binary is instead mirrored into
//!    `CLAUDE_PLUGIN_DATA`, which updates leave alone, and `session-start`
//!    refreshes that copy whenever the plugin's own binary changes.
//! 2. **Not destroying what was there.** The previous `statusLine` is saved
//!    next to the settings file and restored by `uninstall`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use harness_core::paths;
use harness_core::text::slash;

/// Where the status line is installed.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Scope {
    /// `~/.claude/settings.json` (or `$CLAUDE_CONFIG_DIR`): every project.
    User,
    /// `.claude/settings.local.json` in the project: this checkout only, ungitted.
    Project,
}

const STATUS_LINE_KEY: &str = "statusLine";

/// Stable location of the binary inside the plugin's data directory.
///
/// The same path the launchers fall back to, so a copy placed here by an
/// install and one built there by cargo are one and the same file.
pub fn stable_binary(data: &Path) -> PathBuf {
    // From the bin target itself, not a literal: the last rename left a stale
    // copy of this name behind and the mirrored binary silently stopped being
    // found. Cargo knows the answer, so it is asked.
    let name = if cfg!(windows) {
        concat!(env!("CARGO_BIN_NAME"), ".exe")
    } else {
        env!("CARGO_BIN_NAME")
    };
    data.join("bin").join(paths::host_triple()).join(name)
}

/// Mirror the running binary into the data directory if the copy differs.
///
/// Replacement is rename-based because a running executable cannot be
/// overwritten on Windows - and one is often running, since the status line
/// renders continuously. It can be renamed, though, so the old copy is moved
/// aside and the new one moved in. The aside copy is removed when possible; if
/// a render still holds it, the next sync removes it instead.
pub fn sync_binary(data: &Path) -> io::Result<PathBuf> {
    sync_binary_to(&stable_binary(data))
}

fn append_suffix(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let Some(file_name) = path.file_name() else {
        return Err(io::Error::other("target path has no file name"));
    };
    let mut name = file_name.to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// True when `candidate_name` is a retired `.old` artifact produced while
/// replacing `target` (matching `<target_name>.old`, `<target_name>.<digits>.old`,
/// `<target_name>.old.<digits>`, or legacy `<stem>.old` / `<stem>.old<digits>` /
/// `<stem>.old.<digits>`). Never matches `.old` files belonging to other binaries
/// in shared directories such as `~/.cargo/bin`.
fn is_target_retired_file(
    candidate_name: &str,
    target_name: &str,
    target_stem: Option<&str>,
) -> bool {
    if let Some(rest) = candidate_name.strip_prefix(target_name)
        && let Some(after_dot) = rest.strip_prefix('.')
    {
        if after_dot == "old" {
            return true;
        }
        if let Some(digits) = after_dot.strip_suffix(".old")
            && is_ascii_digits(digits)
        {
            return true;
        }
        if let Some(digits) = after_dot.strip_prefix("old.")
            && is_ascii_digits(digits)
        {
            return true;
        }
    }

    if let Some(stem) = target_stem
        && stem != target_name
        && let Some(rest) = candidate_name.strip_prefix(stem)
        && let Some(after_dot) = rest.strip_prefix('.')
    {
        if after_dot == "old" {
            return true;
        }
        if let Some(digits) = after_dot.strip_prefix("old.")
            && is_ascii_digits(digits)
        {
            return true;
        }
        if let Some(digits) = after_dot.strip_prefix("old")
            && is_ascii_digits(digits)
        {
            return true;
        }
    }

    false
}

fn sweep_retired_binaries(parent: &Path, target: &Path) {
    let Some(target_name) = target.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let target_stem = target.file_stem().and_then(|s| s.to_str());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(candidate) = name.to_str()
            && is_target_retired_file(candidate, target_name, target_stem)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Mirror the running binary to an explicit target file path if the copy differs.
///
/// Uses the same atomic stage-and-rename replacement as [`sync_binary`], so
/// updating `~/.cargo/bin/omh.exe` or a plugin data mirror succeeds even while
/// an instance of the binary is currently executing.
pub fn sync_binary_to(target: &Path) -> io::Result<PathBuf> {
    let source = std::env::current_exe()?;

    if same_content(&source, target) {
        return Ok(target.to_path_buf());
    }

    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("stable binary path has no parent"))?;
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let staged = append_suffix(target, &format!(".{pid}.new"))?;
    let base_retired = append_suffix(target, ".old")?;
    if let Err(err) = fs::copy(&source, &staged) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }

    // Sweep any unlocked retired copies of `target` left by earlier syncs.
    sweep_retired_binaries(parent, target);

    if target.exists() {
        // A long-lived `omh mcp` process from an earlier sync may still hold
        // `<target>.old` open on Windows; probe numbered/PID-suffixed aside names
        // until `fs::rename(target, &retired)` succeeds.
        let mut retired_path = None;
        let mut candidates = vec![base_retired];
        for idx in 1..=32u32 {
            candidates.push(append_suffix(target, &format!(".{idx}.old"))?);
        }
        candidates.push(append_suffix(target, &format!(".{pid}.old"))?);
        let mut last_err = None;
        for cand in candidates {
            if cand.exists() {
                let _ = fs::remove_file(&cand);
            }
            match fs::rename(target, &cand) {
                Ok(()) => {
                    retired_path = Some(cand);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let Some(retired) = retired_path else {
            let _ = fs::remove_file(&staged);
            return Err(last_err.unwrap_or_else(|| io::Error::other("failed to rename old binary")));
        };
        if let Err(err) = fs::rename(&staged, target) {
            let _ = fs::rename(&retired, target);
            let _ = fs::remove_file(&staged);
            return Err(err);
        }
        let _ = fs::remove_file(&retired);
    } else if let Err(err) = fs::rename(&staged, target) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    Ok(target.to_path_buf())
}

/// True when both files exist and hold identical bytes (or are the same file).
pub(crate) fn same_content(left: &Path, right: &Path) -> bool {
    if let (Ok(a), Ok(b)) = (left.canonicalize(), right.canonicalize())
        && a == b
    {
        return true;
    }

    let (Ok(left_meta), Ok(right_meta)) = (fs::metadata(left), fs::metadata(right)) else {
        return false;
    };
    if left_meta.len() != right_meta.len() {
        return false;
    }

    matches!((fs::read(left), fs::read(right)), (Ok(a), Ok(b)) if a == b)
}

/// Settings file a scope writes to.
pub fn settings_path(scope: Scope, project: &Path) -> io::Result<PathBuf> {
    match scope {
        Scope::User => paths::claude_config_dir()
            .map(|dir| dir.join("settings.json"))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "cannot locate the home directory")
            }),
        Scope::Project => Ok(project.join(".claude").join("settings.local.json")),
    }
}

/// Point `statusLine` at the stable binary, saving whatever was there before.
///
/// Re-running is safe. The backup is written only when the current status line
/// is someone else's: re-installing over our own would otherwise replace the
/// saved original with a copy of ourselves, and `uninstall` could never give
/// the user their old status line back.
pub fn install(scope: Scope, project: &Path, data: &Path) -> io::Result<String> {
    let binary = sync_binary(data)?;
    let settings = settings_path(scope, project)?;
    let mut root = read_settings(&settings)?;
    let backup = backup_path(&settings);

    let previous = root.get(STATUS_LINE_KEY).cloned();
    if !previous.as_ref().is_some_and(is_ours) {
        write_json(&backup, &previous.unwrap_or(Value::Null))?;
    }

    let command = format!("\"{}\" hud", slash(&binary));
    root.insert(
        STATUS_LINE_KEY.to_string(),
        json!({ "type": "command", "command": command }),
    );
    write_json(&settings, &Value::Object(root))?;

    Ok(format!(
        "status line installed in {}\n  command: {command}\n  previous status line saved to {}\nRestart Claude Code to see it.",
        slash(&settings),
        slash(&backup)
    ))
}

/// Restore the status line that `install` replaced.
///
/// Refuses when the current status line is not ours: the user has changed it
/// since, and restoring a stale backup over their choice would be wrong.
pub fn uninstall(scope: Scope, project: &Path) -> io::Result<String> {
    let settings = settings_path(scope, project)?;
    let mut root = read_settings(&settings)?;
    let backup = backup_path(&settings);

    if !root.get(STATUS_LINE_KEY).is_some_and(is_ours) {
        return Err(io::Error::other(format!(
            "the status line in {} is not oh-my-harness's; leaving it untouched",
            slash(&settings)
        )));
    }

    let restored = match fs::read_to_string(&backup) {
        Ok(raw) => serde_json::from_str::<Value>(&raw).map_err(io::Error::other)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(err) => return Err(err),
    };

    let outcome = if restored.is_null() {
        root.remove(STATUS_LINE_KEY);
        "status line removed"
    } else {
        root.insert(STATUS_LINE_KEY.to_string(), restored);
        "previous status line restored"
    };
    write_json(&settings, &Value::Object(root))?;

    if backup.exists() {
        fs::remove_file(&backup)?;
    }
    Ok(format!(
        "{outcome} in {}\nRestart Claude Code to see it.",
        slash(&settings)
    ))
}

/// Extract the binary path from a `statusLine.command` string that invokes `hud`.
///
/// Accepts both quoted (`"C:/.../omh.exe" hud ...`) and unquoted (`/usr/bin/omh hud ...`)
/// forms, with optional trailing flags after `hud`, and requires whitespace before `hud`.
pub(crate) fn parse_hud_command(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    let (bin_part, rest) = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end_quote = after_quote.find('"')?;
        (&after_quote[..end_quote], &after_quote[end_quote + 1..])
    } else {
        let split = trimmed.find(char::is_whitespace)?;
        (&trimmed[..split], &trimmed[split..])
    };

    if bin_part.is_empty() || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut tokens = rest.split_whitespace();
    if tokens.next()? != "hud" {
        return None;
    }
    Some(PathBuf::from(bin_part))
}

/// Whether a `statusLine` value runs this binary's `hud`.
///
/// `pub(crate)` so `doctor` reports the same verdict `install`/`uninstall` act
/// on; two independent notions of "ours" would drift apart silently.
pub(crate) fn is_ours(value: &Value) -> bool {
    let bin_name = env!("CARGO_BIN_NAME");
    let test_prefix = format!("{}-", bin_name.to_ascii_lowercase());
    value
        .get("command")
        .and_then(Value::as_str)
        .and_then(parse_hud_command)
        .and_then(|bin| bin.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case(bin_name)
                || stem.to_ascii_lowercase().starts_with(&test_prefix)
        })
}

fn backup_path(settings: &Path) -> PathBuf {
    let mut name = settings.file_name().unwrap_or_default().to_os_string();
    name.push(".omh-statusline-backup.json");
    settings.with_file_name(name)
}

/// Parse a settings file; a missing one is an empty object.
///
/// A malformed one is an error, deliberately. Rewriting a file we could not
/// read would silently discard every setting in it.
fn read_settings(path: &Path) -> io::Result<Map<String, Value>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(err),
    };

    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a JSON object", slash(path)),
        )),
        Err(err) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid JSON ({err}); not touching it", slash(path)),
        )),
    }
}

/// Write pretty JSON atomically. Key order is preserved (`preserve_order`), so
/// the user's settings file keeps its layout apart from the one key we change.
fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut rendered = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
    rendered.push('\n');

    let staged = append_suffix(path, &format!(".{}.tmp", std::process::id()))?;
    fs::write(&staged, rendered)?;
    if let Err(err) = fs::rename(&staged, path) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harness-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn recognizes_its_own_status_line() {
        assert!(is_ours(&json!({ "command": "\"C:/x/bin/omh.exe\" hud" })));
        assert!(is_ours(
            &json!({ "command": "\"C:/x/bin/omh.exe\" hud --compact-percent 42" })
        ));
        assert!(is_ours(&json!({ "command": "/usr/local/bin/omh hud" })));
        assert!(!is_ours(&json!({ "command": "node omc-hud.mjs" })));
        assert!(!is_ours(&json!({ "command": "/Users/omh/bin/other hud" })));
        assert!(!is_ours(&json!({ "command": "omh-other-hud" })));
        assert!(!is_ours(
            &json!({ "command": "\"C:/x/omh.exe\" hook stop" })
        ));
    }

    /// The full cycle against a settings file that already has a foreign status
    /// line and unrelated keys: install, reinstall, uninstall.
    #[test]
    fn install_is_reversible_and_idempotent() {
        let project = scratch("cycle");
        let data = project.join("data");
        let settings = settings_path(Scope::Project, &project).unwrap();
        let original = json!({
            "model": "opus",
            "statusLine": { "type": "command", "command": "node omc-hud.mjs" },
            "zeta": 1
        });
        write_json(&settings, &original).unwrap();

        install(Scope::Project, &project, &data).expect("install");
        install(Scope::Project, &project, &data).expect("reinstall");

        let installed = read_settings(&settings).unwrap();
        assert!(is_ours(&installed[STATUS_LINE_KEY]));
        assert_eq!(installed["model"], "opus");
        // preserve_order keeps the user's key order.
        let keys: Vec<&String> = installed.keys().collect();
        assert_eq!(keys, ["model", "statusLine", "zeta"]);
        assert!(stable_binary(&data).exists());

        uninstall(Scope::Project, &project).expect("uninstall");
        let restored = read_settings(&settings).unwrap();
        assert_eq!(Value::Object(restored), original);
        assert!(!backup_path(&settings).exists());

        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn uninstall_without_prior_status_line_removes_the_key() {
        let project = scratch("fresh");
        let data = project.join("data");
        let settings = settings_path(Scope::Project, &project).unwrap();

        install(Scope::Project, &project, &data).expect("install");
        uninstall(Scope::Project, &project).expect("uninstall");

        assert!(
            !read_settings(&settings)
                .unwrap()
                .contains_key(STATUS_LINE_KEY)
        );
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn uninstall_refuses_a_foreign_status_line() {
        let project = scratch("foreign");
        let settings = settings_path(Scope::Project, &project).unwrap();
        write_json(
            &settings,
            &json!({ "statusLine": { "command": "node x.mjs" } }),
        )
        .unwrap();

        assert!(uninstall(Scope::Project, &project).is_err());
        let _ = fs::remove_dir_all(&project);
    }

    /// Rewriting a file we could not parse would wipe the user's settings.
    #[test]
    fn malformed_settings_are_never_rewritten() {
        let project = scratch("malformed");
        let data = project.join("data");
        let settings = settings_path(Scope::Project, &project).unwrap();
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, "{ not json").unwrap();

        assert!(install(Scope::Project, &project, &data).is_err());
        assert_eq!(fs::read_to_string(&settings).unwrap(), "{ not json");
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn sync_is_a_no_op_when_the_copy_matches() {
        let data = scratch("sync");
        let first = sync_binary(&data).expect("first sync");
        let stamp = fs::metadata(&first).unwrap().modified().unwrap();

        let second = sync_binary(&data).expect("second sync");
        assert_eq!(first, second);
        assert_eq!(fs::metadata(&second).unwrap().modified().unwrap(), stamp);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn sync_binary_to_preserves_foreign_old_files_and_sweeps_only_its_own() {
        let dir = scratch("foreign-old");
        let target_name = if cfg!(windows) { "omh.exe" } else { "omh" };
        let target = dir.join(target_name);
        fs::write(&target, b"stale omh binary").unwrap();

        let foreign = ["other-tool.exe.old", "gitnexus.old", "omh-helper.exe.old"];
        for name in foreign {
            fs::write(dir.join(name), b"keep me").unwrap();
        }

        let mut ours_retired = vec![
            format!("{target_name}.old"),
            format!("{target_name}.2.old"),
            format!("{target_name}.old.3"),
        ];
        if cfg!(windows) {
            ours_retired.extend([
                "omh.old".to_string(),
                "omh.old.1".to_string(),
                "omh.old9999".to_string(),
            ]);
        }
        for name in &ours_retired {
            fs::write(dir.join(name), b"stale retired omh").unwrap();
        }

        sync_binary_to(&target).expect("sync succeeds");
        assert!(same_content(&std::env::current_exe().unwrap(), &target));

        for name in foreign {
            assert!(
                dir.join(name).is_file(),
                "foreign file {name} must remain untouched"
            );
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"keep me");
        }
        for name in &ours_retired {
            assert!(
                !dir.join(name).exists(),
                "retired omh artifact {name} should have been swept"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
