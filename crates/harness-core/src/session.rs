//! Multiplexer sessions, for running several workers side by side.
//!
//! The multiplexer is [zellij](https://zellij.dev). oh-my-claudecode used tmux;
//! this is a deliberate change, not a port.
//!
//! # How a session is driven
//!
//! Everything is done from outside, without ever attaching:
//!
//! ```text
//! zellij attach -b <name> -- <cmd>                  create it, headless
//! zellij --session <name> run --cwd <dir> -- <cmd>  a worker in its own pane
//! zellij list-sessions --no-formatting              what exists
//! zellij kill-session <name>                        stop it
//! ```
//!
//! Two behaviours here were found by running zellij 0.45.1, not by reading its
//! documentation, and both are silent traps:
//!
//! - `attach --create-background` with **no command** exits 0 and creates
//!   nothing. A background session needs something to run in its first pane.
//! - `list-sessions` reports exited sessions alongside live ones, so the
//!   `--short` form cannot answer "does this session exist". The long form
//!   marks the dead with `(EXITED`, and that is what gets filtered.
//!
//! The `--session` flag targets a named session from any other terminal, which
//! is what makes this scriptable at all: the agent never has to be inside the
//! multiplexer to put work into it.
//!
//! # Why argv is built by pure functions
//!
//! [`create_args`] and friends return the argument vector rather than running
//! it, so the exact flags are covered by tests. A wrong flag otherwise surfaces
//! as a worker that silently never started - a failure with no error attached
//! to it, which a test should catch rather than a user.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

/// Executable driven by this module.
const ZELLIJ: &str = "zellij";

/// A session as the multiplexer reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Full multiplexer session name as reported by `zellij list-sessions`.
    pub name: String,
    /// Whether the session is dead and merely resurrectable.
    ///
    /// zellij keeps exited sessions in the listing so they can be revived, so
    /// this is the difference between a session that exists and one that can
    /// be worked in.
    pub exited: bool,
}

/// Failure modes when driving `zellij` sessions.
#[derive(Debug)]
pub enum Error {
    /// zellij is not installed, or not on this process's PATH.
    Unavailable,
    /// `zellij` ran and exited with a non-zero status.
    Failed {
        /// Subcommand passed to `zellij` (e.g. `"attach"`, `"run"`).
        command: String,
        /// Trimmed diagnostic text captured from `zellij`.
        message: String,
    },
    /// OS-level I/O error spawning or reading output files from `zellij`.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unavailable => write!(
                f,
                "zellij is not on PATH. Install it from https://zellij.dev; \
                 on Windows, winget install zellij-org.zellij."
            ),
            Error::Failed { command, message } => write!(f, "zellij {command} failed: {message}"),
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

/// Whether the multiplexer can be driven at all.
///
/// Checked before anything else so the caller can say "install zellij" rather
/// than reporting a confusing failure from each individual command.
pub fn available() -> bool {
    crate::handles::seal_std_handles();
    Command::new(ZELLIJ)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Arguments creating a headless session running `command` in its first pane.
///
/// `--create-background` rather than a plain attach: attaching would take over
/// the terminal the agent is running in, which is the one place the session
/// must not appear.
///
/// The command is required. zellij accepts `attach -b <name>` on its own,
/// exits 0, and creates nothing - a background session with an empty first
/// pane has nothing to keep it alive.
pub fn create_args(name: &str, command: &[String]) -> Vec<String> {
    let mut args = vec!["attach".into(), "--create-background".into(), name.into()];
    // `--` keeps the command's own flags from being read as zellij's.
    args.push("--".into());
    if command.is_empty() || command.iter().all(|arg| arg.trim().is_empty()) {
        args.extend(default_shell());
    } else {
        args.extend(command.iter().cloned());
    }
    args
}

/// The shell to park in a session's first pane when the caller names no
/// command. `$SHELL` first, so a session opens in what the user actually uses.
///
/// On Windows, Git Bash / MSYS environments often export POSIX virtual paths
/// like `SHELL=/usr/bin/bash` that Win32 `CreateProcess` cannot resolve; ignore
/// leading-`/` values on Windows unless the path actually exists on disk.
pub fn default_shell() -> Vec<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .filter(|value| {
            if cfg!(windows) && value.starts_with('/') {
                Path::new(value).is_file()
            } else {
                true
            }
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "cmd".into()
            } else {
                "sh".into()
            }
        });
    vec![shell]
}

