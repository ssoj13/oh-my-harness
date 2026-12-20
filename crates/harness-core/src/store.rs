//! Project `.omh/` configuration, multi-guard matching, oracle runner, and
//! multi-session locked runtime state.
//!
//! Two file-backed responsibilities share this module because they share
//! `.omh/`, atomic temp-rename writes, and a strict fail-open hook policy:
//!
//! - [`Config`] (`config.json`, read-only and optional): keyword prompt
//!   injections, pre-compiled [`LazyLock`] + bounded `REGEX_CACHE`
//!   segment-anchored command guards (peeling up to two nested shell wrappers),
//!   protected/pinned file guards (including Win32 drive-relative normalization
//!   and SHA-256 verification), forbidden tool guards, content guards, additive
//!   `extra_*` rule lists, HUD preferences, and continuation/compaction budgets.
//! - [`State`] (`state.json`, mutated exclusively under `state.lock`): recent
//!   edited files, bounded active subagent roster, and a 16-session monotonic
//!   LRU `sessions` map isolating per-window continuation counts, selective-test
//!   streaks, periodic refresh timers, and 3-strike failure loops.
//!
//! Consumed by `harness-cli` (`main.rs`, `mcp.rs`, `hud.rs`, `doctor.rs`) and by
//! sibling core modules (`leases.rs`, `events.rs`, `ultragoal.rs`) via
//! [`run_oracle`], `lock_file`, and `write_atomic`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn lock_file(state_dir: &Path, lock_name: &str) -> io::Result<fs::File> {
    fs::create_dir_all(state_dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state_dir.join(lock_name))?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn write_atomic(target: &Path, contents: &[u8]) -> io::Result<()> {
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp = target.with_file_name(format!("{file_name}.{pid}.{seq}.tmp"));
    fs::write(&temp, contents)?;
    if let Err(err) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

/// How many recently touched files to carry across sessions.
///
/// The list is injected into context on resume, so it is bounded by what is
/// worth reading, not by what is worth storing.
const RECENT_FILES_LIMIT: usize = 50;

/// A prompt keyword that pulls extra instructions into context.
#[derive(Debug, Clone, Deserialize)]
pub struct KeywordRule {
    /// Regex matched case-insensitively against the prompt.
    pub pattern: String,
    /// Text handed to the model when the pattern matches.
    pub context: String,
}

/// A shell command pattern the `PreToolUse` hook refuses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardRule {
    /// Regex matched case-insensitively against the command line.
    pub pattern: String,
    /// Explanation surfaced to the model when the call is denied.
    pub reason: String,
}

/// A file/directory path pattern the `PreToolUse` hook refuses to write, edit,
/// move, or delete.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathGuardRule {
    /// Regex matched case-insensitively against normalized candidate paths.
    pub pattern: String,
    /// Explanation surfaced to the model when the call is denied.
    pub reason: String,
}

/// A file whose SHA-256 digest is pinned by the harness configuration.
///
/// Direct mutations via file tools are refused, and `verify_pinned_files`
/// checks that out-of-band shell commands have not altered the file on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedFileRule {
    /// Workspace-relative or absolute path to the pinned file.
    pub path: String,
    /// Expected lowercase/uppercase hex SHA-256 digest.
    pub sha256: String,
    /// Optional explanation surfaced when a write is blocked or a hash mismatches.
    #[serde(default)]
    pub reason: Option<String>,
}

/// A content pattern refused inside written or staged file payloads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContentGuardRule {
    /// Regex matched case-insensitively against written text payloads.
    pub pattern: String,
    /// Optional regex restricting this rule to matching file paths.
    #[serde(default)]
    pub file_pattern: Option<String>,
    /// Explanation surfaced to the model when the write is denied.
    pub reason: String,
}

/// Details of a file, path, pin, or content guard violation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileGuardHit {
    /// Explanation surfaced to the model.
    pub reason: String,
    /// Pattern or SHA-256 digest that triggered the refusal.
    pub pattern: String,
    /// Target path or `<content>` placeholder that matched.
    pub target: String,
}

/// Outcome of running an objective verification command (`verify_command`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OracleOutcome {
    /// True when the process exited within the timeout with code `0`.
    pub passed: bool,
    /// Process exit code, or `None` if terminated by timeout / signal / spawn error.
    pub exit_code: Option<i32>,
    /// Last 4096 bytes (UTF-8 char-boundary safe) of combined stdout + stderr.
    pub output_tail: String,
    /// The command string that was executed.
    pub command: String,
}

/// Default ceiling on consecutive continuations.
///
/// Claude Code does not stop the loop itself: `stop_hook_active` is set from
/// the second Stop onward, but the session keeps going for as long as the hook
/// keeps answering (verified - five iterations, ended only by the probe). So
/// the ceiling has to live here. 50 is high enough not to interrupt real work
/// and low enough to bound a runaway.
const DEFAULT_MAX_CONTINUATIONS: u32 = 50;
const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 120;
const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 3600;
const DEFAULT_REFRESH_EVERY_TOOLS: u32 = 40;
const DEFAULT_MAX_BROAD_TEST_STREAK: u32 = 2;
const DEFAULT_NORMAL_COMPACT_PERCENT: f64 = 80.0;
const DEFAULT_ACTIVE_COMPACT_PERCENT: f64 = 42.0;

/// Continuation-mode preferences.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ContinuationConfig {
    /// Consecutive continuations before the session is allowed to stop.
    pub max_iterations: u32,
    /// Optional shell command that must exit 0 before a mode/story may complete.
    pub verify_command: Option<String>,
    /// Timeout in seconds for `verify_command` (default 120s).
    pub verify_timeout_secs: u64,
    /// Wall-clock interval in seconds between `.omh/notes.md` heartbeats (`0` disables).
    pub refresh_interval_secs: u64,
    /// Tool-call cadence between `.omh/notes.md` heartbeats (`0` disables).
    pub refresh_every_tools: u32,
    /// Maximum consecutive unscoped full-suite test runs before `PreToolUse` blocks (`0` disables).
    pub max_broad_test_streak: u32,
    /// Optional override for early compaction percentage while continuation/mode is active.
    pub compact_percent: Option<f64>,
}

impl Default for ContinuationConfig {
    fn default() -> Self {
        Self {
            max_iterations: DEFAULT_MAX_CONTINUATIONS,
            verify_command: None,
            verify_timeout_secs: DEFAULT_VERIFY_TIMEOUT_SECS,
            refresh_interval_secs: DEFAULT_REFRESH_INTERVAL_SECS,
            refresh_every_tools: DEFAULT_REFRESH_EVERY_TOOLS,
            max_broad_test_streak: DEFAULT_MAX_BROAD_TEST_STREAK,
            compact_percent: None,
        }
    }
}

/// `harness ask` preferences.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AskConfig {
    /// Whether providers other than Claude may be invoked.
    ///
    /// Reaching one means running another agent's CLI with its approval prompts
    /// bypassed - the only way a CLI answers with no terminal attached, and a
    /// real grant of tool access on this machine. Off until asked for.
    pub enabled: bool,
}

/// Status line preferences.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HudConfig {
    /// Draw with ASCII only (`[####------]`) instead of block characters, for
    /// terminals whose font lacks them. `HARNESS_HUD_ASCII=1` forces it too.
    pub ascii: bool,
    /// How much of the panel to show: `small`, `medium`, `large` or `huge`.
    ///
    /// Written back by `omh hud size`, which is how it is switched: Claude Code
    /// keybindings map to a fixed set of built-in actions and cannot run a
    /// command, but the status line re-reads this file on every frame, so a
    /// change shows up immediately.
    pub size: Size,
    /// How much of the working directory's path to show.
    ///
    /// `"full"` (the default) is the whole path with the home directory as `~`,
    /// `"short"` the last two components, `"name"` just the project name, and
    /// `"url"` the directory's URL on its git host.
    /// The path is where you are; the project name alone cannot say it, and on
    /// a checkout whose folder is not named after its repository it does not
    /// even hint at it.
    pub path: PathStyle,
    /// Show what the session would have cost at API rates.
    ///
    /// Off by default. Claude Code reports the figure whether or not anybody is
    /// paying it - there is no field distinguishing a subscription from an API
    /// key - so on a subscription it answers a question nobody asked, while the
    /// rate-limit windows answer the one they did.
    pub cost: bool,
    /// Context-window percentage at which the status line and hooks advise
    /// compaction during normal interactive sessions (default `80.0`).
    pub compact_percent: Option<f64>,
    /// Context-window percentage at which the status line and hooks advise
    /// compaction while an iterative mode or `ultragoal` is active (default `42.0`).
    pub active_compact_percent: Option<f64>,
}

impl HudConfig {
    /// Effective compaction threshold (`1.0..=100.0`) for the current session state.
    pub fn effective_compact_percent(&self, mode_active: bool) -> f64 {
        if let Ok(raw) = std::env::var("HARNESS_COMPACT_PERCENT")
            && let Ok(val) = raw.trim().parse::<f64>()
            && (1.0..=100.0).contains(&val)
        {
            return val;
        }
        if mode_active {
            self.active_compact_percent
                .filter(|v| v.is_finite())
                .or_else(|| self.compact_percent.filter(|v| v.is_finite()))
                .unwrap_or(DEFAULT_ACTIVE_COMPACT_PERCENT)
                .clamp(1.0, 100.0)
        } else {
            self.compact_percent
                .filter(|v| v.is_finite())
                .unwrap_or(DEFAULT_NORMAL_COMPACT_PERCENT)
                .clamp(1.0, 100.0)
        }
    }
}

/// How much of the panel is shown, by name.
///
/// The groups never change with size - only how many rows they are spread over
/// and, at the smallest, whether the quieter ones are shown at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Size {
    /// One row, and only what you cannot work without.
    Small,
    /// One row with everything on it.
    Medium,
    /// Two rows.
    #[default]
    Large,
    /// Three rows, each group given room.
    Huge,
}

impl Size {
    /// The next size round, for a toggle that cycles.
    pub fn next(self) -> Self {
        match self {
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::Huge,
            Self::Huge => Self::Small,
        }
    }

    /// Lowercase config/wire identifier (`"small"`, `"medium"`, `"large"`, `"huge"`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::Huge => "huge",
        }
    }
}

/// How much of the path the status line shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PathStyle {
    /// The project name alone.
    Name,
    /// The last two components: enough to recognise, short enough to fit.
    Short,
    /// The whole path, with the home directory written `~`.
    #[default]
    Full,
    /// The web URL of the directory on its git host, at the current branch.
    ///
    /// Built from what Claude Code reports - host, owner, repository - plus the
    /// branch and the path inside it, so it is the real address, not a guess.
    /// Most terminals make it clickable.
    Url,
}

fn load_config_object(path: &Path) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    match std::fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(serde_json::Map::new()),
        Ok(raw) => serde_json::from_str(&raw).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot update malformed {}: {err}", path.display()),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(err) => Err(err),
    }
}

