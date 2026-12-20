//! Stdio MCP server (`omh mcp`) exposing 34 project-runtime tools over `rmcp`.
//!
//! Skills cannot invoke the `omh` binary directly because plugin `bin/` paths
//! are absent from the Bash tool's `PATH` and `CLAUDE_PLUGIN_ROOT` is exported
//! only to hook processes. Every runtime capability a skill or agent needs —
//! unified pre-flight guard checks (`guard_check`), multi-agent TTL file leases
//! (`lease_*`), durable project notes (`note_append`, `recent_files`), workflow
//! mode state (`state_*`), `mem-rs` project memory with read-only federation
//! into `filesystem-mcp-rs` (`memory_*`), multi-story goals (`ultragoal_*`),
//! git worktrees (`teleport`, `worktree_*`), zellij sessions (`session_*`),
//! multi-model advisor routing (`ask`), Wikipedia lookup (`wiki_*`), outbound
//! notifications (`notify`), HUD sizing (`hud_size`), and installation health
//! (`status`, `doctor`) — is served here over one implementation in
//! [`harness_core`].
//!
//! All project-scoped tools accept `working_directory` so GUI hosts
//! (Antigravity, Cursor, VS Code, Windsurf) that spawn MCP servers from their
//! application folder resolve `.omh/` against the active workspace. Nothing is
//! written to `stdout` outside JSON-RPC frames.

use std::path::{Path, PathBuf};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::transport::stdio;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use harness_core::store::{Config, State, append_note};
use harness_core::{leases, memory, modes, notify, paths, session, ultragoal, worktree};

use crate::{ask, doctor, wiki};
use mem_rs::{
    MemoryItemInput, MemoryItemType, PutRequest, SearchRequest, SqliteMemoryStore, Visibility,
};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WikiSearchArgs {
    /// What to look for.
    pub query: String,
    /// Wikipedia language edition. Defaults to `en`.
    pub lang: Option<String>,
    /// Most results to return. Defaults to 5.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WikiReadArgs {
    /// Exact article title, as returned by `wiki_search`.
    pub title: String,
    /// Wikipedia language edition. Defaults to `en`.
    pub lang: Option<String>,
    /// Read the whole article instead of just the lead section.
    pub full: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemorySaveArgs {
    /// What kind of record this is.
    pub item_type: MemoryKind,
    /// One line naming it, for scanning a list of results.
    pub title: String,
    /// The record itself, in prose.
    pub text: String,
    /// Tags to find it by later.
    #[serde(default)]
    pub tags: Vec<String>,
    /// How far it travels. Defaults to the whole project.
    pub visibility: Option<MemoryScope>,
    /// Session this belongs to, required for session-scoped records.
    pub session_id: Option<String>,
    /// Project directory. Defaults to the one the server was started in.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemoryForgetArgs {
    /// Record ids to forget, as returned by `memory_search` or `memory_review`.
    pub ids: Vec<String>,
    /// Include this session's own records when resolving ids to forget.
    pub session_id: Option<String>,
    /// Project directory. Defaults to the one the server was started in.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemoryReviewArgs {
    /// Days without an update after which a record counts as stale. Default 90.
    pub stale_days: Option<i64>,
    /// Include this session's own records alongside workspace records.
    pub session_id: Option<String>,
    /// Project directory. Defaults to the one the server was started in.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MemorySearchArgs {
    /// Words to look for in titles, text and tags.
    pub query: String,
    /// Narrow to these kinds.
    #[serde(default)]
    pub item_types: Vec<MemoryKind>,
    /// Narrow to records carrying all of these tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Most records to return. Defaults to 20.
    pub limit: Option<usize>,
    /// Include this session's own records alongside the project's.
    pub session_id: Option<String>,
    /// Project directory. Defaults to the one the server was started in.
    pub working_directory: Option<String>,
}

/// The record kinds, spelled for a caller rather than for the store.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Something that is true about this project.
    Fact,
    /// A choice that was made, and why.
    Decision,
    /// Something that happened: an incident, an attempt, an outcome.
    Episode,
    /// Work to be done.
    Task,
    /// A pointer to something produced.
    Artifact,
    /// A condensed account of several other records.
    Summary,
}

impl From<MemoryKind> for MemoryItemType {
    fn from(kind: MemoryKind) -> Self {
        match kind {
            MemoryKind::Fact => MemoryItemType::Fact,
            MemoryKind::Decision => MemoryItemType::Decision,
            MemoryKind::Episode => MemoryItemType::Episode,
            MemoryKind::Task => MemoryItemType::Task,
            MemoryKind::Artifact => MemoryItemType::Artifact,
            MemoryKind::Summary => MemoryItemType::Summary,
        }
    }
}

/// How far a record travels.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    /// This session only. Gone once it ends.
    Session,
    /// One topic within the project.
    Topic,
    /// The whole project, and every future session in it. The default.
    Workspace,
}

impl From<MemoryScope> for Visibility {
    fn from(scope: MemoryScope) -> Self {
        match scope {
            MemoryScope::Session => Visibility::Session,
            MemoryScope::Topic => Visibility::Topic,
            MemoryScope::Workspace => Visibility::Workspace,
        }
    }
}

/// Arguments shared by the `state_*` tools.
///
/// Every argument in this API is snake_case.
///
/// `workingDirectory` used to be the one exception, inherited from
/// oh-my-claudecode's TypeScript schema and justified here by the claim that the
/// ported skills already spelled it that way. They did not - a search found the
/// name only in one line of prose, never in a tool call - so the exception was
/// costing the inconsistency and buying nothing.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StateArgs {
    /// Mode to act on, e.g. `ralph`, `team`, `deep-interview`.
    pub mode: String,
    /// Project directory. Defaults to the one the server was started in.
    pub working_directory: Option<String>,
    /// This session: its own state plus the shared file, which is exactly what
    /// its Stop hook continues. Omitted, reads and clears cover every session.
    pub session_id: Option<String>,
}

