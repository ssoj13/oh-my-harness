//! Status line renderer.
//!
//! Claude Code runs this on every render, so the whole budget is a few
//! milliseconds. It spawns no processes (the git branch is read out of
//! `.git/HEAD` rather than by calling git) and blocks on nothing slow.
//!
//! Rendering is split in two: [`gather`] collects everything outside the
//! payload - state file, config, environment, clock - and [`compose`] is a pure
//! function of the payload plus that snapshot. The split is what lets every
//! element be tested without a filesystem or a fake clock.
//!
//! Anything that cannot be determined is omitted rather than guessed: a status
//! line showing a plausible but wrong number is worse than one showing nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use harness_core::paths;
use harness_core::store::{Config, PathStyle, RunningAgent, Size, State, continuation};
use harness_core::text::slash;

/// Width of the context-usage bar, in cells.
const BAR_WIDTH: usize = 10;

/// Usage at which a gauge turns yellow, then red.
const WARN_PERCENT: f64 = 60.0;
const DANGER_PERCENT: f64 = 85.0;

// ---------------------------------------------------------------------------
// Payload - the documented statusLine stdin schema, fields we use only.
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct StatusInput {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "de_opt_model")]
    pub model: Option<Model>,
    pub workspace: Option<Workspace>,
    pub cost: Option<Cost>,
    pub context_window: Option<ContextWindow>,
    pub rate_limits: Option<RateLimits>,
    #[serde(default, deserialize_with = "de_opt_named")]
    pub worktree: Option<Named>,
    #[serde(default, deserialize_with = "de_opt_effort")]
    pub effort: Option<Effort>,
    #[serde(default, deserialize_with = "de_opt_thinking")]
    pub thinking: Option<Thinking>,
    pub prompt_cache: Option<PromptCache>,
    pub fast_mode: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Model {
    pub display_name: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Workspace {
    pub current_dir: Option<String>,
    pub project_dir: Option<String>,
    pub repo: Option<Repo>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Repo {
    pub name: Option<String>,
    /// `github.com`, `gitlab.com`, or whatever the remote is on.
    pub host: Option<String>,
    pub owner: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Cost {
    pub total_cost_usd: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub total_duration_ms: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub total_lines_added: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub total_lines_removed: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ContextWindow {
    pub used_percentage: Option<f64>,
    pub remaining_percentage: Option<f64>,
    /// How large the window is - 200k and 1M behave very differently, and a
    /// bare percentage cannot tell you which one you are in.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub context_window_size: Option<u64>,
    /// Current token breakdown inside the context window from the latest API call.
    pub current_usage: Option<CurrentUsage>,
    /// Cumulative input tokens across the entire session (retained for schema
    /// compatibility; never used as current window occupancy when `used_percentage`,
    /// `remaining_percentage`, or `current_usage` is present).
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub total_input_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CurrentUsage {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub cache_read_input_tokens: Option<u64>,
}

impl ContextWindow {
    /// Actual current token count in the context window from the latest API call.
    pub fn current_tokens(&self) -> Option<u64> {
        let usage = self.current_usage.as_ref()?;
        let sum = usage
            .input_tokens
            .unwrap_or(0)
            .saturating_add(usage.output_tokens.unwrap_or(0))
            .saturating_add(usage.cache_creation_input_tokens.unwrap_or(0))
            .saturating_add(usage.cache_read_input_tokens.unwrap_or(0));
        (sum > 0).then_some(sum)
    }

    /// Effective context window usage percentage (`0.0..=100.0`).
    pub fn effective_used_percentage(&self) -> Option<f64> {
        if let Some(used) = self.used_percentage.filter(|v| v.is_finite()) {
            return Some(used.clamp(0.0, 100.0));
        }
        if let Some(rem) = self.remaining_percentage.filter(|v| v.is_finite()) {
            return Some((100.0 - rem).clamp(0.0, 100.0));
        }
        let size = self.context_window_size.filter(|s| *s > 0)?;
        if let Some(used) = self.current_tokens() {
            return Some(((used as f64 / size as f64) * 100.0).clamp(0.0, 100.0));
        }
        if let Some(total) = self.total_input_tokens.filter(|t| *t > 0 && *t <= size) {
            return Some(((total as f64 / size as f64) * 100.0).clamp(0.0, 100.0));
        }
        None
    }
}

/// Prompt caching, which decides whether the next turn is fast or slow.
#[derive(Debug, Default, Deserialize)]
pub struct PromptCache {
    pub hit_ratio: Option<f64>,
    /// Unix epoch seconds at which the cache goes cold.
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RateLimits {
    pub five_hour: Option<Limit>,
    pub seven_day: Option<Limit>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Limit {
    pub used_percentage: Option<f64>,
    /// Unix epoch seconds when the window resets.
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Named {
    pub name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Effort {
    pub level: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Thinking {
    pub enabled: Option<bool>,
}

fn de_opt_model<'de, D>(deserializer: D) -> Result<Option<Model>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Object(Model),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Text(id)) => Some(Model {
            display_name: None,
            id: Some(id),
        }),
        Some(Raw::Object(model)) => Some(model),
    })
}

fn de_opt_named<'de, D>(deserializer: D) -> Result<Option<Named>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Object(Named),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Text(name)) => Some(Named { name: Some(name) }),
        Some(Raw::Object(named)) => Some(named),
    })
}

fn de_opt_effort<'de, D>(deserializer: D) -> Result<Option<Effort>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Object(Effort),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Text(level)) => Some(Effort { level: Some(level) }),
        Some(Raw::Object(effort)) => Some(effort),
    })
}

fn de_opt_thinking<'de, D>(deserializer: D) -> Result<Option<Thinking>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Flag(bool),
        Text(String),
        Object(Thinking),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Flag(enabled)) => Some(Thinking {
            enabled: Some(enabled),
        }),
        Some(Raw::Text(s)) => {
            let trimmed = s.trim();
            let enabled = if trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("disabled")
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed == "0"
            {
                Some(false)
            } else if !trimmed.is_empty() {
                Some(true)
            } else {
                None
            };
            Some(Thinking { enabled })
        }
        Some(Raw::Object(thinking)) => Some(thinking),
    })
}

fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Int(i64),
        Uint(u64),
        Float(f64),
        Text(String),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Int(v)) => Some(v),
        Some(Raw::Uint(v)) => i64::try_from(v).ok(),
        Some(Raw::Float(v)) if v.is_finite() => Some(v.round() as i64),
        Some(Raw::Float(_)) => None,
        Some(Raw::Text(s)) => s.trim().parse::<i64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v.round() as i64)
        }),
    })
}

fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Uint(u64),
        Int(i64),
        Float(f64),
        Text(String),
    }
    Ok(match Option::<Raw>::deserialize(deserializer)? {
        None => None,
        Some(Raw::Uint(v)) => Some(v),
        Some(Raw::Int(v)) => u64::try_from(v).ok(),
        Some(Raw::Float(v)) if v.is_finite() && v >= 0.0 => Some(v.round() as u64),
        Some(Raw::Float(_)) => None,
        Some(Raw::Text(s)) => s.trim().parse::<u64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v.round() as u64)
        }),
    })
}

// ---------------------------------------------------------------------------
// Presentation
// ---------------------------------------------------------------------------

/// ANSI colors, kept together so the palette is visible in one place.
///
/// # What colour means here
///
/// Two meanings, and nothing may invent a third:
///
/// - **Accent** (cyan, magenta) answers *where am I* - the model, the project,
///   the branch. These are what you scan for to orient yourself, and they never
///   change colour, so a glance finds them in the same place every time.
/// - **The ramp** (green, yellow, red) answers *how much is left*, and is used
///   **only** for things that can run out: context, rate limits, a failure
///   streak. A red segment always means the same kind of trouble.
///
/// Everything else is dim. Dim is not decoration either: it marks a fact worth
/// having but never worth looking for.
mod color {
    pub const RESET: &str = "\x1b[0m";
    pub const DIM: &str = "\x1b[2m";
    pub const CYAN: &str = "\x1b[36m";
    pub const GREEN: &str = "\x1b[32m";
    pub const YELLOW: &str = "\x1b[33m";
    pub const RED: &str = "\x1b[31m";
    pub const MAGENTA: &str = "\x1b[35m";
}

