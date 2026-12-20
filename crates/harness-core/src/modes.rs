//! Per-mode state for long-running workflows.
//!
//! Skills like `ralph`, `team` and `deep-interview` survive across turns by
//! parking a JSON blob per mode and reading it back. This module owns that
//! store; `crates/harness-cli/src/mcp.rs` exposes it as the `state_*` tools the
//! ported skills already call.
//!
//! # Layout
//!
//! ```text
//! .omh/state/<mode>-state.json                       shared
//! .omh/state/sessions/<session>/<mode>-state.json     session-scoped
//! ```
//!
//! Matching oh-my-claudecode, whose skills know these paths. Two of its rules
//! are kept because behaviour depends on them: a write **replaces** the
//! document rather than merging into it, and a read without a session id
//! aggregates the shared file plus every session's.
//!
//! Modes are not a fixed enum. The ported skills name retired modes
//! (`ultrawork`, `ultraqa`) that `cancel` still sweeps, and rejecting those
//! would break the sweep; a mode is therefore any name that is safe as one path
//! segment.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

static MODE_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Longest accepted mode or session id.
const MAX_SEGMENT: usize = 128;

/// Upper bound on a stored document, mirroring oh-my-claudecode's payload cap.
///
/// These files are re-read on every turn of a long workflow, so an unbounded
/// one is a slow leak of context and disk alike.
const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

/// Which files an operation looks at.
///
/// An `Option<&str>` was not enough. Three different intentions were hiding
/// behind it, and the `Stop` hook silently got the wrong one: passing its
/// session id scoped the search to that session alone, so a mode whose state
/// lives in the shared file - which is where the skills write by default - was
/// invisible and never continued.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    /// The shared file only.
    Shared,
    /// One session's file only.
    Session(&'a str),
    /// The shared file plus one session's: everything a running session may act
    /// on, and nothing belonging to another.
    Here(&'a str),
    /// Shared plus every session, including sessions that have ended. How state
    /// orphaned by a dead session is found.
    Everywhere,
}

impl<'a> Scope<'a> {
    /// The semantics the `state_*` tools document: a session id means what that
    /// session's `Stop` hook would continue - its own state plus the shared
    /// file - and its absence means look everywhere.
    ///
    /// Not `Session`: skills that omit `session_id` write the shared file, and a
    /// cancel scoped to the session alone left that state running, so the next
    /// `Stop` resumed the mode the user had just cancelled.
    pub fn from_session(session: Option<&'a str>) -> Self {
        match session.map(str::trim).filter(|s| !s.is_empty()) {
            Some(session) => Scope::Here(session),
            None => Scope::Everywhere,
        }
    }
}

/// One mode's state and where it came from.
#[derive(Debug, Clone)]
pub struct ModeState {
    /// Session that owns it, or `None` for the shared file.
    pub session: Option<String>,
    /// File it was read from.
    pub path: PathBuf,
    /// Document as stored.
    pub value: Value,
}

impl ModeState {
    /// Whether the document says the mode is running.
    pub fn is_active(&self) -> bool {
        self.value.get("active") == Some(&Value::Bool(true))
    }

    /// Render for a tool result.
    pub fn to_json(&self) -> Value {
        json!({
            "session_id": self.session,
            "path": crate::text::slash(&self.path),
            "state": self.value,
        })
    }
}

/// Reject anything that is not usable as a single path segment.
///
/// Mode and session id both reach the filesystem, and both arrive from a model
/// following a skill's instructions - so `..` or a separator has to be refused
/// here rather than trusted.
fn segment(kind: &str, value: &str) -> io::Result<String> {
    let trimmed = value.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= MAX_SEGMENT
        && trimmed != "."
        && trimmed != ".."
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));

    if valid {
        Ok(trimmed.to_string())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {kind}: {value:?}"),
        ))
    }
}

fn state_root(state_dir: &Path) -> PathBuf {
    state_dir.join("state")
}