/// Change the status line's size in `config.json`, keeping everything else.
///
/// The file is the user's, so it is edited rather than rewritten: unknown keys,
/// key order and formatting survive. `None` for `size` cycles to the next one,
/// which is what a toggle wants.
///
/// Returns the size now in force.
pub fn set_hud_size(state_dir: &Path, size: Option<Size>) -> std::io::Result<Size> {
    let _lock = lock_file(state_dir, "config.lock")?;
    let path = state_dir.join("config.json");
    let mut document = load_config_object(&path)?;

    let current = Config::load(state_dir).hud.size;
    let next = size.unwrap_or_else(|| current.next());

    let hud = document
        .entry("hud".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(hud) = hud.as_object_mut() {
        hud.insert(
            "size".to_string(),
            serde_json::Value::String(next.name().to_string()),
        );
    }

    let rendered = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
    write_atomic(&path, rendered.as_bytes())?;
    Ok(next)
}

/// Update `hud.compact_percent` and/or `hud.active_compact_percent` in
/// `.omh/config.json` in place, preserving all other keys.
///
/// Returns `(effective_normal, effective_active)` after the update.
pub fn set_hud_compact(
    state_dir: &Path,
    compact_percent: Option<f64>,
    active_compact_percent: Option<f64>,
) -> std::io::Result<(f64, f64)> {
    let _lock = lock_file(state_dir, "config.lock")?;
    let path = state_dir.join("config.json");
    let mut document = load_config_object(&path)?;

    let hud = document
        .entry("hud".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(hud) = hud.as_object_mut() {
        if let Some(normal) = compact_percent.filter(|v| v.is_finite()) {
            hud.insert(
                "compact_percent".to_string(),
                serde_json::Value::from(normal.clamp(1.0, 100.0)),
            );
        }
        if let Some(active) = active_compact_percent.filter(|v| v.is_finite()) {
            hud.insert(
                "active_compact_percent".to_string(),
                serde_json::Value::from(active.clamp(1.0, 100.0)),
            );
        }
    }

    let rendered = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
    write_atomic(&path, rendered.as_bytes())?;

    let updated = Config::load(state_dir);
    Ok((
        updated.effective_compact_percent(false),
        updated.effective_compact_percent(true),
    ))
}

/// User-authored configuration, read from `.omh/config.json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Status line preferences.
    pub hud: HudConfig,
    /// Continuation-mode preferences.
    pub continuation: ContinuationConfig,
    /// `harness ask` preferences.
    pub ask: AskConfig,
    /// Where to send notifications, and for which events. Silent by default.
    pub notify: crate::notify::NotifyConfig,
    /// Prompt keywords. Empty unless the user defines some.
    pub keywords: Vec<KeywordRule>,
    /// Command guards. `None` means "use the built-in set"; an explicit list
    /// replaces the base set, and an explicit empty list disables built-in guarding.
    pub guards: Option<Vec<GuardRule>>,
    /// Additional command guards appended on top of [`Self::guards`] (or the
    /// built-in defaults), so project-specific rules never accidentally disable
    /// built-in `git reset` / `git clean` protection.
    #[serde(default)]
    pub extra_guards: Vec<GuardRule>,
    /// Protected file/directory path patterns. `None` uses the built-in list
    /// protecting `.omh/config.json` and hook manifests; `Some([])` disables it.
    pub protected_paths: Option<Vec<PathGuardRule>>,
    /// Additional protected path patterns appended on top of [`Self::protected_paths`].
    #[serde(default)]
    pub extra_protected_paths: Vec<PathGuardRule>,
    /// Forbidden tool-name patterns checked against unwrapped `PreToolUse` tool names.
    /// `None` uses the built-in list (blocking `extract_symbols`); `Some([])` disables it.
    pub forbidden_tools: Option<Vec<GuardRule>>,
    /// Additional forbidden tool-name patterns appended on top of [`Self::forbidden_tools`].
    #[serde(default)]
    pub extra_forbidden_tools: Vec<GuardRule>,
    /// Files pinned by SHA-256 digest that agents may not modify.
    pub pinned_files: Vec<PinnedFileRule>,
    /// Content regex guards matched against written or staged file text.
    pub content_guards: Vec<ContentGuardRule>,
}

impl Config {
    /// Load configuration, falling back to defaults on any problem.
    ///
    /// A malformed config is treated as an absent one. The alternative -
    /// failing the hook - would block tool calls over a stray comma.
    pub fn load(state_dir: &Path) -> Self {
        fs::read_to_string(state_dir.join("config.json"))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Guards in effect: the user's base list (or built-ins) plus [`Self::extra_guards`].
    pub fn effective_guards(&self) -> Vec<GuardRule> {
        let mut out = self.guards.clone().unwrap_or_else(default_guards);
        out.extend(self.extra_guards.iter().cloned());
        out
    }

    /// Protected path rules in effect: the user's base list (or built-ins) plus
    /// [`Self::extra_protected_paths`].
    pub fn effective_protected_paths(&self) -> Vec<PathGuardRule> {
        let mut out = self
            .protected_paths
            .clone()
            .unwrap_or_else(default_protected_paths);
        out.extend(self.extra_protected_paths.iter().cloned());
        out
    }

    /// Forbidden tool rules in effect: the user's base list (or built-ins) plus
    /// [`Self::extra_forbidden_tools`].
    pub fn effective_forbidden_tools(&self) -> Vec<GuardRule> {
        let mut out = self
            .forbidden_tools
            .clone()
            .unwrap_or_else(default_forbidden_tools);
        out.extend(self.extra_forbidden_tools.iter().cloned());
        out
    }

    /// Effective compaction threshold (`1.0..=100.0`), checking
    /// `continuation.compact_percent` when `mode_active` before delegating to
    /// [`HudConfig::effective_compact_percent`].
    pub fn effective_compact_percent(&self, mode_active: bool) -> f64 {
        if let Ok(raw) = std::env::var("HARNESS_COMPACT_PERCENT")
            && let Ok(val) = raw.trim().parse::<f64>()
            && (1.0..=100.0).contains(&val)
        {
            return val;
        }
        if mode_active && let Some(p) = self.continuation.compact_percent.filter(|v| v.is_finite())
        {
            return p.clamp(1.0, 100.0);
        }
        self.hud.effective_compact_percent(mode_active)
    }

    /// First forbidden-tool rule that refuses `tool_name`, if any.
    pub fn tool_guard_for(&self, tool_name: &str) -> Option<GuardRule> {
        let trimmed = tool_name.trim();
        if trimmed.is_empty() || trimmed == "guard_check" || trimmed.ends_with("__guard_check") {
            return None;
        }
        if let Some(custom) = &self.forbidden_tools {
            for rule in custom.iter().chain(self.extra_forbidden_tools.iter()) {
                if matches_pattern(&rule.pattern, trimmed) {
                    return Some(rule.clone());
                }
            }
            return None;
        }
        for (rule, compiled) in BUILTIN_FORBIDDEN_TOOLS.iter() {
            if compiled.is_match(trimmed) {
                return Some(rule.clone());
            }
        }
        for rule in &self.extra_forbidden_tools {
            if matches_pattern(&rule.pattern, trimmed) {
                return Some(rule.clone());
            }
        }
        None
    }

    /// First guard that refuses `command`, if any.
    ///
    /// Built-in guards are anchored to shell command segments (including inner
    /// `-c` / `/c` / `-Command` payloads of shell wrappers) so mentions of `git
    /// reset` inside quoted commit messages or `rg` queries never false-positive,
    /// while custom rules are checked against both segments and the full line.
    pub fn guard_for(&self, command: &str) -> Option<GuardRule> {
        let segments = executable_segments(command);
        if let Some(custom) = &self.guards {
            return custom
                .iter()
                .chain(self.extra_guards.iter())
                .find(|rule| {
                    matches_pattern(&rule.pattern, command)
                        || segments
                            .iter()
                            .any(|seg| matches_pattern(&rule.pattern, seg))
                })
                .cloned();
        }
        if let Some((rule, _)) = BUILTIN_GUARDS
            .iter()
            .find(|(_, compiled)| segments.iter().any(|seg| compiled.is_match(seg)))
        {
            return Some(rule.clone());
        }
        self.extra_guards
            .iter()
            .find(|rule| {
                matches_pattern(&rule.pattern, command)
                    || segments
                        .iter()
                        .any(|seg| matches_pattern(&rule.pattern, seg))
            })
            .cloned()
    }

    /// First file/path/pin/content guard that refuses a file tool call, if any.
    ///
    /// Shared by the `PreToolUse` hook and the `guard_check` MCP tool.
    pub fn file_guard_for(
        &self,
        project_root: &Path,
        paths: &[String],
        texts: &[String],
    ) -> Option<FileGuardHit> {
        let protected = self.effective_protected_paths();
        for raw_path in paths {
            let variants = candidate_path_variants(project_root, raw_path);
            if self.protected_paths.is_none() {
                for (rule, compiled) in BUILTIN_PROTECTED_PATHS.iter() {
                    if variants.iter().any(|v| compiled.is_match(v)) {
                        return Some(FileGuardHit {
                            reason: rule.reason.clone(),
                            pattern: rule.pattern.clone(),
                            target: raw_path.clone(),
                        });
                    }
                }
                for rule in &self.extra_protected_paths {
                    if variants.iter().any(|v| matches_pattern(&rule.pattern, v)) {
                        return Some(FileGuardHit {
                            reason: rule.reason.clone(),
                            pattern: rule.pattern.clone(),
                            target: raw_path.clone(),
                        });
                    }
                }
            } else {
                for rule in &protected {
                    if variants.iter().any(|v| matches_pattern(&rule.pattern, v)) {
                        return Some(FileGuardHit {
                            reason: rule.reason.clone(),
                            pattern: rule.pattern.clone(),
                            target: raw_path.clone(),
                        });
                    }
                }
            }
            if raw_path.contains('*') || raw_path.contains('?') {
                let glob_regexes: Vec<String> = variants.iter().map(|v| glob_to_regex(v)).collect();
                let target_suffix = literal_glob_suffix(raw_path);
                for rule in &protected {
                    let mut probes: Vec<String> = DEFAULT_PROTECTED_PROBES
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    probes.extend(synthetic_probes_for_rule(&rule.pattern, &target_suffix));
                    if probes.iter().any(|probe| {
                        matches_pattern(&rule.pattern, probe)
                            && glob_regexes.iter().any(|gr| matches_pattern(gr, probe))
                    }) {
                        return Some(FileGuardHit {
                            reason: rule.reason.clone(),
                            pattern: rule.pattern.clone(),
                            target: raw_path.clone(),
                        });
                    }
                }
            }
        }

        for raw_path in paths {
            let target_resolved = resolve_against_root(project_root, raw_path);
            let target_low = target_resolved.to_ascii_lowercase();
            let glob_regexes: Vec<String> = if raw_path.contains('*') || raw_path.contains('?') {
                let mut globs: Vec<String> = candidate_path_variants(project_root, raw_path)
                    .iter()
                    .map(|v| glob_to_regex(v))
                    .collect();
                globs.push(glob_to_regex(&target_resolved));
                globs
            } else {
                Vec::new()
            };

            for pin in &self.pinned_files {
                let pin_trimmed = pin.path.trim();
                if pin_trimmed.is_empty() {
                    continue;
                }
                let pin_resolved = resolve_against_root(project_root, pin_trimmed);
                let pin_low = pin_resolved.to_ascii_lowercase();
                let is_same = target_low == pin_low;
                let is_parent_dir = if target_low == "/" {
                    pin_low.starts_with('/') && pin_low.len() > 1
                } else {
                    pin_low
                        .strip_prefix(&target_low)
                        .is_some_and(|rest| rest.starts_with('/'))
                };
                let matches_glob = !glob_regexes.is_empty() && {
                    let mut pin_candidates = candidate_path_variants(project_root, pin_trimmed);
                    pin_candidates.push(pin_resolved.clone());
                    pin_candidates
                        .iter()
                        .any(|pc| glob_regexes.iter().any(|gr| matches_pattern(gr, pc)))
                };
                if is_same || is_parent_dir || matches_glob {
                    return Some(FileGuardHit {
                        reason: pin.reason.clone().unwrap_or_else(|| {
                            "File is SHA-256 pinned and may not be modified".to_string()
                        }),
                        pattern: pin.path.clone(),
                        target: raw_path.clone(),
                    });
                }
            }
        }

        if !texts.is_empty() {
            for rule in &self.content_guards {
                let path_applies = match &rule.file_pattern {
                    None => true,
                    Some(fp) => {
                        paths.is_empty()
                            || paths.iter().any(|raw_path| {
                                candidate_path_variants(project_root, raw_path)
                                    .iter()
                                    .any(|v| matches_pattern(fp, v))
                            })
                    }
                };
                if path_applies
                    && texts
                        .iter()
                        .any(|text| matches_pattern(&rule.pattern, text))
                {
                    let target = paths
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "<content>".to_string());
                    return Some(FileGuardHit {
                        reason: rule.reason.clone(),
                        pattern: rule.pattern.clone(),
                        target,
                    });
                }
            }
        }

        None
    }

    /// Verify that every file in [`Self::pinned_files`] exists on disk and
    /// matches its pinned SHA-256 digest.
    pub fn verify_pinned_files(&self, project_root: &Path) -> Result<(), FileGuardHit> {
        for pin in &self.pinned_files {
            let trimmed = pin.path.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resolved = if Path::new(trimmed).is_absolute() {
                PathBuf::from(trimmed)
            } else {
                project_root.join(trimmed)
            };
            let actual = sha256_file(&resolved).map_err(|err| FileGuardHit {
                reason: pin.reason.clone().unwrap_or_else(|| {
                    format!("Pinned file `{}` could not be read: {err}", pin.path)
                }),
                pattern: pin.sha256.clone(),
                target: pin.path.clone(),
            })?;
            if !actual.eq_ignore_ascii_case(pin.sha256.trim()) {
                return Err(FileGuardHit {
                    reason: pin.reason.clone().unwrap_or_else(|| {
                        format!(
                            "Pinned file `{}` SHA-256 mismatch (expected {}, got {actual})",
                            pin.path,
                            pin.sha256.trim()
                        )
                    }),
                    pattern: pin.sha256.clone(),
                    target: pin.path.clone(),
                });
            }
        }
        Ok(())
    }

    /// Keyword contexts triggered by `prompt`, in declaration order.
    pub fn keywords_for(&self, prompt: &str) -> Vec<&str> {
        self.keywords
            .iter()
            .filter(|rule| matches_pattern(&rule.pattern, prompt))
            .map(|rule| rule.context.as_str())
            .collect()
    }
}

const REGEX_CACHE_LIMIT: usize = 256;

static REGEX_CACHE: LazyLock<Mutex<BTreeMap<String, Option<regex::Regex>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

static BUILTIN_GUARDS: LazyLock<Vec<(GuardRule, regex::Regex)>> = LazyLock::new(|| {
    default_guards()
        .into_iter()
        .filter_map(|rule| {
            regex::RegexBuilder::new(&rule.pattern)
                .case_insensitive(true)
                .build()
                .ok()
                .map(|re| (rule, re))
        })
        .collect()
});

static BUILTIN_PROTECTED_PATHS: LazyLock<Vec<(PathGuardRule, regex::Regex)>> =
    LazyLock::new(|| {
        default_protected_paths()
            .into_iter()
            .filter_map(|rule| {
                regex::RegexBuilder::new(&rule.pattern)
                    .case_insensitive(true)
                    .build()
                    .ok()
                    .map(|re| (rule, re))
            })
            .collect()
    });

static BUILTIN_FORBIDDEN_TOOLS: LazyLock<Vec<(GuardRule, regex::Regex)>> = LazyLock::new(|| {
    default_forbidden_tools()
        .into_iter()
        .filter_map(|rule| {
            regex::RegexBuilder::new(&rule.pattern)
                .case_insensitive(true)
                .build()
                .ok()
                .map(|re| (rule, re))
        })
        .collect()
});

/// Case-insensitive regex match with process-wide bounded compilation caching,
/// treating an invalid pattern as no match.
///
/// Patterns come from a hand-edited config, so a bad one is a typo rather than
/// a bug - and on a guard rule, failing closed would block every command.
pub fn matches_pattern(pattern: &str, haystack: &str) -> bool {
    let compiled = {
        let mut cache = REGEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.get(pattern) {
            cached.clone()
        } else {
            if cache.len() >= REGEX_CACHE_LIMIT {
                cache.clear();
            }
            let built = regex::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .ok();
            cache.insert(pattern.to_string(), built.clone());
            built
        }
    };
    compiled.is_some_and(|re| re.is_match(haystack))
}

fn default_forbidden_tools() -> Vec<GuardRule> {
    vec![GuardRule {
        pattern: r"(?:^|__|/|:|\.)extract_symbols$".to_string(),
        reason: "`extract_symbols` in filesystem-mcp-rs deletes/mutates Unicode character ranges \
                 in place instead of listing declarations. Use `grep_files`, `read_text_file`, or \
                 `gitnexus-rs` (`context` / `impact`) for symbol discovery."
            .to_string(),
    }]
}

fn executable_segments(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    collect_executable_segments(command, 0, &mut out);
    out
}

fn split_shell_pipelines(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut units = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if (b == b'&' && bytes.get(i + 1) == Some(&b'&'))
                || (b == b'|' && bytes.get(i + 1) == Some(&b'|'))
            {
                let unit = command[start..i].trim();
                if !unit.is_empty() {
                    units.push(unit);
                }
                i += 2;
                start = i;
                continue;
            }
            if matches!(b, b';' | b'\n') {
                let unit = command[start..i].trim();
                if !unit.is_empty() {
                    units.push(unit);
                }
                i += 1;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        units.push(tail);
    }
    units
}

fn collect_executable_segments(command: &str, depth: usize, out: &mut Vec<String>) {
    for pipeline in split_shell_pipelines(command) {
        out.push(pipeline.to_string());
    }
    for seg in split_shell_segments(command) {
        if !out.iter().any(|existing| existing == seg) {
            out.push(seg.to_string());
        }
        if depth >= 2 {
            continue;
        }
        let tokens = tokenize_shell_segment(seg);
        let mut idx = 0;
        while idx < tokens.len()
            && (tokens[idx] == "&"
                || (tokens[idx].contains('=') && !tokens[idx].starts_with('-'))
                || matches!(tokens[idx].as_str(), "sudo" | "env" | "command" | "nohup"))
        {
            idx += 1;
        }
        let Some(prog_raw) = tokens.get(idx) else {
            continue;
        };
        let prog = prog_raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(prog_raw)
            .trim_end_matches(".exe")
            .to_ascii_lowercase();

        if matches!(
            prog.as_str(),
            "sh" | "bash" | "zsh" | "dash" | "pwsh" | "powershell" | "cmd"
        ) {
            for i in (idx + 1)..tokens.len() {
                let flag = tokens[i].to_ascii_lowercase();
                if matches!(flag.as_str(), "-c" | "/c" | "-command" | "-encodedcommand")
                    || (flag.starts_with('-') && !flag.starts_with("--") && flag.ends_with('c'))
                {
                    if let Some(script) = tokens.get(i + 1) {
                        collect_executable_segments(script, depth + 1, out);
                    }
                    break;
                }
            }
        }
    }
}

/// Commands denied unless the user overrides the list.
///
/// These are the irreversible ones: they discard work that no later command can
/// bring back, or trip known workstation/process traps. Everything recoverable
/// is left to the normal permission flow.
fn default_guards() -> Vec<GuardRule> {
    const SEG_HEAD: &str = r#"^\s*(?:&\s*)?(?:(?:sudo|env|command|nohup)\s+)*(?:[A-Za-z_][A-Za-z0-9_]*=(?:"[^"]*"|'[^']*'|[^\s;&|]+)\s+)*"#;
    const GIT_ARG: &str = r#"(?:"[^"]*"|'[^']*'|[^\s;&|]+)"#;
    const NON_STAGED_LONG: &str = r"--(?:[^s\s;&|][^\s;&|]*|s(?:[^t\s;&|][^\s;&|]*)?|st(?:[^a\s;&|][^\s;&|]*)?|sta(?:[^g\s;&|][^\s;&|]*)?|stag(?:[^e\s;&|][^\s;&|]*)?|stage(?:[^d\s;&|][^\s;&|]*)?|staged[^\s;&|]+)";
    const NON_DRY_RUN_LONG: &str = r"--(?:[^d\s;&|][^\s;&|]*|d(?:[^r\s;&|][^\s;&|]*)?|dr(?:[^y\s;&|][^\s;&|]*)?|dry(?:[^-\s;&|][^\s;&|]*)?|dry-(?:[^r\s;&|][^\s;&|]*)?|dry-r(?:[^u\s;&|][^\s;&|]*)?|dry-ru(?:[^n\s;&|][^\s;&|]*)?|dry-run[^\s;&|]+)";
    let git_bin = format!(
        r#"{SEG_HEAD}(?:["'](?:[^"']*[/\\])?git(?:\.exe)?["']|(?:[^\s"';&|]*[/\\])?git(?:\.exe)?\b)"#
    );
    let git_global = format!(
        r"(?:\s+(?:-[cC](?:\s+{GIT_ARG}|{GIT_ARG})|--(?:git-dir|work-tree|namespace|super-prefix|config-env)(?:={GIT_ARG}|\s+{GIT_ARG})|--[a-z0-9-]+(?:={GIT_ARG})?|-[pP]))*"
    );
    let clean_safe_arg = format!(
        r#"(?:(?-i:-[A-Za-mo-z0-9]+)|{NON_DRY_RUN_LONG}|--|"[^"]*"|'[^']*'|[^-\s;&|][^\s;&|]*)"#
    );
    let clean_force_flag = r"(?:--force\b|(?-i:-[A-Za-mo-z0-9]*f[A-Za-mo-z0-9]*))";

    vec![
        GuardRule {
            pattern: format!(r"{git_bin}{git_global}\s+reset\b"),
            reason: "git reset discards work irreversibly. Recover the file from \
                     a commit instead, or ask the user to run it themselves."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r"{git_bin}{git_global}\s+checkout\b[^;&|\n]*\s+(?:--|--force|(?-i:-f)|\.(?:[/\\][^\s;&|]*)?)(?:\s|$|[;&|])"
            ),
            reason: "git checkout (-- / --force / .) overwrites uncommitted work with no \
                     way back. Inspect the file first and ask the user."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r"{git_bin}{git_global}\s+restore\b(?:[^;&|\n]*(?:--worktree\b|\s+(?-i:-[A-Za-z]*W[A-Za-z]*)(?:\s|$|[;&|]))|(?:\s+(?:[^-\s;&|][^\s;&|]*|--|(?-i:-s[^\s;&|]+)|-(?-i:[^-\s;&|S])+|{NON_STAGED_LONG}))+\s*(?:[;&|\n]|$))"
            ),
            reason: "git restore overwrites uncommitted worktree changes. Use \
                     `git restore --staged` to unstage index entries, or ask the user."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r"{git_bin}{git_global}\s+clean(?:\s+{clean_safe_arg})*\s+{clean_force_flag}(?:\s+{clean_safe_arg})*\s*(?:$|[;&|\n])"
            ),
            reason: "git clean (-f / --force) irreversibly deletes untracked files (including \
                     user scratch files). Use `git clean -n` to preview or ask the user."
                .to_string(),
        },
        GuardRule {
            pattern: format!(r"{git_bin}{git_global}\s+stash\s+(?:drop|clear)\b"),
            reason: "git stash drop/clear permanently discards stashed work. Ask the user first."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r"{git_bin}{git_global}\s+branch\b[^;&|\n]*(?:\s+(?-i:-[A-Za-z]*(?:D|df|fd)[A-Za-z]*)(?:\s|$|[;&|])|\s+(?:--delete|(?-i:-d))\b[^;&|\n]*\s+(?:--force|(?-i:-f))\b|\s+(?:--force|(?-i:-f))\b[^;&|\n]*\s+(?:--delete|(?-i:-d))\b)"
            ),
            reason: "git branch -D force-deletes unmerged commits. Use `git branch -d` for \
                     merged branches or ask the user."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r#"{git_bin}{git_global}\s+push\b[^;&|\n]*\s+(?:--force(?:-[a-z-]+)?(?:\S*)?|(?-i:-[A-Za-z0-9]*f[A-Za-z0-9]*)|["']?\+[A-Za-z0-9_./~^@{{}}-]+(?::[A-Za-z0-9_./~^@{{}}-]*)?["']?)(?:\s|$|[;&|])"#
            ),
            reason: "Force-pushing rewrites published history. Ask the user \
                     before touching a remote this way."
                .to_string(),
        },
        GuardRule {
            pattern: format!(
                r"{SEG_HEAD}rm(?:\s+--[a-z-]+|\s+-[a-z]+)*\s+(?:-[a-z]*[rf][a-z]*|--recursive|--force)(?:\s+--[a-z-]+|\s+-[a-z]+)*\s+/\*?(?:\s|$|[;&|])"
            ),
            reason: "Recursive delete of the filesystem root.".to_string(),
        },
        GuardRule {
            pattern: format!(
                r"(?:{SEG_HEAD}(?:taskkill(?:\.exe)?|pkill|killall|Stop-Process|spps|kill)\b[^;&|\n]*\bbun(?:\.exe)?\b|\b(?:Get-Process|gps|ps)\b[^;&|\n]*\bbun(?:\.exe)?\b[^;&|\n]*\.Kill\s*\(|\b(?:Get-Process|gps|ps)\b[^;&|\n]*\bbun(?:\.exe)?\b[^;&\n]*\|\s*(?:Stop-Process|spps|kill)\b)"
            ),
            reason: "Killing `bun` processes is forbidden: sibling agent tooling and dev daemons \
                     rely on live bun runtimes."
                .to_string(),
        },
        GuardRule {
            pattern: r"(?:[A-Za-z]:[/\\][Ww]indows[/\\]|[/\\][Ww]indows[/\\]|[/\\])(?:[Ss]ystem32|[Ss]ysnative)[/\\]bash(?:\.exe)?\b"
                .to_string(),
            reason: "Invoking the Windows WSL `System32\\bash.exe` launcher drops environment \
                     variables and `$var` bindings across the Win32/WSL boundary. Use `pwsh` or \
                     Git Bash instead."
                .to_string(),
        },
    ]
}