/// Arguments starting `command` in its own pane of `name`.
pub fn run_args(
    name: &str,
    pane: Option<&str>,
    cwd: Option<&Path>,
    command: &[String],
) -> Vec<String> {
    let mut args = vec!["--session".into(), name.into(), "run".into()];
    if let Some(pane) = pane {
        args.push("--name".into());
        args.push(pane.into());
    }
    if let Some(cwd) = cwd {
        args.push("--cwd".into());
        args.push(cwd.display().to_string());
    }

    // `--` keeps the worker's own flags from being read as zellij's. A worker
    // command is nearly always something like `claude --model opus`.
    args.push("--".into());
    if command.is_empty() || command.iter().all(|arg| arg.trim().is_empty()) {
        args.extend(default_shell());
    } else {
        args.extend(command.iter().cloned());
    }
    args
}

/// Arguments listing sessions.
///
/// The long form, because `--short` prints exited sessions with no way to tell
/// them from live ones.
pub fn list_args() -> Vec<String> {
    vec!["list-sessions".into(), "--no-formatting".into()]
}

/// Arguments stopping a session.
pub fn kill_args(name: &str) -> Vec<String> {
    vec!["kill-session".into(), name.into()]
}

/// Arguments removing a stopped session's saved state.
pub fn delete_args(name: &str, force: bool) -> Vec<String> {
    let mut args = vec!["delete-session".into(), name.into()];
    if force {
        args.push("--force".into());
    }
    args
}

/// Create a headless session, or do nothing when one is already live.
///
/// Its first pane holds a shell, so the session stays up with no work in it.
pub fn create(name: &str) -> Result<(), Error> {
    if exists(name)? {
        return Ok(());
    }
    zellij_in(None, &create_args(name, &default_shell())).map(drop)
}

/// Start `command` in a pane of `name`, creating the session if needed.
///
/// When the session has to be created, the command becomes its first pane
/// rather than being opened next to a placeholder shell - one fewer pane, and
/// one fewer process, for the same result. `attach` takes no `--cwd`, so zellij
/// itself is launched from the working directory in that case.
pub fn run(
    name: &str,
    pane: Option<&str>,
    cwd: Option<&Path>,
    command: &[String],
) -> Result<(), Error> {
    let fallback;
    let effective_cmd = if command.is_empty() || command.iter().all(|arg| arg.trim().is_empty()) {
        fallback = default_shell();
        fallback.as_slice()
    } else {
        command
    };
    if exists(name)? {
        zellij_in(None, &run_args(name, pane, cwd, effective_cmd)).map(drop)
    } else {
        zellij_in(cwd, &create_args(name, effective_cmd)).map(drop)
    }
}