/// Arguments for `hud_size`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HudSizeArgs {
    /// `small`, `medium`, `large`, `huge`, or omitted to cycle to the next.
    pub size: Option<String>,
    /// Optional context compaction warning threshold percentage for normal sessions (default: 80).
    pub compact_percent: Option<f64>,
    /// Optional context compaction warning threshold percentage when an autonomous mode is active (default: 42).
    pub active_compact_percent: Option<f64>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StateWriteArgs {
    pub mode: String,
    /// Whether the mode is currently running.
    pub active: Option<bool>,
    pub iteration: Option<i64>,
    pub max_iterations: Option<i64>,
    pub current_phase: Option<String>,
    pub task_description: Option<String>,
    pub plan_path: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub error: Option<String>,
    /// Extra fields. The named parameters above win on a clash.
    pub state: Option<Map<String, Value>>,
    pub working_directory: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StateListArgs {
    pub working_directory: Option<String>,
    pub session_id: Option<String>,
    /// List across every session rather than just `session_id` and the shared file.
    pub all: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StateStatusArgs {
    /// One mode, or every mode when omitted.
    pub mode: Option<String>,
    pub working_directory: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct GuardCheckArgs {
    /// Shell command line to test against the active guards.
    #[serde(default)]
    pub command: String,
    /// Optional tool name to test against forbidden-tool guards (e.g. `extract_symbols`).
    pub tool: Option<String>,
    /// Optional target file path to test against file guards, leases, and immutable pinned files.
    pub path: Option<String>,
    /// Optional file content / edit snippet to test against file content guards.
    pub content: Option<String>,
    /// Optional session id for session-scoped lease and broad-test streak evaluation.
    pub session_id: Option<String>,
    /// Project directory whose `.omh/config.json` guards apply. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LeaseClaimArgs {
    /// Workspace-relative or absolute file paths, directories, or globs to claim.
    pub paths: Vec<String>,
    /// Session / conversation ID claiming the lease (or `"user"` for a permanent user lock).
    pub owner: String,
    /// Optional TTL in seconds (`0` = permanent; defaults to 1800s for agent sessions, permanent for `"user"`).
    pub ttl_secs: Option<u64>,
    /// Optional human-readable task note shown when another session collides with this lease.
    pub note: Option<String>,
    /// Project directory whose `.omh/leases.json` holds the lease.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LeaseReleaseArgs {
    /// Owner whose lease(s) should be released (`session_id` or `"user"`).
    pub owner: Option<String>,
    /// Specific paths to release; omit to release all paths held by `owner`.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Force-release matching paths even if owned by another session.
    pub force: Option<bool>,
    /// Project directory whose `.omh/leases.json` holds the lease.
    pub working_directory: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct LeaseListArgs {
    /// Project directory whose `.omh/leases.json` is inspected.
    pub working_directory: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct StatusArgs {
    /// Scope to inspect: `"user"` (default) or `"project"`.
    pub scope: Option<String>,
    /// Project directory when `scope` is `"project"`. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NoteArgs {
    /// Text to append, as a single bullet.
    pub text: String,
    /// Project directory whose `.omh/notes.md` receives the note. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RecentFilesArgs {
    /// Project directory whose `.omh/state.json` is read. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DoctorArgs {
    /// Project to diagnose. Defaults to the one this server started in.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AskArgs {
    /// Which CLI to ask.
    pub provider: AskProvider,
    /// The question, in full. The provider gets no other context.
    pub prompt: String,
    /// Role to put the provider in, prefixed to the prompt.
    pub role: Option<String>,
    /// Optional model tier or ID to pass via `--model` (e.g. `gemini-4-neon-high`).
    pub model: Option<String>,
    /// Strip `//` and `/* */` code comments and apply zero-trust review framing.
    pub strip_comments: Option<bool>,
    /// Project whose `.omh/` holds the config and receives the transcript.
    pub working_directory: Option<String>,
}

/// The provider CLIs, spelled for a caller.
///
/// A separate enum from [`ask::Provider`] because that one derives
/// `clap::ValueEnum` for argv and this one needs `JsonSchema` for the tool
/// schema; [`AskProvider::into_provider`] is the single crossing point.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AskProvider {
    Claude,
    Codex,
    Gemini,
    Antigravity,
    Grok,
    Cursor,
}

impl AskProvider {
    fn into_provider(self) -> ask::Provider {
        match self {
            AskProvider::Claude => ask::Provider::Claude,
            AskProvider::Codex => ask::Provider::Codex,
            AskProvider::Gemini => ask::Provider::Gemini,
            AskProvider::Antigravity => ask::Provider::Antigravity,
            AskProvider::Grok => ask::Provider::Grok,
            AskProvider::Cursor => ask::Provider::Cursor,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalCreateArgs {
    /// The objective in one line. Do not paste the story list in here.
    pub brief: String,
    /// The stories in order, each `Title::Objective`.
    pub goals: Vec<String>,
    /// Whether one `/goal` covers the run, or each story gets its own.
    pub claude_goal_mode: Option<UltragoalMode>,
    /// Isolate this plan so concurrent sessions do not share one file.
    pub plan_id: Option<String>,
    /// Optional verification command run before story/mode completion.
    pub verify_command: Option<String>,
    /// Optional context compaction warning threshold percentage for this plan.
    pub compact_percent: Option<f64>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum UltragoalMode {
    Aggregate,
    PerStory,
}

impl From<UltragoalMode> for ultragoal::GoalMode {
    fn from(value: UltragoalMode) -> Self {
        match value {
            UltragoalMode::Aggregate => ultragoal::GoalMode::Aggregate,
            UltragoalMode::PerStory => ultragoal::GoalMode::PerStory,
        }
    }
}

/// The outcomes a caller may record.
///
/// `pending` is absent deliberately: a story is never un-started, and offering
/// it would invite erasing an attempt count that is there to show how hard the
/// story turned out to be.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum UltragoalStatus {
    Complete,
    Failed,
    InProgress,
    ReviewBlocked,
}

impl From<UltragoalStatus> for ultragoal::Status {
    fn from(value: UltragoalStatus) -> Self {
        match value {
            UltragoalStatus::Complete => ultragoal::Status::Complete,
            UltragoalStatus::Failed => ultragoal::Status::Failed,
            UltragoalStatus::InProgress => ultragoal::Status::InProgress,
            UltragoalStatus::ReviewBlocked => ultragoal::Status::ReviewBlocked,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalStartArgs {
    /// Target exactly this story instead of carrying on with the run.
    pub goal_id: Option<String>,
    /// Allow restarting a story that previously failed.
    pub retry_failed: Option<bool>,
    pub plan_id: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalCheckpointArgs {
    pub goal_id: String,
    pub status: UltragoalStatus,
    /// What proves it: tests run, files changed, a PR.
    pub evidence: Option<String>,
    /// The final story's gate results. Needs `aiSlopCleaner`, `verification`
    /// and `codeReview`.
    pub quality_gate: Option<Value>,
    /// A snapshot of the active `/goal`, recorded in the ledger.
    pub claude_goal: Option<Value>,
    pub plan_id: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalBlockersArgs {
    /// The story that failed review.
    pub goal_id: String,
    /// Title for the follow-up story.
    pub title: String,
    /// What the follow-up story must achieve.
    pub objective: String,
    /// The findings themselves.
    pub evidence: Option<String>,
    pub claude_goal: Option<Value>,
    pub plan_id: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalStatusArgs {
    pub plan_id: Option<String>,
    /// Include the event ledger alongside the plan.
    pub include_ledger: Option<bool>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UltragoalPlansArgs {
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TeleportArgs {
    /// `#123`, `owner/repo#123`, a GitHub issue or pull URL, or a feature name.
    pub reference: String,
    /// Treat a bare `#123` as a pull request. A URL says which it is already.
    pub pull_request: Option<bool>,
    /// Where worktrees live. Defaults to `~/Workspace/harness-worktrees`.
    pub root: Option<String>,
    /// Branch to start from. Defaults to the remote's default branch.
    pub base: Option<String>,
    /// Repository to act on. Defaults to the one this server started in.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorktreeListArgs {
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorktreeRemoveArgs {
    /// Branch name, such as `issue/my-repo-123`, or a path.
    pub target: String,
    /// Remove it even with uncommitted work in it.
    pub force: Option<bool>,
    pub root: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NotifyArgs {
    /// The message headline.
    pub title: String,
    /// Detail below the headline.
    pub text: Option<String>,
    /// Which event this is. Defaults to `manual`, which always sends.
    pub event: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionRunArgs {
    /// Session to start the worker in. Created if it does not exist.
    pub session: String,
    /// The command and its arguments, e.g. `["claude", "--model", "opus"]`.
    pub command: Vec<String>,
    /// Label for the pane, so a listing says which worker is which.
    pub pane: Option<String>,
    /// Directory to start the command in - a worktree, usually.
    pub cwd: Option<String>,
    /// Project directory used to namespace the zellij session. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionListArgs {
    /// Project directory whose zellij sessions are listed. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionNameArgs {
    pub session: String,
    /// Also remove the session's saved state.
    pub delete: Option<bool>,
    /// Project directory used to namespace the zellij session. Defaults to the server's startup project.
    pub working_directory: Option<String>,
}

/// Server bound to one project's `.omh/` directory.
#[derive(Clone)]
pub struct HarnessServer {
    /// Resolved once at startup: an MCP server outlives individual tool calls
    /// and its process cwd does not track the session's working directory.
    project_dir: PathBuf,
    state_dir: PathBuf,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl HarnessServer {
    pub fn new() -> Self {
        let project = paths::project();
        let state_dir = paths::state_dir_for(&project);

        Self {
            project_dir: project,
            state_dir,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "guard_check",
        description = "Ask whether a shell command, tool name, file path, leased file, pinned file, or written \
            content snippet would be refused by oh-my-harness before running it. Evaluates the exact six-stage \
            rules the PreToolUse hook enforces (SHA-256 pinned-file integrity, forbidden tools such as \
            extract_symbols, protected path/pin/content file guards, multi-agent file leases, destructive \
            command guards, and per-session consecutive broad-test-suite streak limits) across built-in and MCP \
            tools alike."
    )]
    async fn guard_check(
        &self,
        Parameters(args): Parameters<GuardCheckArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_dir_for(args.working_directory.as_ref());
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let verdict = evaluate_guard_check(&project, &state_dir, &args);

        Ok(CallToolResult::success(vec![ContentBlock::text(
            verdict.to_string(),
        )]))
    }

    #[tool(
        name = "lease_claim",
        description = "Claim exclusive write ownership over files, directories, or globs in `.omh/leases.json` \
            for parallel IDE windows and `/swarm` waves. Agent session leases default to a 30-minute auto-expiring \
            TTL (refreshed on write and released on SessionEnd); `owner: \"user\"` locks are permanent until \
            released. Refuses atomically if any requested path overlaps an active lease held by another owner."
    )]
    async fn lease_claim(
        &self,
        Parameters(args): Parameters<LeaseClaimArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_dir_for(args.working_directory.as_ref());
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let now = leases::now_unix_secs();
        match leases::claim_at(
            &state_dir,
            &project,
            &args.owner,
            &args.paths,
            args.ttl_secs,
            args.note,
            now,
        ) {
            Ok(Ok(lease)) => Ok(json_result(json!({
                "claimed": true,
                "lease": lease.to_json_at(now),
            }))),
            Ok(Err(conflicts)) => Ok(json_result(json!({
                "claimed": false,
                "conflicts": conflicts,
            }))),
            Err(err) => Err(McpError::invalid_params(err.to_string(), None)),
        }
    }

    #[tool(
        name = "lease_release",
        description = "Release file-ownership leases in `.omh/leases.json` for `owner` (or specific `paths` \
            within that lease). Pass `force: true` only when clearing a stale lock on explicit user instruction."
    )]
    async fn lease_release(
        &self,
        Parameters(args): Parameters<LeaseReleaseArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_dir_for(args.working_directory.as_ref());
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let filter = (!args.paths.is_empty()).then_some(args.paths.as_slice());
        match leases::release(
            &state_dir,
            &project,
            args.owner.as_deref(),
            filter,
            args.force.unwrap_or(false),
        ) {
            Ok(released) => Ok(json_result(json!({
                "released_rules": released,
            }))),
            Err(err) => Err(McpError::invalid_params(err.to_string(), None)),
        }
    }

    #[tool(
        name = "lease_list",
        description = "List all active (non-expired) file-ownership leases in `.omh/leases.json` without \
            creating `.omh/` in uninitialized repositories."
    )]
    async fn lease_list(
        &self,
        Parameters(args): Parameters<LeaseListArgs>,
    ) -> Result<CallToolResult, McpError> {
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let now = leases::now_unix_secs();
        let items: Vec<Value> = leases::list_at(&state_dir, now)
            .into_iter()
            .map(|l| l.to_json_at(now))
            .collect();
        Ok(json_result(json!({
            "count": items.len(),
            "leases": items,
        })))
    }

    #[tool(
        name = "note_append",
        description = "Append a line to the project notes that oh-my-harness injects at the start of every \
            session. Use it for something that must outlive this conversation: a decision and why, a \
            constraint that is not visible in the code, a trap already hit. Keep entries short - every \
            future session pays for them out of its context window."
    )]
    async fn note_append(
        &self,
        Parameters(args): Parameters<NoteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        match append_note(&state_dir, &args.text) {
            Ok(path) => Ok(CallToolResult::success(vec![ContentBlock::text(
                json!({ "appended": true, "path": path.display().to_string() }).to_string(),
            )])),
            Err(err) => Err(McpError::invalid_params(err.to_string(), None)),
        }
    }

    #[tool(
        name = "hud_size",
        description = "Change how much of the status line panel is shown, or cycle to the next \
            size. Sizes are small (one row, only what you cannot work without), medium (one row, \
            everything), large (two rows) and huge (three). Call it with no size to cycle. The \
            change appears on the next frame - the status line re-reads its config every time it \
            renders - so this is the closest thing to a toggle: Claude Code keybindings map to a \
            fixed set of built-in actions and cannot run a command."
    )]
    async fn hud_size(
        &self,
        Parameters(args): Parameters<HudSizeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let size = match args.size.as_deref().map(str::trim) {
            None | Some("") | Some("next") | Some("cycle") => None,
            Some("small") => Some(harness_core::store::Size::Small),
            Some("medium") => Some(harness_core::store::Size::Medium),
            Some("large") => Some(harness_core::store::Size::Large),
            Some("huge") => Some(harness_core::store::Size::Huge),
            Some(other) => {
                return Err(McpError::invalid_params(
                    format!(
                        "unknown size {other:?}; use small, medium, large, huge, or omit it to cycle"
                    ),
                    None,
                ));
            }
        };

        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let has_compact_args =
            args.compact_percent.is_some() || args.active_compact_percent.is_some();
        let applied = if args.size.is_none() && has_compact_args {
            Config::load(&state_dir).hud.size
        } else {
            harness_core::store::set_hud_size(&state_dir, size)
                .map_err(|error| McpError::internal_error(error.to_string(), None))?
        };

        let (compact_pct, active_compact_pct) = if has_compact_args {
            harness_core::store::set_hud_compact(
                &state_dir,
                args.compact_percent,
                args.active_compact_percent,
            )
            .map_err(|error| McpError::internal_error(error.to_string(), None))?
        } else {
            let hud = Config::load(&state_dir).hud;
            (
                hud.effective_compact_percent(false),
                hud.effective_compact_percent(true),
            )
        };

        Ok(json_result(json!({
            "size": applied.name(),
            "compact_percent": compact_pct,
            "active_compact_percent": active_compact_pct,
            "detail": "the status line picks it up on its next frame; no restart",
        })))
    }

    #[tool(
        name = "status",
        description = "Where this runtime is registered across the coding agents it knows: Claude Code, \
            Antigravity, Codex, Cursor and twenty-three more - the same answer `omh status` gives at a terminal, which is \
            why it carries the same name. Read-only. Not to be confused with `state_get_status`, which \
            reports a workflow mode rather than an installation. Use it with `doctor` when something is not \
            working - `doctor` answers what the runtime sees in this project, this answers whether \
            the host is pointed at it at all. Installing and removing are not tools on purpose: \
            they rewrite other programs\' configuration files, which is a decision for the person \
            at the keyboard. It asks each host in turn, so it takes a few seconds."
    )]
    async fn status(
        &self,
        Parameters(args): Parameters<StatusArgs>,
    ) -> Result<CallToolResult, McpError> {
        let spec = crate::setup::host_spec_readonly()
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        let (scope, scope_label) = match args
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => (mcp_setup::types::Scope::User, "user"),
            Some(s) if s.eq_ignore_ascii_case("user") => (mcp_setup::types::Scope::User, "user"),
            Some(s) if s.eq_ignore_ascii_case("project") => (
                mcp_setup::types::Scope::Project(
                    self.project_dir_for(args.working_directory.as_ref()),
                ),
                "project",
            ),
            Some(other) => {
                return Err(McpError::invalid_params(
                    format!("unknown scope {other:?}; use \"user\" or \"project\""),
                    None,
                ));
            }
        };

        // Each host is asked, and some of them shell out to their own CLI, so
        // this is done off the async runtime rather than blocking it.
        let reports = tokio::task::spawn_blocking(move || {
            let ctx = mcp_setup::types::SetupContext::from_user_dirs()?;
            let mut rows = Vec::new();
            for client in mcp_setup::clients::all() {
                // A client that cannot be asked is reported as such rather than
                // failing the call: one unreachable agent must not hide the
                // twenty-six that answered.
                let row = match mcp_setup::host::status(&ctx, client, &scope, &spec) {
                    Ok(report) => json!({ "client": client.id(), "report": report }),
                    Err(error) => json!({ "client": client.id(), "error": error.to_string() }),
                };
                rows.push(row);
            }
            Ok::<_, mcp_setup::SetupError>(rows)
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(
            json!({ "scope": scope_label, "clients": reports }),
        ))
    }

    #[tool(
        name = "doctor",
        description = "Diagnose this oh-my-harness installation: which binary is answering, the paths it \
            resolved, the plugin versions in Claude Code's cache, whether the status line is installed, \
            whether config.json parses, whether the memory database opens, and which workflow modes are \
            still marked active. Use it when something the plugin should be doing is not happening - a \
            leftover active mode, a config silently running on defaults, and a stale cached binary all \
            show up here."
    )]
    async fn doctor(
        &self,
        Parameters(args): Parameters<DoctorArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_dir_for(args.working_directory.as_ref());
        let dir = self.state_dir_for(args.working_directory.as_ref());

        Ok(json_result(doctor::report_for(&project, &dir)))
    }

    #[tool(
        name = "ask",
        description = "Put a question to another model's CLI and return its answer, saving the exchange \
            under .omh/. Use it for a second opinion from a different model, not for work this \
            session can do itself. Providers other than claude are refused unless ask.enabled is set in \
            .omh/config.json, because reaching one runs that agent's CLI with its approval prompts \
            bypassed. The provider sees only the prompt given here - include the context it needs."
    )]
    async fn ask(&self, Parameters(args): Parameters<AskArgs>) -> Result<CallToolResult, McpError> {
        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let provider = args.provider.into_provider();
        let strip_comments = args.strip_comments.unwrap_or(false);

        // The provider is a child process that may take minutes; running it on
        // the async worker would stall every other tool call for its duration.
        let answer = tokio::task::spawn_blocking(move || {
            ask::ask_with_options(
                &project_dir,
                &dir,
                provider,
                args.role.as_deref(),
                args.model.as_deref(),
                &args.prompt,
                strip_comments,
            )
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "provider": answer.provider,
            "exit_code": answer.exit_code,
            "answer": answer.output,
            "artifact": answer.artifact.display().to_string().replace('\\', "/"),
        })))
    }

    #[tool(
        name = "ultragoal_create",
        description = "Start a durable multi-story plan for work too large for one session. Stories are \
            ordered and each carries its own objective, attempt count and evidence; the plan survives \
            session restarts and fresh worktrees, which Claude Code's own /goal does not. Use it when an \
            initiative needs several rounds of work; for a single change use plan or ralph instead."
    )]
    async fn ultragoal_create(
        &self,
        Parameters(args): Parameters<UltragoalCreateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let mode = args.claude_goal_mode.map(Into::into).unwrap_or_default();

        let plan = ultragoal::create_with_options(
            &dir,
            &args.brief,
            &args.goals,
            mode,
            args.plan_id.as_deref(),
            args.verify_command.as_deref(),
            args.compact_percent,
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(plan.to_json()))
    }

    #[tool(
        name = "ultragoal_start",
        description = "Start or resume a story and return what to work on. With no goal_id this carries on \
            with the run - resuming whatever is active, else starting the first pending story. With one it \
            targets exactly that story and never falls through to another. Returns the text for the session \
            goal: only the user can set it, so ask them to type it rather than trying to set it yourself."
    )]
    async fn ultragoal_start(
        &self,
        Parameters(args): Parameters<UltragoalStartArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());

        let handoff = ultragoal::start(
            &dir,
            args.goal_id.as_deref(),
            args.retry_failed.unwrap_or(false),
            args.plan_id.as_deref(),
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(handoff.to_json()))
    }

    #[tool(
        name = "ultragoal_checkpoint",
        description = "Record the outcome of a story, with the evidence for it. Completing the final story \
            completes the run and requires quality_gate carrying aiSlopCleaner, verification and codeReview \
            results - without them the call is refused and nothing is written. If the review was not clean, \
            do not force it through here: use ultragoal_review_blockers instead."
    )]
    async fn ultragoal_checkpoint(
        &self,
        Parameters(args): Parameters<UltragoalCheckpointArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let dir = self.state_dir_for(args.working_directory.as_ref());

        let plan = ultragoal::checkpoint(
            &project_dir,
            &dir,
            ultragoal::Checkpoint {
                goal_id: &args.goal_id,
                status: args.status.into(),
                evidence: args.evidence.as_deref(),
                quality_gate: args.quality_gate.as_ref(),
                claude_goal: args.claude_goal.as_ref(),
                plan_id: args.plan_id.as_deref(),
            },
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(json!({
            "complete": plan.is_complete(),
            "plan": plan.to_json(),
        })))
    }

    #[tool(
        name = "ultragoal_review_blockers",
        description = "Mark a story review-blocked and queue a follow-up story carrying the findings. Use \
            this when the final review was not clean: it keeps the run open so the findings must actually \
            be addressed, rather than completing a story that failed its gate."
    )]
    async fn ultragoal_review_blockers(
        &self,
        Parameters(args): Parameters<UltragoalBlockersArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());

        let plan = ultragoal::record_review_blockers(
            &dir,
            &args.goal_id,
            &args.title,
            &args.objective,
            args.evidence.as_deref(),
            args.claude_goal.as_ref(),
            args.plan_id.as_deref(),
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(plan.to_json()))
    }

    #[tool(
        name = "ultragoal_status",
        description = "The ultragoal plan as it stands: every story with its status, attempt count and \
            evidence. Read it when resuming work to see what is done and what is next."
    )]
    async fn ultragoal_status(
        &self,
        Parameters(args): Parameters<UltragoalStatusArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let plan_id = args.plan_id.as_deref();

        let Some(plan) = ultragoal::status(&dir, plan_id) else {
            return Ok(json_result(json!({ "plan": Value::Null })));
        };

        let ledger = args
            .include_ledger
            .unwrap_or(false)
            .then(|| ultragoal::ledger(&dir, plan_id));

        Ok(json_result(json!({
            "plan": plan.to_json(),
            "complete": plan.is_complete(),
            "ledger": ledger,
        })))
    }

    #[tool(
        name = "ultragoal_list_plans",
        description = "Plan ids of the isolated ultragoal plans in this project. The shared plan has no id \
            and is read by ultragoal_status with plan_id omitted."
    )]
    async fn ultragoal_list_plans(
        &self,
        Parameters(args): Parameters<UltragoalPlansArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());

        Ok(json_result(json!({ "plans": ultragoal::list_plans(&dir) })))
    }

    #[tool(
        name = "teleport",
        description = "Create an isolated git worktree for an issue, pull request or feature, and return \
            its path. Use it before starting work that should not disturb the current checkout - reviewing \
            a pull request, or a second task in parallel - instead of stashing or switching branches. A \
            worktree that already exists is returned rather than recreated, so calling twice is safe."
    )]
    async fn teleport(
        &self,
        Parameters(args): Parameters<TeleportArgs>,
    ) -> Result<CallToolResult, McpError> {
        let start = self.project_dir_for(args.working_directory.as_ref());
        let repo = worktree::repo_root(&start)
            .ok_or_else(|| McpError::invalid_params("not inside a git repository", None))?;

        let reference =
            worktree::Reference::parse(&args.reference, args.pull_request.unwrap_or(false))
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!(
                            "cannot read {:?} as an issue, pull request or feature name",
                            args.reference
                        ),
                        None,
                    )
                })?;

        let root = args
            .root
            .map(PathBuf::from)
            .unwrap_or_else(worktree::default_root);

        // Creating a worktree runs git and can take a moment on a large
        // repository; the async workers are shared with every other tool.
        let base = args.base.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            worktree::create(&repo, &reference, &root, base.as_deref())
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        match outcome {
            Ok(path) => Ok(json_result(json!({
                "path": path.display().to_string().replace('\\', "/"),
                "created": true,
            }))),
            // Already there is the state the caller wanted, not a failure.
            Err(worktree::Error::Exists(path)) => Ok(json_result(json!({
                "path": path.display().to_string().replace('\\', "/"),
                "created": false,
            }))),
            Err(error) => Err(McpError::internal_error(error.to_string(), None)),
        }
    }

    #[tool(
        name = "worktree_list",
        description = "List this repository's git worktrees with their branches. Use it to find an existing \
            worktree before making another, or to see what parallel work is already checked out."
    )]
    async fn worktree_list(
        &self,
        Parameters(args): Parameters<WorktreeListArgs>,
    ) -> Result<CallToolResult, McpError> {
        let start = self.project_dir_for(args.working_directory.as_ref());
        let repo = worktree::repo_root(&start)
            .ok_or_else(|| McpError::invalid_params("not inside a git repository", None))?;

        let trees = tokio::task::spawn_blocking(move || worktree::list(&repo))
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        let rendered: Vec<Value> = trees.iter().map(worktree::Worktree::to_json).collect();
        Ok(json_result(json!({ "worktrees": rendered })))
    }

    #[tool(
        name = "worktree_remove",
        description = "Remove a git worktree once its task is finished. Git refuses while uncommitted work \
            remains; force overrides that and discards the work, so confirm with the user before passing it."
    )]
    async fn worktree_remove(
        &self,
        Parameters(args): Parameters<WorktreeRemoveArgs>,
    ) -> Result<CallToolResult, McpError> {
        let start = self.project_dir_for(args.working_directory.as_ref());
        let repo = worktree::repo_root(&start)
            .ok_or_else(|| McpError::invalid_params("not inside a git repository", None))?;

        let root = args
            .root
            .map(PathBuf::from)
            .unwrap_or_else(worktree::default_root);
        let force = args.force.unwrap_or(false);
        let target = args.target.clone();

        let path =
            tokio::task::spawn_blocking(move || worktree::remove(&repo, &target, &root, force))
                .await
                .map_err(|error| McpError::internal_error(error.to_string(), None))?
                .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "removed": path.display().to_string().replace('\\', "/"),
        })))
    }

    #[tool(
        name = "notify",
        description = "Send a message to the channels configured in the notify block of \
            .omh/config.json - Telegram, Discord, Slack or a webhook. Use it to reach the user when \
            they are away from the terminal, and to test a channel after configuring it. Nothing is sent \
            unless a channel is configured, and the result says which channels accepted the message."
    )]
    async fn notify(
        &self,
        Parameters(args): Parameters<NotifyArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let config = Config::load(&dir).notify;

        if config.channels.is_empty() {
            return Ok(json_result(json!({
                "sent": 0,
                "failed": 0,
                "channels": [],
                "detail": "no channels configured; see the configure-notifications skill",
            })));
        }

        let event = match args.event.as_deref() {
            None => notify::Event::Manual,
            Some(raw) => notify::Event::parse(raw)
                .ok_or_else(|| McpError::invalid_params(format!("unknown event {raw:?}"), None))?,
        };

        let project = self.project_dir_for(args.working_directory.as_ref());
        let message = notify::Message {
            event,
            title: args.title,
            text: args.text.unwrap_or_default(),
            project: crate::notifycmd::project_name(Some(&project), &dir),
        };

        // Each channel is an HTTP round trip on a ten-second budget.
        let outcomes =
            tokio::task::spawn_blocking(move || crate::notifycmd::deliver(&config, &message))
                .await
                .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(crate::notifycmd::outcomes_json(&outcomes)))
    }

    #[tool(
        name = "session_run",
        description = "Start a command in its own pane of a zellij session, creating the session if \
            needed. Use it to run long-lived workers side by side - one per worktree, say - where each \
            needs its own terminal the user can watch and interact with. The session is headless, so it \
            never takes over the terminal this session is running in. Requires zellij on PATH."
    )]
    async fn session_run(
        &self,
        Parameters(args): Parameters<SessionRunArgs>,
    ) -> Result<CallToolResult, McpError> {
        if args.command.is_empty() {
            return Err(McpError::invalid_params("command must not be empty", None));
        }

        // Qualified by project, because zellij's sessions are machine-global
        // while every other tool here is scoped to one project. Same function
        // the CLI uses, so both doors name a session identically - and a name
        // that is already addressable, including one of PSM's, is left alone.
        let (project_root, directory) =
            self.resolve_session_paths(args.working_directory.as_ref(), args.cwd.as_ref());
        let project = paths::project_id(&project_root);
        let name = session::address(&project, &args.session);
        let full = name.clone();
        let pane = args.pane.clone();
        let command = args.command.clone();

        // Spawning through the multiplexer is a couple of process launches.
        tokio::task::spawn_blocking(move || {
            session::run(&name, pane.as_deref(), directory.as_deref(), &command)
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "session": args.session,
            "zellij_session": full,
            "started": args.command.join(" "),
        })))
    }

    #[tool(
        name = "session_list",
        description = "List this project's zellij sessions. Use it to find a worker session that is \
            already running before starting another. Sessions started by other projects are counted \
            but not named: zellij's sessions are machine-global, this runtime's are not. Sessions the \
            project-session-manager skill created are named in full under psm_sessions, because it \
            names them its own way; pass one of those names verbatim to session_run or session_kill."
    )]
    async fn session_list(
        &self,
        Parameters(args): Parameters<SessionListArgs>,
    ) -> Result<CallToolResult, McpError> {
        if !session::available() {
            return Ok(json_result(json!({
                "available": false,
                "sessions": [],
                "detail": "zellij is not on PATH; install it from https://zellij.dev",
            })));
        }

        let sessions = tokio::task::spawn_blocking(session::list)
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        // Exited sessions are reported separately, never as `sessions`: zellij
        // keeps them so they can be resurrected, and a caller looking for a
        // worker to reuse must not be handed one that is not running.
        let (live, exited) = session::partition(sessions);
        let project_root = self.project_dir_for(args.working_directory.as_ref());
        let project = paths::project_id(&project_root);
        let mine: Vec<&str> = live
            .iter()
            .filter(|s| session::belongs_to(&project, &s.name))
            .map(|s| session::unscoped(&project, &s.name))
            .collect();
        // PSM names its sessions its own way, so they are neither ours by
        // `belongs_to` nor somebody else's project: reported separately, by the
        // full name, which is what `session_kill` needs to address one.
        let psm: Vec<&str> = live
            .iter()
            .map(|s| s.name.as_str())
            .filter(|name| name.starts_with(session::PSM_PREFIX))
            .collect();
        let others = live.len() - mine.len() - psm.len();

        Ok(json_result(json!({
            "available": true,
            "sessions": mine,
            "psm_sessions": psm,
            "other_projects": others,
            "exited": exited
                .iter()
                .filter(|s| session::belongs_to(&project, &s.name))
                .map(|s| session::unscoped(&project, &s.name))
                .collect::<Vec<_>>(),
        })))
    }

    #[tool(
        name = "session_kill",
        description = "Stop a zellij session, ending every worker in it. Pass delete to also remove its \
            saved state. Anything running in the session is terminated, so confirm with the user unless \
            they asked for it."
    )]
    async fn session_kill(
        &self,
        Parameters(args): Parameters<SessionNameArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project_root = self.project_dir_for(args.working_directory.as_ref());
        let project = paths::project_id(&project_root);
        let name = session::address(&project, &args.session);
        let delete = args.delete.unwrap_or(false);

        tokio::task::spawn_blocking(move || {
            session::kill(&name)?;
            if delete {
                session::delete(&name, true)?;
            }
            Ok::<(), session::Error>(())
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(
            json!({ "killed": args.session, "deleted": delete }),
        ))
    }

    /// State directory for this call: the argument's project, else the server's.
    ///
    /// A long-lived server can be asked about a directory other than the one it
    /// started in, which is why the skills and GUI hosts pass `working_directory`.
    fn state_dir_for(&self, working_directory: Option<&String>) -> PathBuf {
        match working_directory
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(dir) => paths::state_dir_for(Path::new(dir)),
            None => self.state_dir.clone(),
        }
    }

    /// Project directory for this call, for tools that act on the repository
    /// rather than on `.omh/`.
    fn project_dir_for(&self, working_directory: Option<&String>) -> PathBuf {
        match working_directory
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(dir) => PathBuf::from(dir),
            None => self.project_dir.clone(),
        }
    }

    /// Resolve `(project_root, pane_directory)` for `session_run` so GUI hosts
    /// launched in `${PLUGIN_ROOT}` start workers in the workspace rather than
    /// the plugin directory.
    fn resolve_session_paths(
        &self,
        working_directory: Option<&String>,
        cwd: Option<&String>,
    ) -> (PathBuf, Option<PathBuf>) {
        let trimmed_cwd = cwd.map(|s| s.trim()).filter(|s| !s.is_empty());
        let project_root = if working_directory.is_some_and(|s| !s.trim().is_empty()) {
            self.project_dir_for(working_directory)
        } else if let Some(c) = trimmed_cwd
            && Path::new(c).is_absolute()
        {
            PathBuf::from(c)
        } else {
            self.project_dir.clone()
        };
        let directory = match trimmed_cwd {
            Some(c) if Path::new(c).is_absolute() => Some(PathBuf::from(c)),
            Some(c) => Some(project_root.join(c)),
            None => Some(project_root.clone()),
        };
        (project_root, directory)
    }

    fn memory_for(
        &self,
        working_directory: Option<&String>,
    ) -> Result<SqliteMemoryStore, McpError> {
        let state_dir = self.state_dir_for(working_directory);
        memory::open(&state_dir).map_err(|error| McpError::internal_error(error.to_string(), None))
    }

    #[tool(
        name = "wiki_search",
        description = "Search Wikipedia for articles. Returns titles with the snippet that matched; \
            pass a title to wiki_read for the article itself. For world knowledge - who, what, when, \
            how a thing works - not for anything about this repository, which is what memory_search \
            is for."
    )]
    async fn wiki_search(
        &self,
        Parameters(args): Parameters<WikiSearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let limit = args.limit.unwrap_or(5);
        // The lookup blocks on the network; keep it off the reactor.
        let hits = tokio::task::spawn_blocking(move || {
            wiki::search(&args.query, args.lang.as_deref(), limit)
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "found": hits.len(),
            "results": hits
                .iter()
                .map(|hit| json!({ "title": hit.title, "snippet": hit.snippet }))
                .collect::<Vec<_>>(),
        })))
    }

    #[tool(
        name = "wiki_read",
        description = "Read a Wikipedia article as plain text - no navigation, no markup. The lead \
            section by default, which is usually the answer; pass full:true for the whole article, \
            which can be tens of thousands of words."
    )]
    async fn wiki_read(
        &self,
        Parameters(args): Parameters<WikiReadArgs>,
    ) -> Result<CallToolResult, McpError> {
        let intro_only = !args.full.unwrap_or(false);
        let article = tokio::task::spawn_blocking(move || {
            wiki::read(&args.title, args.lang.as_deref(), intro_only)
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(json!({
            "title": article.title,
            "url": article.url,
            "text": article.extract,
        })))
    }

    #[tool(
        name = "memory_save",
        description = "Remember something about THIS project so later sessions find it: a fact, a \
            decision and its reasoning, an episode worth not repeating. Workspace-scoped records are \
            also injected at the start of every future session in this project, so put there what the \
            next session must not have to rediscover - and keep it short, since it is paid for out of \
            every session's context. Distinct from the machine-wide mem_* tools: this memory belongs \
            to one repository."
    )]
    async fn memory_save(
        &self,
        Parameters(args): Parameters<MemorySaveArgs>,
    ) -> Result<CallToolResult, McpError> {
        let visibility = args.visibility.unwrap_or(MemoryScope::Workspace);
        // A session-scoped record with no session would be invisible the moment
        // it was written: refuse rather than silently lose it.
        if matches!(visibility, MemoryScope::Session) && args.session_id.is_none() {
            return Err(McpError::invalid_params(
                "a session-scoped record needs session_id; use workspace visibility for project knowledge",
                None,
            ));
        }

        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let response = self
            .memory_for(args.working_directory.as_ref())?
            .put(PutRequest {
                scope: memory::scope(&project_dir, args.session_id.as_deref()),
                actor: memory::actor(),
                item: MemoryItemInput {
                    item_type: args.item_type.into(),
                    title: Some(args.title),
                    summary_text: Some(args.text.clone()),
                    content_json: json!({ "text": args.text }),
                    visibility: visibility.into(),
                    status: None,
                    tags: args.tags,
                    owner_actor_id: None,
                    source_kind: None,
                    source_ref: None,
                    confidence: None,
                    expires_at: None,
                    supersedes_id: None,
                },
            })
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "saved": true,
            "id": response.id.to_string(),
            "visibility": Visibility::from(visibility).as_str(),
        })))
    }

    #[tool(
        name = "memory_search",
        description = "Search what earlier sessions recorded about this project across `.omh/memory.db` \
            and (read-only) `filesystem-mcp-rs` (`~/.filesystem-mcp-rs/memory2.db`). Use it before \
            re-deriving something that looks like it must already be known - a past decision, why \
            an approach was abandoned, where something lives."
    )]
    async fn memory_search(
        &self,
        Parameters(args): Parameters<MemorySearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let ext_db = memory::external_fs_mcp_database_path();
        let hits = memory::federated_search(memory::FederatedQuery {
            project: &project_dir,
            state_dir: &state_dir,
            external_db: ext_db.as_deref(),
            session_id: args.session_id.as_deref(),
            query: &args.query,
            item_types: args.item_types.into_iter().map(Into::into).collect(),
            tags: args.tags,
            visibility: Vec::new(),
            limit: args.limit.unwrap_or(20),
        })
        .await
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        let items: Vec<Value> = hits
            .iter()
            .map(|hit| {
                json!({
                    "id": hit.item.id.to_string(),
                    "source": hit.source,
                    "type": hit.item.item_type.as_str(),
                    "title": hit.item.title,
                    "text": hit.text,
                    "tags": hit.item.tags,
                    "visibility": hit.item.visibility.as_str(),
                    "created_at": hit.item.created_at,
                })
            })
            .collect();

        Ok(json_result(json!({ "found": items.len(), "items": items })))
    }

    #[tool(
        name = "memory_forget",
        description = "Delete records from this project's memory: something that stopped being true, \
            a duplicate, a note that was never worth keeping. Use memory_review to find candidates. \
            Records stop being readable but the rows remain, so what was once believed can still be \
            audited."
    )]
    async fn memory_forget(
        &self,
        Parameters(args): Parameters<MemoryForgetArgs>,
    ) -> Result<CallToolResult, McpError> {
        let ids = args
            .ids
            .iter()
            .map(|id| id.parse::<uuid::Uuid>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| McpError::invalid_params(format!("not a record id: {error}"), None))?;

        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let response = self
            .memory_for(args.working_directory.as_ref())?
            .delete(mem_rs::DeleteRequest {
                scope: memory::scope(&project_dir, args.session_id.as_deref()),
                actor: memory::actor(),
                ids,
            })
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(json!({
            "forgotten": response.deleted.len(),
            "ids": response.deleted.iter().map(ToString::to_string).collect::<Vec<_>>(),
        })))
    }

    #[tool(
        name = "memory_review",
        description = "Report what has gone wrong with this project's memory: records nothing has \
            touched in a long time, duplicate titles, entries too long to be worth injecting, and how \
            much every future session now pays to load the workspace level. A memory nobody prunes \
            stops being worth reading - run this occasionally and act on what it says, with \
            memory_forget or by rewriting an entry."
    )]
    async fn memory_review(
        &self,
        Parameters(args): Parameters<MemoryReviewArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project_dir = self.project_dir_for(args.working_directory.as_ref());
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let stale_days = args.stale_days.unwrap_or(90);
        let Some(store_res) = memory::open_existing(&memory::database(&state_dir)) else {
            return Ok(json_result(review(&[], stale_days)));
        };
        let store = store_res.map_err(|error| McpError::internal_error(error.to_string(), None))?;
        let everything = store
            .search(SearchRequest {
                scope: memory::scope(&project_dir, args.session_id.as_deref()),
                actor: memory::actor(),
                // Empty query lists rather than searches.
                query: String::new(),
                item_types: Vec::new(),
                tags: Vec::new(),
                visibility: Vec::new(),
                limit: 1000,
            })
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(json_result(review(&everything.items, stale_days)))
    }

    #[tool(
        name = "state_read",
        description = "Read a workflow mode's saved state (ralph, team, autopilot, deep-interview, ...). \
            Returns every matching document: with session_id, that session's plus the shared file; \
            without it, the shared file plus every session's, which is how state left behind by a dead session is found."
    )]
    async fn state_read(
        &self,
        Parameters(args): Parameters<StateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let found = modes::read(
            &dir,
            &args.mode,
            modes::Scope::from_session(args.session_id.as_deref()),
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(json!({
            "mode": args.mode,
            "found": found.len(),
            "states": found.iter().map(modes::ModeState::to_json).collect::<Vec<_>>(),
        })))
    }

    #[tool(
        name = "state_write",
        description = "Save a workflow mode's state, creating the file if needed. This REPLACES the \
            document rather than merging into it, so write the whole picture each time. Named parameters \
            take precedence over keys in `state`. Pass session_id to keep a run isolated from other \
            sessions; state owned by a different session is refused."
    )]
    async fn state_write(
        &self,
        Parameters(args): Parameters<StateWriteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut document = args.state.unwrap_or_default();

        // Named parameters win, so insert them after the free-form map.
        let named: [(&str, Option<Value>); 9] = [
            ("active", args.active.map(Value::from)),
            ("iteration", args.iteration.map(Value::from)),
            ("max_iterations", args.max_iterations.map(Value::from)),
            ("current_phase", args.current_phase.map(Value::from)),
            ("task_description", args.task_description.map(Value::from)),
            ("plan_path", args.plan_path.map(Value::from)),
            ("started_at", args.started_at.map(Value::from)),
            ("completed_at", args.completed_at.map(Value::from)),
            ("error", args.error.map(Value::from)),
        ];
        for (key, value) in named {
            if let Some(value) = value {
                document.insert(key.to_string(), value);
            }
        }

        let dir = self.state_dir_for(args.working_directory.as_ref());
        let path = modes::write(&dir, &args.mode, args.session_id.as_deref(), document)
            .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(json!({
            "written": true,
            "mode": args.mode,
            "path": path.display().to_string().replace('\\', "/"),
        })))
    }

    #[tool(
        name = "state_clear",
        description = "Delete a workflow mode's state - how a mode is cancelled. With session_id, clears \
            that session's state and the shared file - everything its Stop hook would continue; without it, the shared file and every session's. Clearing state that is not \
            there is not an error."
    )]
    async fn state_clear(
        &self,
        Parameters(args): Parameters<StateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let removed = modes::clear(
            &dir,
            &args.mode,
            modes::Scope::from_session(args.session_id.as_deref()),
        )
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;

        Ok(json_result(json!({
            "cleared": removed.len(),
            "mode": args.mode,
            "paths": removed
                .iter()
                .map(|path| path.display().to_string().replace('\\', "/"))
                .collect::<Vec<_>>(),
        })))
    }

    #[tool(
        name = "state_list_active",
        description = "List workflow modes currently marked active. Scoped to session_id when given, or \
            pass all:true to look across every session - useful for finding a run left behind by a session \
            that ended."
    )]
    async fn state_list_active(
        &self,
        Parameters(args): Parameters<StateListArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        // `all` overrides a session id: that is the documented escape hatch for
        // finding a run left behind by a session that ended.
        let scope = if args.all == Some(true) {
            modes::Scope::Everywhere
        } else {
            modes::Scope::from_session(args.session_id.as_deref())
        };

        let active: Vec<Value> = modes::list(&dir, scope)
            .map_err(|error| McpError::invalid_params(error.to_string(), None))?
            .into_iter()
            .filter_map(|(mode, states)| {
                let running: Vec<Value> = states
                    .iter()
                    .filter(|state| state.is_active())
                    .map(modes::ModeState::to_json)
                    .collect();
                (!running.is_empty()).then(|| json!({ "mode": mode, "states": running }))
            })
            .collect();

        Ok(json_result(json!({ "active": active })))
    }

    #[tool(
        name = "state_get_status",
        description = "Detailed status for one mode, or for every mode with saved state when mode is \
            omitted: whether it is active, where its file is, and what it holds."
    )]
    async fn state_get_status(
        &self,
        Parameters(args): Parameters<StateStatusArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = self.state_dir_for(args.working_directory.as_ref());
        let session = args.session_id.as_deref();

        let modes = match &args.mode {
            Some(mode) => vec![(
                mode.clone(),
                modes::read(&dir, mode, modes::Scope::from_session(session))
                    .map_err(|error| McpError::invalid_params(error.to_string(), None))?,
            )],
            None => modes::list(&dir, modes::Scope::from_session(session))
                .map_err(|error| McpError::invalid_params(error.to_string(), None))?,
        };

        let rendered: Vec<Value> = modes
            .into_iter()
            .map(|(mode, states)| {
                json!({
                    "mode": mode,
                    "active": states.iter().any(modes::ModeState::is_active),
                    "states": states.iter().map(modes::ModeState::to_json).collect::<Vec<_>>(),
                })
            })
            .collect();

        Ok(json_result(json!({ "modes": rendered })))
    }

    #[tool(
        name = "recent_files",
        description = "List files this project's sessions have edited most recently, newest first, as \
            recorded by the PostToolUse hook. Useful when resuming work to see where the previous \
            session left off."
    )]
    async fn recent_files(
        &self,
        Parameters(args): Parameters<RecentFilesArgs>,
    ) -> Result<CallToolResult, McpError> {
        let state_dir = self.state_dir_for(args.working_directory.as_ref());
        let recent = State::load(&state_dir).recent_files;

        Ok(CallToolResult::success(vec![ContentBlock::text(
            json!({ "recent_files": recent }).to_string(),
        )]))
    }
}