const DEFAULT_PROTECTED_PROBES: [&str; 12] = [
    ".omh",
    ".omh/config.json",
    ".omh/hooks/hooks.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".claude-plugin/hooks/hooks.json",
    ".agents/hooks.json",
    ".agent/hooks.json",
    ".cursor/hooks.json",
    "hooks.json",
    "hooks/hooks.json",
    "hooks/hooks-cursor.json",
];

fn literal_glob_suffix(raw_glob: &str) -> String {
    let unified = raw_glob.trim().replace('\\', "/");
    let leaf = unified.rsplit('/').next().unwrap_or(&unified);
    match leaf.rfind(['*', '?']) {
        Some(idx) => leaf[idx + 1..].to_string(),
        None => String::new(),
    }
}

fn synthetic_probes_for_rule(regex_pattern: &str, target_suffix: &str) -> Vec<String> {
    let trimmed = regex_pattern
        .trim()
        .trim_start_matches('^')
        .trim_start_matches("(?:^|/)")
        .trim_start_matches("(^|/)");
    let mut literal = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&escaped) = chars.peek()
                && matches!(escaped, '.' | '-' | '_' | '/')
            {
                literal.push(chars.next().unwrap_or(escaped));
                continue;
            }
            break;
        }
        if matches!(
            ch,
            '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|'
        ) {
            break;
        }
        literal.push(ch);
    }
    let clean = literal.trim_matches('/');
    if clean.is_empty() {
        return Vec::new();
    }
    let ext = if target_suffix.is_empty() {
        ".probe"
    } else {
        target_suffix
    };
    vec![
        clean.to_string(),
        format!("{clean}/__probe__{ext}"),
        format!("{clean}/sub/__probe__{ext}"),
    ]
}

