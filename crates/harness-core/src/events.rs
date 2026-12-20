//! Bounded hook event ring-buffer (`.omh/hook-events.jsonl`) for instant diagnosis.
//!
//! When a host reports a terse error such as `tool call denied by pre-tool hook`
//! across several open IDE windows, raw `capture` dumps are disabled in
//! production and stderr is often hidden by the host UI. This module records
//! high-signal hook anomalies — `PreToolUse` refusals, `Stop` verification
//! blocks, caught panics, and slow hook executions exceeding
//! [`SLOW_HOOK_THRESHOLD_MS`] — in a self-compacting ring-buffer capped at
//! [`MAX_HOOK_EVENTS`] JSONL lines under `.omh/events.lock`.
//!
//! Read by `omh doctor` (`crates/harness-cli/src/doctor.rs`) and `omh hook log`
//! (`crates/harness-cli/src/main.rs`) without ever creating `.omh/` in an
//! uninitialized repository.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::store::{lock_file, write_atomic};

/// Maximum number of recent hook anomaly events retained in `.omh/hook-events.jsonl`.
pub const MAX_HOOK_EVENTS: usize = 64;

/// Hook execution duration in milliseconds past which a slow-hook telemetry entry is logged.
pub const SLOW_HOOK_THRESHOLD_MS: u64 = 500;

const MAX_TARGET_CHARS: usize = 240;
const MAX_REASON_CHARS: usize = 500;

/// Category of recorded hook anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventKind {
    /// `PreToolUse` denied a command, file path, content snippet, forbidden tool, or lease.
    PreToolDenied,
    /// `Stop` blocked idle completion due to a tampered pinned file or failing verification oracle.
    StopBlocked,
    /// A hook role panicked and failed open via `catch_unwind`.
    HookPanic,
    /// A hook role took at least [`SLOW_HOOK_THRESHOLD_MS`] milliseconds to finish.
    SlowHook,
}

/// One structured entry in `.omh/hook-events.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookEventRecord {
    /// RFC 3339 second-precision timestamp when the event was recorded.
    pub at: String,
    /// Category of anomaly.
    pub kind: EventKind,
    /// Verdict dialect of the hook invocation (`"claude"`, `"cursor"`, `"antigravity"`).
    pub dialect: String,
    /// Hook event or role name (`"PreToolUse"`, `"Stop"`, ...).
    pub hook: String,
    /// Optional session / conversation ID from the hook payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional unwrapped tool name under inspection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Optional command or file target (clamped to 240 chars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Human-readable explanation of why the event was recorded (clamped to 500 chars).
    pub reason: String,
    /// Optional wall-clock execution time of the hook in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => format!("{}...", &trimmed[..byte_idx]),
        None => trimmed.to_string(),
    }
}

/// Path to `.omh/hook-events.jsonl` inside `state_dir`.
pub fn events_file(state_dir: &Path) -> PathBuf {
    state_dir.join("hook-events.jsonl")
}

/// Append one anomaly record to `.omh/hook-events.jsonl`, compacting older
/// entries so at most [`MAX_HOOK_EVENTS`] remain on disk.
pub fn record(state_dir: &Path, mut entry: HookEventRecord) {
    entry.target = entry
        .target
        .as_deref()
        .map(|t| clamp_chars(t, MAX_TARGET_CHARS))
        .filter(|t| !t.is_empty());
    entry.reason = clamp_chars(&entry.reason, MAX_REASON_CHARS);
    entry.session_id = entry
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    entry.tool = entry
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let Ok(_lock) = lock_file(state_dir, "events.lock") else {
        return;
    };
    let path = events_file(state_dir);
    let mut records: Vec<HookEventRecord> = fs::read_to_string(&path)
        .ok()
        .map(|raw| {
            raw.lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| serde_json::from_str::<HookEventRecord>(line).ok())
                .collect()
        })
        .unwrap_or_default();

    records.push(entry);
    if records.len() > MAX_HOOK_EVENTS {
        let drop_count = records.len() - MAX_HOOK_EVENTS;
        records.drain(..drop_count);
    }

    let mut out = String::new();
    for item in &records {
        if let Ok(line) = serde_json::to_string(item) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    let _ = write_atomic(&path, out.as_bytes());
}

/// Read up to `limit` most recent hook events (newest first) without creating `.omh/`.
pub fn recent(state_dir: &Path, limit: usize) -> Vec<HookEventRecord> {
    if limit == 0 {
        return Vec::new();
    }
    let path = events_file(state_dir);
    if !path.is_file() {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut all: Vec<HookEventRecord> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<HookEventRecord>(line).ok())
        .collect();
    all.reverse();
    all.truncate(limit);
    all
}

/// Remove `.omh/hook-events.jsonl` if present, without creating `.omh/`.
pub fn clear(state_dir: &Path) -> io::Result<()> {
    match fs::remove_file(events_file(state_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_caps_at_max_events_and_returns_newest_first() {
        let dir = std::env::temp_dir().join(format!("omh-events-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Reading an uninitialized directory must never create it.
        assert!(recent(&dir, 5).is_empty());
        assert!(!dir.exists());

        for idx in 0..(MAX_HOOK_EVENTS + 10) {
            record(
                &dir,
                HookEventRecord {
                    at: format!("2026-12-13T00:00:{:02}Z", idx % 60),
                    kind: EventKind::PreToolDenied,
                    dialect: "antigravity".into(),
                    hook: "PreToolUse".into(),
                    session_id: Some("conv-1".into()),
                    tool: Some("run_command".into()),
                    target: Some(format!("cmd-{idx}")),
                    reason: format!("reason-{idx}"),
                    duration_ms: Some(12),
                },
            );
        }

        let all = recent(&dir, 100);
        assert_eq!(all.len(), MAX_HOOK_EVENTS);
        assert_eq!(
            all[0].target.as_deref(),
            Some(format!("cmd-{}", MAX_HOOK_EVENTS + 9).as_str())
        );
        assert_eq!(all[MAX_HOOK_EVENTS - 1].target.as_deref(), Some("cmd-10"));

        clear(&dir).unwrap();
        assert!(recent(&dir, 5).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