/// Evaluate all six `PreToolUse` guard stages in exact hook precedence order:
/// `verify_pinned_files` -> `tool_guard_for` -> `file_guard_for` -> `leases::check_access`
/// -> `guard_for` -> per-session `is_broad_test_command` streak enforcement.
fn evaluate_guard_check(project: &Path, state_dir: &Path, args: &GuardCheckArgs) -> Value {
    let config = Config::load(state_dir);

    if let Err(hit) = config.verify_pinned_files(project) {
        return json!({
            "blocked": true,
            "reason": hit.reason,
            "pattern": hit.pattern,
            "target": hit.target,
        });
    }

    if let Some(tool_name) = args
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(rule) = config.tool_guard_for(tool_name)
    {
        return json!({
            "blocked": true,
            "reason": rule.reason,
            "pattern": rule.pattern,
            "target": tool_name,
        });
    }

    let check_file_mutations = args
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(harness_core::is_mutating_file_or_blob_tool);

    if check_file_mutations {
        let paths: Vec<String> = args
            .path
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        let texts: Vec<String> = args
            .content
            .iter()
            .filter(|c| !c.is_empty())
            .cloned()
            .collect();
        if (!paths.is_empty() || !texts.is_empty())
            && let Some(hit) = config.file_guard_for(project, &paths, &texts)
        {
            return json!({
                "blocked": true,
                "reason": hit.reason,
                "pattern": hit.pattern,
                "target": hit.target,
            });
        }

        if !paths.is_empty()
            && let Some(conflict) =
                leases::check_access(state_dir, project, args.session_id.as_deref(), &paths)
        {
            return json!({
                "blocked": true,
                "reason": conflict.reason(),
                "pattern": format!("lease:{}", conflict.matched_rule),
                "target": conflict.target,
                "owner": conflict.owner,
            });
        }
    }

    if !args.command.trim().is_empty() {
        if let Some(rule) = config.guard_for(&args.command) {
            return json!({
                "blocked": true,
                "reason": rule.reason,
                "pattern": rule.pattern,
            });
        }

        if harness_core::store::is_broad_test_command(&args.command)
            && config.continuation.max_broad_test_streak > 0
        {
            let loaded = State::load(state_dir);
            let streak = loaded
                .session(args.session_id.as_deref())
                .map_or(0, |s| s.broad_test_streak);
            if streak >= config.continuation.max_broad_test_streak {
                return json!({
                    "blocked": true,
                    "reason": format!(
                        "Blocked unscoped full-suite test run ({streak} consecutive broad runs). \
                         Run ONLY the specific test(s) for the code you changed \
                         (e.g. `cargo test -p <crate> <test_name> --quiet`) while iterating, \
                         and reserve the full test suite for the final completion gate."
                    ),
                    "pattern": "broad_test_streak",
                });
            }
        }
    }

    json!({ "blocked": false })
}