pub(crate) fn glob_to_regex(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            if chars.get(i + 2) == Some(&'/') {
                out.push_str("(?:.+/)?");
                i += 3;
            } else {
                out.push_str(".*");
                i += 2;
            }
            continue;
        }
        match chars[i] {
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\' => {
                out.push('\\');
                out.push(chars[i]);
            }
            other => out.push(other),
        }
        i += 1;
    }
    out.push('$');
    out
}

/// Built-in protected paths that autonomous agents may not modify via file tools.
fn default_protected_paths() -> Vec<PathGuardRule> {
    vec![PathGuardRule {
        pattern: r"((^|/)(\.omh$|\.omh/config\.json$|\.omh/hooks(/|$)|\.claude$|\.claude/settings(\.local)?\.json$|\.claude-plugin$|\.claude-plugin/hooks(/|$)|\.agents?$|\.agents?/hooks\.json$|\.cursor$|\.cursor/hooks\.json$)|^(hooks$|hooks\.json$|hooks/hooks(-cursor)?\.json$))".to_string(),
        reason: "Harness configuration and hook manifests are protected: autonomous agents may not modify guard rules, iteration caps, or hook wiring.".to_string(),
    }]
}

pub(crate) fn normalize_lexical_path(raw: &str) -> String {
    let mut unified = raw.trim().replace('\\', "/");
    if unified
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("//?/unc/") || p.eq_ignore_ascii_case("//./unc/"))
    {
        unified = format!("//{}", &unified[8..]);
    } else if let Some(rest) = unified
        .strip_prefix("//?/")
        .or_else(|| unified.strip_prefix("//./"))
    {
        unified = rest.to_string();
    }

    let is_unc = unified.starts_with("//") && unified.as_bytes().get(2) != Some(&b'/');
    let has_drive_root = unified.len() >= 3
        && unified.as_bytes()[0].is_ascii_alphabetic()
        && unified.as_bytes()[1] == b':'
        && unified.as_bytes()[2] == b'/';
    let leading_slash = !is_unc && !has_drive_root && unified.starts_with('/');
    let rooted = is_unc || has_drive_root || leading_slash;

    let min_parts = if is_unc {
        2
    } else if has_drive_root {
        1
    } else {
        0
    };

    let mut parts: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if parts.len() > min_parts && parts.last().is_some_and(|prev| *prev != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if is_unc {
        format!("//{joined}")
    } else if leading_slash {
        format!("/{joined}")
    } else if has_drive_root && parts.len() == 1 {
        format!("{joined}/")
    } else {
        joined
    }
}

fn is_lexical_abs(norm: &str) -> bool {
    norm.starts_with('/')
        || (norm.len() >= 3
            && norm.as_bytes()[0].is_ascii_alphabetic()
            && norm.as_bytes()[1] == b':'
            && norm.as_bytes()[2] == b'/')
}

fn strip_win_drive_relative(norm: &str) -> Option<(u8, &str)> {
    if norm.len() >= 2
        && norm.as_bytes()[0].is_ascii_alphabetic()
        && norm.as_bytes()[1] == b':'
        && norm.as_bytes().get(2) != Some(&b'/')
    {
        Some((norm.as_bytes()[0].to_ascii_lowercase(), &norm[2..]))
    } else {
        None
    }
}

pub(crate) fn resolve_against_root(project_root: &Path, raw_path: &str) -> String {
    let norm = normalize_lexical_path(raw_path);
    if is_lexical_abs(&norm) {
        return norm;
    }
    let root_norm = normalize_lexical_path(&project_root.display().to_string());
    let effective_root = if root_norm.is_empty() {
        "@root"
    } else {
        root_norm.as_str()
    };
    let rel_norm = if let Some((drive, rel)) = strip_win_drive_relative(&norm) {
        let root_drive = (root_norm.len() >= 2 && root_norm.as_bytes()[1] == b':')
            .then(|| root_norm.as_bytes()[0].to_ascii_lowercase());
        if root_drive.is_some_and(|rd| rd != drive) {
            let clean_rel = normalize_lexical_path(rel);
            return if clean_rel.is_empty() {
                format!("@drive_{}", char::from(drive))
            } else {
                format!("@drive_{}/{clean_rel}", char::from(drive))
            };
        }
        normalize_lexical_path(rel)
    } else {
        norm
    };
    if rel_norm.is_empty() {
        effective_root.to_string()
    } else if effective_root == "/" {
        normalize_lexical_path(&format!("/{rel_norm}"))
    } else if effective_root.ends_with('/') {
        normalize_lexical_path(&format!("{effective_root}{rel_norm}"))
    } else {
        normalize_lexical_path(&format!("{effective_root}/{rel_norm}"))
    }
}

pub(crate) fn candidate_path_variants(project_root: &Path, raw_path: &str) -> Vec<String> {
    let norm = normalize_lexical_path(raw_path);
    let mut variants = vec![norm.clone()];
    if let Some((_, rel)) = strip_win_drive_relative(&norm) {
        let clean_rel = normalize_lexical_path(rel);
        if !clean_rel.is_empty() && !variants.contains(&clean_rel) {
            variants.push(clean_rel);
        }
    }
    let root_norm = normalize_lexical_path(&project_root.display().to_string());
    let root_trimmed = root_norm.trim_end_matches('/');
    if root_norm == "/" {
        if let Some(tail) = norm.strip_prefix('/') {
            let rel = normalize_lexical_path(tail);
            if !rel.is_empty() && !variants.contains(&rel) {
                variants.push(rel);
            }
        }
    } else if !root_trimmed.is_empty()
        && norm.as_bytes().get(root_trimmed.len()) == Some(&b'/')
        && let Some(prefix) = norm.get(..root_trimmed.len())
        && prefix.eq_ignore_ascii_case(root_trimmed)
        && let Some(tail) = norm.get(root_trimmed.len() + 1..)
    {
        let rel = normalize_lexical_path(tail);
        if !rel.is_empty() && !variants.contains(&rel) {
            variants.push(rel);
        }
    }
    variants
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Compute the lowercase hex FIPS 180-4 SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let (blocks, rem) = bytes.as_chunks::<64>();
    for block in blocks {
        sha256_compress(&mut state, block);
    }
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let bit_len = (bytes.len() as u64).wrapping_mul(8);

    if rem.len() < 56 {
        let mut block = [0u8; 64];
        block.copy_from_slice(&tail[..64]);
        block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        sha256_compress(&mut state, &block);
    } else {
        let mut block1 = [0u8; 64];
        let mut block2 = [0u8; 64];
        block1.copy_from_slice(&tail[..64]);
        block2.copy_from_slice(&tail[64..128]);
        block2[56..64].copy_from_slice(&bit_len.to_be_bytes());
        sha256_compress(&mut state, &block1);
        sha256_compress(&mut state, &block2);
    }

    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7]
    )
}

/// Compute the lowercase hex FIPS 180-4 SHA-256 digest of a file on disk.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(sha256_hex(&bytes))
}

const ORACLE_TAIL_BYTES: usize = 4096;

fn tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

/// Execute `command` in `cwd` with a hard timeout and sealed standard handles,
/// returning the pass/fail verdict and the last 4096 bytes of combined output.
pub fn run_oracle(command: &str, cwd: &Path, timeout_secs: u64) -> OracleOutcome {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    crate::handles::seal_std_handles();

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.arg("/d")
            .arg("/s")
            .arg("/c")
            .raw_arg(format!("\"{command}\""));
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c.process_group(0);
        c
    };
    #[cfg(not(any(windows, unix)))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };

    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return OracleOutcome {
                passed: false,
                exit_code: None,
                output_tail: format!("failed to spawn oracle command: {err}"),
                command: command.to_string(),
            };
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    fn read_bounded_tail(mut pipe: impl std::io::Read) -> Vec<u8> {
        const CAP: usize = ORACLE_TAIL_BYTES * 2;
        let mut buf = Vec::with_capacity(ORACLE_TAIL_BYTES);
        let mut chunk = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > CAP {
                let drain = buf.len() - ORACLE_TAIL_BYTES;
                buf.drain(..drain);
            }
        }
        buf
    }

    let out_reader =
        std::thread::spawn(move || stdout_pipe.map(read_bounded_tail).unwrap_or_default());
    let err_reader =
        std::thread::spawn(move || stderr_pipe.map(read_bounded_tail).unwrap_or_default());

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut exit_code = None;
    let mut timed_out = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    #[cfg(windows)]
                    {
                        let _ = Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &child.id().to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    #[cfg(unix)]
                    {
                        let _ = Command::new("kill")
                            .args(["-KILL", &format!("-{}", child.id())])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }

    let stdout_bytes = out_reader.join().unwrap_or_default();
    let stderr_bytes = err_reader.join().unwrap_or_default();

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    let mut combined = String::new();
    if !stdout_str.trim().is_empty() {
        combined.push_str(stdout_str.trim_end());
    }
    if !stderr_str.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr_str.trim_end());
    }
    if timed_out {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&format!(
            "[oracle timed out after {}s]",
            timeout_secs.max(1)
        ));
    }

    OracleOutcome {
        passed: !timed_out && exit_code == Some(0),
        exit_code,
        output_tail: tail_utf8(&combined, ORACLE_TAIL_BYTES),
        command: command.to_string(),
    }
}