fn sessions_root(state_dir: &Path) -> PathBuf {
    state_root(state_dir).join("sessions")
}

fn canonical_mode_name(mode: &str) -> io::Result<String> {
    let seg = segment("mode", mode)?;
    let mut base = seg.as_str();
    while let Some(stripped) = base.strip_suffix("-state") {
        base = stripped;
    }
    segment("mode", base)
}

/// File holding `mode`, shared or under `session`.
fn state_path(state_dir: &Path, mode: &str, session: Option<&str>) -> io::Result<PathBuf> {
    let canonical = canonical_mode_name(mode)?;
    // oh-my-claudecode's own rule, kept so a mode named "x-state" (or
    // "x-state-state") does not gain duplicate `-state` suffixes.
    let name = format!("{canonical}-state.json");

    Ok(match session {
        Some(session) => sessions_root(state_dir)
            .join(segment("session id", session)?)
            .join(name),
        None => state_root(state_dir).join(name),
    })
}

/// Directories a scope covers, paired with the session that owns each.
fn dirs(state_dir: &Path, scope: Scope<'_>) -> io::Result<Vec<(PathBuf, Option<String>)>> {
    let session_dir = |session: &str| -> io::Result<PathBuf> {
        Ok(sessions_root(state_dir).join(segment("session id", session)?))
    };

    Ok(match scope {
        Scope::Shared => vec![(state_root(state_dir), None)],
        Scope::Session(session) => {
            let canonical = segment("session id", session)?;
            vec![(session_dir(&canonical)?, Some(canonical))]
        }
        Scope::Here(session) => {
            let canonical = segment("session id", session)?;
            vec![
                (state_root(state_dir), None),
                (session_dir(&canonical)?, Some(canonical)),
            ]
        }
        Scope::Everywhere => {
            let mut all = vec![(state_root(state_dir), None)];
            for session in sessions(state_dir) {
                all.push((sessions_root(state_dir).join(&session), Some(session)));
            }
            all
        }
    })
}

/// Every valid session directory currently on disk.
fn sessions(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(sessions_root(state_dir)) else {
        return Vec::new();
    };

    let mut found: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let raw = entry.file_name().to_str()?.to_string();
            segment("session id", &raw).ok()
        })
        .collect();
    // Directory order is arbitrary; a stable listing is easier to read and test.
    found.sort();
    found.dedup();
    found
}

fn load(path: &Path, session: Option<String>) -> Option<ModeState> {
    let raw = fs::read_to_string(path).ok()?;
    // A malformed document is reported as absent rather than as an error: the
    // caller's recourse is the same either way, and a half-written file must not
    // stall a workflow.
    let value = serde_json::from_str(&raw).ok()?;
    Some(ModeState {
        session,
        path: path.to_path_buf(),
        value,
    })
}

/// Read `mode` across a scope, shared file first.
pub fn read(state_dir: &Path, mode: &str, scope: Scope<'_>) -> io::Result<Vec<ModeState>> {
    let mut found = Vec::new();
    for (_, owner) in dirs(state_dir, scope)? {
        let path = state_path(state_dir, mode, owner.as_deref())?;
        if let Some(state) = load(&path, owner) {
            found.push(state);
        }
    }
    Ok(found)
}

