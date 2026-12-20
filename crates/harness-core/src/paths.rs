//! Where the plugin lives and where it is allowed to keep things.
//!
//! Claude Code exports three path variables to a hook process. The distinction
//! that matters: `CLAUDE_PLUGIN_ROOT` is the installation directory and is
//! replaced wholesale on update, while `CLAUDE_PLUGIN_DATA` survives it. Caches
//! and built binaries therefore belong in the latter — anything written under
//! the root is lost on the next `claude plugin update`.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Project-local state directory, sibling to `.git`.
pub const STATE_DIR_NAME: &str = ".omh";

/// Installation directory of the plugin.
///
/// Checks Claude Code's `CLAUDE_PLUGIN_ROOT` first, then the portable /
/// Antigravity `PLUGIN_ROOT` exported to plugin hooks and MCP servers.
/// Absent when the binary is run by hand rather than as a hook, so callers get
/// an `Option` instead of a fabricated path.
pub fn plugin_root() -> Option<PathBuf> {
    non_empty("CLAUDE_PLUGIN_ROOT").or_else(|| non_empty("PLUGIN_ROOT"))
}

/// Persistent per-plugin directory that survives plugin updates.
///
/// Checks `CLAUDE_PLUGIN_DATA` (Claude Code) and `PLUGIN_DATA` (Antigravity).
pub fn plugin_data() -> Option<PathBuf> {
    non_empty("CLAUDE_PLUGIN_DATA").or_else(|| non_empty("PLUGIN_DATA"))
}

/// Project root as Claude Code sees it.
///
/// `None` outside a hook. Most callers want [`project`], which decides what to
/// do about that; this one exists for `doctor`, which reports the raw fact.
pub fn project_dir() -> Option<PathBuf> {
    non_empty("CLAUDE_PROJECT_DIR")
}