fn tokenize_shell_segment(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap_or(next));
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Classify a single shell segment as `Some(true)` (broad/unscoped test suite),
/// `Some(false)` (targeted test run), or `None` (not a test command).
fn strip_shell_redirections(raw_tokens: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw_tokens.len());
    let mut i = 0;
    while i < raw_tokens.len() {
        let tok = raw_tokens[i].as_str();
        let is_bare_redir = matches!(
            tok,
            ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>" | "<"
        );
        if is_bare_redir {
            i += 2;
            continue;
        }
        let is_attached_redir = tok.starts_with('>')
            || tok.starts_with('<')
            || tok.starts_with("&>")
            || (tok.len() >= 2
                && tok.as_bytes()[0].is_ascii_digit()
                && matches!(tok.as_bytes()[1], b'>' | b'<'));
        if is_attached_redir {
            i += 1;
            continue;
        }
        out.push(raw_tokens[i].clone());
        i += 1;
    }
    out
}

fn classify_test_segment(segment: &str) -> Option<bool> {
    let raw_tokens = tokenize_shell_segment(segment);
    let owned_tokens = strip_shell_redirections(&raw_tokens);
    let tokens: Vec<&str> = owned_tokens.iter().map(String::as_str).collect();

    let mut idx = 0;
    while idx < tokens.len() && tokens[idx].contains('=') && !tokens[idx].starts_with('-') {
        idx += 1;
    }
    if idx >= tokens.len() {
        return None;
    }

    if tokens[idx + 1..]
        .iter()
        .any(|t| matches!(*t, "--no-run" | "--list"))
    {
        return None;
    }

    let prog = tokens[idx]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(tokens[idx])
        .trim_end_matches(".exe")
        .to_ascii_lowercase();

    // Case 1: cargo test / cargo nextest run
    if prog == "cargo" {
        let mut i = idx + 1;
        while i < tokens.len()
            && (tokens[i].starts_with('+')
                || matches!(
                    tokens[i],
                    "-q" | "--quiet" | "--locked" | "--frozen" | "--offline" | "-v" | "-vv"
                ))
        {
            i += 1;
        }
        if i >= tokens.len() {
            return None;
        }
        let rest = if tokens[i] == "test" || tokens[i] == "t" {
            &tokens[i + 1..]
        } else if tokens[i] == "nextest" {
            if tokens.get(i + 1).copied() == Some("run") {
                &tokens[i + 2..]
            } else {
                return None;
            }
        } else {
            return None;
        };

        if rest.iter().any(|t| *t == "--workspace" || *t == "--all") {
            return Some(true);
        }

        let mut j = 0;
        let mut has_positional_filter = false;
        while j < rest.len() {
            let tok = rest[j];
            if matches!(
                tok,
                "-p" | "--package"
                    | "--manifest-path"
                    | "--target"
                    | "--target-dir"
                    | "--profile"
                    | "--features"
                    | "-F"
                    | "--jobs"
                    | "-j"
                    | "--color"
                    | "--message-format"
                    | "--test-threads"
                    | "--skip"
                    | "--logfile"
            ) {
                j += 2;
                continue;
            }
            if matches!(
                tok,
                "-E" | "--filter-expr" | "--test" | "--bin" | "--example" | "--bench"
            ) {
                if j + 1 < rest.len() {
                    has_positional_filter = true;
                }
                j += 2;
                continue;
            }
            if tok.starts_with("--test=")
                || tok.starts_with("--bin=")
                || tok.starts_with("--example=")
                || tok.starts_with("--bench=")
                || tok.starts_with("--filter-expr=")
            {
                has_positional_filter = true;
                j += 1;
                continue;
            }
            if tok == "--" || tok.starts_with('-') {
                j += 1;
                continue;
            }
            has_positional_filter = true;
            j += 1;
        }

        return Some(!has_positional_filter);
    }

    // Case 2: bootstrap.py test / t / check / c
    if let Some(boot_pos) = tokens[idx..].iter().position(|t| {
        let lower = t.to_ascii_lowercase();
        lower == "bootstrap.py"
            || lower.ends_with("/bootstrap.py")
            || lower.ends_with("\\bootstrap.py")
    }) {
        let after_boot = &tokens[idx + boot_pos + 1..];
        if let Some(action) = after_boot.first().copied()
            && matches!(action, "test" | "t" | "check" | "c")
        {
            let args = &after_boot[1..];
            if args.iter().any(|t| *t == "--workspace" || *t == "--all") {
                return Some(true);
            }
            if let Some(dd_pos) = args.iter().position(|t| *t == "--") {
                let after_dd = &args[dd_pos + 1..];
                let has_filter = after_dd.iter().any(|t| !t.starts_with('-'));
                return Some(!has_filter);
            }
            return Some(true);
        }
    }

    // Case 3: pytest / py.test / python -m pytest
    let pytest_args = if prog == "pytest" || prog == "py.test" {
        Some(&tokens[idx + 1..])
    } else if matches!(prog.as_str(), "python" | "python3" | "py" | "uv") {
        tokens[idx + 1..]
            .iter()
            .position(|t| *t == "pytest" || *t == "py.test")
            .map(|pos| &tokens[idx + 1 + pos + 1..])
    } else {
        None
    };

    if let Some(args) = pytest_args {
        let mut j = 0;
        let mut targeted = false;
        while j < args.len() {
            let tok = args[j];
            if tok == "-k" {
                if j + 1 < args.len() {
                    targeted = true;
                }
                j += 2;
                continue;
            }
            if tok.starts_with("-k") && tok.len() > 2 {
                targeted = true;
                j += 1;
                continue;
            }
            if !tok.starts_with('-') && (tok.contains(".py") || tok.contains("::")) {
                targeted = true;
            }
            j += 1;
        }
        return Some(!targeted);
    }

    None
}

fn split_shell_segments(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if (b == b'&' && bytes.get(i + 1) == Some(&b'&'))
                || (b == b'|' && bytes.get(i + 1) == Some(&b'|'))
            {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                i += 2;
                start = i;
                continue;
            }
            if matches!(b, b';' | b'\n' | b'|') {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                i += 1;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

/// True when `command` invokes a full/unscoped test suite instead of a narrow
/// targeted test.
pub fn is_broad_test_command(command: &str) -> bool {
    split_shell_segments(command)
        .into_iter()
        .any(|seg| classify_test_segment(seg) == Some(true))
}

/// True when `command` runs a test runner with an explicit test filter and no
/// broad unscoped test segment.
pub fn is_targeted_test_command(command: &str) -> bool {
    let mut saw_targeted = false;
    for seg in split_shell_segments(command) {
        match classify_test_segment(seg) {
            Some(true) => return false,
            Some(false) => saw_targeted = true,
            None => {}
        }
    }
    saw_targeted
}

/// How many identical failures in a row count as a loop worth interrupting.
///
/// Two can be coincidence - a flaky test, a race. Three in a row means the
/// approach is not working, and saying so early is cheaper than watching it
/// repeat.
const FAILURE_LOOP_THRESHOLD: u32 = 3;

/// A repeated tool failure, tracked to notice loops.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Failure {
    /// Tool that failed.
    pub tool: String,
    /// Stable fingerprint of the failure, used to tell repeats apart.
    pub signature: String,
    /// Consecutive occurrences.
    pub count: u32,
    /// Highest consecutive count already surfaced via a prompt-hook advisory.
    pub notified_count: u32,
}

/// Maximum concurrent sessions tracked simultaneously in `.omh/state.json`.
///
/// Bounding the map with monotonic LRU eviction keeps `state.json` compact while
/// allowing 16 concurrent IDE windows or `/swarm` workers in one repository to
/// maintain isolated continuation caps, broad-test streaks, and failure loops.
pub const MAX_TRACKED_SESSIONS: usize = 16;

/// Activity counters and failure-loop tracking for one session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStats {
    /// Session these counts belong to (`""` when a host supplies no session ID).
    pub id: String,
    /// Monotonic activity sequence assigned by [`State::session_mut`] for LRU eviction.
    pub last_active_seq: u64,
    /// Tool calls that finished, successful or not.
    pub tools: u32,
    /// Subagents started.
    pub agents: u32,
    /// Skill invocations.
    pub skills: u32,
    /// Most recently invoked skill.
    pub last_skill: Option<String>,
    /// Consecutive continuations granted by the `Stop` hook.
    pub continuations: u32,
    /// Unix seconds of the last prompt the user submitted.
    pub prompt_at: Option<i64>,
    /// Subagents currently running, in start order.
    pub running: Vec<RunningAgent>,
    /// Unix seconds when `.omh/notes.md` was last injected into context.
    pub last_notes_refresh_at: Option<i64>,
    /// Tool calls elapsed since `.omh/notes.md` was last injected.
    pub tools_since_refresh: u32,
    /// Most recent context-window usage percentage reported by the HUD.
    pub last_context_percent: Option<f64>,
    /// Consecutive broad/unscoped test suite invocations without a targeted test in between.
    pub broad_test_streak: u32,
    /// Tool counter at which a compaction nudge was last emitted.
    pub compaction_nudged_at_tools: Option<u32>,
    /// The failure currently repeating inside this session, if any.
    pub last_failure: Option<Failure>,
}

/// A subagent between its `SubagentStart` and `SubagentStop`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RunningAgent {
    /// `agent_id` from the hook event; pairs the start with its stop.
    pub id: String,
    /// `agent_type`, e.g. `Explore`.
    pub kind: String,
}

/// Upper bound on tracked running agents.
///
/// A `SubagentStop` can be missed - the session is killed mid-run - and the
/// entry would otherwise sit there forever. Capping keeps a stale list from
/// growing without bound; the next session starts empty regardless.
const RUNNING_AGENTS_LIMIT: usize = 32;

impl SessionStats {
    /// Record a subagent starting.
    pub fn agent_started(&mut self, id: &str, kind: &str) {
        self.agents = self.agents.saturating_add(1);
        self.running.retain(|agent| agent.id != id);
        self.running.push(RunningAgent {
            id: id.to_string(),
            kind: kind.to_string(),
        });
        if self.running.len() > RUNNING_AGENTS_LIMIT {
            self.running.remove(0);
        }
    }

    /// Record a subagent finishing; unknown ids are ignored.
    pub fn agent_stopped(&mut self, id: &str) {
        self.running.retain(|agent| agent.id != id);
    }

    /// Count one continuation and report whether it is still within the cap.
    ///
    /// Counting before the check means the cap is the number of continuations
    /// granted, not the number of attempts.
    pub fn grant_continuation(&mut self, cap: u32) -> Option<u32> {
        self.continuations = self.continuations.saturating_add(1);
        (self.continuations <= cap).then_some(self.continuations)
    }

    /// True when the periodic instruction refresh cadence (by tool count or
    /// elapsed wall-clock seconds) has been reached.
    pub fn should_refresh_notes(&self, now: i64, interval_secs: u64, every_tools: u32) -> bool {
        let by_tools = every_tools > 0 && self.tools_since_refresh >= every_tools;
        let by_time = interval_secs > 0
            && self.last_notes_refresh_at.is_some_and(|last| {
                u64::try_from(now.saturating_sub(last))
                    .is_ok_and(|elapsed| elapsed >= interval_secs)
            });
        by_tools || by_time
    }

    /// Reset the instruction-refresh counters after emitting a heartbeat.
    pub fn mark_notes_refreshed(&mut self, now: i64) {
        self.last_notes_refresh_at = Some(now);
        self.tools_since_refresh = 0;
    }