/// Length past which a record is too long to be worth injecting every session.
///
/// Roughly a screenful. Longer than that is usually a document that wants to be
/// a file, or several records that want separating.
const MEMORY_ENTRY_LIMIT: usize = 1200;

/// What has gone wrong with a set of records.
///
/// Pure, so the judgement is testable without a database. Every check is one
/// this store can actually answer - there is deliberately no "orphan" check,
/// because nothing here creates relations automatically and it would flag
/// everything.
fn review(items: &[mem_rs::MemoryItem], stale_days: i64) -> Value {
    let now = std::time::SystemTime::now();
    let cutoff = now
        .checked_sub(std::time::Duration::from_secs(
            (stale_days.max(0) * 86_400) as u64,
        ))
        .map(|at| humantime::format_rfc3339_seconds(at).to_string());

    let mut stale = Vec::new();
    let mut oversized = Vec::new();
    let mut injected_chars = 0usize;
    let mut injected = 0usize;
    let mut titles: Vec<(&str, Vec<String>)> = Vec::new();

    for item in items {
        let id = item.id.to_string();
        let title = item.title.as_deref().unwrap_or("(untitled)");
        let text = item.summary_text.as_deref().unwrap_or_default();

        // RFC3339 stamps compare correctly as strings when both are UTC, which
        // is how the store writes them.
        if let (Some(cutoff), Some(updated)) = (
            cutoff.as_deref(),
            item.updated_at.as_deref().or(item.created_at.as_deref()),
        ) && updated < cutoff
        {
            stale.push(json!({ "id": id, "title": title, "last_touched": updated }));
        }

        if text.len() > MEMORY_ENTRY_LIMIT {
            oversized.push(json!({ "id": id, "title": title, "chars": text.len() }));
        }

        if item.visibility == mem_rs::Visibility::Workspace {
            injected += 1;
            injected_chars += title.len() + text.len();
        }

        match titles.iter_mut().find(|(seen, _)| *seen == title) {
            Some((_, ids)) => ids.push(id),
            None => titles.push((title, vec![id])),
        }
    }

    let duplicates: Vec<Value> = titles
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(title, ids)| json!({ "title": title, "ids": ids }))
        .collect();

    json!({
        "records": items.len(),
        "injected_every_session": {
            "records": injected,
            "characters": injected_chars,
        },
        "stale": stale,
        "duplicate_titles": duplicates,
        "oversized": oversized,
    })
}