/// The project to act on: what Claude Code says, else the working directory.
///
/// Every entry point needs this and each had its own copy of the fallback
/// chain. One of them disagreeing - falling back to `.` where another used the
/// working directory - would put a session's state in two places, which is the
/// kind of split nobody notices until state goes missing.
pub fn project() -> PathBuf {
    project_dir()
        .or_else(|| env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The state directory for the project being acted on.
pub fn state_dir() -> PathBuf {
    state_dir_for(&project())
}

/// Where `project` keeps its state.
///
/// **The only place this is decided.** Eleven call sites used to join
/// `STATE_DIR_NAME` themselves. That was harmless while the answer was a
/// constant, and stopped being harmless the moment it was not.
///
/// Normally `<project>/.omh`. When `OMH_STATE_DIR` names a directory, state
/// goes to `<OMH_STATE_DIR>/<identity>` instead, shared by every git worktree
/// of the same repository - see [`project_id`].
pub fn state_dir_for(project: &Path) -> PathBuf {
    match non_empty("OMH_STATE_DIR") {
        Some(root) => root.join(project_id(project)),
        None => project.join(STATE_DIR_NAME),
    }
}

/// A stable name for the repository `project` belongs to.
///
/// Every linked worktree of a repository must resolve to the same name - that
/// is the whole point of centralizing state. `teleport` makes a worktree per
/// task, and notes and memory describe the project, not the checkout.
///
/// `--git-common-dir` is what makes it work: from inside a linked worktree it
/// still points at the main repository's `.git`. Outside a repository the
/// project directory is its own identity.
///
/// The digest disambiguates two repositories that share a directory name; the
/// readable half is there so a person can find the directory.
/// One answer to "which project is this", used wherever something has to be
/// named per project but stored somewhere shared: the centralised state
/// directory, and the zellij session names, which are machine-global.
pub fn project_id(project: &Path) -> String {
    let main = main_worktree(project)
        .or_else(|| fs::canonicalize(project).ok())
        .unwrap_or_else(|| project.to_path_buf());

    let mut normalized = crate::text::slash(&main);
    if normalized.len() > 1 {
        normalized = normalized.trim_end_matches('/').to_string();
    }
    if cfg!(windows) {
        normalized = normalized.to_lowercase();
    }

    let name = Path::new(&normalized)
        .file_name()
        .map(|name| crate::text::slug(&name.to_string_lossy(), 40))
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| "project".to_string());

    format!("{name}-{}", &crate::text::digest(&normalized)[..8])
}

fn resolve_common_git_dir(raw_common: PathBuf) -> Option<PathBuf> {
    if raw_common.as_os_str().is_empty() {
        return None;
    }
    let common = fs::canonicalize(&raw_common).unwrap_or(raw_common);
    // `<main>/.git` for a standard repository or linked worktree resolves to
    // `<main>`; bare repositories (`foo.git`) and submodule gitdirs
    // (`.git/modules/<sub>`) keep their own path so distinct repos never
    // collapse onto their shared parent directory.
    if common.file_name() == Some(OsStr::new(".git")) {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}

/// The main worktree of the repository containing `project`.
///
/// Only called when `OMH_STATE_DIR` is set, so the default path costs no
/// process launch - and hooks run this on every single tool call.
fn main_worktree(project: &Path) -> Option<PathBuf> {
    crate::handles::seal_std_handles();

    let abs = std::process::Command::new("git")
        .current_dir(project)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string()))
        .filter(|path| !path.as_os_str().is_empty());

    let raw_common = abs.or_else(|| {
        let output = std::process::Command::new("git")
            .current_dir(project)
            .args(["rev-parse", "--git-common-dir"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        let rel = PathBuf::from(trimmed);
        Some(if rel.is_absolute() {
            rel
        } else {
            project.join(rel)
        })
    })?;

    resolve_common_git_dir(raw_common)
}

/// Host-neutral home for things that must outlive a plugin update: `~/.omh`.
///
/// `CLAUDE_PLUGIN_DATA` is the better home when it exists, but Claude Code only
/// exports it to hook processes - a user running `omh install` from a terminal
/// has no such variable, and the other agents never set one. This is where the
/// binary they are pointed at lives, so their config survives an update of the
/// plugin that shipped it.
///
/// `None` only when no home directory can be determined.
pub fn user_dir() -> Option<PathBuf> {
    env::home_dir().map(|home| home.join(STATE_DIR_NAME))
}

/// Claude Code's user configuration directory: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
///
/// `None` only when no home directory can be determined, which callers must
/// report rather than paper over with a relative path.
pub fn claude_config_dir() -> Option<PathBuf> {
    non_empty("CLAUDE_CONFIG_DIR").or_else(|| env::home_dir().map(|home| home.join(".claude")))
}

/// Target triple this binary was built for.
///
/// The launcher scripts use the same string to pick a directory under `bin/`,
/// so a mismatch between the two shows up as "binary not found" rather than as
/// an exec format error at hook time.
pub fn host_triple() -> &'static str {
    // Resolved at compile time from the platform cfg rather than at runtime:
    // the value describes the binary itself, not the machine running it.
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else {
        "unknown"
    }
}

/// Read an environment variable, treating empty as unset.
///
/// Claude Code exports the variable as an empty string in some contexts, and an
/// empty `PathBuf` silently resolves to the current directory — which would
/// scatter plugin state into whatever project happens to be open.
fn non_empty(key: &str) -> Option<PathBuf> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => Some(PathBuf::from(value.trim())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env vars are process-global, so these run under one lock rather than
    /// racing each other through the same variable.
    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Var(&'static str, Option<String>);

    impl Var {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = env::var(key).ok();
            // SAFETY: the mutex above serializes every test that touches the
            // environment, and each restores what it found on drop.
            match value {
                Some(value) => unsafe { env::set_var(key, value) },
                None => unsafe { env::remove_var(key) },
            }
            Var(key, previous)
        }
    }

    impl Drop for Var {
        fn drop(&mut self) {
            match self.1.take() {
                Some(value) => unsafe { env::set_var(self.0, value) },
                None => unsafe { env::remove_var(self.0) },
            }
        }
    }

    #[test]
    fn state_lives_in_the_project_by_default() {
        let _lock = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _var = Var::set("OMH_STATE_DIR", None);

        let project = PathBuf::from("/work/repo");

        assert_eq!(state_dir_for(&project), project.join(".omh"));
    }

    /// The point of a centralized root: state no longer sits inside the
    /// checkout, so a linked worktree cannot take it away when it is removed.
    #[test]
    fn a_central_root_moves_state_out_of_the_project() {
        let _lock = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _var = Var::set("OMH_STATE_DIR", Some("/central"));

        let resolved = state_dir_for(Path::new("/work/repo"));

        assert!(resolved.starts_with("/central"), "{resolved:?}");
        assert!(!resolved.starts_with("/work/repo"), "{resolved:?}");
    }

    /// An empty value is not a request to centralize anything.
    #[test]
    fn an_empty_central_root_is_ignored() {
        let _lock = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _var = Var::set("OMH_STATE_DIR", Some("   "));

        let project = PathBuf::from("/work/repo");

        assert_eq!(state_dir_for(&project), project.join(".omh"));
    }

    /// Two repositories sharing a directory name must not share state. The
    /// readable half of the identity collides; the digest is what separates
    /// them.
    #[test]
    fn same_named_projects_get_different_identities() {
        let one = project_id(Path::new("/a/shared-name"));
        let two = project_id(Path::new("/b/shared-name"));

        assert_ne!(one, two);
        assert!(one.starts_with("shared-name-"), "{one}");
        assert!(two.starts_with("shared-name-"), "{two}");
    }

    /// The identity has to be usable as a single directory name.
    #[test]
    fn an_identity_is_a_safe_single_path_segment() {
        let name = project_id(Path::new("/tmp/Weird Name!! v2"));

        assert!(!name.contains('/') && !name.contains('\\'), "{name}");
        assert!(!name.contains(' '), "{name}");
        assert!(!name.is_empty());
    }

    #[test]
    fn an_unset_variable_reads_as_absent() {
        let _lock = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _var = Var::set("OMH_STATE_DIR", Some(""));

        assert!(non_empty("OMH_STATE_DIR").is_none());
    }

    #[test]
    fn non_empty_trims_surrounding_whitespace() {
        let _lock = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _var = Var::set("OMH_STATE_DIR", Some("  /central/state  "));

        assert_eq!(
            non_empty("OMH_STATE_DIR"),
            Some(PathBuf::from("/central/state"))
        );
    }

    #[test]
    fn project_id_normalizes_separators_trailing_slashes_and_verbatim_prefix() {
        let base = project_id(Path::new("C:/NonExistentRepoForTest"));
        assert_eq!(project_id(Path::new(r"C:\NonExistentRepoForTest")), base);
        assert_eq!(project_id(Path::new("C:/NonExistentRepoForTest/")), base);
        assert_eq!(
            project_id(Path::new(r"\\?\C:\NonExistentRepoForTest")),
            base
        );
        if cfg!(windows) {
            assert_eq!(project_id(Path::new(r"c:\nonexistentrepofortest")), base);
        }
    }

    #[test]
    fn common_git_dir_strips_dot_git_only_and_preserves_submodules_and_bare_repos() {
        assert_eq!(
            resolve_common_git_dir(PathBuf::from("/work/my-repo/.git")),
            Some(PathBuf::from("/work/my-repo"))
        );
        assert_eq!(
            resolve_common_git_dir(PathBuf::from("/work/super/.git/modules/sub-a")),
            Some(PathBuf::from("/work/super/.git/modules/sub-a"))
        );
        assert_eq!(
            resolve_common_git_dir(PathBuf::from("/srv/repos/foo.git")),
            Some(PathBuf::from("/srv/repos/foo.git"))
        );
    }
}