/// Take the state directory's lock, held until the returned file is dropped.
///
/// One file for the whole directory, matching [`crate::store::State::update`].
/// These operations are short, and a lock per mode would buy contention we do
/// not have. Every mutation goes through it - `write`, `update` and `clear` -
/// because a mutation that skips it can land inside another's read-modify-write
/// and be silently undone.
fn lock(state_dir: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(state_dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state_dir.join("modes.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Replace `mode`'s document.
///
/// Replaces rather than merges, as oh-my-claudecode does: a skill writes the
/// whole picture each time, and a merge would resurrect fields it had
/// deliberately dropped. `_meta` is added for provenance.
///
/// Refuses to overwrite session-scoped state owned by a different session, so
/// two concurrent workflows cannot silently trample each other.
pub fn write(
    state_dir: &Path,
    mode: &str,
    session: Option<&str>,
    document: Map<String, Value>,
) -> io::Result<PathBuf> {
    let _lock = lock(state_dir)?;
    store(state_dir, mode, session, document)
}

/// [`write()`] without taking the lock, for callers that already hold it.
fn store(
    state_dir: &Path,
    mode: &str,
    session: Option<&str>,
    mut document: Map<String, Value>,
) -> io::Result<PathBuf> {
    let canonical_mode = canonical_mode_name(mode)?;
    let canonical_session = match session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(segment("session id", s)?),
        None => None,
    };
    let path = state_path(state_dir, &canonical_mode, canonical_session.as_deref())?;

    if let Some(session) = canonical_session.as_deref()
        && let Some(existing) = load(&path, Some(session.to_string()))
        && let Some(owner) = existing
            .value
            .get("_meta")
            .and_then(|meta| meta.get("session_id"))
            .and_then(Value::as_str)
        && owner != session
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("state for {canonical_mode:?} is owned by session {owner:?}"),
        ));
    }

    document.insert(
        "_meta".to_string(),
        json!({
            "mode": canonical_mode,
            "session_id": canonical_session,
            "updated_at": crate::text::now(),
        }),
    );

    let rendered =
        serde_json::to_string_pretty(&Value::Object(document)).map_err(io::Error::other)?;
    if rendered.len() > MAX_DOCUMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "state document is {} bytes, over the {MAX_DOCUMENT_BYTES} limit",
                rendered.len()
            ),
        ));
    }

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("state path has no parent"))?;
    fs::create_dir_all(parent)?;

    // Same discipline as the session state file: write beside, then rename, so
    // a concurrent reader never sees a partial document.
    let seq = MODE_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = path.with_extension(format!("tmp{}.{seq}", std::process::id()));
    fs::write(&staged, rendered)?;
    if let Err(error) = fs::rename(&staged, &path) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    Ok(path)
}

/// Read `mode`'s document, change it, and write it back under a lock.
///
/// `write` alone renames atomically, so a reader never sees half a document -
/// but a read followed by a write is two operations, and anything that lands
/// between them is lost. The iteration counter that bounds the Stop loop is
/// read-modify-written on every turn, and a `state_write` cancel arriving in
/// that gap would be overwritten by the document the hook had already read.
///
/// `apply` receives `None` when no document exists - including one that was
/// cleared since the caller last looked. Returning `None` from it writes
/// nothing, which is how a caller declines after seeing the state.
pub fn update<R>(
    state_dir: &Path,
    mode: &str,
    session: Option<&str>,
    apply: impl FnOnce(Option<Map<String, Value>>) -> Option<(Map<String, Value>, R)>,
) -> io::Result<Option<R>> {
    let _lock = lock(state_dir)?;

    let canonical_session = match session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(segment("session id", s)?),
        None => None,
    };
    let path = state_path(state_dir, mode, canonical_session.as_deref())?;
    let current =
        load(&path, canonical_session.clone()).and_then(|state| state.value.as_object().cloned());

    match apply(current) {
        Some((document, result)) => {
            store(state_dir, mode, canonical_session.as_deref(), document)?;
            Ok(Some(result))
        }
        None => Ok(None),
    }
}

