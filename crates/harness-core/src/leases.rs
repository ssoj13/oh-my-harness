//! Cooperative and enforced file-ownership leases for multi-window and `/swarm` sessions.
//!
//! When several IDE windows or parallel `/swarm` workers share one working tree,
//! prompt-only file ownership (`ALLOWED_WRITE_FILES`) can fail if a worker
//! misreads its scope or touches a user's uncommitted scratch file. This module
//! backs physical enforcement in `.omh/leases.json`:
//!
//! - Agent session leases carry an automatic TTL ([`DEFAULT_LEASE_TTL_SECS`],
//!   30 minutes, refreshed on write and released on `SessionEnd`) so a crashed
//!   or rate-limited worker never leaves a permanent lock behind.
//! - User locks (`owner == "user"`) default to permanent (`expires_at: None`)
//!   until explicitly released.
//! - Overlap checks reuse [`crate::store`]'s lexical path normalizer (including
//!   Win32 drive-relative path normalization) plus exact 2D dynamic-programming
//!   segment-glob intersection, catching exact file matches, parent/child
//!   directory containment, and glob-vs-glob overlaps.
//!
//! Consumed by `crates/harness-cli/src/main.rs` (`PreToolUse`, `PostToolUse`,
//! `SessionStart`, `PreCompact`, `SessionEnd`, `omh lease`),
//! `crates/harness-cli/src/mcp.rs` (`lease_claim`, `lease_release`,
//! `lease_list`, `guard_check`), and `crates/harness-cli/src/doctor.rs`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::store::{
    candidate_path_variants, glob_to_regex, lock_file, matches_pattern, normalize_lexical_path,
    resolve_against_root, write_atomic,
};

/// Default TTL in seconds for non-user session leases (30 minutes).
pub const DEFAULT_LEASE_TTL_SECS: u64 = 1800;

/// Reserved owner identifier for human operator file locks (permanent by default).
pub const USER_OWNER: &str = "user";

/// One active file/directory/glob ownership lease stored in `.omh/leases.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Lease {
    /// Session identifier (`session_id` / `conversationId`) or [`USER_OWNER`].
    pub owner: String,
    /// Claimed workspace-relative or absolute paths, directories, or globs.
    pub paths: Vec<String>,
    /// Unix timestamp (seconds) when the lease was created or last refreshed.
    pub claimed_at: i64,
    /// Optional Unix timestamp (seconds) when the lease expires (`None` = permanent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Configured TTL window in seconds used to refresh [`Self::expires_at`] on write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// Optional human-readable reason or task label shown on conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Lease {
    /// True when this lease is still active at `now_secs`.
    pub fn is_active_at(&self, now_secs: i64) -> bool {
        self.expires_at.is_none_or(|exp| exp > now_secs)
    }

    /// Remaining lifetime in seconds at `now_secs`, or `None` for permanent leases.
    pub fn remaining_secs_at(&self, now_secs: i64) -> Option<u64> {
        self.expires_at
            .map(|exp| u64::try_from(exp.saturating_sub(now_secs)).unwrap_or(0))
    }

    /// Serialize this lease entry to JSON including remaining TTL at `now_secs`.
    pub fn to_json_at(&self, now_secs: i64) -> Value {
        json!({
            "owner": self.owner,
            "paths": self.paths,
            "claimed_at": self.claimed_at,
            "expires_at": self.expires_at,
            "expires_in_secs": self.remaining_secs_at(now_secs),
            "note": self.note,
        })
    }
}