/// The characters a line is drawn with.
#[derive(Debug)]
struct Glyphs {
    full: &'static str,
    empty: &'static str,
    open: &'static str,
    close: &'static str,
    /// Between items of one group.
    sep: &'static str,
    /// Between groups. Heavier, so the eye lands on a group before an item.
    group: &'static str,
    running: &'static str,
    warn: &'static str,
    /// `project into branch into directory`.
    into: &'static str,
}

const UNICODE: Glyphs = Glyphs {
    full: "\u{2588}",
    empty: "\u{2591}",
    open: "\u{2595}",
    close: "\u{258f}",
    sep: "\u{b7}",
    group: "\u{2502}",
    running: "\u{25b8}",
    warn: "\u{26a0}",
    into: "\u{25b8}",
};

/// For terminals whose font lacks block characters.
const ASCII: Glyphs = Glyphs {
    full: "#",
    empty: "-",
    open: "[",
    close: "]",
    sep: "-",
    group: "|",
    running: ">",
    warn: "!",
    into: ">",
};

/// Everything the line depends on besides the payload, collected once.
struct Snapshot {
    glyphs: &'static Glyphs,
    /// Whether the user asked for the API-rate figure. See `HudConfig::cost`.
    show_cost: bool,
    /// How much of the path to show. See `HudConfig::path`.
    path: PathStyle,
    /// How much of the panel to show. See `HudConfig::size`.
    size: Size,
    /// Context percentage at which a compaction warning line is rendered.
    compact_percent: f64,
    state: State,
    continuation: bool,
    branch: Option<String>,
    profile: Option<String>,
    now: i64,
}

/// Render the status line for one payload.
pub fn render(input: &StatusInput) -> String {
    render_with_compact_override(input, None)
}

/// Render the status line for one payload, with an optional override for the
/// context compaction warning threshold percentage.
pub fn render_with_compact_override(input: &StatusInput, compact_override: Option<f64>) -> String {
    // Two different directories, and confusing them loses the whole state.
    //
    // `display` is where you are standing and is what the line shows. `root` is
    // the project, and is where `.omh/` lives. Resolving state from the working
    // directory meant that stepping into `crates/` found no config, no notes
    // and no session statistics - the panel quietly reverted to defaults and
    // nothing said why.
    let display = working_dir(input);
    let root = project_root(input).or_else(|| display.clone());
    let mut snap = gather(root.as_deref());
    if let Some(override_pct) = compact_override.filter(|v| v.is_finite()) {
        snap.compact_percent = override_pct.clamp(10.0, 100.0);
    }

    if let (Some(used), Some(root_dir)) = (
        input
            .context_window
            .as_ref()
            .and_then(ContextWindow::effective_used_percentage),
        root.as_deref(),
    ) {
        let changed = snap
            .state
            .session(input.session_id.as_deref())
            .and_then(|s| s.last_context_percent)
            .is_none_or(|prev| (used - prev).abs() >= 1.0);
        if changed {
            let state_dir = paths::state_dir_for(root_dir);
            if state_dir.is_dir() {
                let _ = State::update(&state_dir, |state| {
                    state
                        .session_mut(input.session_id.as_deref())
                        .last_context_percent = Some(used);
                });
            }
            snap.state
                .session_mut(input.session_id.as_deref())
                .last_context_percent = Some(used);
        }
    }

    compose(input, display.as_deref(), &snap)
}

/// The project root as Claude Code reports it, which is where `.omh/` lives.
fn project_root(input: &StatusInput) -> Option<PathBuf> {
    input
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.project_dir.as_deref())
        .or(input.cwd.as_deref())
        .map(PathBuf::from)
}

/// Collect the snapshot. The only function here that touches the outside world.
fn gather(dir: Option<&Path>) -> Snapshot {
    let state_dir = dir.map(paths::state_dir_for);
    let config = state_dir.as_deref().map(Config::load).unwrap_or_default();
    let ascii = config.hud.ascii || env_flag("HARNESS_HUD_ASCII");
    let continuation = state_dir
        .as_deref()
        .is_some_and(|state_dir| continuation(state_dir).is_some());
    let active_plan = state_dir
        .as_deref()
        .and_then(|sd| harness_core::ultragoal::status(sd, None))
        .filter(|p| !p.is_complete());
    let mode_active = continuation
        || active_plan.is_some()
        || state_dir.as_deref().is_some_and(|sd| {
            harness_core::modes::active(sd, harness_core::modes::Scope::Everywhere)
                .is_ok_and(|m| !m.is_empty())
        });
    let compact_percent = active_plan
        .and_then(|p| p.compact_percent)
        .unwrap_or_else(|| config.effective_compact_percent(mode_active));

    Snapshot {
        glyphs: if ascii { &ASCII } else { &UNICODE },
        show_cost: config.hud.cost,
        path: config.hud.path,
        size: config.hud.size,
        compact_percent,
        state: state_dir.as_deref().map(State::load).unwrap_or_default(),
        continuation,
        branch: dir.and_then(git_branch),
        profile: profile_name(),
        now: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64),
    }
}

/// The groups a line is built from, in the order they are read.
///
/// The order is not taste. It is what you look for, most urgent first: what am
/// I talking to, where am I, how much room is left, how long until I am cut
/// off, what has been done, and what is wrong. Anything belonging to none of
/// these does not belong on the line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Who,
    Where,
    Context,
    Limits,
    Work,
    Alert,
}

/// A line under construction.
///
/// Segments go into a group rather than into one flat list, and that is the
/// whole of the layout system: items inside a group are separated lightly, the
/// groups heavily, and a group with nothing in it takes no space and leaves no
/// stray separator behind. The previous version pushed everything into one
/// vector, which is why it read as fifteen unrelated facts in a row.
struct Line {
    segments: Vec<(Group, String)>,
}

impl Line {
    fn new() -> Self {
        Self {
            segments: Vec::new(),
        }
    }

    fn add(&mut self, group: Group, text: impl Into<String>) {
        self.segments.push((group, text.into()));
    }

    /// Add only when there is something to say.
    ///
    /// A segment reading `0 files`, or repeating what the segment beside it
    /// already said, is worse than no segment: it costs width on every frame
    /// and is read every time before being discarded.
    fn maybe(&mut self, group: Group, text: Option<String>) {
        if let Some(text) = text {
            self.add(group, text);
        }
    }

    /// Which groups share a row, for each panel height.
    ///
    /// The groups never change - only how they are spread. One row is the
    /// densest thing that still reads; three give each pair of groups room and
    /// spend three rows of screen for the whole session.
    fn rows(size: Size) -> &'static [&'static [Group]] {
        use Group::{Alert, Context, Limits, Where, Who, Work};
        match size {
            // Not a narrower version of the others: it drops the quieter groups
            // entirely, keeping only what you cannot work without.
            Size::Small => &[&[Context, Alert]],
            Size::Medium => &[&[Who, Where, Context, Limits, Work, Alert]],
            // Which groups share a row is a question of meaning, not of
            // arithmetic: who you are and where you are on one row, the
            // measurements on the next. Spreading them evenly instead - which
            // this did for one version - put the context gauge back beside the
            // path, which is exactly what the split was for.
            Size::Large => &[&[Who, Where], &[Context, Limits, Work, Alert]],
            Size::Huge => &[&[Who, Where], &[Context, Limits], &[Work, Alert]],
        }
    }

    fn render(&self, glyphs: &Glyphs, height: Size) -> String {
        let item = format!(" {} ", dim(glyphs.sep));
        let between = format!("  {} ", dim(glyphs.group));

        let columns = columns();

        Self::rows(height)
            .iter()
            .filter_map(|row| {
                // Only the groups in this row that have something to say.
                let groups: Vec<String> = row
                    .iter()
                    .filter_map(|group| {
                        let items: Vec<&str> = self
                            .segments
                            .iter()
                            .filter(|(candidate, _)| candidate == group)
                            .map(|(_, text)| text.as_str())
                            .collect();
                        (!items.is_empty()).then(|| items.join(&item))
                    })
                    .collect();

                // A row with nothing in it is skipped rather than left blank.
                (!groups.is_empty()).then(|| flow(&groups, &between, columns))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Fit one row's groups into the terminal, wrapping onto further lines.
///
/// Which groups belong on a row is decided by meaning, in `Line::rows`. This
/// only answers what to do when they do not fit: start another line, because a
/// row the terminal wraps by itself is unreadable and dropping a group would
/// hide something.
fn flow(groups: &[String], between: &str, columns: usize) -> String {
    let mut lines: Vec<String> = Vec::new();

    for group in groups {
        let fits = lines.last().is_some_and(|line| {
            visible_width(line) + visible_width(between) + visible_width(group) <= columns
        });

        match lines.last_mut() {
            Some(line) if fits => {
                line.push_str(between);
                line.push_str(group);
            }
            _ => lines.push(group.clone()),
        }
    }

    lines.join("\n")
}

/// How wide a rendered segment actually is on screen.
///
/// Colour codes are bytes the terminal consumes without drawing, so counting
/// them would make every measurement wrong by roughly the number of colours
/// used - and the more informative a row, the wronger it would be.
fn visible_width(text: &str) -> usize {
    let mut width = 0;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // Skip to the end of the escape sequence.
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            width += 1;
        }
    }
    width
}

/// The terminal width, as the host reports it.
///
/// Claude Code sets `COLUMNS` in the status line's environment - verified by
/// capturing it, because the process cannot ask for itself: its stdout is a
/// pipe, so every console query fails. The fallback is a common width rather
/// than infinity, so an unknown terminal still gets a laid-out panel instead of
/// one very long line.
fn columns() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|columns| *columns >= 40)
        .unwrap_or(120)
}