/// Every session the multiplexer knows about.
pub fn list() -> Result<Vec<Session>, Error> {
    // An empty listing exits non-zero in some versions, which is not a failure
    // worth reporting: "no sessions" is a perfectly good answer.
    match zellij_in(None, &list_args()) {
        Ok(raw) => Ok(parse_sessions(&raw)),
        Err(Error::Failed { message, .. }) if is_no_sessions_message(&message) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn is_no_sessions_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no active zellij sessions") || lower.contains("no sessions")
}

/// Whether a **live** session goes by this name.
///
/// An exited session still appears in the listing, and treating one as present
/// would send work to a session that cannot run it.
pub fn exists(name: &str) -> Result<bool, Error> {
    Ok(live()?.iter().any(|session| session.name == name))
}

/// Stop a running `zellij` session by its qualified name.
pub fn kill(name: &str) -> Result<(), Error> {
    zellij_in(None, &kill_args(name)).map(drop)
}

/// Remove a session's saved state.
///
/// A session that is already gone is success, not failure: on zellij 0.45.1
/// `kill-session` removes the session outright, so the delete that follows it
/// finds nothing. The caller asked for the session to be gone, and it is.
pub fn delete(name: &str, force: bool) -> Result<(), Error> {
    match zellij_in(None, &delete_args(name, force)) {
        Ok(_) => Ok(()),
        Err(Error::Failed { message, .. })
            if {
                let lower = message.to_ascii_lowercase();
                lower.contains("not found") || lower.contains("no session")
            } =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Sessions that can actually be worked in.
pub fn live() -> Result<Vec<Session>, Error> {
    Ok(partition(list()?).0)
}

/// Split a listing into the live sessions and the exited ones.
///
/// The single definition of "live". Three callers had their own copy of the
/// filter, and a listing that disagreed with `exists` would send work to a
/// session that cannot run it.
pub fn partition(sessions: Vec<Session>) -> (Vec<Session>, Vec<Session>) {
    sessions.into_iter().partition(|session| !session.exited)
}

/// Run zellij, optionally from `cwd`.
///
/// The directory matters only when creating a session: `attach` has no `--cwd`,
/// so the first pane inherits the one zellij was launched from.
fn zellij_in(cwd: Option<&Path>, args: &[String]) -> Result<String, Error> {
    // Output goes to files, never to pipes.
    //
    // This is half of the protection; the other half is
    // `crate::handles::seal_std_handles`, which stops the background server
    // zellij leaves behind from inheriting *our* stdout. Neither half is
    // sufficient alone - see that module for the measurement.
    //
    // Creating a background session leaves a server process holding whatever
    // stdout it was given, so anything that reads a pipe to EOF - which is
    // exactly what `Command::output` does - waits forever for a handle that is
    // never closed. Verified against zellij 0.45.1: piped, it hangs; redirected
    // to files, it returns immediately and the session comes up. A file has no
    // EOF to wait for, and the diagnostics are still there to read afterwards.
    crate::handles::seal_std_handles();

    static ZELLIJ_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = ZELLIJ_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let base = std::env::temp_dir().join(format!(
        "harness-zellij-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let out_path = base.with_extension("out");
    let err_path = base.with_extension("err");

    let out_file = File::create(&out_path)
        .map_err(|_| Error::Io(io::Error::other("cannot capture zellij output")))?;
    let err_file = match File::create(&err_path) {
        Ok(err) => err,
        Err(_) => {
            let _ = fs::remove_file(&out_path);
            return Err(Error::Io(io::Error::other("cannot capture zellij output")));
        }
    };

    let mut command = Command::new(ZELLIJ);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    const ZELLIJ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    const ZELLIJ_POLL: std::time::Duration = std::time::Duration::from_millis(20);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return Err(Error::Unavailable);
        }
        Err(error) => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return Err(Error::Io(error));
        }
    };

    let deadline = std::time::Instant::now() + ZELLIJ_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(&out_path);
                    let _ = fs::remove_file(&err_path);
                    return Err(Error::Failed {
                        command: args.join(" "),
                        message: format!("timed out after {}s", ZELLIJ_TIMEOUT.as_secs()),
                    });
                }
                std::thread::sleep(ZELLIJ_POLL);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_file(&err_path);
                return Err(Error::Io(error));
            }
        }
    };

    let stdout = fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = fs::read_to_string(&err_path).unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);

    if status.success() {
        Ok(stdout)
    } else {
        let err_trimmed = stderr.trim();
        let out_trimmed = stdout.trim();
        let message = match (!err_trimmed.is_empty(), !out_trimmed.is_empty()) {
            (true, true) => format!("{err_trimmed}\n{out_trimmed}"),
            (true, false) => err_trimmed.to_string(),
            (false, true) => out_trimmed.to_string(),
            (false, false) => format!("exit {status}"),
        };
        Err(Error::Failed {
            command: args.join(" "),
            message,
        })
    }
}

/// Read `list-sessions`, one session per line:
///
/// ```text
/// worker [Created 40s ago]
/// old-one [Created 3months ago] (EXITED - attach to resurrect)
/// ```
///
/// Colour is stripped rather than assumed absent: `--no-formatting` suppresses
/// it, but a name carrying escapes would never match the one being looked for,
/// and that failure is silent.
fn parse_sessions(raw: &str) -> Vec<Session> {
    raw.lines()
        .map(strip_ansi)
        .filter_map(|line| {
            let line = line.trim();
            let name = line.split_whitespace().next()?;
            (!name.is_empty()).then(|| Session {
                name: name.to_string(),
                exited: line.contains("(EXITED"),
            })
        })
        .collect()
}