/// Details of an ownership conflict when claiming or mutating a leased path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaseConflict {
    /// Path or glob the caller attempted to mutate or claim.
    pub target: String,
    /// Existing leased path or glob that overlapped [`Self::target`].
    pub matched_rule: String,
    /// Session ID or [`USER_OWNER`] holding the conflicting lease.
    pub owner: String,
    /// Remaining lifetime in seconds of the conflicting lease (`None` = permanent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
    /// Optional note attached by the lease holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl LeaseConflict {
    /// Format an actionable refusal reason for `PreToolUse` and `guard_check`.
    pub fn reason(&self) -> String {
        let ttl_part = match self.expires_in_secs {
            Some(secs) => format!("expires in {secs}s"),
            None => "permanent lock".to_string(),
        };
        let note_part = self
            .note
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        format!(
            "File `{}` is leased by `{}` via rule `{}` [{ttl_part}]{note_part}. \
             Do not edit or overwrite another agent's or the user's leased files.",
            self.target, self.owner, self.matched_rule
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LeaseStore {
    leases: Vec<Lease>,
}

/// Path to `.omh/leases.json` inside `state_dir`.
pub fn leases_file(state_dir: &Path) -> PathBuf {
    state_dir.join("leases.json")
}

/// Current Unix wall-clock time in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn has_glob_meta(path: &str) -> bool {
    path.contains('*') || path.contains('?')
}

fn static_glob_prefix(norm: &str) -> &str {
    let end = norm.find(['*', '?']).unwrap_or(norm.len());
    let prefix = &norm[..end];
    match prefix.rfind('/') {
        Some(0) => "/",
        Some(idx) => &prefix[..idx],
        None => "",
    }
}

fn same_or_ancestor_dir(a_low: &str, b_low: &str) -> bool {
    if a_low.is_empty() || b_low.is_empty() {
        return false;
    }
    if a_low == b_low {
        return true;
    }
    if a_low == "/" {
        return b_low.starts_with('/');
    }
    b_low
        .strip_prefix(a_low)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn canonical_owner(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case(USER_OWNER) {
        USER_OWNER.to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_lease_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm = normalize_lexical_path(trimmed);
    if norm.is_empty() {
        Some(".".to_string())
    } else {
        Some(norm)
    }
}

fn segment_globs_intersect(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let n = ac.len();
    let m = bc.len();
    let mut dp = vec![vec![false; m + 1]; n + 1];
    dp[0][0] = true;
    for i in 1..=n {
        if ac[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for j in 1..=m {
        if bc[j - 1] == '*' {
            dp[0][j] = dp[0][j - 1];
        }
    }
    for i in 1..=n {
        for j in 1..=m {
            let ca = ac[i - 1];
            let cb = bc[j - 1];
            let mut ok = false;
            if ca == '*' {
                ok |= dp[i - 1][j] || dp[i][j - 1];
            }
            if cb == '*' {
                ok |= dp[i][j - 1] || dp[i - 1][j];
            }
            if ca != '*' && cb != '*' && (ca == '?' || cb == '?' || ca == cb) {
                ok |= dp[i - 1][j - 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[n][m]
}

fn path_segments_intersect_or_contain(a_norm: &str, b_norm: &str) -> bool {
    let seg_a: Vec<&str> = a_norm.split('/').filter(|s| !s.is_empty()).collect();
    let seg_b: Vec<&str> = b_norm.split('/').filter(|s| !s.is_empty()).collect();
    let n = seg_a.len();
    let m = seg_b.len();
    let mut dp = vec![vec![false; m + 1]; n + 1];
    dp[0][0] = true;
    for i in 1..=n {
        if seg_a[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for j in 1..=m {
        if seg_b[j - 1] == "**" {
            dp[0][j] = dp[0][j - 1];
        }
    }
    for i in 1..=n {
        for j in 1..=m {
            let sa = seg_a[i - 1];
            let sb = seg_b[j - 1];
            let mut ok = false;
            if sa == "**" {
                ok |= dp[i - 1][j] || dp[i][j - 1];
            }
            if sb == "**" {
                ok |= dp[i][j - 1] || dp[i - 1][j];
            }
            if sa != "**" && sb != "**" && segment_globs_intersect(sa, sb) {
                ok |= dp[i - 1][j - 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[n][m] || (0..m).any(|j| dp[n][j]) || (0..n).any(|i| dp[i][m])
}

fn ancestor_prefixes(path: &str) -> Vec<String> {
    let mut out = vec![path.to_string()];
    let mut cur = path;
    while let Some(idx) = cur.rfind('/') {
        if idx == 0 {
            out.push("/".to_string());
            break;
        }
        cur = &cur[..idx];
        if !cur.is_empty() {
            out.push(cur.to_string());
        }
    }
    out
}

/// Determine whether two paths, directories, or globs overlap under `project_root`.
pub fn paths_overlap(project_root: &Path, path_a: &str, path_b: &str) -> bool {
    let a_trim = path_a.trim();
    let b_trim = path_b.trim();
    if a_trim.is_empty() || b_trim.is_empty() {
        return false;
    }

    let a_glob = has_glob_meta(a_trim);
    let b_glob = has_glob_meta(b_trim);
    let a_res = resolve_against_root(project_root, a_trim).to_ascii_lowercase();
    let b_res = resolve_against_root(project_root, b_trim).to_ascii_lowercase();

    if !a_glob && !b_glob {
        return same_or_ancestor_dir(&a_res, &b_res) || same_or_ancestor_dir(&b_res, &a_res);
    }

    if a_glob && !b_glob && glob_matches_concrete(project_root, a_trim, &a_res, b_trim, &b_res) {
        return true;
    }
    if !a_glob && b_glob && glob_matches_concrete(project_root, b_trim, &b_res, a_trim, &a_res) {
        return true;
    }

    path_segments_intersect_or_contain(&a_res, &b_res)
}

fn glob_matches_concrete(
    project_root: &Path,
    glob_raw: &str,
    glob_resolved: &str,
    concrete_raw: &str,
    concrete_resolved: &str,
) -> bool {
    let mut glob_patterns: Vec<String> = candidate_path_variants(project_root, glob_raw)
        .into_iter()
        .map(|v| glob_to_regex(&v))
        .collect();
    glob_patterns.push(glob_to_regex(glob_resolved));

    let mut concrete_candidates = Vec::new();
    for v in candidate_path_variants(project_root, concrete_raw) {
        for anc in ancestor_prefixes(&v) {
            if !concrete_candidates.contains(&anc) {
                concrete_candidates.push(anc);
            }
        }
    }
    for anc in ancestor_prefixes(concrete_resolved) {
        if !concrete_candidates.contains(&anc) {
            concrete_candidates.push(anc);
        }
    }

    if concrete_candidates
        .iter()
        .any(|cc| glob_patterns.iter().any(|gr| matches_pattern(gr, cc)))
    {
        return true;
    }

    // Deleting/moving a parent directory of a glob's static prefix also overlaps.
    let glob_low = glob_resolved.to_ascii_lowercase();
    let prefix_low = static_glob_prefix(&glob_low);
    let concrete_low = concrete_resolved.to_ascii_lowercase();
    !prefix_low.is_empty() && same_or_ancestor_dir(&concrete_low, prefix_low)
}

fn load_store_unlocked(state_dir: &Path) -> LeaseStore {
    fs::read_to_string(leases_file(state_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_store_unlocked(state_dir: &Path, store: &LeaseStore) -> io::Result<()> {
    let path = leases_file(state_dir);
    if store.leases.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    let rendered = serde_json::to_string_pretty(store).map_err(io::Error::other)?;
    write_atomic(&path, rendered.as_bytes())
}

fn resolve_expires_at(owner: &str, ttl_secs: Option<u64>, now_secs: i64) -> Option<i64> {
    match ttl_secs {
        Some(0) => None,
        Some(secs) => Some(now_secs.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX / 2))),
        None if owner.eq_ignore_ascii_case(USER_OWNER) => None,
        None => Some(now_secs.saturating_add(DEFAULT_LEASE_TTL_SECS as i64)),
    }
}

/// List all active (non-expired) leases without creating `.omh/` or touching disk.
pub fn list(state_dir: &Path) -> Vec<Lease> {
    list_at(state_dir, now_unix_secs())
}

/// Deterministic timestamped variant of [`list`].
pub fn list_at(state_dir: &Path, now_secs: i64) -> Vec<Lease> {
    if !leases_file(state_dir).is_file() {
        return Vec::new();
    }
    load_store_unlocked(state_dir)
        .leases
        .into_iter()
        .filter(|lease| lease.is_active_at(now_secs))
        .collect()
}

/// Claim ownership over `paths` for `owner`.
///
/// Refuses atomically without mutating `.omh/leases.json` if any requested path
/// overlaps an active lease held by a different owner.
pub fn claim(
    state_dir: &Path,
    project_root: &Path,
    owner: &str,
    paths: &[String],
    ttl_secs: Option<u64>,
    note: Option<String>,
) -> io::Result<Result<Lease, Vec<LeaseConflict>>> {
    claim_at(
        state_dir,
        project_root,
        owner,
        paths,
        ttl_secs,
        note,
        now_unix_secs(),
    )
}

/// Deterministic timestamped variant of [`claim`].
pub fn claim_at(
    state_dir: &Path,
    project_root: &Path,
    owner: &str,
    paths: &[String],
    ttl_secs: Option<u64>,
    note: Option<String>,
    now_secs: i64,
) -> io::Result<Result<Lease, Vec<LeaseConflict>>> {
    let owner_canon = canonical_owner(owner);
    if owner_canon.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "lease owner must not be empty",
        ));
    }
    let mut cleaned_paths: Vec<String> = Vec::new();
    let mut seen_resolved: Vec<String> = Vec::new();
    for raw in paths {
        if let Some(clean) = normalize_lease_path(raw) {
            let res_key = resolve_against_root(project_root, &clean).to_ascii_lowercase();
            if !seen_resolved.contains(&res_key) {
                seen_resolved.push(res_key);
                cleaned_paths.push(clean);
            }
        }
    }
    if cleaned_paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least one non-empty path is required to claim a lease",
        ));
    }

    let _lock = lock_file(state_dir, "leases.lock")?;
    let mut store = load_store_unlocked(state_dir);
    store.leases.retain(|lease| lease.is_active_at(now_secs));

    let mut conflicts = Vec::new();
    for req_path in &cleaned_paths {
        for existing in &store.leases {
            if canonical_owner(&existing.owner) == owner_canon {
                continue;
            }
            for held_path in &existing.paths {
                if paths_overlap(project_root, req_path, held_path) {
                    conflicts.push(LeaseConflict {
                        target: req_path.clone(),
                        matched_rule: held_path.clone(),
                        owner: existing.owner.clone(),
                        expires_in_secs: existing.remaining_secs_at(now_secs),
                        note: existing.note.clone(),
                    });
                }
            }
        }
    }

    if !conflicts.is_empty() {
        save_store_unlocked(state_dir, &store)?;
        return Ok(Err(conflicts));
    }

    let configured_ttl = match ttl_secs {
        Some(0) => None,
        Some(secs) => Some(secs),
        None if owner_canon == USER_OWNER => None,
        None => Some(DEFAULT_LEASE_TTL_SECS),
    };
    let expires_at = resolve_expires_at(&owner_canon, ttl_secs, now_secs);
    let clean_note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());

    let updated =
        if let Some(existing) = store
            .leases
            .iter_mut()
            .find(|lease| canonical_owner(&lease.owner) == owner_canon)
        {
            existing.owner = owner_canon;
            for p in cleaned_paths {
                let p_res = resolve_against_root(project_root, &p).to_ascii_lowercase();
                if !existing.paths.iter().any(|cur| {
                    resolve_against_root(project_root, cur).to_ascii_lowercase() == p_res
                }) {
                    existing.paths.push(p);
                }
            }
            existing.claimed_at = now_secs;
            existing.expires_at = match (existing.expires_at, expires_at) {
                (Some(old), Some(new)) => Some(old.max(new)),
                (_, next) => next,
            };
            existing.ttl_secs = match (existing.ttl_secs, configured_ttl) {
                (Some(old), Some(new)) => Some(old.max(new)),
                (_, next) => next,
            };
            if clean_note.is_some() {
                existing.note = clean_note;
            }
            existing.clone()
        } else {
            let created = Lease {
                owner: owner_canon,
                paths: cleaned_paths,
                claimed_at: now_secs,
                expires_at,
                ttl_secs: configured_ttl,
                note: clean_note,
            };
            store.leases.push(created.clone());
            created
        };

    save_store_unlocked(state_dir, &store)?;
    Ok(Ok(updated))
}

/// Refresh the TTL of any active non-permanent lease held by `owner`.
///
/// No-op when `.omh/leases.json` does not exist so normal `PostToolUse` runs
/// incur zero lock or disk overhead.
pub fn touch_owner(state_dir: &Path, owner: &str) {
    touch_owner_at(state_dir, owner, DEFAULT_LEASE_TTL_SECS, now_unix_secs());
}

/// Deterministic timestamped variant of [`touch_owner`].
pub fn touch_owner_at(state_dir: &Path, owner: &str, ttl_secs: u64, now_secs: i64) {
    let owner_canon = canonical_owner(owner);
    if owner_canon.is_empty() || owner_canon == USER_OWNER || !leases_file(state_dir).is_file() {
        return;
    }
    let Ok(_lock) = lock_file(state_dir, "leases.lock") else {
        return;
    };
    let mut store = load_store_unlocked(state_dir);
    store.leases.retain(|lease| lease.is_active_at(now_secs));
    let mut dirty = false;
    for lease in &mut store.leases {
        if canonical_owner(&lease.owner) == owner_canon
            && let Some(old_exp) = lease.expires_at
        {
            let window = lease.ttl_secs.unwrap_or(ttl_secs);
            let candidate = now_secs
                .saturating_add(i64::try_from(window).unwrap_or(DEFAULT_LEASE_TTL_SECS as i64));
            if candidate > old_exp {
                lease.expires_at = Some(candidate);
                dirty = true;
            }
        }
    }
    if dirty {
        let _ = save_store_unlocked(state_dir, &store);
    }
}

/// Release leases held by `owner` (or matching `paths` within `owner`'s lease).
///
/// When `force` is `true`, removes matching `paths` (or the lease for `owner`)
/// regardless of which session originally claimed them. Returns the number of
/// path rules released.
pub fn release(
    state_dir: &Path,
    project_root: &Path,
    owner: Option<&str>,
    paths: Option<&[String]>,
    force: bool,
) -> io::Result<usize> {
    if !leases_file(state_dir).is_file() {
        return Ok(0);
    }
    let owner_canon = owner.map(canonical_owner).filter(|s| !s.is_empty());
    if !force && owner_canon.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "owner (or --force) is required to release leases",
        ));
    }

    let now_secs = now_unix_secs();
    let _lock = lock_file(state_dir, "leases.lock")?;
    let mut store = load_store_unlocked(state_dir);
    store.leases.retain(|lease| lease.is_active_at(now_secs));

    let filter_paths: Vec<String> = paths
        .unwrap_or(&[])
        .iter()
        .filter_map(|p| normalize_lease_path(p))
        .collect();

    let mut released_paths = 0usize;
    store.leases.retain_mut(|lease| {
        let lease_owner = canonical_owner(&lease.owner);
        let owner_matches = match owner_canon.as_deref() {
            Some(o) => lease_owner == o,
            None => force,
        };
        if !owner_matches && !(force && !filter_paths.is_empty()) {
            return true;
        }
        if filter_paths.is_empty() {
            released_paths += lease.paths.len();
            return false;
        }
        let before = lease.paths.len();
        lease.paths.retain(|held| {
            !filter_paths.iter().any(|target| {
                held.eq_ignore_ascii_case(target)
                    || resolve_against_root(project_root, held)
                        .eq_ignore_ascii_case(&resolve_against_root(project_root, target))
            })
        });
        released_paths += before - lease.paths.len();
        !lease.paths.is_empty()
    });

    save_store_unlocked(state_dir, &store)?;
    Ok(released_paths)
}

/// Auto-release all leases owned by an agent session when `SessionEnd` fires.
///
/// Never releases [`USER_OWNER`] locks.
pub fn release_session(state_dir: &Path, project_root: &Path, session_id: Option<&str>) {
    let Some(id) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if id.eq_ignore_ascii_case(USER_OWNER) || !leases_file(state_dir).is_file() {
        return;
    }
    let _ = release(state_dir, project_root, Some(id), None, false);
}

/// Check whether `requester_session` is blocked from mutating `target_paths`.
///
/// Returns `None` in one stat syscall when `.omh/leases.json` is absent.
pub fn check_access(
    state_dir: &Path,
    project_root: &Path,
    requester_session: Option<&str>,
    target_paths: &[String],
) -> Option<LeaseConflict> {
    check_access_at(
        state_dir,
        project_root,
        requester_session,
        target_paths,
        now_unix_secs(),
    )
}

/// Deterministic timestamped variant of [`check_access`].
pub fn check_access_at(
    state_dir: &Path,
    project_root: &Path,
    requester_session: Option<&str>,
    target_paths: &[String],
    now_secs: i64,
) -> Option<LeaseConflict> {
    if target_paths.is_empty() || !leases_file(state_dir).is_file() {
        return None;
    }
    let requester = requester_session.map(str::trim).filter(|s| !s.is_empty());
    let store = load_store_unlocked(state_dir);

    for raw_target in target_paths {
        for lease in &store.leases {
            if !lease.is_active_at(now_secs) {
                continue;
            }
            // User locks block every automated tool call; agent leases allow only their own session.
            if !lease.owner.eq_ignore_ascii_case(USER_OWNER)
                && requester == Some(lease.owner.as_str())
            {
                continue;
            }
            for held in &lease.paths {
                if paths_overlap(project_root, raw_target, held) {
                    return Some(LeaseConflict {
                        target: raw_target.clone(),
                        matched_rule: held.clone(),
                        owner: lease.owner.clone(),
                        expires_in_secs: lease.remaining_secs_at(now_secs),
                        note: lease.note.clone(),
                    });
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("omh-leases-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let state = root.join(".omh");
        fs::create_dir_all(&state).expect("scratch state");
        (root, state)
    }

    #[test]
    fn sibling_sessions_block_each_other_while_owner_passes_and_ttl_expires() {
        let (root, state) = scratch("conflict-ttl");

        let lease = claim_at(
            &state,
            &root,
            "worker-a",
            &[
                "crates/core/src/graph.rs".into(),
                "crates/cli/src/*.rs".into(),
            ],
            Some(60),
            Some("refactoring DAG".into()),
            1000,
        )
        .unwrap()
        .expect("claim ok");
        assert_eq!(lease.expires_at, Some(1060));

        // Owner passes.
        assert!(
            check_access_at(
                &state,
                &root,
                Some("worker-a"),
                &["crates/core/src/graph.rs".into()],
                1020
            )
            .is_none()
        );

        // Sibling worker-b is blocked on exact file, parent directory, and glob match.
        let hit = check_access_at(
            &state,
            &root,
            Some("worker-b"),
            &["crates/core/src/graph.rs".into()],
            1020,
        )
        .expect("blocked");
        assert_eq!(hit.owner, "worker-a");
        assert_eq!(hit.expires_in_secs, Some(40));
        assert!(hit.reason().contains("refactoring DAG"));

        assert!(
            check_access_at(
                &state,
                &root,
                Some("worker-b"),
                &["crates/core/src".into()],
                1020
            )
            .is_some(),
            "deleting/moving parent directory of a leased file must be blocked"
        );
        assert!(
            check_access_at(
                &state,
                &root,
                Some("worker-b"),
                &["crates/cli/src/main.rs".into()],
                1020
            )
            .is_some(),
            "glob lease must block concrete file inside it"
        );

        // Competing claim before expiry fails without overwriting worker-a.
        let denied = claim_at(
            &state,
            &root,
            "worker-b",
            &["crates/core/src/graph.rs".into()],
            Some(60),
            None,
            1030,
        )
        .unwrap();
        assert!(denied.is_err());

        // Past t=1060 the lease auto-expires; worker-b can now edit and claim!
        assert!(
            check_access_at(
                &state,
                &root,
                Some("worker-b"),
                &["crates/core/src/graph.rs".into()],
                1061
            )
            .is_none()
        );
        assert!(
            claim_at(
                &state,
                &root,
                "worker-b",
                &["crates/core/src/graph.rs".into()],
                Some(60),
                None,
                1061,
            )
            .unwrap()
            .is_ok()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn user_locks_are_permanent_and_survive_session_end() {
        let (root, state) = scratch("user-lock");

        let user_lease = claim_at(
            &state,
            &root,
            USER_OWNER,
            &["BUG3.md".into(), "task.md".into()],
            None,
            Some("user draft".into()),
            1000,
        )
        .unwrap()
        .expect("user lock");
        assert!(user_lease.expires_at.is_none());

        // Even far in the future, user lock blocks every session (including one spoofing "user").
        assert!(
            check_access_at(&state, &root, Some("conv-1"), &["BUG3.md".into()], 999_999).is_some()
        );
        assert!(
            check_access_at(&state, &root, Some("user"), &["BUG3.md".into()], 999_999).is_some()
        );

        // release_session ignores "user".
        release_session(&state, &root, Some("user"));
        assert_eq!(list_at(&state, 999_999).len(), 1);

        // Explicit release clears and removes leases.json cleanly.
        let removed = release(&state, &root, Some(USER_OWNER), None, false).unwrap();
        assert_eq!(removed, 2);
        assert!(!leases_file(&state).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_globs_disjoint_globs_root_dot_and_custom_long_ttl_work_precisely() {
        let (root, state) = scratch("dir-globs-ttl");

        assert!(!paths_overlap(
            &root,
            "*.md",
            "crates/harness-core/src/*.rs"
        ));
        assert!(!paths_overlap(&root, "src/a_*.rs", "src/b_*.rs"));
        assert!(paths_overlap(&root, "src/*_test.rs", "src/auth_*.rs"));
        assert!(paths_overlap(
            &root,
            "crates/*/src",
            "crates/harness-core/src/leases.rs"
        ));

        let claimed = claim_at(
            &state,
            &root,
            "worker-long",
            &["crates/*/src".into()],
            Some(7200),
            None,
            1000,
        )
        .unwrap()
        .expect("claim dir glob");
        assert_eq!(claimed.expires_at, Some(8200));

        assert!(
            check_access_at(
                &state,
                &root,
                Some("worker-other"),
                &["crates/harness-core/src/leases.rs".into()],
                1050
            )
            .is_some()
        );

        touch_owner_at(&state, "worker-long", DEFAULT_LEASE_TTL_SECS, 1100);
        let refreshed = list_at(&state, 1100);
        assert_eq!(refreshed[0].expires_at, Some(8300));

        release(&state, &root, Some("worker-long"), None, false).unwrap();

        let root_lease = claim_at(&state, &root, "User", &[".".into()], None, None, 2000)
            .unwrap()
            .expect("root lease");
        assert_eq!(root_lease.owner, "user");
        assert!(
            check_access_at(&state, &root, Some("w1"), &["any/file.rs".into()], 2001).is_some()
        );
        assert_eq!(
            release(&state, &root, Some("user"), None, false).unwrap(),
            1
        );

        let _ = fs::remove_dir_all(&root);
    }
}