/// Build the line from the payload and a snapshot. Pure.
fn compose(input: &StatusInput, dir: Option<&Path>, snap: &Snapshot) -> String {
    let glyphs = snap.glyphs;
    let mut line = Line::new();

    // --- who ---------------------------------------------------------------
    if let Some(model) = model_name(input) {
        line.add(Group::Who, accent(&model, color::CYAN));
    }
    line.maybe(
        Group::Who,
        input
            .effort
            .as_ref()
            .and_then(|effort| effort.level.as_deref())
            .filter(|level| !level.trim().is_empty())
            // `medium` on its own invites the question "medium what?".
            .map(|level| dim(&format!("effort {level}"))),
    );
    if input
        .thinking
        .as_ref()
        .and_then(|thinking| thinking.enabled)
        == Some(true)
    {
        line.add(Group::Who, dim("think"));
    }
    if input.fast_mode == Some(true) {
        line.add(Group::Who, dim("fast"));
    }
    line.maybe(
        Group::Who,
        snap.profile
            .as_ref()
            .map(|name| dim(&format!("profile {name}"))),
    );

    // --- where -------------------------------------------------------------
    line.maybe(Group::Where, place(input, dir, snap, glyphs));
    line.maybe(
        Group::Where,
        input
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.name.as_deref())
            .map(|name| dim(&format!("worktree {name}"))),
    );

    // --- context -----------------------------------------------------------
    let used = input
        .context_window
        .as_ref()
        .and_then(ContextWindow::effective_used_percentage);
    line.maybe(Group::Context, context(input, glyphs));

    // --- limits ------------------------------------------------------------
    line.maybe(Group::Limits, rate_limits(input, snap.now, glyphs));
    line.maybe(Group::Limits, cache_warning(input, snap.now));

    // --- work --------------------------------------------------------------
    line.maybe(Group::Work, input.cost.as_ref().and_then(diff_summary));
    line.maybe(
        Group::Work,
        input
            .cost
            .as_ref()
            .and_then(|cost| cost.total_duration_ms)
            .map(|ms| dim(&format!("uptime {}", span(ms / 1000)))),
    );
    // What the session would have cost at API rates. Off unless asked for; see
    // `HudConfig::cost` for why that figure is not the question most people have.
    if snap.show_cost
        && let Some(cost) = input.cost.as_ref().and_then(|cost| cost.total_cost_usd)
        && cost >= 0.01
    {
        line.add(Group::Work, dim(&format!("${cost:.2}")));
    }
    for part in session_parts(input, snap) {
        line.add(Group::Work, part);
    }

    // --- alert -------------------------------------------------------------
    if snap.continuation {
        line.add(Group::Alert, accent("continue", color::GREEN));
    }
    // A single failure is ordinary; a streak is what the user wants to see.
    // Never fall back to another window's session when a non-empty session_id
    // was supplied by the host.
    let active_stats = match input.session_id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => snap.state.session(Some(id)),
        _ => snap.state.latest_session(),
    };
    if let Some(failure) = active_stats.and_then(|s| s.last_failure.as_ref())
        && failure.count > 1
    {
        line.add(
            Group::Alert,
            accent(&format!("{}x {}", failure.count, failure.tool), color::RED),
        );
    }

    let mut rendered = line.render(glyphs, snap.size);

    // Our own name and version, only when nothing else had anything to say.
    //
    // On a normal frame it is width spent on a fact that does not change, and
    // the line has better uses for it. On an empty payload it is the difference
    // between a status line that is quiet and one that looks broken.
    if rendered.is_empty() {
        rendered = dim(&format!("OMH#{}", env!("CARGO_PKG_VERSION")));
    }

    if let Some(used) = used
        && used >= snap.compact_percent
    {
        rendered.push_str(&format!(
            "\n{}{} context {used:.0}% full (threshold {:.0}%) - consider /compact{}",
            color::YELLOW,
            glyphs.warn,
            snap.compact_percent,
            color::RESET
        ));
    }

    rendered
}

/// `oh-my-harness > main > crates/harness-cli`.
///
/// The directory appears only when it is not the project root: inside the root
/// it would repeat the project name, and a segment repeating its neighbour is
/// width spent on nothing. A deep path keeps its last two components, enough to
/// recognise where you are without pushing the rest of the line off the screen.
fn place(
    input: &StatusInput,
    dir: Option<&Path>,
    snap: &Snapshot,
    glyphs: &Glyphs,
) -> Option<String> {
    let mut parts = Vec::new();

    // The path, because "where am I" is a question about the filesystem. The
    // project name alone cannot answer it - and on a checkout whose folder is
    // not named after its repository, as this one's is not, it does not even
    // hint: `oh-my-harness` is the repository, `.claude_plugin_harness` the
    // directory you are standing in.
    if let Some(shown) = path_label(input, dir, snap.path, snap.branch.as_deref()) {
        // The `url` style returns an address that already carries its own
        // colours; anything else is a path, and paths are the accent.
        if snap.path == PathStyle::Url {
            parts.push(shown);
        } else {
            parts.push(accent(&shown, color::CYAN));
        }
    }
    // Where it is on the web, beside where it is on disk.
    //
    // These answer different questions - one is the checkout you are editing,
    // the other is the address you would send somebody - so both belong, and
    // the URL carries the branch and the repository with it. The `url` style
    // shows the address alone, for anyone who does not want both.
    let url = (snap.path != PathStyle::Name)
        .then(|| repo_url(input, dir, snap.branch.as_deref()))
        .flatten();

    match url {
        // Already coloured: the address is dim, the branch inside it is not.
        Some(url) if snap.path != PathStyle::Url => parts.push(url),
        // Nothing to link to - no git remote, or a host we know nothing about -
        // so the branch and repository are said the plain way instead.
        None => {
            if let Some(branch) = &snap.branch {
                parts.push(accent(branch, color::MAGENTA));
            }
            if snap.path != PathStyle::Name
                && let Some(repo) = repo_name(input)
                && Some(repo.as_str())
                    != dir
                        .and_then(|dir| dir.file_name())
                        .map(|n| n.to_string_lossy())
                        .as_deref()
            {
                parts.push(dim(&repo));
            }
        }
        // `url` style: `path_label` already returned the address.
        Some(_) => {}
    }

    (!parts.is_empty()).then(|| parts.join(&format!(" {} ", dim(glyphs.into))))
}

fn strip_dir_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() || path.len() < prefix.len() || !path.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, rest) = path.split_at(prefix.len());
    let matches = if cfg!(windows) {
        head.eq_ignore_ascii_case(prefix)
    } else {
        head == prefix
    };
    (matches && (rest.is_empty() || rest.starts_with('/'))).then_some(rest)
}