/// Wrap a JSON value as a tool result.
///
/// Every tool here answers in JSON rather than prose: the caller is a model
/// acting on the answer, and a shape it can rely on beats a sentence.
fn json_result(value: Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(value.to_string())])
}

impl Default for HarnessServer {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for HarnessServer {
    fn get_info(&self) -> ServerInfo {
        let mut implementation = Implementation::default();
        implementation.name = "oh-my-harness".to_string();
        implementation.version = env!("CARGO_PKG_VERSION").to_string();

        let mut info = ServerInfo::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info = implementation;
        info.instructions = Some(
            "oh-my-harness runtime state for this project.\n\n\
            guard_check: ask before running a command or writing a path/content you suspect is \
            protected or destructive. Evaluates pinned-file integrity, file/path/content guards, \
            command guards, and broad-test-suite streak caps in the same order as PreToolUse.\n\
            note_append: record something that must survive this conversation; it is injected at the \
            start of every future session.\n\
            recent_files: what previous sessions edited, newest first.\n\
            state_read / state_write / state_clear / state_list_active / state_get_status: per-mode \
            state for long-running workflows (ralph, team, autopilot, deep-interview). A write replaces \
            the document; clearing a mode's state is how it is cancelled."
                .to_string(),
        );
        info
    }
}

/// Serve on stdio until the client disconnects.
///
/// Logging is deliberately never initialized: in stdio transport any stray
/// write to stdout corrupts the protocol framing, and stderr noise during the
/// handshake is what MCP clients report as "connection closed".
pub async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let service = HarnessServer::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mem_rs::{MemoryItem, MemoryItemType, ScopeRef};