    /// Record a failure in this session and report consecutive repeat count.
    ///
    /// A different tool or signature resets the streak to `1`.
    pub fn record_failure(&mut self, tool: &str, signature: &str) -> u32 {
        let repeated = self
            .last_failure
            .as_ref()
            .is_some_and(|previous| previous.tool == tool && previous.signature == signature);

        let (count, notified_count) = if repeated {
            self.last_failure
                .as_ref()
                .map_or((1, 0), |prev| (prev.count + 1, prev.notified_count))
        } else {
            (1, 0)
        };

        self.last_failure = Some(Failure {
            tool: tool.to_string(),
            signature: signature.to_string(),
            count,
            notified_count,
        });
        count
    }

    /// Forget the repeating failure once a tool call succeeds in this session.
    pub fn clear_failure(&mut self) {
        self.last_failure = None;
    }
}

/// State the hooks accumulate, kept in `.omh/state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Files edited or written across the workspace, most recent first.
    pub recent_files: Vec<String>,
    /// Monotonic counter stamped onto [`SessionStats::last_active_seq`].
    pub next_activity_seq: u64,
    /// Concurrent active sessions keyed by session ID (bounded at [`MAX_TRACKED_SESSIONS`]).
    pub sessions: BTreeMap<String, SessionStats>,
}

impl State {
    /// Load state, treating any problem as "no state yet".
    ///
    /// Safe without the lock: `Self::save` stages a sibling file and replaces
    /// the target by atomic rename, so a reader sees a complete old or new
    /// version, never a partial write.
    pub fn load(state_dir: &Path) -> Self {
        fs::read_to_string(state_file(state_dir))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Load, modify and save under an exclusive lock.
    ///
    /// Every writer goes through here. Hosts run the hooks of a parallel tool
    /// batch concurrently, and a plain load-modify-save from two of them loses
    /// one update - an atomic rename prevents a torn file, not a lost
    /// increment. The lock is released when the handle drops.
    pub fn update<R>(state_dir: &Path, apply: impl FnOnce(&mut State) -> R) -> io::Result<R> {
        let _lock = lock_file(state_dir, "state.lock")?;

        let mut state = Self::load(state_dir);
        let result = apply(&mut state);
        state.save(state_dir)?;
        Ok(result)
    }

    /// Borrow counters for `session_id` without creating an entry.
    pub fn session(&self, session_id: Option<&str>) -> Option<&SessionStats> {
        let key = session_id.unwrap_or_default().trim();
        self.sessions.get(key)
    }

    /// Borrow the most recently active session across the workspace, if any.
    pub fn latest_session(&self) -> Option<&SessionStats> {
        self.sessions.values().max_by_key(|s| s.last_active_seq)
    }

    /// Mutable counters for `session_id`, creating the entry on first sight and
    /// evicting the least-recently-active session past [`MAX_TRACKED_SESSIONS`].
    pub fn session_mut(&mut self, session_id: Option<&str>) -> &mut SessionStats {
        let key = session_id.unwrap_or_default().trim().to_string();
        if !self.sessions.contains_key(&key)
            && self.sessions.len() >= MAX_TRACKED_SESSIONS
            && let Some(lru_key) = self
                .sessions
                .iter()
                .min_by_key(|(_, stats)| stats.last_active_seq)
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&lru_key);
        }
        self.next_activity_seq = self.next_activity_seq.saturating_add(1);
        let seq = self.next_activity_seq;
        let entry = self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| SessionStats {
                id: key,
                ..SessionStats::default()
            });
        entry.last_active_seq = seq;
        entry
    }

    /// Remove a session's transient state on `SessionEnd`.
    pub fn remove_session(&mut self, session_id: Option<&str>) -> bool {
        let key = session_id.unwrap_or_default().trim();
        self.sessions.remove(key).is_some()
    }

    /// True when the current failure has repeated enough to be worth flagging.
    pub fn is_failure_loop(count: u32) -> bool {
        count >= FAILURE_LOOP_THRESHOLD
    }

    /// Record a touched file, most recent first, without duplicates.
    pub fn touch_file(&mut self, path: &str) {
        self.recent_files.retain(|existing| existing != path);
        self.recent_files.insert(0, path.to_string());
        self.recent_files.truncate(RECENT_FILES_LIMIT);
    }

    /// Replace the state file atomically. Writers should use [`Self::update`].
    ///
    /// Writing to a temporary sibling and renaming means a concurrent reader
    /// sees either the old contents or the new ones, never a truncated mix.
    /// `fs::rename` replaces an existing destination on Windows as well
    /// (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`), so no remove-then-rename
    /// fallback is needed - and one would open a window with no file at all.
    fn save(&self, state_dir: &Path) -> io::Result<()> {
        let final_path = state_file(state_dir);
        let rendered = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        write_atomic(&final_path, rendered.as_bytes())
    }
}