/// The working directory, rendered as the style asks.
///
/// `Full` writes the home directory as `~`, which is both shorter and the form
/// a person recognises. `Short` keeps the last two components - enough to know
/// where you are without spending half the line saying it.
fn path_label(
    input: &StatusInput,
    dir: Option<&Path>,
    style: PathStyle,
    branch: Option<&str>,
) -> Option<String> {
    if style == PathStyle::Name {
        return project_name(input, dir);
    }
    if style == PathStyle::Url {
        return repo_url(input, dir, branch).or_else(|| project_name(input, dir));
    }

    let dir = dir?;
    let text = slash(dir);
    let home = std::env::home_dir().map(|home| slash(&home));

    let shown = match home
        .as_deref()
        .and_then(|home| strip_dir_prefix(&text, home))
    {
        Some(rest) => format!("~{rest}"),
        None => text,
    };

    if style == PathStyle::Full {
        return Some(shown);
    }

    let parts: Vec<&str> = shown.split('/').filter(|part| !part.is_empty()).collect();
    Some(match parts.len() {
        0 => shown,
        1..=2 => parts.join("/"),
        _ => format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]),
    })
}

/// The directory's address on its git host, at the branch you are on.
///
/// Every part comes from the payload - `workspace.repo` carries the host, the
/// owner and the name - or from the branch already read for the line, so this
/// is the real URL rather than a guess at one. Hosts other than GitHub and
/// GitLab are not assumed to use `/tree/`: an unknown host gets the repository
/// address without the branch, which is still right, rather than a link shaped
/// like GitHub's that happens to 404.
fn repo_url(input: &StatusInput, dir: Option<&Path>, branch: Option<&str>) -> Option<String> {
    let remote = payload_remote(input).or_else(|| git_remote(dir?))?;
    let Remote { host, owner, name } = remote;

    // Each part marked by what it is, on the same rule as the rest of the line.
    // The repository is identity, so it takes the accent; the branch takes the
    // colour that means branch everywhere else. The owner gets no colour at all
    // - only normal weight against the dim address - because a third colour
    // here would be a third meaning, and the palette has exactly two.
    //
    // Buried in one dim string, the parts you actually read were the hardest to
    // find.
    let address = format!(
        "{}https://{host}/{}{owner}{}/{}{name}{}",
        color::DIM,
        color::RESET,
        color::DIM,
        color::CYAN,
        color::DIM,
    );

    let tree_style = host.contains("github") || host.contains("gitlab");
    let Some(branch) = branch.filter(|_| tree_style) else {
        return Some(format!("{address}{}", color::RESET));
    };

    let inner = inner_path(input)
        .map(|inner| format!("/{inner}"))
        .unwrap_or_default();

    Some(format!(
        "{address}/tree/{}{branch}{}{inner}{}",
        color::MAGENTA,
        color::DIM,
        color::RESET,
    ))
}