/// Delete `mode`'s state, from one session or from everywhere.
///
/// Returns the files actually removed; an absent file is not an error, because
/// clearing is what a caller does when unsure whether anything is there.
pub fn clear(state_dir: &Path, mode: &str, scope: Scope<'_>) -> io::Result<Vec<PathBuf>> {
    let _lock = lock(state_dir)?;
    let mut removed = Vec::new();
    for (_, owner) in dirs(state_dir, scope)? {
        let target = state_path(state_dir, mode, owner.as_deref())?;
        match fs::remove_file(&target) {
            Ok(()) => removed.push(target),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

/// Every mode with state in a scope, paired with its documents.
///
/// Callers wanting only running modes filter on [`ModeState::is_active`], or
/// use [`active`].
pub fn list(state_dir: &Path, scope: Scope<'_>) -> io::Result<Vec<(String, Vec<ModeState>)>> {
    let mut modes: Vec<(String, Vec<ModeState>)> = Vec::new();
    for (dir, owner) in dirs(state_dir, scope)? {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        files.sort();

        for file in files {
            let Some(raw_stem) = file
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix("-state.json"))
            else {
                continue;
            };
            let Ok(mode) = canonical_mode_name(raw_stem) else {
                continue;
            };
            let Some(state) = load(&file, owner.clone()) else {
                continue;
            };

            match modes.iter_mut().find(|(name, _)| name == &mode) {
                Some((_, states)) => states.push(state),
                None => modes.push((mode, vec![state])),
            }
        }
    }
    Ok(modes)
}

/// Modes currently marked active, most significant first.
///
/// Ordering matters when several are active at once: the `Stop` hook continues
/// exactly one, and a nested run (a `ralph` loop inside a `team`) should be
/// driven by the innermost. [`PRIORITY`] fixes that order; anything unlisted
/// follows, alphabetically, so the choice never depends on directory order.
pub fn active(state_dir: &Path, scope: Scope<'_>) -> io::Result<Vec<(String, ModeState)>> {
    let mut found: Vec<(String, ModeState)> = list(state_dir, scope)?
        .into_iter()
        .flat_map(|(mode, states)| {
            states
                .into_iter()
                .filter(ModeState::is_active)
                .map(move |state| (mode.clone(), state))
        })
        .collect();

    found.sort_by_key(|(mode, _)| {
        let rank = PRIORITY
            .iter()
            .position(|known| known == mode)
            .unwrap_or(PRIORITY.len());
        (rank, mode.clone())
    });
    Ok(found)
}

/// Continuation order for simultaneously active modes.
///
/// Innermost first: `ralph` iterates inside an `autopilot` or `team` run, and
/// `ultragoal` is the outermost wrapper of all of them.
pub const PRIORITY: [&str; 5] = ["ralph", "autopilot", "team", "ralplan", "ultragoal"];

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-modes-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn doc(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    #[test]
    fn write_then_read_round_trips_and_stamps_meta() {
        let dir = scratch("round");
        write(
            &dir,
            "ralph",
            Some("s1"),
            doc(&[("active", json!(true)), ("iteration", json!(3))]),
        )
        .expect("write");

        let found = read(&dir, "ralph", Scope::Session("s1")).expect("read");
        assert_eq!(found.len(), 1);
        assert!(found[0].is_active());
        assert_eq!(found[0].value["iteration"], 3);
        assert_eq!(found[0].value["_meta"]["mode"], "ralph");
        assert_eq!(found[0].value["_meta"]["session_id"], "s1");
        assert!(found[0].path.ends_with("ralph-state.json"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// A write replaces: a field dropped by the caller must not survive.
    #[test]
    fn write_replaces_rather_than_merges() {
        let dir = scratch("replace");
        write(
            &dir,
            "team",
            None,
            doc(&[("active", json!(true)), ("phase", json!("one"))]),
        )
        .unwrap();
        write(&dir, "team", None, doc(&[("active", json!(false))])).unwrap();

        let found = read(&dir, "team", Scope::Everywhere).unwrap();
        assert_eq!(found.len(), 1);
        assert!(!found[0].is_active());
        assert!(found[0].value.get("phase").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Without a session id a read aggregates shared plus every session - how
    /// `cancel` finds state left behind by a session that died.
    #[test]
    fn read_without_session_aggregates() {
        let dir = scratch("aggregate");
        write(&dir, "ralph", None, doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s2"), doc(&[("active", json!(false))])).unwrap();

        let all = read(&dir, "ralph", Scope::Everywhere).unwrap();
        assert_eq!(all.len(), 3);

        // `Here` is what a running session may act on: its own plus the shared
        // file, never another session's.
        let here = read(&dir, "ralph", Scope::Here("s1")).unwrap();
        assert_eq!(here.len(), 2);
        assert_eq!(here[0].session, None);
        assert_eq!(here[1].session.as_deref(), Some("s1"));
        assert_eq!(read(&dir, "ralph", Scope::Shared).unwrap().len(), 1);
        assert_eq!(all[0].session, None);
        assert_eq!(all[1].session.as_deref(), Some("s1"));
        assert_eq!(all.iter().filter(|state| state.is_active()).count(), 2);

        // One session sees only its own.
        assert_eq!(read(&dir, "ralph", Scope::Session("s2")).unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_everywhere_or_just_one_session() {
        let dir = scratch("clear");
        write(&dir, "ralph", None, doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s2"), doc(&[("active", json!(true))])).unwrap();

        assert_eq!(clear(&dir, "ralph", Scope::Session("s1")).unwrap().len(), 1);
        assert_eq!(read(&dir, "ralph", Scope::Everywhere).unwrap().len(), 2);

        assert_eq!(clear(&dir, "ralph", Scope::Everywhere).unwrap().len(), 2);
        assert!(read(&dir, "ralph", Scope::Everywhere).unwrap().is_empty());

        // Clearing nothing is not an error.
        assert!(clear(&dir, "ralph", Scope::Everywhere).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// A tool call with a session id sees what that session's `Stop` hook would
    /// continue: its own state and the shared file, never another session's.
    #[test]
    fn a_session_id_scopes_tools_like_the_stop_hook() {
        let dir = scratch("tool-scope");
        write(&dir, "ralph", None, doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();
        write(&dir, "ralph", Some("s2"), doc(&[("active", json!(true))])).unwrap();

        let removed = clear(&dir, "ralph", Scope::from_session(Some("s1"))).unwrap();
        assert_eq!(removed.len(), 2);
        let left = read(&dir, "ralph", Scope::Everywhere).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].session.as_deref(), Some("s2"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// A mode cleared after the caller read it must reach `update` as absent, so
    /// the `Stop` hook declines instead of writing its stale copy back - which
    /// would resurrect a mode the user had just cancelled.
    #[test]
    fn update_sees_a_cleared_mode_as_absent() {
        let dir = scratch("cleared");
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();
        let stale = read(&dir, "ralph", Scope::Session("s1")).unwrap();
        assert_eq!(stale.len(), 1);

        clear(&dir, "ralph", Scope::Session("s1")).unwrap();

        let outcome = update(&dir, "ralph", Some("s1"), |current| {
            let document = current?;
            Some((document, ()))
        })
        .unwrap();
        assert!(outcome.is_none());
        assert!(read(&dir, "ralph", Scope::Everywhere).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// With several modes running, the innermost is continued first.
    #[test]
    fn active_orders_by_priority_then_name() {
        let dir = scratch("priority");
        for mode in ["ultragoal", "zebra", "ralph", "team", "aardvark"] {
            write(&dir, mode, None, doc(&[("active", json!(true))])).unwrap();
        }
        write(&dir, "idle", None, doc(&[("active", json!(false))])).unwrap();

        let order: Vec<String> = active(&dir, Scope::Everywhere)
            .unwrap()
            .into_iter()
            .map(|(mode, _)| mode)
            .collect();
        assert_eq!(order, ["ralph", "team", "ultragoal", "aardvark", "zebra"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_groups_by_mode() {
        let dir = scratch("list");
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();
        write(&dir, "team", Some("s1"), doc(&[("active", json!(false))])).unwrap();
        write(&dir, "ralph", None, doc(&[("active", json!(true))])).unwrap();

        let all = list(&dir, Scope::Everywhere).unwrap();
        let ralph = all.iter().find(|(mode, _)| mode == "ralph").expect("ralph");
        assert_eq!(ralph.1.len(), 2);

        let active: Vec<&str> = all
            .iter()
            .filter(|(_, states)| states.iter().any(ModeState::is_active))
            .map(|(mode, _)| mode.as_str())
            .collect();
        assert_eq!(active, ["ralph"]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Both names reach the filesystem and both come from a model following a
    /// skill, so traversal has to be refused rather than trusted.
    #[test]
    fn path_traversal_is_refused() {
        let dir = scratch("traversal");
        for bad in ["..", ".", "", "a/b", "a\\b", "../../etc"] {
            assert!(
                state_path(&dir, bad, None).is_err(),
                "mode {bad:?} accepted"
            );
            assert!(
                state_path(&dir, "ralph", Some(bad)).is_err(),
                "session {bad:?} accepted"
            );
        }
        assert!(state_path(&dir, &"x".repeat(MAX_SEGMENT + 1), None).is_err());
    }

    /// A mode already ending in `-state` must not gain a second suffix.
    #[test]
    fn mode_suffix_is_not_doubled() {
        let dir = scratch("suffix");
        let path = state_path(&dir, "cancel-signal-state", None).unwrap();
        assert!(path.ends_with("cancel-signal-state.json"));
    }

    #[test]
    fn session_state_is_not_overwritten_by_another_session() {
        let dir = scratch("owner");
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))])).unwrap();

        // Same path, different claimed session: the document says s1 owns it.
        let path = state_path(&dir, "ralph", Some("s1")).unwrap();
        let mut hijack = doc(&[("active", json!(false))]);
        hijack.insert("_meta".into(), json!({ "session_id": "s2" }));
        fs::write(
            &path,
            serde_json::to_string(&Value::Object(hijack)).unwrap(),
        )
        .unwrap();

        let refused = write(&dir, "ralph", Some("s1"), doc(&[("active", json!(true))]));
        assert!(refused.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_documents_are_refused() {
        let dir = scratch("oversize");
        let big = doc(&[("blob", json!("x".repeat(MAX_DOCUMENT_BYTES + 1)))]);
        assert!(write(&dir, "ralph", None, big).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A half-written document must read as absent, not stall a workflow.
    #[test]
    fn malformed_state_reads_as_absent() {
        let dir = scratch("malformed");
        let path = state_path(&dir, "ralph", None).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();

        assert!(read(&dir, "ralph", Scope::Everywhere).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_session_scope_falls_back_to_everywhere_and_meta_is_canonicalized() {
        let dir = scratch("canonical-meta");
        assert!(matches!(
            Scope::from_session(Some("   ")),
            Scope::Everywhere
        ));
        assert!(matches!(Scope::from_session(Some("")), Scope::Everywhere));

        write(
            &dir,
            "ralph-state",
            Some("  s1  "),
            doc(&[("active", json!(true))]),
        )
        .unwrap();
        // Subsequent write with trimmed session id and canonical mode must succeed
        // because ownership in `_meta` was stored as canonical `"s1"` and `"ralph"`.
        write(&dir, "ralph", Some("s1"), doc(&[("active", json!(false))])).unwrap();

        let states = read(&dir, "ralph", Scope::from_session(Some("   "))).unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].value["_meta"]["mode"], "ralph");
        assert_eq!(states[0].value["_meta"]["session_id"], "s1");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stray_invalid_session_dir_and_repeated_state_suffixes_are_handled_cleanly() {
        let dir = scratch("stray-session");
        write(
            &dir,
            "ralph-state-state",
            Some("s1"),
            doc(&[("active", json!(true))]),
        )
        .unwrap();

        // Create an invalid directory name under `.omh/state/sessions/`.
        fs::create_dir_all(sessions_root(&dir).join("stray invalid dir!")).unwrap();

        let states = read(&dir, "ralph", Scope::Everywhere).unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].value["_meta"]["mode"], "ralph");

        let removed = clear(&dir, "ralph-state-state", Scope::Everywhere).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(state_path(&dir, "-state", None).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