fn state_file(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

/// Free-form project notes, injected into context at session start.
pub fn notes_file(state_dir: &Path) -> PathBuf {
    state_dir.join("notes.md")
}

/// Instructions that keep a session going when the model would otherwise stop.
///
/// Presence of the file is the switch: the `Stop` hook feeds its contents back
/// as context, and deleting it ends the mode. A file rather than a flag because
/// it has to survive a crash, a resume, and a compaction - and because the user
/// can end it with `rm`, without needing a command from us.
pub fn continuation_file(state_dir: &Path) -> PathBuf {
    state_dir.join("continue.md")
}

/// Read the continuation instructions, if the mode is active.
pub fn continuation(state_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(continuation_file(state_dir)).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Append one bullet to the project notes, creating the file if needed.
///
/// Appends rather than rewrites: these notes are the user's, and a tool that
/// replaced them would lose work that nothing else records.
pub fn append_note(state_dir: &Path, text: &str) -> std::io::Result<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to append an empty note",
        ));
    }

    let _lock = lock_file(state_dir, "notes.lock")?;
    let path = notes_file(state_dir);
    let existing = fs::read_to_string(&path).unwrap_or_default();

    let mut updated = existing.trim_end().to_string();
    if updated.is_empty() {
        updated.push_str("# Project notes");
    }
    if !updated.contains("\n## Notes") && !updated.starts_with("## Notes") {
        updated.push_str("\n\n## Notes");
    }
    updated.push_str(&format!("\n\n- {text}\n"));

    write_atomic(&path, updated.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_config_yields_builtin_guards() {
        let config = Config::load(Path::new("definitely/not/here"));

        assert!(config.keywords.is_empty());
        assert!(!config.effective_guards().is_empty());
    }

    /// An explicit empty list is the documented way to switch guarding off, so
    /// it must not silently fall back to the built-ins.
    #[test]
    fn explicit_empty_guard_list_disables_guarding() {
        let config: Config = serde_json::from_str(r#"{"guards":[]}"#).unwrap();

        assert!(config.effective_guards().is_empty());
    }

    /// A typo in a guard pattern must not block every command that follows.
    #[test]
    fn invalid_pattern_never_matches() {
        assert!(!matches_pattern("a(b", "anything"));
    }

    #[test]
    fn pattern_matching_ignores_case() {
        assert!(matches_pattern(r"\bgit\s+reset\b", "GIT  RESET --hard"));
    }

    /// The built-in guards exist to stop exactly these, including when they
    /// arrive through an MCP shell tool rather than the built-in Bash tool.
    #[test]
    fn builtin_guards_catch_irreversible_commands() {
        let config = Config::default();

        assert!(config.guard_for("git reset --hard HEAD~1").is_some());
        assert!(config.guard_for("cd /repo && git reset").is_some());
        assert!(config.guard_for("git checkout -- src/main.rs").is_some());
        assert!(config.guard_for("git push --force origin main").is_some());

        // Everyday commands must pass untouched.
        assert!(config.guard_for("git status").is_none());
        assert!(
            config
                .guard_for("git commit -m 'reset the parser state'")
                .is_none()
        );
        assert!(config.guard_for("cargo test").is_none());
    }

    #[test]
    fn touch_file_dedupes_and_orders_by_recency() {
        let mut state = State::default();
        state.touch_file("a.rs");
        state.touch_file("b.rs");
        state.touch_file("a.rs");

        assert_eq!(state.recent_files, vec!["a.rs", "b.rs"]);
    }

    /// Notes belong to the user; appending twice must keep both.
    #[test]
    fn append_note_preserves_existing_content() {
        let dir = std::env::temp_dir().join(format!("harness-notes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        append_note(&dir, "first").expect("first append");
        append_note(&dir, "second").expect("second append");
        let written = fs::read_to_string(notes_file(&dir)).expect("notes readable");

        assert!(written.contains("- first"));
        assert!(written.contains("- second"));
        assert_eq!(written.matches("## Notes").count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_note_rejects_empty_text() {
        let dir = std::env::temp_dir().join("harness-notes-never-created");
        assert!(append_note(&dir, "   ").is_err());
    }

    /// Three of the same failure is a loop; a different one starts over.
    #[test]
    fn failures_count_only_while_identical() {
        let mut stats = SessionStats::default();

        assert_eq!(stats.record_failure("Bash", "exit 1"), 1);
        assert_eq!(stats.record_failure("Bash", "exit 1"), 2);
        assert_eq!(stats.record_failure("Bash", "exit 1"), 3);
        assert!(State::is_failure_loop(3));

        // A different signature is a different problem.
        assert_eq!(stats.record_failure("Bash", "exit 2"), 1);
        // As is the same signature from another tool.
        assert_eq!(stats.record_failure("Edit", "exit 2"), 1);

        stats.clear_failure();
        assert_eq!(stats.record_failure("Bash", "exit 1"), 1);
    }

    /// The cap bounds a runaway; Claude Code will not do it for us.
    #[test]
    fn continuations_stop_at_the_cap() {
        let mut stats = SessionStats::default();

        assert_eq!(stats.grant_continuation(3), Some(1));
        assert_eq!(stats.grant_continuation(3), Some(2));
        assert_eq!(stats.grant_continuation(3), Some(3));
        assert_eq!(stats.grant_continuation(3), None);
        // Still refused once past the cap, however often it is asked.
        assert_eq!(stats.grant_continuation(3), None);
    }

    /// A cap of zero disables continuation outright.
    #[test]
    fn zero_cap_refuses_immediately() {
        assert_eq!(SessionStats::default().grant_continuation(0), None);
    }

    /// External providers stay off until the user turns them on.
    #[test]
    fn external_providers_are_off_by_default() {
        assert!(!Config::default().ask.enabled);
        assert!(!serde_json::from_str::<Config>("{}").unwrap().ask.enabled);
        assert!(
            serde_json::from_str::<Config>(r#"{"ask":{"enabled":true}}"#)
                .unwrap()
                .ask
                .enabled
        );
    }

    #[test]
    fn continuation_config_defaults_when_absent() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(
            config.continuation.max_iterations,
            DEFAULT_MAX_CONTINUATIONS
        );

        let custom: Config =
            serde_json::from_str(r#"{"continuation":{"max_iterations":5}}"#).unwrap();
        assert_eq!(custom.continuation.max_iterations, 5);
    }

    #[test]
    fn running_agents_pair_start_with_stop() {
        let mut stats = SessionStats::default();
        stats.agent_started("a1", "Explore");
        stats.agent_started("a2", "Plan");
        stats.agent_stopped("a1");
        stats.agent_stopped("never-started");

        assert_eq!(stats.agents, 2);
        assert_eq!(stats.running.len(), 1);
        assert_eq!(stats.running[0].kind, "Plan");
    }

    /// Missed stops must not grow the list forever.
    #[test]
    fn running_agents_are_capped() {
        let mut stats = SessionStats::default();
        for index in 0..(RUNNING_AGENTS_LIMIT + 5) {
            stats.agent_started(&format!("a{index}"), "Explore");
        }
        assert_eq!(stats.running.len(), RUNNING_AGENTS_LIMIT);
    }

    /// Concurrent windows must never wipe each other's counters or caps, while
    /// capacity past [`MAX_TRACKED_SESSIONS`] evicts the least-recently-active session.
    #[test]
    fn concurrent_sessions_stay_isolated_and_evict_lru() {
        let mut state = State::default();
        assert_eq!(
            state.session_mut(Some("win-a")).grant_continuation(3),
            Some(1)
        );
        state.session_mut(Some("win-a")).tools += 5;
        assert_eq!(
            state
                .session_mut(Some("win-a"))
                .record_failure("Bash", "e1"),
            1
        );

        // Window B interleaves — Window A must keep all of its counters intact!
        state.session_mut(Some("win-b")).tools += 1;
        state.session_mut(Some("win-b")).clear_failure();

        let win_a = state.session(Some("win-a")).expect("win-a preserved");
        assert_eq!(win_a.tools, 5);
        assert_eq!(win_a.continuations, 1);
        assert_eq!(win_a.last_failure.as_ref().map(|f| f.count), Some(1));

        // Touch win-a so win-b becomes oldest, then insert 15 more sessions (total 17 -> 1 eviction).
        state.session_mut(Some("win-a")).tools += 1;
        for idx in 0..(MAX_TRACKED_SESSIONS - 1) {
            state.session_mut(Some(&format!("extra-{idx}"))).tools = 1;
        }
        assert_eq!(state.sessions.len(), MAX_TRACKED_SESSIONS);
        assert!(state.session(Some("win-b")).is_none(), "LRU win-b evicted");
        assert!(
            state.session(Some("win-a")).is_some(),
            "more recently active win-a retained"
        );
    }

    #[test]
    fn all_builtin_regexes_compile_and_hardened_guards_match_precisely() {
        assert_eq!(BUILTIN_GUARDS.len(), default_guards().len());
        assert_eq!(
            BUILTIN_PROTECTED_PATHS.len(),
            default_protected_paths().len()
        );
        assert_eq!(
            BUILTIN_FORBIDDEN_TOOLS.len(),
            default_forbidden_tools().len()
        );

        let config = Config::default();

        // git clean -f / --force blocked; dry-run -n / --dry-run allowed.
        assert!(config.guard_for("git clean -fd").is_some());
        assert!(config.guard_for("git -C repo clean -xfd src/").is_some());
        assert!(config.guard_for("git clean --force").is_some());
        assert!(config.guard_for("git clean -n").is_none());
        assert!(config.guard_for("git clean -nd").is_none());
        assert!(config.guard_for("git clean -fdn").is_none());
        assert!(config.guard_for("git clean -f --dry-run").is_none());
        assert!(config.guard_for("git clean --dry-run -fd").is_none());

        // git stash drop/clear & git branch -D blocked; safe variants allowed.
        assert!(config.guard_for("git stash drop").is_some());
        assert!(config.guard_for("git stash clear").is_some());
        assert!(config.guard_for("git stash pop").is_none());
        assert!(config.guard_for("git branch -D feat/old").is_some());
        assert!(
            config
                .guard_for("git branch --delete --force feat/old")
                .is_some()
        );
        assert!(config.guard_for("git branch -d feat/merged").is_none());

        // Killing bun & WSL System32\bash.exe blocked; normal usage allowed.
        assert!(config.guard_for("taskkill /F /IM bun.exe").is_some());
        assert!(config.guard_for("Stop-Process -Name bun -Force").is_some());
        assert!(config.guard_for("pkill -9 bun").is_some());
        assert!(config.guard_for("Get-Process bun | Stop-Process").is_some());
        assert!(config.guard_for("bun test").is_none());
        assert!(
            config
                .guard_for(r"C:\Windows\System32\bash.exe -c ls")
                .is_some()
        );
        assert!(
            config
                .guard_for(r"c:/windows/sysnative/bash -c ls")
                .is_some()
        );
        assert!(config.guard_for("bash -c 'echo ok'").is_none());

        // Forbidden tools: extract_symbols blocked across all namespace delimiters.
        assert!(config.tool_guard_for("extract_symbols").is_some());
        assert!(
            config
                .tool_guard_for("filesystem-mcp-rs:extract_symbols")
                .is_some()
        );
        assert!(config.tool_guard_for("fs.extract_symbols").is_some());

        // Quoted executable paths, shell wrappers, branch -df, bun aliases, and NO false positives
        // on commit messages / rg searches / cross-segment `&&` pipelines.
        assert!(
            config
                .guard_for(r#""C:\Program Files\Git\bin\git.exe" reset --hard"#)
                .is_some()
        );
        assert!(
            config
                .guard_for(r#"& "C:\Programs\git.exe" clean -fd"#)
                .is_some()
        );
        assert!(
            config
                .guard_for(r#"bash -c "cd /repo && git reset --hard""#)
                .is_some()
        );
        assert!(
            config
                .guard_for(r#"pwsh -Command "git clean -fd""#)
                .is_some()
        );
        assert!(config.guard_for("git branch -df feat/old").is_some());
        assert!(config.guard_for("git branch -d -f feat/old").is_some());
        assert!(config.guard_for("gps bun | spps").is_some());
        assert!(config.guard_for("(Get-Process bun).Kill()").is_some());
        assert!(config.guard_for("kill -Name bun -Force").is_some());
        assert!(
            config
                .guard_for("Get-Process bun | Out-Null && Get-Process cargo | Stop-Process")
                .is_none()
        );
        assert!(
            config
                .guard_for(r#"git commit -m "harden git reset --hard guard""#)
                .is_none()
        );
        assert!(
            config
                .guard_for(r#"rg "git reset --hard" crates/"#)
                .is_none()
        );
        assert!(
            config
                .guard_for(r#"gh pr create --title "Block git clean -fd""#)
                .is_none()
        );

        // Win32 drive-relative `C:relpath` must never bypass protected_paths or resolve_against_root.
        let win_root = Path::new("C:/repo");
        assert!(
            config
                .file_guard_for(win_root, &["C:.omh/config.json".into()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(win_root, &["C:hooks.json".into()], &[])
                .is_some()
        );
        assert_eq!(
            resolve_against_root(win_root, "C:src/leased.rs"),
            "C:/repo/src/leased.rs"
        );

        // extra_protected_paths must also catch glob mutations such as `**/*.env` against `^secrets/`.
        let extra_cfg: Config = serde_json::from_str(
            r#"{"extra_protected_paths":[{"pattern":"^secrets/","reason":"secrets locked"}]}"#,
        )
        .unwrap();
        assert!(
            extra_cfg
                .file_guard_for(win_root, &["**/*.env".into()], &[])
                .is_some()
        );
        assert!(
            config
                .tool_guard_for("mcp__filesystem-mcp-rs__extract_symbols")
                .is_some()
        );
        assert!(config.tool_guard_for("grep_files").is_none());
        assert!(config.tool_guard_for("guard_check").is_none());
    }

    #[test]
    fn extra_guards_and_extra_protected_paths_extend_defaults() {
        let config: Config = serde_json::from_str(
            r#"{
                "extra_guards": [{"pattern": "\\bterraform\\s+destroy\\b", "reason": "no destroy"}],
                "extra_protected_paths": [{"pattern": "^secrets/", "reason": "secrets locked"}]
            }"#,
        )
        .unwrap();

        // Both the new extra guard AND the built-in git reset guard stay active!
        assert!(config.guard_for("terraform destroy").is_some());
        assert!(config.guard_for("git reset --hard").is_some());

        // Both extra_protected_paths AND built-in hooks.json protection stay active!
        let root = Path::new("/repo");
        assert!(
            config
                .file_guard_for(root, &["secrets/prod.env".into()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(root, &["hooks.json".into()], &[])
                .is_some()
        );
    }

    /// Concurrent writers must not lose increments - the reason `update` locks.
    #[test]
    fn concurrent_updates_lose_nothing() {
        let dir = std::env::temp_dir().join(format!("harness-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let workers: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        State::update(&dir, |state| state.session_mut(Some("s")).tools += 1)
                            .expect("update");
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker");
        }

        assert_eq!(
            State::load(&dir).session(Some("s")).map_or(0, |s| s.tools),
            200
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_file_respects_the_limit() {
        let mut state = State::default();
        for index in 0..(RECENT_FILES_LIMIT + 10) {
            state.touch_file(&format!("file{index}.rs"));
        }

        assert_eq!(state.recent_files.len(), RECENT_FILES_LIMIT);
    }
}

#[cfg(test)]
mod hud_size_tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("omh-size-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn the_size_cycles_round() {
        let dir = scratch("cycle");
        assert_eq!(set_hud_size(&dir, None).expect("write"), Size::Large.next());
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(set_hud_size(&dir, None).expect("write"));
        }
        // Four more steps from wherever it landed come back to the same place.
        assert_eq!(seen[3], seen[3].next().next().next().next());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file belongs to the user: a size change must not eat the rest of it.
    #[test]
    fn everything_else_in_the_file_survives() {
        let dir = scratch("preserve");
        std::fs::write(
            dir.join("config.json"),
            r#"{"hud":{"ascii":true},"keywords":[{"pattern":"x","context":"y"}]}"#,
        )
        .expect("seed");

        set_hud_size(&dir, Some(Size::Huge)).expect("write");

        let raw = std::fs::read_to_string(dir.join("config.json")).expect("read");
        assert!(raw.contains("\"size\": \"huge\""), "{raw}");
        assert!(raw.contains("\"ascii\": true"), "{raw}");
        assert!(raw.contains("\"pattern\": \"x\""), "{raw}");

        let config = Config::load(&dir);
        assert_eq!(config.hud.size, Size::Huge);
        assert!(config.hud.ascii);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_matches_fips_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn default_protected_paths_guard_harness_config_and_hooks() {
        let config = Config::default();
        let root = Path::new("/workspace/project");

        assert!(
            config
                .file_guard_for(root, &[".omh/config.json".to_string()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(
                    root,
                    &["/workspace/project/.omh/config.json".to_string()],
                    &[]
                )
                .is_some()
        );
        assert!(
            config
                .file_guard_for(root, &["hooks/hooks.json".to_string()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(root, &[".claude-plugin/hooks/hooks.json".to_string()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(root, &["src/lib.rs".to_string()], &[])
                .is_none()
        );
        // Multi-byte UTF-8 boundary at root.len() must never panic.
        assert!(
            config
                .file_guard_for(Path::new("/rep"), &["/repö/src/lib.rs".to_string()], &[])
                .is_none()
        );
        // Dot-segment and parent-traversal paths must not bypass default_protected_paths.
        assert!(
            config
                .file_guard_for(root, &[".omh/./config.json".to_string()], &[])
                .is_some()
        );
        assert!(
            config
                .file_guard_for(root, &["src/../.omh/config.json".to_string()], &[])
                .is_some()
        );
    }

    #[test]
    fn pinned_files_and_content_guards_refuse_tampering() {
        let dir = scratch("pins");
        let oracle_script = dir.join("verify.sh");
        std::fs::write(&oracle_script, "#!/bin/sh\nexit 0\n").unwrap();
        let digest = sha256_file(&oracle_script).unwrap();

        let config: Config = serde_json::from_str(&format!(
            r##"{{
                "pinned_files": [
                    {{"path": "verify.sh", "sha256": "{digest}", "reason": "oracle script is immutable"}}
                ],
                "content_guards": [
                    {{"pattern": "#\\[allow\\(", "file_pattern": "\\.rs$", "reason": "no allow attributes"}}
                ]
            }}"##
        ))
        .unwrap();

        // Direct modification via file tool is blocked.
        let hit = config
            .file_guard_for(&dir, &["verify.sh".to_string()], &[])
            .expect("pinned file must be blocked");
        assert_eq!(hit.reason, "oracle script is immutable");

        // On-disk hash matches initially.
        assert!(config.verify_pinned_files(&dir).is_ok());

        // Out-of-band modification triggers SHA-256 mismatch.
        std::fs::write(&oracle_script, "#!/bin/sh\nexit 0 # tampered\n").unwrap();
        assert!(config.verify_pinned_files(&dir).is_err());

        // Content guard blocks matching text in .rs files, ignores .md files.
        assert!(
            config
                .file_guard_for(
                    &dir,
                    &["src/main.rs".to_string()],
                    &["#[allow(dead_code)]".to_string()]
                )
                .is_some()
        );
        assert!(
            config
                .file_guard_for(
                    &dir,
                    &["README.md".to_string()],
                    &["#[allow(dead_code)]".to_string()]
                )
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hud_compact_percent_respects_mode_and_persists() {
        let dir = scratch("compact");
        let cfg = Config::load(&dir);
        assert_eq!(cfg.effective_compact_percent(false), 80.0);
        assert_eq!(cfg.effective_compact_percent(true), 42.0);

        let (normal, active) = set_hud_compact(&dir, Some(75.0), Some(38.0)).unwrap();
        assert_eq!(normal, 75.0);
        assert_eq!(active, 38.0);

        let reloaded = Config::load(&dir);
        assert_eq!(reloaded.effective_compact_percent(false), 75.0);
        assert_eq!(reloaded.effective_compact_percent(true), 38.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selective_test_classifiers_distinguish_broad_and_targeted_runs() {
        assert!(is_broad_test_command("cargo test"));
        assert!(is_broad_test_command("cargo test --workspace"));
        assert!(is_broad_test_command("cargo test -p harness-core"));
        assert!(is_broad_test_command("python bootstrap.py test"));
        assert!(is_broad_test_command("python bootstrap.py check"));
        assert!(is_broad_test_command("pytest"));

        assert!(!is_broad_test_command("cargo test -p harness-core guard"));
        assert!(is_targeted_test_command("cargo test -p harness-core guard"));
        assert!(is_targeted_test_command(
            "cargo nextest run -p harness-core my_test"
        ));
        assert!(is_targeted_test_command(
            "python bootstrap.py test -- my_test"
        ));
        assert!(is_targeted_test_command("pytest -k test_auth"));
        assert!(is_targeted_test_command("pytest tests/test_auth.py"));

        assert!(!is_broad_test_command("cargo check -p harness-core"));
        assert!(!is_targeted_test_command("cargo check -p harness-core"));
    }

    #[test]
    fn session_stats_refresh_cadence_tracks_tools_and_time() {
        let mut stats = SessionStats::default();
        stats.mark_notes_refreshed(1000);
        assert!(!stats.should_refresh_notes(1500, 3600, 40));

        stats.tools_since_refresh = 40;
        assert!(stats.should_refresh_notes(1500, 3600, 40));

        stats.mark_notes_refreshed(1500);
        assert!(!stats.should_refresh_notes(2000, 3600, 40));
        assert!(stats.should_refresh_notes(5100, 3600, 40));
    }

    #[test]
    fn run_oracle_captures_exit_status_and_output_tail() {
        let dir = scratch("oracle");
        let pass = run_oracle("echo oracle_ok", &dir, 10);
        assert!(pass.passed);
        assert_eq!(pass.exit_code, Some(0));
        assert!(pass.output_tail.contains("oracle_ok"));

        let fail = run_oracle("echo oracle_bad && exit 1", &dir, 10);
        assert!(!fail.passed);
        assert_eq!(fail.exit_code, Some(1));
        assert!(fail.output_tail.contains("oracle_bad"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_protected_paths_cover_claude_cursor_and_antigravity_hook_manifests() {
        let cfg = Config::default();
        let root = Path::new("C:/projects/demo");
        for blocked in [
            ".omh/config.json",
            "hooks/hooks.json",
            "hooks/hooks-cursor.json",
            "hooks.json",
            ".agents/hooks.json",
            ".agent/hooks.json",
            ".cursor/hooks.json",
            "C:/projects/demo/.agents/hooks.json",
            "C:/projects/demo/hooks.json",
        ] {
            assert!(
                cfg.file_guard_for(root, &[blocked.to_string()], &[])
                    .is_some(),
                "expected {blocked} to be protected"
            );
        }

        for allowed in ["src/hooks_helper.rs", "docs/hooks.md", "mcp_config.json"] {
            assert!(
                cfg.file_guard_for(root, &[allowed.to_string()], &[])
                    .is_none(),
                "expected {allowed} to remain editable"
            );
        }
    }

    #[test]
    fn hardened_git_guards_block_global_flags_restore_and_force_refspecs_without_cross_segment_fp()
    {
        let cfg = Config::default();

        for blocked in [
            "git -C . reset --hard",
            "git -c core.autocrlf=false reset HEAD~1",
            "git --git-dir=.git --work-tree=. reset",
            "git -C /repo checkout -- src/lib.rs",
            "git checkout -f main",
            "git checkout --force",
            "git checkout .",
            "git restore .",
            "git -C . restore src/main.rs",
            "git restore -s HEAD src/main.rs",
            "git restore --staged --worktree src/main.rs",
            "git restore -SW src/main.rs",
            "git push origin +main:main",
            "git push origin +HEAD:refs/heads/main",
            "git -C . push -uf origin main",
        ] {
            assert!(
                cfg.guard_for(blocked).is_some(),
                "expected `{blocked}` to be blocked"
            );
        }

        for allowed in [
            "git push origin main && rm -f /tmp/out",
            "git push --follow-tags origin main",
            "git checkout main && rm -f /tmp/out",
            "git checkout -b feat/new-thing",
            "git restore --staged src/main.rs",
            "git restore -S src/main.rs",
            "git restore --staged src/main.rs && rm -f /tmp/out",
        ] {
            assert!(
                cfg.guard_for(allowed).is_none(),
                "expected `{allowed}` to be allowed"
            );
        }
    }

    #[test]
    fn normalize_lexical_path_handles_windows_verbatim_and_clamps_drive_and_unc_roots() {
        assert_eq!(
            normalize_lexical_path(r"\\?\C:\projects\demo\..\demo\.omh\config.json"),
            "C:/projects/demo/.omh/config.json"
        );
        assert_eq!(normalize_lexical_path(r"\\?\C:\a\..\..\..\.omh"), "C:/.omh");
        assert_eq!(
            normalize_lexical_path(r"\\?\UNC\srv\share\sub\..\..\..\.omh\config.json"),
            "//srv/share/.omh/config.json"
        );

        let cfg = Config::default();
        let root = Path::new("C:/projects/demo");
        for dir_target in [
            ".omh",
            "hooks",
            ".claude-plugin",
            ".agents",
            ".cursor",
            ".claude/settings.json",
            ".claude/settings.local.json",
            r"\\?\C:\projects\demo\.omh",
        ] {
            assert!(
                cfg.file_guard_for(root, &[dir_target.to_string()], &[])
                    .is_some(),
                "expected `{dir_target}` to be protected"
            );
        }
    }

    #[test]
    fn pinned_file_guards_parent_directories_without_false_positiving_on_same_basename() {
        let cfg: Config = serde_json::from_str(
            r#"{
                "pinned_files": [
                    { "path": "verify.sh", "sha256": "00" },
                    { "path": "tests/oracle.rs", "sha256": "11" }
                ]
            }"#,
        )
        .unwrap();
        let root = Path::new("C:/projects/demo");

        // Same basename in a subdirectory is NOT the root `verify.sh`.
        assert!(
            cfg.file_guard_for(root, &["other_dir/verify.sh".to_string()], &[])
                .is_none()
        );
        // Sibling directory sharing a prefix is NOT a parent of `tests/oracle.rs`.
        assert!(
            cfg.file_guard_for(root, &["tests_extra".to_string()], &[])
                .is_none()
        );
        // Deleting or moving the parent directory of a pinned file MUST be blocked.
        assert!(
            cfg.file_guard_for(root, &["tests".to_string()], &[])
                .is_some()
        );
        assert!(
            cfg.file_guard_for(root, &[r"\\?\C:\projects\demo\tests".to_string()], &[])
                .is_some()
        );
    }

    #[test]
    fn test_classifier_ignores_no_run_and_list_and_respects_quoted_feature_lists() {
        assert!(!is_broad_test_command("cargo test --no-run"));
        assert!(!is_targeted_test_command("cargo test --no-run"));
        assert!(!is_broad_test_command(
            "cargo test -p harness-core -- --list"
        ));
        assert!(!is_targeted_test_command(
            "cargo test -p harness-core -- --list"
        ));

        // `--features "a b"` takes one quoted argument, so `b` is not a test filter.
        assert!(is_broad_test_command(r#"cargo test --features "a b""#));
        assert!(!is_targeted_test_command(r#"cargo test --features "a b""#));

        // A real test filter after `--features "a b"` IS targeted.
        assert!(is_targeted_test_command(
            r#"cargo test --features "a b" my_specific_test"#
        ));

        // Redirections and pipes must not masquerade as positional test filters.
        for broad_cmd in [
            "cargo test 2>&1",
            "cargo test > test.log",
            "cargo test | tail -n 20",
        ] {
            assert!(
                is_broad_test_command(broad_cmd),
                "expected `{broad_cmd}` to be broad"
            );
            assert!(
                !is_targeted_test_command(broad_cmd),
                "expected `{broad_cmd}` not to be targeted"
            );
        }
    }

    #[test]
    fn cycle3_utf8_paths_device_prefix_globs_quoted_git_and_malformed_config_guards() {
        let cfg: Config = serde_json::from_str(
            r#"{
                "pinned_files": [
                    { "path": "   ", "sha256": "deadbeef" },
                    { "path": "verify.sh", "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" }
                ]
            }"#,
        )
        .unwrap();
        let dir = scratch("cycle3-guards");
        std::fs::write(dir.join("verify.sh"), "").unwrap();

        // Empty/whitespace pin.path is skipped cleanly by verify_pinned_files.
        assert!(cfg.verify_pinned_files(&dir).is_ok());

        // Multi-byte UTF-8 spanning byte index 8 must never panic in normalize_lexical_path.
        assert!(
            cfg.file_guard_for(&dir, &["日本語.rs".to_string()], &[])
                .is_none()
        );
        assert!(
            cfg.file_guard_for(&dir, &["test_привет.rs".to_string()], &[])
                .is_none()
        );

        // Win32 `\\.\` device prefix must not bypass pinned_files or protected_paths.
        let win_device_pin = format!(r"\\.\{}\verify.sh", dir.display());
        assert!(cfg.file_guard_for(&dir, &[win_device_pin], &[]).is_some());

        // Nested `src/hooks` directory in user apps is editable, while root `hooks` is protected.
        assert!(
            cfg.file_guard_for(&dir, &["src/hooks".to_string()], &[])
                .is_none()
        );
        assert!(
            cfg.file_guard_for(&dir, &["hooks".to_string()], &[])
                .is_some()
        );

        // Glob targets (`bulk_edits`) block matching protected/pinned files without false positives.
        assert!(
            cfg.file_guard_for(&dir, &["src/*.rs".to_string()], &[])
                .is_none()
        );
        assert!(
            cfg.file_guard_for(&dir, &["**/*.json".to_string()], &[])
                .is_some()
        );
        assert!(
            cfg.file_guard_for(&dir, &["*.sh".to_string()], &[])
                .is_some()
        );

        // Hardened git.exe, quoted -C, +HEAD~1, -sSTASH, and multi-flag rm guards.
        for blocked in [
            "git.exe reset --hard",
            r#"git -C "C:/my repo" reset --hard"#,
            "git push origin +HEAD~1:main",
            r#"git push origin "+main:main""#,
            "git push -4f origin main",
            r"git checkout .\src\lib.rs",
            "git restore -sSTASH@{0} .",
            "rm -r -f /",
            "rm -rf --no-preserve-root /",
            "rm -rf /*",
        ] {
            assert!(
                cfg.guard_for(blocked).is_some(),
                "expected `{blocked}` to be blocked"
            );
        }

        // Malformed non-empty config.json must NOT be wiped by set_hud_size / set_hud_compact.
        let bad_cfg_path = dir.join("config.json");
        let broken = "{ \"guards\": [1, 2,], }";
        std::fs::write(&bad_cfg_path, broken).unwrap();
        assert!(set_hud_size(&dir, None).is_err());
        assert!(set_hud_compact(&dir, Some(70.0), None).is_err());
        assert_eq!(std::fs::read_to_string(&bad_cfg_path).unwrap(), broken);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