/// The remote as Claude Code reports it, when it reports one.
fn payload_remote(input: &StatusInput) -> Option<Remote> {
    let repo = input.workspace.as_ref()?.repo.as_ref()?;
    let host = repo.host.as_deref()?.trim();
    let owner = repo.owner.as_deref()?.trim();
    let name = repo.name.as_deref()?.trim();
    if host.is_empty() || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(Remote {
        host: host.to_string(),
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// The repository name, when Claude Code knows one.
fn repo_name(input: &StatusInput) -> Option<String> {
    input
        .workspace
        .as_ref()?
        .repo
        .as_ref()?
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
}

/// Where the working directory sits inside the project, or `None` at the root.
fn inner_path(input: &StatusInput) -> Option<String> {
    let workspace = input.workspace.as_ref()?;
    let current = slash(Path::new(workspace.current_dir.as_deref()?));
    let root = slash(Path::new(workspace.project_dir.as_deref()?));

    let rest = strip_dir_prefix(current.trim_end_matches('/'), root.trim_end_matches('/'))?;
    let components: Vec<&str> = rest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();

    if components.is_empty() {
        return None;
    }
    let shown = if components.len() > 2 {
        components[components.len() - 2..].join("/")
    } else {
        components.join("/")
    };
    Some(shown)
}

/// The bar, then `588k/1M`, then how much is still free.
///
/// The bar answers "roughly how full" at a glance; the figures answer "how much
/// can I still fit", which a percentage cannot: 41% free of 200k and of 1M are
/// different situations, and the payload knows which one this is.
fn context(input: &StatusInput, glyphs: &Glyphs) -> Option<String> {
    let window = input.context_window.as_ref()?;
    let used_pct = window.effective_used_percentage()?;

    let Some(size) = window.context_window_size.filter(|size| *size > 0) else {
        // No window size: the percentage is all there is, so it is worth saying.
        return Some(gauge(used_pct, glyphs));
    };
    // The bar is labelled `context` for the same reason everything else here
    // is: it is obvious once you know, and the point is not to have to know.
    let bar = format!("{} {}", dim("context"), gauge(used_pct, glyphs));

    let has_explicit_pct = window.used_percentage.is_some_and(|v| v.is_finite())
        || window.remaining_percentage.is_some_and(|v| v.is_finite());
    let used = window
        .current_tokens()
        .or_else(|| {
            (!has_explicit_pct)
                .then(|| window.total_input_tokens.filter(|t| *t > 0 && *t <= size))
                .flatten()
        })
        .unwrap_or_else(|| ((used_pct.clamp(0.0, 100.0) / 100.0) * size as f64).round() as u64)
        .min(size);
    let free = size.saturating_sub(used);

    Some(format!(
        "{bar} {} {} {} {}{} free{}",
        dim(glyphs.sep),
        dim(&format!("{} / {}", tokens(used), tokens(size))),
        dim(glyphs.sep),
        tint(used_pct),
        tokens(free),
        color::RESET,
    ))
}

/// `588k`, `1M`, `999` - short enough to read without counting digits.
fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{}k", count / 1_000),
        _ => {
            let millions = count as f64 / 1_000_000.0;
            if (millions - millions.round()).abs() < 0.05 {
                format!("{}M", millions.round() as u64)
            } else {
                format!("{millions:.1}M")
            }
        }
    }
}

/// `lines changed: +1535 -28` - what this session actually changed.
///
/// The figure that replaced the dollar amount in the default line: it describes
/// the work rather than a price nobody may be paying.
///
/// The noun is not decoration. Green and red around a plus and a minus look
/// like a diff, which is the right guess - but it is still a guess, and the
/// first person to see it asked what the numbers were.
fn diff_summary(cost: &Cost) -> Option<String> {
    let added = cost.total_lines_added.unwrap_or(0);
    let removed = cost.total_lines_removed.unwrap_or(0);
    if added == 0 && removed == 0 {
        return None;
    }
    Some(format!(
        "{} {}+{added}{} {}-{removed}{}",
        dim("lines changed:"),
        color::GREEN,
        color::RESET,
        color::RED,
        color::RESET,
    ))
}

fn normalize_epoch_secs(ts: i64) -> i64 {
    if ts > 10_000_000_000 { ts / 1_000 } else { ts }
}

/// Speaks only when the prompt cache is about to stop helping.
///
/// A warm cache is the normal case, and saying so every frame would be noise.
/// A cache about to expire, or already missing often, is the difference between
/// the next turn being quick and being slow - and it is something you can act
/// on, by sending the next thing now rather than in ten minutes.
fn cache_warning(input: &StatusInput, now: i64) -> Option<String> {
    let cache = input.prompt_cache.as_ref()?;

    if let Some(ratio) = cache.hit_ratio.filter(|r| r.is_finite())
        && ratio < 0.8
    {
        return Some(format!(
            "{}cache hits {:.0}%{}",
            color::YELLOW,
            (ratio * 100.0).clamp(0.0, 100.0),
            color::RESET
        ));
    }

    let expires = normalize_epoch_secs(cache.expires_at?);
    let left = expires.checked_sub(now).filter(|left| *left > 0)?;
    (left <= 300).then(|| {
        format!(
            "{}cache goes cold in {}{}",
            color::YELLOW,
            span(left as u64),
            color::RESET
        )
    })
}

/// One of the two accent colours, applied whole.
fn accent(text: &str, colour: &str) -> String {
    format!("{colour}{text}{}", color::RESET)
}

/// Counts, running agents, last skill and prompt age - from this session only.
///
/// The state file is per project, and figures from a previous session would be
/// a confident wrong number, so nothing is shown unless the ids match.
fn session_parts(input: &StatusInput, snap: &Snapshot) -> Vec<String> {
    let Some(id) = input.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    let Some(stats) = snap.state.session(Some(id)) else {
        return Vec::new();
    };

    let mut parts = Vec::new();

    // Spelled out, and only what happened. `T:6 A:0 S:0` needs decoding and
    // then turns out to have said one thing; two of its three figures were
    // width spent on zero.
    let counted = [
        (stats.tools, "tool"),
        (stats.agents, "agent"),
        (stats.skills, "skill"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, noun)| {
        let plural = if count == 1 { "" } else { "s" };
        format!("{count} {noun}{plural}")
    })
    .collect::<Vec<_>>();
    if !counted.is_empty() {
        parts.push(dim(&counted.join(" ")));
    }

    if !stats.running.is_empty() {
        // The glyph alone said "something is happening" without saying what.
        parts.push(format!(
            "{}{} running {}{}",
            color::YELLOW,
            snap.glyphs.running,
            agent_summary(&stats.running),
            color::RESET
        ));
    }

    if let Some(skill) = &stats.last_skill {
        // Captured events name a skill as "<plugin>:<skill>"; the plugin half is
        // the same for every one of ours and just eats width.
        let short = skill.rsplit(':').next().unwrap_or(skill);
        parts.push(dim(&format!("skill {short}")));
    }

    if let Some(at) = stats.prompt_at
        && snap.now >= at
    {
        parts.push(dim(&format!(
            "last prompt {} ago",
            span((snap.now - at) as u64)
        )));
    }

    parts
}

/// `Explore x2,Plan` - running agents grouped by type, in first-seen order.
fn agent_summary(running: &[RunningAgent]) -> String {
    let mut groups: Vec<(&str, usize)> = Vec::new();
    for agent in running {
        match groups.iter_mut().find(|(kind, _)| *kind == agent.kind) {
            Some(group) => group.1 += 1,
            None => groups.push((agent.kind.as_str(), 1)),
        }
    }

    groups
        .iter()
        .map(|(kind, count)| {
            if *count > 1 {
                format!("{kind} x{count}")
            } else {
                (*kind).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn dim(text: &str) -> String {
    format!("{}{text}{}", color::DIM, color::RESET)
}

fn env_flag(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
}

/// Name of a non-default Claude config directory, the way profiles are usually
/// run. Absent for the default `~/.claude`, which is not worth a label.
fn profile_name() -> Option<String> {
    let dir = std::env::var("CLAUDE_CONFIG_DIR").ok()?;
    let name = Path::new(dir.trim())
        .file_name()?
        .to_string_lossy()
        .to_string();
    (!name.is_empty() && name != ".claude").then_some(name)
}

/// Prefer the human-facing name; fall back to the raw id, never to a guess.
fn model_name(input: &StatusInput) -> Option<String> {
    let model = input.model.as_ref()?;
    model
        .display_name
        .as_deref()
        .or(model.id.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn working_dir(input: &StatusInput) -> Option<PathBuf> {
    input
        .workspace
        .as_ref()
        .and_then(|workspace| {
            workspace
                .current_dir
                .as_deref()
                .or(workspace.project_dir.as_deref())
        })
        .or(input.cwd.as_deref())
        .map(PathBuf::from)
}

/// Repository name when Claude Code knows it, otherwise the folder name.
///
/// The repo name survives an oddly named checkout - this project's folder is
/// `.claude_plugin_harness`, its repository `oh-my-harness`.
fn project_name(input: &StatusInput, dir: Option<&Path>) -> Option<String> {
    input
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.repo.as_ref())
        .and_then(|repo| repo.name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| Some(dir?.file_name()?.to_string_lossy().to_string()))
}

/// A remote, however its URL happened to be written.
#[derive(Debug, PartialEq, Eq)]
struct Remote {
    host: String,
    owner: String,
    name: String,
}

/// Parse the forms git accepts for a remote URL.
///
/// Claude Code reports `workspace.repo` for the checkouts it recognises, and
/// this is the fallback for the ones it does not - which is why it takes every
/// form rather than the one this machine happens to use:
///
/// ```text
/// https://github.com/owner/repo.git     https, with or without the suffix
/// ssh://git@github.com/owner/repo.git   ssh with a scheme
/// git@github.com:owner/repo.git         ssh the scp way, the common one
/// git://github.com/owner/repo.git       the old anonymous protocol
/// ```
///
/// Anything else - a local path, a relative remote - has no web address, and
/// `None` is the right answer rather than a guess at one.
fn parse_remote(url: &str) -> Option<Remote> {
    let url = url.trim();

    // The scp-like form is the only one without `//`, and its separator is a
    // colon rather than a slash: `git@host:owner/repo`.
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        None => url.replacen(':', "/", 1),
    };

    // Credentials, when a URL carries them, are not part of the address.
    let rest = rest
        .rsplit_once('@')
        .map_or(rest.as_str(), |(_, after)| after);

    let mut parts = rest.trim_end_matches('/').split('/');
    let host = parts.next()?.trim();
    let host = host.split(':').next().unwrap_or(host).trim();
    let owner = parts.next()?.trim();
    // Everything left is the repository path; GitLab nests groups, so only the
    // last segment is the repository itself.
    let name = parts.next_back()?.trim().trim_end_matches(".git");

    if host.is_empty() || owner.is_empty() || name.is_empty() || !host.contains('.') {
        return None;
    }

    Some(Remote {
        host: host.to_string(),
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// `origin`'s remote, read from `.git/config` rather than from `git`.
///
/// Same reason as the branch: spawning a process would dominate a render that
/// happens on every frame.
fn git_remote(start: &Path) -> Option<Remote> {
    let git_dir = find_git_dir(start)?;
    // A linked worktree's gitdir may have no config of its own, or a
    // worktree-local config without `[remote "origin"]`; check both.
    for path in [
        git_dir.join("config"),
        git_dir.join("..").join("..").join("config"),
    ] {
        let Ok(config) = fs::read_to_string(path) else {
            continue;
        };
        let mut in_origin = false;
        for line in config.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                in_origin = compact == "[remote\"origin\"]";
                continue;
            }
            if in_origin
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == "url"
                && let Some(remote) = parse_remote(value)
            {
                return Some(remote);
            }
        }
    }
    None
}

/// Current branch, read from the filesystem rather than from `git`.
///
/// Spawning a process would dominate the render budget. `HEAD` holds either
/// `ref: refs/heads/<branch>` or a bare sha when detached.
fn git_branch(start: &Path) -> Option<String> {
    let git_dir = find_git_dir(start)?;
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();

    if let Some(reference) = head.strip_prefix("ref: ") {
        // Branch names may contain slashes (`feature/x`); keep all of it.
        return Some(
            reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_string(),
        );
    }

    // Detached HEAD: a short sha. `get` because HEAD is not guaranteed ASCII.
    head.get(..7).map(|short| format!("@{short}"))
}

/// Walk up for a `.git`, handling the linked-worktree case where it is a file.
fn find_git_dir(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let candidate = ancestor.join(".git");
        match fs::metadata(&candidate) {
            Ok(meta) if meta.is_dir() => return Some(candidate),
            Ok(meta) if meta.is_file() => {
                let contents = fs::read_to_string(&candidate).ok()?;
                let target = PathBuf::from(contents.trim().strip_prefix("gitdir: ")?);
                // Relative since git's worktree.useRelativePaths.
                return Some(if target.is_relative() {
                    ancestor.join(target)
                } else {
                    target
                });
            }
            _ => continue,
        }
    }
    None
}

/// Compact duration: `46m`, `3h46m`, `4d18h`. Two units at most.
fn span(secs: u64) -> String {
    let (days, hours, mins) = (secs / 86_400, (secs / 3600) % 24, (secs / 60) % 60);
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else {
        format!("{mins}m")
    }
}

fn tint(percent: f64) -> &'static str {
    if percent >= DANGER_PERCENT {
        color::RED
    } else if percent >= WARN_PERCENT {
        color::YELLOW
    } else {
        color::GREEN
    }
}

/// A fixed-width bar with percentage that changes color as the window fills.
fn gauge(used: f64, glyphs: &Glyphs) -> String {
    let clamped = if used.is_nan() {
        0.0
    } else {
        used.clamp(0.0, 100.0)
    };
    let filled = (((clamped / 100.0) * BAR_WIDTH as f64).round() as usize).min(BAR_WIDTH);
    let tint = tint(clamped);

    format!(
        "{open}{tint}{full}{dim}{empty}{reset}{close} {tint}{clamped:.0}%{reset}",
        open = glyphs.open,
        close = glyphs.close,
        full = glyphs.full.repeat(filled),
        empty = glyphs.empty.repeat(BAR_WIDTH - filled),
        dim = color::DIM,
        reset = color::RESET,
    )
}

/// Both rate-limit windows with usage and time until reset: `5h 79% 3h46m`.
///
/// Always shown when present - the countdown is the useful part, and it matters
/// most exactly when the percentage still looks harmless.
fn rate_limits(input: &StatusInput, now: i64, glyphs: &Glyphs) -> Option<String> {
    let limits = input.rate_limits.as_ref()?;
    let mut shown = Vec::new();

    for (label, limit) in [("5-hour", &limits.five_hour), ("weekly", &limits.seven_day)] {
        let Some(limit) = limit else {
            continue;
        };
        let Some(used) = limit
            .used_percentage
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0))
        else {
            continue;
        };

        // `(-2h25m)` - the minus says it is counting down, the brackets keep it
        // from reading as another figure in its own right. A bare `2h25m`
        // beside a percentage looks like something that already took that long.
        let reset = limit
            .resets_at
            .map(normalize_epoch_secs)
            .filter(|at| *at > now)
            .map(|at| {
                format!(
                    "{}{} (-{})",
                    color::RESET,
                    color::DIM,
                    span((at - now) as u64)
                )
            })
            .unwrap_or_default();

        shown.push(format!(
            "{label} {}{used:.0}% used{reset}{}",
            tint(used),
            color::RESET
        ));
    }

    (!shown.is_empty()).then(|| shown.join(&format!(" {} ", dim(glyphs.sep))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::store::SessionStats;

    fn plain(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                for next in chars.by_ref() {
                    if next == 'm' {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn snapshot(glyphs: &'static Glyphs) -> Snapshot {
        Snapshot {
            glyphs,
            show_cost: false,
            path: PathStyle::Short,
            size: Size::Medium,
            compact_percent: 80.0,
            state: State::default(),
            continuation: false,
            branch: None,
            profile: None,
            now: 1_000_000,
        }
    }

    #[test]
    fn gauge_is_fixed_width_in_both_glyph_sets() {
        for glyphs in [&UNICODE, &ASCII] {
            for used in [0.0, 12.0, 50.0, 99.0, 100.0] {
                let text = plain(&gauge(used, glyphs));
                let cells = text.matches(glyphs.full).count() + text.matches(glyphs.empty).count();
                assert_eq!(cells, BAR_WIDTH, "width drifted at {used}");
            }
        }
        assert_eq!(plain(&gauge(40.0, &ASCII)), "[####------] 40%");
    }

    /// Out-of-range and non-finite input must not panic or overflow.
    #[test]
    fn gauge_clamps_absurd_values() {
        assert_eq!(plain(&gauge(f64::INFINITY, &ASCII)), "[##########] 100%");
        assert_eq!(plain(&gauge(-40.0, &ASCII)), "[----------] 0%");
        assert_eq!(plain(&gauge(f64::NAN, &ASCII)), "[----------] 0%");
    }

    /// Before the first API response most fields are absent; only the label
    /// remains, and nothing panics.
    #[test]
    fn empty_payload_renders_only_the_label() {
        let line = compose(&StatusInput::default(), None, &snapshot(&UNICODE));
        assert_eq!(plain(&line), format!("OMH#{}", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn model_prefers_display_name_then_id() {
        let named = StatusInput {
            model: Some(Model {
                display_name: Some("Opus".into()),
                id: Some("claude-opus-5".into()),
            }),
            ..Default::default()
        };
        assert_eq!(model_name(&named).as_deref(), Some("Opus"));

        let blank = StatusInput {
            model: Some(Model {
                display_name: Some("  ".into()),
                id: None,
            }),
            ..Default::default()
        };
        assert_eq!(model_name(&blank), None);
    }

    #[test]
    fn span_uses_two_units_at_most() {
        assert_eq!(span(0), "0m");
        assert_eq!(span(46 * 60), "46m");
        assert_eq!(span(3 * 3600 + 46 * 60), "3h46m");
        assert_eq!(span(3600 + 5 * 60), "1h05m");
        assert_eq!(span(4 * 86_400 + 18 * 3600 + 59 * 60), "4d18h");
    }

    /// The groups keep their order and their separators, and an empty group
    /// leaves nothing behind - the failure mode of the old flat list was a
    /// stray separator wherever a fact happened to be missing.
    #[test]
    fn groups_are_ordered_and_empty_ones_vanish() {
        let mut line = Line::new();
        line.add(Group::Work, "work");
        line.add(Group::Who, "who");
        line.add(Group::Who, "also-who");

        // One row: every group on the same line, in order.
        assert_eq!(
            plain(&line.render(&ASCII, Size::Medium)),
            "who - also-who  | work"
        );
        // Where the rows break is the terminal's business, and is tested
        // against `flow` directly; here the point is that the groups keep their
        // order and an empty one leaves no stray separator behind.
        assert_eq!(
            plain(&line.render(&ASCII, Size::Huge)).replace('\n', "  | "),
            "who - also-who  | work"
        );
    }

    /// A window size turns a percentage into an amount, which is the thing you
    /// actually decide on: 41% free of 1M and of 200k are different situations.
    #[test]
    fn context_says_how_much_room_is_left_when_it_can() {
        let input = StatusInput {
            context_window: Some(ContextWindow {
                used_percentage: Some(59.0),
                context_window_size: Some(1_000_000),
                current_usage: Some(CurrentUsage {
                    input_tokens: Some(500_000),
                    output_tokens: Some(9_000),
                    cache_creation_input_tokens: Some(30_000),
                    cache_read_input_tokens: Some(50_000),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let shown = plain(&context(&input, &ASCII).expect("a window was given"));
        assert_eq!(shown, "context [######----] 59% - 589k / 1M - 411k free");
    }

    #[test]
    fn cumulative_total_input_tokens_does_not_corrupt_free_context() {
        // `total_input_tokens` accumulates across the entire session and can
        // easily exceed `context_window_size` after multiple turns or `/compact`.
        // Current window occupancy must come from `current_usage` or `used_percentage`,
        // never `total_input_tokens`.
        let input = StatusInput {
            context_window: Some(ContextWindow {
                used_percentage: Some(25.0),
                remaining_percentage: Some(75.0),
                context_window_size: Some(1_000_000),
                current_usage: None,
                total_input_tokens: Some(4_500_000),
            }),
            ..Default::default()
        };
        let shown = plain(&context(&input, &ASCII).expect("a window was given"));
        assert_eq!(shown, "context [###-------] 25% - 250k / 1M - 750k free");
    }

    /// Without a size there is nothing to count, so the percentage stays.
    #[test]
    fn context_falls_back_to_the_percentage_alone() {
        let input = StatusInput {
            context_window: Some(ContextWindow {
                used_percentage: Some(59.0),
                context_window_size: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let shown = plain(&context(&input, &ASCII).expect("a percentage was given"));
        assert_eq!(shown, "[######----] 59%");
    }

    /// Every part of the URL comes from the payload, so it is the real address.
    #[test]
    fn the_url_is_built_from_what_the_payload_reports() {
        let input = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj/crates/harness-cli".into()),
                project_dir: Some("/w/proj".into()),
                repo: Some(Repo {
                    name: Some("oh-my-harness".into()),
                    host: Some("github.com".into()),
                    owner: Some("ssoj13".into()),
                }),
            }),
            ..Default::default()
        };
        let url = repo_url(&input, None, Some("main")).expect("a repository");
        assert_eq!(
            plain(&url),
            "https://github.com/ssoj13/oh-my-harness/tree/main/crates/harness-cli"
        );
        // The branch keeps the colour that means "branch" everywhere else: in a
        // dim address it is the one part you actually read.
        assert!(
            url.contains(&format!("{}main", color::MAGENTA)),
            "the branch is not tinted: {url:?}"
        );
    }

    /// Both belong: the checkout you are editing and the address you would send
    /// somebody are different answers to different questions.
    #[test]
    fn the_path_and_the_url_are_shown_together() {
        let input = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj".into()),
                project_dir: Some("/w/proj".into()),
                repo: Some(Repo {
                    name: Some("oh-my-harness".into()),
                    host: Some("github.com".into()),
                    owner: Some("ssoj13".into()),
                }),
            }),
            ..Default::default()
        };
        let mut snap = snapshot(&ASCII);
        snap.branch = Some("main".into());
        snap.path = PathStyle::Full;

        let shown =
            plain(&place(&input, Some(Path::new("/w/proj")), &snap, &ASCII).expect("a place"));
        assert!(shown.contains("/w/proj"), "{shown}");
        assert!(
            shown.contains("https://github.com/ssoj13/oh-my-harness/tree/main"),
            "{shown}"
        );
        // The branch is inside the URL, so it is not repeated beside it.
        assert_eq!(shown.matches("main").count(), 1, "{shown}");
    }

    /// Without a remote there is no address, so the branch is said plainly.
    #[test]
    fn without_a_remote_the_branch_is_named_on_its_own() {
        let input = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj".into()),
                project_dir: Some("/w/proj".into()),
                repo: None,
            }),
            ..Default::default()
        };
        let mut snap = snapshot(&ASCII);
        snap.branch = Some("main".into());
        snap.path = PathStyle::Full;

        let shown =
            plain(&place(&input, Some(Path::new("/w/proj")), &snap, &ASCII).expect("a place"));
        assert!(shown.contains("main"), "{shown}");
        assert!(!shown.contains("http"), "{shown}");
    }

    /// An unknown host gets the repository address without a branch path: a
    /// link shaped like GitHub's that happens to 404 is worse than a shorter
    /// one that works.
    #[test]
    fn an_unknown_host_is_not_assumed_to_use_tree() {
        let input = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj".into()),
                project_dir: Some("/w/proj".into()),
                repo: Some(Repo {
                    name: Some("thing".into()),
                    host: Some("git.example.internal".into()),
                    owner: Some("team".into()),
                }),
            }),
            ..Default::default()
        };
        assert_eq!(
            plain(&repo_url(&input, None, Some("main")).expect("a repository")),
            "https://git.example.internal/team/thing"
        );
    }

    /// No repository, no URL - and the caller falls back rather than inventing.
    #[test]
    fn every_kind_of_remote_url_is_understood() {
        let expected = Remote {
            host: "github.com".into(),
            owner: "ssoj13".into(),
            name: "oh-my-harness".into(),
        };

        for url in [
            "https://github.com/ssoj13/oh-my-harness.git",
            "https://github.com/ssoj13/oh-my-harness",
            "http://github.com/ssoj13/oh-my-harness.git",
            "ssh://git@github.com/ssoj13/oh-my-harness.git",
            "git@github.com:ssoj13/oh-my-harness.git",
            "git@github.com:ssoj13/oh-my-harness",
            "git://github.com/ssoj13/oh-my-harness.git",
            "https://user:token@github.com/ssoj13/oh-my-harness.git",
            "  https://github.com/ssoj13/oh-my-harness.git/  ",
        ] {
            assert_eq!(parse_remote(url).as_ref(), Some(&expected), "{url}");
        }
    }

    /// A nested GitLab group keeps the repository, not the middle of the path.
    #[test]
    fn a_nested_group_still_names_the_repository() {
        let parsed = parse_remote("git@gitlab.com:team/sub/thing.git").expect("parsed");
        assert_eq!(parsed.owner, "team");
        assert_eq!(parsed.name, "thing");
    }

    /// A remote with no web address gets `None`, not a guess at one.
    #[test]
    fn a_remote_that_is_not_a_web_address_is_refused() {
        for url in ["/srv/git/thing.git", "../sibling", ""] {
            assert_eq!(parse_remote(url), None, "{url}");
        }
    }

    /// Every form git accepts, because the fallback exists for the checkouts
    /// the host did not recognise - and those are the unusual ones.
    #[test]
    fn without_a_repository_there_is_no_url() {
        assert_eq!(repo_url(&StatusInput::default(), None, Some("main")), None);
    }

    /// Small keeps only what you cannot work without; huge spreads the same
    /// groups over three rows. The groups themselves never change.
    #[test]
    fn size_changes_the_layout_not_the_content() {
        let mut line = Line::new();
        line.add(Group::Who, "who");
        line.add(Group::Context, "ctx");
        line.add(Group::Work, "work");

        assert_eq!(plain(&line.render(&ASCII, Size::Small)), "ctx");
        assert_eq!(
            plain(&line.render(&ASCII, Size::Medium)),
            "who  | ctx  | work"
        );
        // Huge shows the same three groups; how many rows they take is the
        // terminal's business, and `flow` is what decides it.
        let huge = plain(&line.render(&ASCII, Size::Huge));
        for group in ["who", "ctx", "work"] {
            assert!(huge.contains(group), "{huge}");
        }
    }

    /// Width is the hard constraint: a group that will not fit starts a row.
    #[test]
    fn a_group_that_does_not_fit_starts_a_new_row() {
        let groups = vec!["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()];

        assert_eq!(flow(&groups, " | ", 100), "aaaa | bbbb | cccc");
        assert_eq!(flow(&groups, " | ", 12), "aaaa | bbbb\ncccc");
        assert_eq!(flow(&groups, " | ", 4), "aaaa\nbbbb\ncccc");
    }

    /// Which groups share a row is meaning, not arithmetic: identity on one,
    /// the measurements on the next. Spreading them evenly instead put the
    /// context gauge back beside the path, which is what the split was for.
    #[test]
    fn the_rows_are_grouped_by_what_they_mean() {
        use Group::{Context, Limits, Where, Who};

        let large = Line::rows(Size::Large);
        assert!(
            large[0].contains(&Who) && large[0].contains(&Where),
            "identity first"
        );
        assert!(
            large[1].contains(&Context),
            "the gauge is not beside the path"
        );

        let huge = Line::rows(Size::Huge);
        assert!(huge[1].contains(&Context) && huge[1].contains(&Limits));
    }

    #[test]
    fn no_groups_render_to_nothing() {
        assert_eq!(flow(&[], " | ", 100), "");
    }

    /// Colour codes are consumed by the terminal, not drawn, so counting them
    /// would make every measurement wrong - and the more informative the row,
    /// the wronger it would be.
    #[test]
    fn width_ignores_the_colour_codes() {
        assert_eq!(visible_width("plain"), 5);
        assert_eq!(visible_width(&dim("plain")), 5);
        assert_eq!(visible_width(&accent("plain", color::RED)), 5);
    }

    #[test]
    fn token_counts_are_short_enough_to_read() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_000), "1k");
        assert_eq!(tokens(589_042), "589k");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_500_000), "1.5M");
        // 1.04M rounds to a whole million and drops the decimal; the threshold
        // is there so "1.0M" never appears.
        assert_eq!(tokens(1_040_000), "1M");
    }

    /// The directory is shown when it is not the project root, and not when it
    /// is - where it would only repeat the project name beside it.
    #[test]
    fn the_directory_appears_only_when_it_adds_something() {
        let at_root = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj".into()),
                project_dir: Some("/w/proj".into()),
                repo: None,
            }),
            ..Default::default()
        };
        assert_eq!(inner_path(&at_root), None);

        let inside = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj/crates/harness-cli".into()),
                project_dir: Some("/w/proj".into()),
                repo: None,
            }),
            ..Default::default()
        };
        assert_eq!(inner_path(&inside).as_deref(), Some("crates/harness-cli"));

        // A deep path keeps its tail: enough to place you, not enough to push
        // the rest of the line off the screen.
        let deep = StatusInput {
            workspace: Some(Workspace {
                current_dir: Some("/w/proj/a/b/c/d".into()),
                project_dir: Some("/w/proj".into()),
                repo: None,
            }),
            ..Default::default()
        };
        assert_eq!(inner_path(&deep).as_deref(), Some("c/d"));
    }

    /// The default line describes the work, not a price that may be nobody's.
    #[test]
    fn cost_is_absent_unless_asked_for() {
        let input = StatusInput {
            cost: Some(Cost {
                total_cost_usd: Some(299.32),
                total_duration_ms: None,
                total_lines_added: Some(1535),
                total_lines_removed: Some(28),
            }),
            ..Default::default()
        };

        let quiet = plain(&compose(&input, None, &snapshot(&ASCII)));
        assert!(quiet.contains("+1535 -28"), "{quiet}");
        assert!(!quiet.contains("299"), "{quiet}");

        let mut snap = snapshot(&ASCII);
        snap.show_cost = true;
        let loud = plain(&compose(&input, None, &snap));
        assert!(loud.contains("$299.32"), "{loud}");
    }

    /// A healthy cache says nothing; one about to go cold says so while there
    /// is still time to do something about it.
    #[test]
    fn the_cache_speaks_only_when_it_is_about_to_stop_helping() {
        let now = 1_000_000;

        let healthy = StatusInput {
            prompt_cache: Some(PromptCache {
                hit_ratio: Some(0.98),
                expires_at: Some(now + 3_600),
            }),
            ..Default::default()
        };
        assert_eq!(cache_warning(&healthy, now), None);

        let cooling = StatusInput {
            prompt_cache: Some(PromptCache {
                hit_ratio: Some(0.98),
                expires_at: Some(now + 120),
            }),
            ..Default::default()
        };
        assert!(
            plain(&cache_warning(&cooling, now).expect("about to expire")).contains("goes cold")
        );

        let missing = StatusInput {
            prompt_cache: Some(PromptCache {
                hit_ratio: Some(0.4),
                expires_at: Some(now + 3_600),
            }),
            ..Default::default()
        };
        assert_eq!(
            plain(&cache_warning(&missing, now).expect("missing often")),
            "cache hits 40%"
        );
    }

    #[test]
    fn rate_limits_show_usage_and_countdown() {
        let now = 1_000_000;
        let input = StatusInput {
            rate_limits: Some(RateLimits {
                five_hour: Some(Limit {
                    used_percentage: Some(79.0),
                    resets_at: Some(now + 3 * 3600 + 46 * 60),
                }),
                seven_day: Some(Limit {
                    used_percentage: Some(9.0),
                    resets_at: Some(now + 4 * 86_400 + 18 * 3600),
                }),
            }),
            ..Default::default()
        };
        assert_eq!(
            plain(&rate_limits(&input, now, &ASCII).unwrap()),
            "5-hour 79% used (-3h46m) - weekly 9% used (-4d18h)"
        );
    }

    /// A reset time in the past is stale data, not a negative countdown.
    #[test]
    fn past_reset_is_not_shown() {
        let input = StatusInput {
            rate_limits: Some(RateLimits {
                five_hour: Some(Limit {
                    used_percentage: Some(10.0),
                    resets_at: Some(5),
                }),
                seven_day: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            plain(&rate_limits(&input, 100, &ASCII).unwrap()),
            "5-hour 10% used"
        );
    }

    #[test]
    fn repo_name_wins_over_folder_name() {
        let input = StatusInput {
            workspace: Some(Workspace {
                repo: Some(Repo {
                    name: Some("oh-my-harness".into()),
                    host: None,
                    owner: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = Path::new("C:/src/.claude_plugin_harness");
        assert_eq!(
            project_name(&input, Some(dir)).as_deref(),
            Some("oh-my-harness")
        );
        assert_eq!(
            project_name(&StatusInput::default(), Some(dir)).as_deref(),
            Some(".claude_plugin_harness")
        );
    }

    #[test]
    fn running_agents_group_by_type_in_first_seen_order() {
        let running = [
            RunningAgent {
                id: "1".into(),
                kind: "Explore".into(),
            },
            RunningAgent {
                id: "2".into(),
                kind: "Plan".into(),
            },
            RunningAgent {
                id: "3".into(),
                kind: "Explore".into(),
            },
        ];
        assert_eq!(agent_summary(&running), "Explore x2,Plan");
    }

    /// Session figures appear for the matching session and vanish for any other.
    #[test]
    fn session_parts_require_a_matching_session() {
        let mut snap = snapshot(&ASCII);
        *snap.state.session_mut(Some("s1")) = SessionStats {
            id: "s1".into(),
            tools: 199,
            agents: 3,
            skills: 2,
            last_skill: Some("oh-my-harness:plan".into()),
            prompt_at: Some(snap.now - 240),
            running: vec![RunningAgent {
                id: "a".into(),
                kind: "Explore".into(),
            }],
            ..SessionStats::default()
        };

        let mine = StatusInput {
            session_id: Some("s1".into()),
            ..Default::default()
        };
        let text = plain(&session_parts(&mine, &snap).join(" | "));
        assert_eq!(
            text,
            "199 tools 3 agents 2 skills | > running Explore | skill plan | last prompt 4m ago"
        );

        let other = StatusInput {
            session_id: Some("s2".into()),
            ..Default::default()
        };
        assert!(session_parts(&other, &snap).is_empty());
    }

    #[test]
    fn full_context_adds_a_compaction_line() {
        let input = StatusInput {
            context_window: Some(ContextWindow {
                context_window_size: None,
                used_percentage: Some(83.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let line = plain(&compose(&input, None, &snapshot(&ASCII)));
        let mut lines = line.lines();
        assert!(lines.next().unwrap().contains("[########--] 83%"));
        assert_eq!(
            lines.next(),
            Some("! context 83% full (threshold 80%) - consider /compact")
        );
    }

    #[test]
    fn custom_compact_percent_triggers_early_in_active_mode() {
        let input = StatusInput {
            context_window: Some(ContextWindow {
                context_window_size: None,
                used_percentage: Some(45.0),
                ..Default::default()
            }),
            ..Default::default()
        };

        // At default 80%, 45% does not warn.
        let normal = plain(&compose(&input, None, &snapshot(&ASCII)));
        assert!(!normal.contains("consider /compact"), "{normal}");

        // At active-mode 42%, 45% warns with the active threshold.
        let mut active_snap = snapshot(&ASCII);
        active_snap.compact_percent = 42.0;
        let active = plain(&compose(&input, None, &active_snap));
        assert!(
            active.contains("! context 45% full (threshold 42%) - consider /compact"),
            "{active}"
        );
    }

    /// This repository is a git checkout, so the branch must resolve here.
    #[test]
    fn git_branch_reads_head_without_spawning_git() {
        let here = std::env::current_dir().expect("cwd");
        assert!(git_branch(&here).is_some());
    }

    #[test]
    fn flexible_deserialization_accepts_scalar_and_float_payload_shapes() {
        let raw = r#"{
            "model": "claude-sonnet-4-6",
            "effort": "high",
            "thinking": true,
            "worktree": "feat-hud",
            "cost": { "total_duration_ms": 12500.7, "total_lines_added": 42.0 },
            "context_window": { "used_percentage": 35.0, "context_window_size": 200000.0 },
            "rate_limits": { "five_hour": { "used_percentage": 50.0, "resets_at": 1741234567000.0 } }
        }"#;
        let parsed: StatusInput = serde_json::from_str(raw).expect("flexible payload parses");
        assert_eq!(model_name(&parsed).as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(
            parsed.effort.as_ref().and_then(|e| e.level.as_deref()),
            Some("high")
        );
        assert_eq!(parsed.thinking.as_ref().and_then(|t| t.enabled), Some(true));
        assert_eq!(
            parsed.worktree.as_ref().and_then(|w| w.name.as_deref()),
            Some("feat-hud")
        );
        assert_eq!(
            parsed.cost.as_ref().and_then(|c| c.total_duration_ms),
            Some(12501)
        );
    }

    #[test]
    fn strip_dir_prefix_enforces_path_boundaries_and_ssh_ports_parse() {
        assert_eq!(strip_dir_prefix("/Users/alice", "/Users/al"), None);
        assert_eq!(
            strip_dir_prefix("/Users/alice/proj", "/Users/alice"),
            Some("/proj")
        );
        let parsed =
            parse_remote("ssh://git@github.com:2222/ssoj13/oh-my-harness.git").expect("ssh port");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.owner, "ssoj13");
        assert_eq!(parsed.name, "oh-my-harness");
    }

    #[test]
    fn render_does_not_create_omh_dir_in_uninitialized_project() {
        let dir = std::env::temp_dir().join(format!("omh-hud-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let input = StatusInput {
            session_id: Some("s1".into()),
            cwd: Some(dir.display().to_string()),
            context_window: Some(ContextWindow {
                used_percentage: Some(55.0),
                ..Default::default()
            }),
            ..Default::default()
        };

        let state_dir = paths::state_dir_for(&dir);
        let _ = fs::remove_dir_all(&state_dir);

        let rendered = render(&input);
        assert!(!rendered.is_empty());
        assert!(
            !state_dir.exists(),
            "globally installed HUD must not create .omh/ in an uninitialized project"
        );

        // Once a hook or tool has initialized `state_dir`, HUD persists `last_context_percent`.
        fs::create_dir_all(&state_dir).unwrap();
        let _ = render(&input);
        assert_eq!(
            State::load(&state_dir)
                .session(input.session_id.as_deref())
                .and_then(|s| s.last_context_percent),
            Some(55.0)
        );

        let _ = fs::remove_dir_all(&state_dir);
        let _ = fs::remove_dir_all(&dir);
    }
}