/// Remove ANSI CSI sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        // Skip `[` and everything up to the final byte in @-~.
        if chars.next() == Some('[') {
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        }
    }
    out
}

/// A session name safe to pass to the multiplexer and to read in a listing.
///
/// The bound covers the prefix too: it is the whole name that has to stay
/// readable in `zellij list-sessions`, not the part after the prefix.
pub fn session_name(prefix: &str, topic: &str) -> String {
    let room = 48usize.saturating_sub(prefix.len()).max(8);
    let slugged = crate::text::slug(topic, room);
    let slugged = if slugged.is_empty() {
        "default"
    } else {
        &slugged
    };
    format!("{prefix}{slugged}")
}

/// Maximum byte length of a scoped session name so Unix domain socket paths
/// (`sun_path`, 104-108 bytes total including `/var/folders/.../zellij-.../`)
/// never overflow.
const MAX_SCOPED_LEN: usize = 40;
const MAX_SCOPE_PREFIX_LEN: usize = 24;

/// Separator between the project half of a session name and the caller's half.
///
/// A double dash, because [`crate::text::slug`] never produces two in a row:
/// splitting on it therefore cannot be fooled by a project or a topic that
/// happens to contain a dash.
const SCOPE_SEP: &str = "--";

fn scope_prefix(project_id: &str) -> String {
    let trimmed = project_id.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= MAX_SCOPE_PREFIX_LEN
        && !trimmed.contains(SCOPE_SEP)
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return trimmed.to_string();
    }
    let head = crate::text::slug(trimmed, 15);
    let head = if head.is_empty() { "proj" } else { &head };
    format!("{head}-{}", &crate::text::digest(trimmed)[..8])
}

/// A session name that belongs to one project, capped at `<= 40` bytes.
///
/// zellij sessions are machine-global - that is zellij's model, not a choice we
/// get to make - while everything else this runtime does is scoped to a project.
/// Unqualified, two checkouts both starting a worker called `build` would silently
/// share one session, and a worker from one project would appear in the other's
/// terminal. The project id is the same one the centralised state directory uses,
/// compressed when long so the full session name never exceeds 40 bytes.
pub fn scoped(project_id: &str, name: &str) -> String {
    let prefix = format!("{}{SCOPE_SEP}", scope_prefix(project_id));
    let room = MAX_SCOPED_LEN.saturating_sub(prefix.len()).max(7);
    let slugged = crate::text::slug(name, room);
    let slugged = if slugged.is_empty() {
        "default"
    } else {
        &slugged
    };
    format!("{prefix}{slugged}")
}

/// Whether `session` is one of `project_id`'s.
///
/// Used to keep listings project-scoped; a session nobody here created is not
/// ours to report on, still less to kill.
pub fn belongs_to(project_id: &str, session: &str) -> bool {
    let pfx = scope_prefix(project_id);
    session
        .strip_prefix(&pfx)
        .or_else(|| session.strip_prefix(project_id))
        .is_some_and(|rest| rest.starts_with(SCOPE_SEP))
}

/// Prefix the `project-session-manager` skill's `psm.sh` gives its sessions.
///
/// It names them `psm_<alias>_<type>-<id>` - a translation its `sessions.json`
/// registry has used since the tmux implementation, so it cannot adopt
/// [`scoped`] without orphaning registries already on disk. The two schemes
/// therefore coexist, and this runtime has to recognise the other one: without
/// it `session_list` reported nothing while PSM's sessions were running, and
/// `session_kill` could not name one.
pub const PSM_PREFIX: &str = "psm_";

/// The multiplexer name for a session argument.
///
/// A bare name is qualified with the project. A name that is already one this
/// runtime may address - its own scoped form, or one of PSM's - is passed
/// through, so `session_kill("psm_omh_pr-123")` reaches the session the user
/// can see in `zellij list-sessions`.
pub fn address(project_id: &str, name: &str) -> String {
    if belongs_to(project_id, name) || name.starts_with(PSM_PREFIX) {
        name.to_string()
    } else {
        scoped(project_id, name)
    }
}