    fn record(title: &str, text: &str, updated: &str, visibility: Visibility) -> MemoryItem {
        MemoryItem {
            id: uuid::Uuid::new_v4(),
            scope: ScopeRef {
                tenant_id: "local".into(),
                app_id: "oh-my-harness".into(),
                workspace_id: "/p".into(),
                topic_id: None,
                session_id: None,
                run_id: None,
            },
            item_type: MemoryItemType::Fact,
            title: Some(title.into()),
            summary_text: Some(text.into()),
            content_json: json!({}),
            visibility,
            status: "active".into(),
            tags: Vec::new(),
            created_by_actor_id: "oh-my-harness".into(),
            owner_actor_id: None,
            source_kind: None,
            source_ref: None,
            confidence: None,
            expires_at: None,
            supersedes_id: None,
            created_at: Some(updated.into()),
            updated_at: Some(updated.into()),
            deleted_at: None,
        }
    }

    /// Each finding is one the store can actually answer, and the injection
    /// budget counts only what a session is really made to read.
    #[test]
    fn review_reports_what_has_rotted() {
        let items = vec![
            record(
                "Fresh",
                "still true",
                "2099-01-01T00:00:00Z",
                Visibility::Workspace,
            ),
            record(
                "Ancient",
                "long ago",
                "2000-01-01T00:00:00Z",
                Visibility::Workspace,
            ),
            record(
                "Ancient",
                "said twice",
                "2099-01-01T00:00:00Z",
                Visibility::Workspace,
            ),
            record(
                "Enormous",
                &"x".repeat(MEMORY_ENTRY_LIMIT + 1),
                "2099-01-01T00:00:00Z",
                // Session-scoped: never injected, so it must not be counted in
                // the budget even though it is oversized.
                Visibility::Session,
            ),
        ];

        let found = review(&items, 90);
        assert_eq!(found["records"], 4);
        assert_eq!(found["stale"].as_array().unwrap().len(), 1);
        assert_eq!(found["stale"][0]["title"], "Ancient");
        assert_eq!(found["oversized"].as_array().unwrap().len(), 1);
        assert_eq!(found["oversized"][0]["title"], "Enormous");

        let duplicates = found["duplicate_titles"].as_array().unwrap();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0]["ids"].as_array().unwrap().len(), 2);

        // Three workspace records; the session-scoped one is excluded.
        assert_eq!(found["injected_every_session"]["records"], 3);
    }

    /// An empty memory is a clean report, not a panic or a pile of nulls.
    #[test]
    fn review_of_nothing_is_empty() {
        let found = review(&[], 90);
        assert_eq!(found["records"], 0);
        assert_eq!(found["injected_every_session"]["characters"], 0);
        assert!(found["stale"].as_array().unwrap().is_empty());
    }

    #[test]
    fn server_project_and_state_dir_honor_working_directory_and_centralized_state() {
        let server = HarnessServer {
            project_dir: PathBuf::from("/workspace/repo"),
            state_dir: PathBuf::from("/central/omh-state/repo-12345678"),
            tool_router: HarnessServer::tool_router(),
        };

        // Without working_directory (or with whitespace), preserve explicit project_dir
        // rather than deriving state_dir.parent() ("/central/omh-state").
        assert_eq!(
            server.project_dir_for(None),
            PathBuf::from("/workspace/repo")
        );
        let blank = "   ".to_string();
        assert_eq!(
            server.project_dir_for(Some(&blank)),
            PathBuf::from("/workspace/repo")
        );
        assert_eq!(
            server.state_dir_for(Some(&blank)),
            PathBuf::from("/central/omh-state/repo-12345678")
        );

        // With explicit working_directory (GUI IDE caller), resolve against that repo.
        let explicit = "/other/project".to_string();
        assert_eq!(
            server.project_dir_for(Some(&explicit)),
            PathBuf::from("/other/project")
        );
        assert_eq!(
            server.state_dir_for(Some(&explicit)),
            paths::state_dir_for(Path::new("/other/project"))
        );

        // `session_run` cwd resolution covers None, relative, and absolute paths.
        assert_eq!(
            server.resolve_session_paths(Some(&explicit), None),
            (
                PathBuf::from("/other/project"),
                Some(PathBuf::from("/other/project"))
            )
        );
        let rel_cwd = "crates/harness-cli".to_string();
        assert_eq!(
            server.resolve_session_paths(Some(&explicit), Some(&rel_cwd)),
            (
                PathBuf::from("/other/project"),
                Some(PathBuf::from("/other/project").join("crates/harness-cli"))
            )
        );
        assert_eq!(
            server.resolve_session_paths(None, Some(&rel_cwd)),
            (
                PathBuf::from("/workspace/repo"),
                Some(PathBuf::from("/workspace/repo").join("crates/harness-cli"))
            )
        );
        let abs_cwd = if cfg!(windows) {
            r"C:\worktrees\feat".to_string()
        } else {
            "/worktrees/feat".to_string()
        };
        assert_eq!(
            server.resolve_session_paths(Some(&explicit), Some(&abs_cwd)),
            (
                PathBuf::from("/other/project"),
                Some(PathBuf::from(&abs_cwd))
            )
        );
    }

    #[test]
    fn guard_check_matches_pre_tool_four_stage_order() {
        let dir = std::env::temp_dir().join(format!("omh-mcp-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join(".omh");
        std::fs::create_dir_all(&state_dir).unwrap();

        // Stage 4: broad test streak blocks unscoped `cargo test --workspace`.
        State::update(&state_dir, |s| {
            let stats = s.session_mut(Some("s1"));
            stats.broad_test_streak = 2;
        })
        .unwrap();

        let broad = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                command: "cargo test --workspace".into(),
                session_id: Some("s1".into()),
                ..Default::default()
            },
        );
        assert_eq!(broad["blocked"], true);
        assert_eq!(broad["pattern"], "broad_test_streak");

        // Targeted test passes.
        let targeted = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                command: "cargo test -p harness-cli review_of_nothing_is_empty".into(),
                session_id: Some("s1".into()),
                ..Default::default()
            },
        );
        assert_eq!(targeted["blocked"], false);

        // Stage 2 outranks Stage 3/4: protected path blocks before command evaluation.
        let protected = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                command: "echo ok".into(),
                path: Some(".omh/config.json".into()),
                ..Default::default()
            },
        );
        assert_eq!(protected["blocked"], true);
        assert_eq!(protected["target"], ".omh/config.json");

        // Stage 1 outranks Stage 2/3/4: tampered pinned file blocks immediately.
        let pinned_file = dir.join("spec.txt");
        std::fs::write(&pinned_file, "tampered").unwrap();
        std::fs::write(
            state_dir.join("config.json"),
            serde_json::to_string(&json!({
                "pinned_files": [{
                    "path": "spec.txt",
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let pin_hit = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                command: "git reset --hard".into(),
                path: Some(".omh/config.json".into()),
                ..Default::default()
            },
        );
        assert_eq!(pin_hit["blocked"], true);
        assert_eq!(pin_hit["target"], "spec.txt");

        // Remove pin and verify forbidden tool (`extract_symbols`) and file leases.
        std::fs::remove_file(state_dir.join("config.json")).unwrap();

        let forbidden = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                tool: Some("extract_symbols".into()),
                ..Default::default()
            },
        );
        assert_eq!(forbidden["blocked"], true);
        assert_eq!(forbidden["target"], "extract_symbols");

        leases::claim(
            &state_dir,
            &dir,
            "worker-1",
            &["src/owned.rs".into()],
            Some(120),
            Some("slice A".into()),
        )
        .unwrap()
        .unwrap();

        let lease_denied = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                path: Some("src/owned.rs".into()),
                session_id: Some("worker-2".into()),
                ..Default::default()
            },
        );
        assert_eq!(lease_denied["blocked"], true);
        assert_eq!(lease_denied["owner"], "worker-1");

        let lease_allowed = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                path: Some("src/owned.rs".into()),
                session_id: Some("worker-1".into()),
                ..Default::default()
            },
        );
        assert_eq!(lease_allowed["blocked"], false);

        // Read-only tools (`read_text_file`) must NOT be falsely blocked on protected or leased paths.
        let readonly_on_protected = evaluate_guard_check(
            &dir,
            &state_dir,
            &GuardCheckArgs {
                tool: Some("read_text_file".into()),
                path: Some("hooks.json".into()),
                session_id: Some("worker-2".into()),
                ..Default::default()
            },
        );
        assert_eq!(readonly_on_protected["blocked"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn federated_memory_merges_omh_and_external_fs_mcp_records() {
        let dir = std::env::temp_dir().join(format!("omh-fed-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("demo-repo");
        let state_dir = repo.join(".omh");
        std::fs::create_dir_all(&state_dir).unwrap();

        // 1. Save a local omh record.
        let local_store = memory::open(&state_dir).unwrap();
        local_store
            .put(PutRequest {
                scope: memory::scope(&repo, None),
                actor: memory::actor(),
                item: MemoryItemInput {
                    item_type: MemoryItemType::Fact,
                    title: Some("Local fact".into()),
                    summary_text: Some("Saved via omh".into()),
                    content_json: json!({ "text": "Saved via omh" }),
                    visibility: Visibility::Workspace,
                    status: None,
                    tags: vec![],
                    owner_actor_id: None,
                    source_kind: None,
                    source_ref: None,
                    confidence: None,
                    expires_at: None,
                    supersedes_id: None,
                },
            })
            .await
            .unwrap();

        // 2. Save an external filesystem-mcp-rs record (`tenant=default`, `app=default`,
        // `workspace=demo-repo`, `summary_text=None`, structured JSON content).
        let ext_db = dir.join("ext-memory2.db");
        let ext_store =
            SqliteMemoryStore::new(ext_db.clone(), mem_rs::MemoryAccessMode::EnforceVisibility)
                .unwrap();
        ext_store
            .put(PutRequest {
                scope: mem_rs::ScopeRef {
                    tenant_id: "default".into(),
                    app_id: "default".into(),
                    workspace_id: "demo-repo".into(),
                    topic_id: None,
                    session_id: None,
                    run_id: None,
                },
                actor: mem_rs::ActorContext {
                    actor_id: "antigravity".into(),
                    actor_type: mem_rs::ActorType::Agent,
                    tenant_user_id: None,
                    host_user: None,
                    environment: None,
                    impersonated_user_id: None,
                },
                item: MemoryItemInput {
                    item_type: MemoryItemType::Decision,
                    title: Some("External ADR".into()),
                    summary_text: None,
                    content_json: json!({
                        "context": "Hook output",
                        "decision": "Always return allow JSON"
                    }),
                    visibility: Visibility::Workspace,
                    status: None,
                    tags: vec![],
                    owner_actor_id: None,
                    source_kind: None,
                    source_ref: None,
                    confidence: None,
                    expires_at: None,
                    supersedes_id: None,
                },
            })
            .await
            .unwrap();

        let hits = memory::federated_search(memory::FederatedQuery {
            project: &repo,
            state_dir: &state_dir,
            external_db: Some(&ext_db),
            session_id: None,
            query: "",
            item_types: Vec::new(),
            tags: Vec::new(),
            visibility: vec![Visibility::Workspace],
            limit: 10,
        })
        .await
        .unwrap();

        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter()
                .any(|h| h.source == "omh" && h.text == "Saved via omh")
        );
        assert!(hits.iter().any(|h| {
            h.source == "filesystem-mcp" && h.text == "Hook output — Always return allow JSON"
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