/// The caller's half of a scoped name, for display.
pub fn unscoped<'a>(project_id: &str, session: &'a str) -> &'a str {
    let pfx = scope_prefix(project_id);
    session
        .strip_prefix(&pfx)
        .or_else(|| session.strip_prefix(project_id))
        .and_then(|rest| rest.strip_prefix(SCOPE_SEP))
        .unwrap_or(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare name is qualified; a name this runtime may already address -
    /// its own, or one of PSM's - is passed through untouched.
    #[test]
    fn address_qualifies_bare_names_and_passes_through_known_ones() {
        let project = "alpha-1234abcd";
        assert_eq!(address(project, "build"), scoped(project, "build"));

        let own = scoped(project, "build");
        assert_eq!(address(project, &own), own);

        // PSM's own scheme, which its registry has used since the tmux days.
        assert_eq!(address(project, "psm_omh_pr-123"), "psm_omh_pr-123");
        // Another project's session is not ours to address, so it is qualified
        // rather than passed through - `scoped` of a foreign name, not the name.
        let foreign = scoped("beta-5678efgh", "build");
        assert_ne!(address(project, &foreign), foreign);
    }

    /// Two projects naming a worker the same thing must not meet.
    #[test]
    fn the_same_name_in_two_projects_is_two_sessions() {
        let one = scoped("alpha-1234abcd", "build");
        let two = scoped("beta-5678efgh", "build");
        assert_ne!(one, two);
        assert!(belongs_to("alpha-1234abcd", &one));
        assert!(!belongs_to("alpha-1234abcd", &two));
    }

    /// The display name is what the caller asked for, not the qualified one.
    #[test]
    fn a_scoped_name_reads_back_as_the_callers_name() {
        let full = scoped("alpha-1234abcd", "build");
        assert_eq!(unscoped("alpha-1234abcd", &full), "build");
        // A session we did not create is left alone, name and all.
        assert_eq!(unscoped("alpha-1234abcd", "someone-elses"), "someone-elses");
    }

    /// A dash in either half cannot be mistaken for the separator.
    #[test]
    fn the_separator_cannot_be_forged() {
        let full = scoped("my-project-1234abcd", "build-and-test");
        assert!(belongs_to("my-project-1234abcd", &full));
        assert_eq!(unscoped("my-project-1234abcd", &full), "build-and-test");
    }

    /// The whole qualified name still has to be readable in a listing.
    #[test]
    fn a_scoped_name_stays_within_the_bound() {
        let full = scoped("a-very-long-project-name-here-1234abcd", &"x".repeat(200));
        assert!(
            full.len() <= MAX_SCOPED_LEN,
            "{full} is {} chars",
            full.len()
        );
    }

    /// A background session needs a command. zellij 0.45.1 accepts
    /// `attach -b <name>` on its own, exits 0, and creates nothing.
    #[test]
    fn a_background_session_is_created_with_a_command() {
        assert_eq!(
            create_args("team-auth", &["sh".to_string()]),
            ["attach", "--create-background", "team-auth", "--", "sh"]
        );
    }

    #[test]
    fn the_session_command_keeps_its_own_flags() {
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "opus".to_string(),
        ];

        assert_eq!(
            create_args("s", &command),
            [
                "attach",
                "--create-background",
                "s",
                "--",
                "claude",
                "--model",
                "opus"
            ]
        );
    }

    #[test]
    fn running_a_worker_targets_the_session_and_stops_flag_parsing() {
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "opus".to_string(),
        ];

        let args = run_args(
            "team-auth",
            Some("reviewer"),
            Some(Path::new("/wt/x")),
            &command,
        );

        assert_eq!(
            args,
            [
                "--session",
                "team-auth",
                "run",
                "--name",
                "reviewer",
                "--cwd",
                "/wt/x",
                "--",
                "claude",
                "--model",
                "opus",
            ]
        );
    }

    /// Without the `--` the worker's own flags would be read as zellij's.
    #[test]
    fn the_separator_is_present_even_with_no_options() {
        let args = run_args("s", None, None, &["bash".to_string()]);

        assert_eq!(args, ["--session", "s", "run", "--", "bash"]);
    }

    #[test]
    fn kill_and_delete_name_the_session() {
        assert_eq!(kill_args("s"), ["kill-session", "s"]);
        assert_eq!(delete_args("s", false), ["delete-session", "s"]);
        assert_eq!(delete_args("s", true), ["delete-session", "s", "--force"]);
    }

    /// `--short` prints exited sessions with nothing to tell them apart, so the
    /// long form is the only one that can answer "is this session usable".
    #[test]
    fn the_listing_is_the_long_form() {
        assert_eq!(list_args(), ["list-sessions", "--no-formatting"]);
    }

    /// The real output of zellij 0.45.1.
    #[test]
    fn a_listing_separates_live_sessions_from_exited_ones() {
        let raw = "worker [Created 40s ago] \n\
                   old-one [Created 3months 22days ago] (EXITED - attach to resurrect)\n";

        let sessions = parse_sessions(raw);

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].name, "worker");
        assert!(!sessions[0].exited);
        assert_eq!(sessions[1].name, "old-one");
        assert!(
            sessions[1].exited,
            "an exited session must not read as usable"
        );
    }

    /// A name carrying escapes would never match the session being looked for,
    /// and that failure is silent.
    #[test]
    fn colour_is_stripped_from_session_names() {
        let sessions = parse_sessions("\u{1b}[32;1mteam-auth\u{1b}[m [Created 2s ago] \n");

        assert_eq!(sessions[0].name, "team-auth");
        assert!(!sessions[0].exited);
    }

    #[test]
    fn no_sessions_is_an_empty_list() {
        assert!(parse_sessions("").is_empty());
        assert!(parse_sessions("\n  \n").is_empty());
    }

    static SHELL_ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A session opens in the shell the user actually uses, when they have one.
    #[test]
    fn the_default_shell_follows_the_environment() {
        let _lock = SHELL_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var("SHELL").ok();

        #[cfg(not(windows))]
        {
            unsafe { std::env::set_var("SHELL", "/usr/bin/fish") };
            assert_eq!(default_shell(), ["/usr/bin/fish"]);
        }

        #[cfg(windows)]
        {
            unsafe { std::env::set_var("SHELL", "pwsh.exe") };
            assert_eq!(default_shell(), ["pwsh.exe"]);

            if !Path::new("/usr/bin/fish").is_file() {
                unsafe { std::env::set_var("SHELL", "/usr/bin/fish") };
                assert_eq!(default_shell(), ["cmd"]);
            }
        }

        unsafe { std::env::remove_var("SHELL") };
        assert_eq!(default_shell().len(), 1, "there is always a fallback shell");
        let fallback_create = create_args("team-empty", &[]);
        assert_eq!(fallback_create.len(), 5);

        match previous {
            Some(value) => unsafe { std::env::set_var("SHELL", value) },
            None => unsafe { std::env::remove_var("SHELL") },
        }
    }

    #[test]
    fn session_names_are_safe_and_bounded() {
        assert_eq!(session_name("team-", "Add Webhooks!"), "team-add-webhooks");
        assert_eq!(session_name("team-", "  "), "team-default");
        assert!(session_name("team-", &"x".repeat(200)).len() <= 48);
    }

    #[test]
    fn scoped_preserves_separator_for_max_length_project_id_and_empty_topic() {
        let max_project_id = format!("{}-1234abcd", "a".repeat(40));
        assert_eq!(max_project_id.len(), 49);

        let full = scoped(&max_project_id, "worker");
        assert!(full.len() <= MAX_SCOPED_LEN, "{full} len {}", full.len());
        assert!(belongs_to(&max_project_id, &full), "{full}");
        assert_eq!(unscoped(&max_project_id, &full), "worker");

        let max_both = scoped(&max_project_id, &"w".repeat(100));
        assert!(
            max_both.len() <= MAX_SCOPED_LEN,
            "{max_both} len {}",
            max_both.len()
        );
        assert!(belongs_to(&max_project_id, &max_both), "{max_both}");

        let empty_topic = scoped("proj-1234abcd", "   ");
        assert!(belongs_to("proj-1234abcd", &empty_topic), "{empty_topic}");
        assert_eq!(unscoped("proj-1234abcd", &empty_topic), "default");
    }

    #[test]
    fn no_sessions_detector_matches_only_empty_session_messages() {
        assert!(is_no_sessions_message("No active zellij sessions found."));
        assert!(is_no_sessions_message("no sessions"));
        assert!(!is_no_sessions_message(
            "Permission denied (os error 13): No access"
        ));
    }
}
