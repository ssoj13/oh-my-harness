//! Native `omh` binary serving multi-host hook roles, the 34-tool MCP stdio
//! server, the Claude Code status line, and the 27-agent installer.
//!
//! Dispatch is by subcommand (`hook`, `lease`, `hud`, `mcp`,
//! `install`/`uninstall`/`status`, `doctor`, `ask`, `graph`, `session`,
//! `teleport`, `ultragoal`, `notify`) rather than one executable per hook role:
//! process startup stays in the low tens of milliseconds without Node.js, and a
//! single Tokio runtime is built only inside `omh mcp`.
//!
//! # Failure & dialect policy
//!
//! A hook error or unreadable stdin payload must never brick a live coding
//! session. Every hook role runs inside `catch_unwind`, respects the emergency
//! `OMH_HOOKS_DISABLED=1` / `~/.omh/hooks.disabled` kill-switch (`omh hook
//! disable|enable`), and fails open according to [`harness_core::Dialect`]:
//! silent exit `0` on Claude/Cursor (reserving [`harness_core::EXIT_BLOCK`] for
//! deliberate `PreToolUse` denials), and single-object `protojson` with exit `0`
//! on Antigravity (`{"decision":"allow"}` on `PreToolUse`, `{}` elsewhere).
//!
//! # Field names
//!
//! Hook field accessors in [`harness_core::HookInput`] are verified against
//! captured Claude Code, Codex, Cursor, and Antigravity events (`prompt`,
//! `tool_response`, `CommandLine`, `TargetFile`, `call_mcp_tool`) rather than
//! unverified upstream prose.

#![warn(missing_docs)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod ask;
mod doctor;
mod goalcmd;
mod graphcmd;
mod hud;
mod install;
mod notifycmd;
mod selftest;
mod teleportcmd;
mod wiki;
// Generates the plugin manifests and checks the committed copies against
// their definition. Nothing in the running binary reads them, so it is
// built only for the test that does.
#[cfg(test)]
mod manifest;
mod mcp;
mod setup;

use clap::{Parser, Subcommand};
use harness_core::store::{Config, State};
use harness_core::text::slash;
use harness_core::{EXIT_BLOCK, HookInput, HookOutput, PermissionDecision, modes, paths};
use serde_json::Value;

/// Upper bound on injected note text.
///
/// Session context is a shared budget; notes past this are the user's to prune,
/// and truncating visibly beats quietly eating the window.
const NOTES_LIMIT: usize = 16 * 1024;

/// How many recently touched files to show when resuming a session.
const RECENT_FILES_SHOWN: usize = 10;

/// How many recorded memories to inject at session start.
///
/// Every one is paid for out of every session's context window, so this is a
/// deliberately small number; the rest is found with `memory_search`.
const REMEMBERED_SHOWN: usize = 20;

#[derive(Parser)]
#[command(name = env!("CARGO_BIN_NAME"), version, about = "oh-my-harness plugin runtime")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Handle one hook event: JSON on stdin, JSON verdict on stdout.
    Hook {
        /// Verdict dialect of the host that will read the answer.
        ///
        /// Written into each host's generated hooks file by `omh manifest`, so
        /// it is known at generation time and never guessed at runtime.
        #[arg(long, value_enum, default_value_t = DialectArg::Claude, global = true)]
        dialect: DialectArg,
        #[command(subcommand)]
        role: Role,
    },
    /// Render the status line from the payload on stdin, or manage its install.
    ///
    /// Not an MCP tool: Claude Code's statusLine accepts only a command, and it
    /// renders far too often to afford anything slow.
    Hud {
        /// Override the context compaction warning threshold percentage (e.g. 42).
        #[arg(long, short = 'c')]
        compact_percent: Option<f64>,
        #[command(subcommand)]
        action: Option<HudAction>,
    },
    /// Put a prompt to another model's CLI and save the answer.
    ///
    /// A second opinion from a different model. Providers other than Claude run
    /// with their approval prompts bypassed, so they stay off until
    /// `ask.enabled` is set in `.omh/config.json`.
    Ask {
        /// Which CLI to ask.
        #[arg(value_enum)]
        provider: ask::Provider,
        /// Role to answer as, e.g. `architect` or `critic`.
        #[arg(long)]
        agent_prompt: Option<String>,
        /// Optional model ID to request (e.g. `gemini-4-neon-high`, `gemini-4-hydrogen-high`).
        #[arg(long, short = 'm')]
        model: Option<String>,
        /// Strip `//` and `/* */` code comments and apply zero-trust review framing.
        #[arg(long, short = 'S')]
        strip_comments: bool,
        /// The prompt. Also accepted as trailing arguments.
        #[arg(long = "print", short = 'p', alias = "prompt")]
        prompt: Option<String>,
        /// Prompt words, when not given with `--print`.
        #[arg(trailing_var_arg = true)]
        rest: Vec<String>,
    },
    /// Run a deterministic DAG pipeline that survives being killed.
    Graph {
        #[command(subcommand)]
        action: GraphAction,
    },
    /// Manage zellij sessions for running workers side by side.
    ///
    /// Also exposed over MCP, which is how a skill reaches it.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Send a notification, or test the configured channels.
    ///
    /// Channels live in the `notify` block of `.omh/config.json`; nothing
    /// is sent until one is configured.
    Notify {
        /// The message headline.
        title: String,
        /// Detail below the headline.
        #[arg(long)]
        text: Option<String>,
        /// Which event this is. Defaults to `manual`, which always sends.
        #[arg(long)]
        event: Option<String>,
    },
    /// Make an isolated git worktree for an issue, pull request or feature.
    ///
    /// Also exposed over MCP, which is how a skill reaches it.
    Teleport {
        /// `#123`, `owner/repo#123`, a GitHub URL, or a feature name.
        reference: Option<String>,
        #[command(subcommand)]
        action: Option<teleportcmd::Action>,
        /// Where worktrees live. Defaults to `~/Workspace/harness-worktrees`.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Branch to start from. Defaults to the remote's default branch.
        #[arg(long)]
        base: Option<String>,
        /// Treat a bare `#123` as a pull request rather than an issue.
        #[arg(long)]
        pr: bool,
        #[arg(long)]
        json: bool,
    },
    /// Track a multi-story goal that outlives one session.
    ///
    /// Also exposed over MCP, which is how a skill reaches it: this binary
    /// is not on the Bash tool's PATH.
    Ultragoal {
        #[command(subcommand)]
        action: goalcmd::Action,
    },
    /// Claim, release, or list file-ownership leases across parallel windows and `/swarm`.
    #[command(visible_alias = "l")]
    Lease {
        #[command(subcommand)]
        action: LeaseAction,
    },
    /// Serve the runtime's state over MCP on stdio. Started by the client.
    Mcp,
    /// Register this runtime (MCP server + curated skills) in coding agents.
    Install {
        #[command(flatten)]
        args: mcp_setup::cli::InstallArgs,
        /// Which skill set from `skills/` to materialize into user skill directories
        /// (`all` = every shipped skill, `none` = skip).
        #[arg(long, value_enum, default_value_t = setup::SkillsMode::None)]
        skills: setup::SkillsMode,
    },
    /// Remove a registration created by `install`.
    Uninstall {
        #[command(flatten)]
        args: mcp_setup::cli::TargetArgs,
        /// Which skill set to unlink from user skill directories (`all`, `none`).
        #[arg(long, value_enum, default_value_t = setup::SkillsMode::None)]
        skills: setup::SkillsMode,
    },
    /// Show where this runtime and its skills are registered.
    Status {
        #[command(flatten)]
        args: mcp_setup::cli::TargetArgs,
        /// Which skill set to check in user skill directories (`all`, `none`).
        #[arg(long, value_enum, default_value_t = setup::SkillsMode::None)]
        skills: setup::SkillsMode,
        /// Emit machine-readable JSON instead of the formatted table.
        #[arg(long)]
        json: bool,
    },
    /// Report what the runtime can see. Diagnostic only - never runs as a hook.
    Doctor {
        /// Emit the raw report instead of the rendered summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum GraphAction {
    /// Execute the graph, resuming from its journal when one exists.
    Run {
        descriptor: PathBuf,
        /// Where run state lives. Defaults to `.omh/graph-runs`.
        #[arg(long)]
        runs_root: Option<PathBuf>,
    },
    /// Check a descriptor without running it.
    Validate { descriptor: PathBuf },
}

#[derive(Subcommand)]
enum SessionAction {
    /// Create a headless session, or do nothing if it exists.
    Create { name: String },
    /// Start a command in its own pane, creating the session if needed.
    Run {
        name: String,
        /// Label for the pane.
        #[arg(long)]
        pane: Option<String>,
        /// Directory to start the command in.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// The command, after `--`.
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// List sessions.
    List,
    /// Stop a session.
    Kill { name: String },
    /// Remove a stopped session's saved state.
    Delete {
        name: String,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum LeaseAction {
    /// Claim exclusive write ownership over files, directories, or globs.
    #[command(visible_alias = "c")]
    Claim {
        /// Workspace-relative or absolute paths, directories, or globs to lock.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Owner identifier (`user` for permanent operator locks, or a session ID).
        #[arg(long, short = 'o', default_value = harness_core::leases::USER_OWNER)]
        owner: String,
        /// Lease TTL in seconds (`0` = permanent; defaults to permanent for `user`, 1800s otherwise).
        #[arg(long, short = 't')]
        ttl: Option<u64>,
        /// Optional reason surfaced when another session attempts to edit these paths.
        #[arg(long, short = 'n')]
        note: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Release leased paths (or all leases held by `--owner`).
    #[command(visible_alias = "r")]
    Release {
        /// Specific paths to release; omit to release every path held by `--owner` (or all leases under `--force`).
        paths: Vec<String>,
        /// Owner whose lease to release (defaults to `user` unless `--force` is set).
        #[arg(long, short = 'o')]
        owner: Option<String>,
        /// Force-release matching paths (or all leases when no owner/paths are given).
        #[arg(long, short = 'f')]
        force: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List active file-ownership leases in this workspace.
    #[command(visible_alias = "ls")]
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HudAction {
    /// Point Claude Code's statusLine at this runtime, saving the previous one.
    Install {
        #[arg(long, value_enum, default_value_t = install::Scope::User)]
        scope: install::Scope,
        /// Plugin data directory for the stable binary copy. Defaults to
        /// `CLAUDE_PLUGIN_DATA`, which is set when run from inside the plugin.
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// Change how much of the panel is shown, or cycle to the next size.
    ///
    /// Claude Code keybindings map to a fixed set of built-in actions and
    /// cannot run a command, so this is the toggle. It takes effect on the next
    /// frame: the status line re-reads the config every time it renders.
    Size {
        /// `small`, `medium`, `large` or `huge`. Omitted, cycles.
        size: Option<SizeArg>,
    },
    /// Set or inspect the context compaction warning threshold percentage.
    #[command(visible_alias = "c")]
    Compact {
        /// Compaction threshold percentage for normal sessions (e.g. 80).
        percent: Option<f64>,
        /// Compaction threshold percentage when an autonomous mode is active (default: 42).
        #[arg(long, short = 'a')]
        active: Option<f64>,
    },
    /// Restore the statusLine that `install` replaced.
    Uninstall {
        #[arg(long, value_enum, default_value_t = install::Scope::User)]
        scope: install::Scope,
    },
}

/// Clap's view of [`harness_core::Dialect`].
///
/// A separate enum because deriving `ValueEnum` in the core crate would make it
/// depend on clap for the sake of one argument the library itself never parses.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum DialectArg {
    Claude,
    Cursor,
    Antigravity,
}

impl From<DialectArg> for harness_core::Dialect {
    fn from(arg: DialectArg) -> Self {
        match arg {
            DialectArg::Claude => Self::Claude,
            DialectArg::Cursor => Self::Cursor,
            DialectArg::Antigravity => Self::Antigravity,
        }
    }
}

/// Clap's view of [`harness_core::store::Size`], for the same reason
/// `DialectArg` exists: the core crate does not depend on clap.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum SizeArg {
    Small,
    Medium,
    Large,
    Huge,
}

impl From<SizeArg> for harness_core::store::Size {
    fn from(arg: SizeArg) -> Self {
        match arg {
            SizeArg::Small => Self::Small,
            SizeArg::Medium => Self::Medium,
            SizeArg::Large => Self::Large,
            SizeArg::Huge => Self::Huge,
        }
    }
}

#[derive(Subcommand)]
enum Role {
    /// Inject project notes and recent files at session start.
    SessionStart,
    /// Match prompt keywords and inject the context they carry.
    UserPrompt,
    /// Refuse irreversible shell commands.
    PreTool,
    /// Record files the session touched.
    PostTool,
    /// Notice a tool failing the same way repeatedly.
    PostToolFailure,
    /// Keep going while continuation mode is active.
    Stop,
    /// Carry what matters across a context compaction.
    PreCompact,
    /// Track a subagent starting.
    SubagentStart,
    /// Track a subagent finishing.
    SubagentStop,
    /// Leave a record of the session that just ended.
    SessionEnd,
    /// Dump the raw event to `.omh/capture/` and stay silent.
    ///
    /// The documented payloads are incomplete - several field names are marked
    /// as inferred, and two are wrong - so this records what Claude Code
    /// actually sends. Diagnostic: never wired into shipped hooks.
    Capture,
    /// Run the end-to-end subprocess hook contract verifier across all dialects.
    #[command(visible_alias = "selftest")]
    Test,
    /// Disarm all hooks immediately (`~/.omh/hooks.disabled` + Antigravity `enabled: false`).
    Disable,
    /// Re-arm hooks previously disarmed by `omh hook disable`.
    Enable,
    /// Show or clear the bounded `.omh/hook-events.jsonl` anomaly ring-buffer.
    Log {
        /// Maximum number of recent events to display (newest first).
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: usize,
        /// Clear `.omh/hook-events.jsonl` instead of printing entries.
        #[arg(long)]
        clear: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Role {
    /// Canonical event name when the host omits `hook_event_name` in stdin.
    const fn default_event_name(&self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPrompt => "UserPromptSubmit",
            Self::PreTool => "PreToolUse",
            Self::PostTool => "PostToolUse",
            Self::PostToolFailure => "PostToolUseFailure",
            Self::Stop => "Stop",
            Self::PreCompact => "PreCompact",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
            Self::SessionEnd => "SessionEnd",
            Self::Capture => "Capture",
            Self::Test => "Test",
            Self::Disable => "Disable",
            Self::Enable => "Enable",
            Self::Log { .. } => "Log",
        }
    }
}

fn main() -> ExitCode {
    // Before anything is spawned: our stdout is the protocol on every surface,
    // and a child that inherits it can hand it to a background process that
    // never closes it. See `harness_core::handles` for the measurement.
    harness_core::handles::seal_std_handles();

    match Cli::parse().command {
        Command::Hook { dialect, role } => {
            harness_core::set_dialect(dialect.into());
            run_hook(role)
        }
        Command::Hud {
            compact_percent,
            action: None,
        } => {
            render_hud(compact_percent);
            ExitCode::SUCCESS
        }
        Command::Hud {
            compact_percent: _,
            action: Some(action),
        } => run_hud_action(action),
        Command::Ask {
            provider,
            agent_prompt,
            model,
            strip_comments,
            prompt,
            rest,
        } => run_ask(
            provider,
            agent_prompt.as_deref(),
            model.as_deref(),
            strip_comments,
            prompt,
            &rest,
        ),
        Command::Graph { action } => {
            let project = paths::project();
            let code = match action {
                GraphAction::Run {
                    descriptor,
                    runs_root,
                } => graphcmd::run(&descriptor, runs_root, &project),
                GraphAction::Validate { descriptor } => graphcmd::validate(&descriptor),
            };
            // The graph's exit codes are normative, so they are returned as-is
            // rather than flattened to success or failure.
            ExitCode::from(u8::try_from(code).unwrap_or(70))
        }
        Command::Install { args, skills } => {
            run_setup(&mcp_setup::cli::SetupCommand::Install(args), skills, false)
        }
        Command::Uninstall { args, skills } => run_setup(
            &mcp_setup::cli::SetupCommand::Uninstall(args),
            skills,
            false,
        ),
        Command::Status { args, skills, json } => {
            run_setup(&mcp_setup::cli::SetupCommand::Status(args), skills, json)
        }
        Command::Session { action } => run_session(action),
        Command::Notify { title, text, event } => {
            let project = paths::project();
            notifycmd::run(
                &project,
                &paths::state_dir_for(&project),
                event,
                title,
                text,
            )
        }
        Command::Teleport {
            reference,
            action,
            path,
            base,
            pr,
            json,
        } => {
            let start = paths::project();
            teleportcmd::run(&start, reference, action, path, base, pr, json)
        }
        Command::Ultragoal { action } => {
            let project = paths::project();
            goalcmd::run(&project, &paths::state_dir_for(&project), action)
        }
        Command::Lease { action } => run_lease(action),
        Command::Mcp => serve_mcp(),
        Command::Doctor { json } => {
            run_doctor(json);
            ExitCode::SUCCESS
        }
    }
}

/// Render one status line, staying silent if the payload is unreadable.
///
/// A broken status line is a cosmetic problem; making it a loud one would put
/// an error where the user expects their context gauge.
fn render_hud(compact_percent: Option<f64>) {
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return;
    }

    let input: hud::StatusInput = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => return,
    };

    let line = match compact_percent {
        Some(pct) => hud::render_with_compact_override(&input, Some(pct)),
        None => hud::render(&input),
    };
    if !line.is_empty() {
        println!("{line}");
    }
}

/// Install or uninstall the status line.
///
/// Unlike a hook this is a command a person runs, so failures are reported
/// loudly with a nonzero exit instead of being swallowed.
/// Register this runtime in coding agents, or report where it is registered.
///
/// A client that is broken or unreachable comes back inside the result table as
/// a failed row, not as an error, so the outcome is turned into an exit code
/// rather than printed as a second error line over the table that already said
/// so. Only a failure to build the spec at all - no home directory, an
/// unwritable mirror - is worth a message of its own.
fn run_setup(
    action: &mcp_setup::cli::SetupCommand,
    skills: setup::SkillsMode,
    as_json: bool,
) -> ExitCode {
    let spec_res = match action {
        mcp_setup::cli::SetupCommand::Install(_) => setup::host_spec_install(),
        mcp_setup::cli::SetupCommand::Uninstall(_) | mcp_setup::cli::SetupCommand::Status(_) => {
            setup::host_spec_readonly()
        }
    };
    let spec = match spec_res {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!("omh: {error}");
            return ExitCode::FAILURE;
        }
    };
    if as_json && let mcp_setup::cli::SetupCommand::Status(target) = action {
        let code = match setup::run_status_json(target, &spec, skills) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("omh: {error}");
                return ExitCode::FAILURE;
            }
        };
        setup::run_skills(action, skills, true);
        return code;
    }
    let mut code = match mcp_setup::cli::run(action, &spec) {
        Ok(outcome) => ExitCode::from(u8::try_from(outcome.exit_code()).unwrap_or(1)),
        Err(error) => {
            eprintln!("omh: {error}");
            return ExitCode::FAILURE;
        }
    };
    if matches!(action, mcp_setup::cli::SetupCommand::Install(_)) {
        setup::sync_auxiliary_binaries();
    }
    if !setup::run_antigravity_hooks(action, &spec, as_json) {
        code = ExitCode::FAILURE;
    }
    setup::run_skills(action, skills, as_json);
    code
}

fn run_hud_action(action: HudAction) -> ExitCode {
    let project = paths::project();

    let outcome = match action {
        HudAction::Install { scope, data } => match data.or_else(paths::plugin_data) {
            Some(data) => install::install(scope, &project, &data),
            None => Err(std::io::Error::other(
                "no plugin data directory: pass --data <dir>, or run /oh-my-harness:hud \
                 from a Claude Code session where CLAUDE_PLUGIN_DATA is set",
            )),
        },
        HudAction::Uninstall { scope } => install::uninstall(scope, &project),
        HudAction::Size { size } => {
            harness_core::store::set_hud_size(&paths::state_dir_for(&project), size.map(Into::into))
                .map(|size| format!("status line size: {}", size.name()))
        }
        HudAction::Compact { percent, active } => {
            harness_core::store::set_hud_compact(&paths::state_dir_for(&project), percent, active)
                .map(|(normal, active)| {
                    format!(
                        "status line compact threshold: {normal:.0}% (active mode: {active:.0}%)"
                    )
                })
        }
    };

    match outcome {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("omh hud: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Put a prompt to another provider and report where the answer was saved.
///
/// The answer goes to stdout so a caller can read it directly, and the artifact
/// path to stderr so piping the answer stays clean.
fn run_ask(
    provider: ask::Provider,
    role: Option<&str>,
    model: Option<&str>,
    strip_comments: bool,
    prompt: Option<String>,
    rest: &[String],
) -> ExitCode {
    let prompt = prompt.unwrap_or_else(|| rest.join(" "));
    let prompt = prompt.trim();
    if prompt.is_empty() {
        eprintln!("harness ask: no prompt given");
        return ExitCode::FAILURE;
    }

    let project = paths::project();
    let state_dir = paths::state_dir_for(&project);
    let outcome = ask::ask_with_options(
        &project,
        &state_dir,
        provider,
        role,
        model,
        prompt,
        strip_comments,
    );

    match outcome {
        Ok(answer) => {
            println!("{}", answer.output);
            eprintln!(
                "[omh] {} answered; saved to {}",
                answer.provider,
                slash(&answer.artifact)
            );
            // A provider that answered but exited nonzero still answered; the
            // caller sees both the text and the code.
            match answer.exit_code {
                Some(0) | None => ExitCode::SUCCESS,
                Some(_) => ExitCode::FAILURE,
            }
        }
        Err(error) => {
            eprintln!("harness ask: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Run the MCP server, building the async runtime only for this path.
///
/// Hooks stay fully synchronous: they run per tool call, and paying tokio's
/// startup on every one of them would undo the reason this is native code.
fn serve_mcp() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[omh] cannot start async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(mcp::serve()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // stderr only: stdout belongs to the MCP transport.
            eprintln!("[omh] mcp server stopped: {error}");
            ExitCode::FAILURE
        }
    }
}

/// True when hooks have been disarmed via `OMH_HOOKS_DISABLED=1` or `~/.omh/hooks.disabled`.
///
/// Setting `OMH_HOOKS_DISABLED=0` (or `false`) overrides the sentinel file so
/// `omh hook test` can verify active guard behavior deterministically even while
/// the machine is disarmed.
pub(crate) fn hooks_globally_disabled() -> bool {
    if let Some(val) = std::env::var_os("OMH_HOOKS_DISABLED") {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return false;
        }
        return trimmed != "0" && !trimmed.eq_ignore_ascii_case("false");
    }
    paths::user_dir().is_some_and(|dir| dir.join("hooks.disabled").is_file())
}

fn run_hook_toggle(disable: bool) -> ExitCode {
    let Some(user_dir) = paths::user_dir() else {
        eprintln!("omh hook: cannot locate user home directory");
        return ExitCode::FAILURE;
    };
    let sentinel = user_dir.join("hooks.disabled");
    if disable {
        if let Err(err) = fs::create_dir_all(&user_dir).and_then(|()| {
            fs::write(
                &sentinel,
                format!("disabled at {}\n", harness_core::text::now()),
            )
        }) {
            eprintln!("omh hook disable: {err}");
            return ExitCode::FAILURE;
        }
        let _ = setup::set_user_antigravity_hooks_enabled(false);
        println!("hooks disarmed: {}", slash(&sentinel));
        ExitCode::SUCCESS
    } else {
        if sentinel.is_file()
            && let Err(err) = fs::remove_file(&sentinel)
        {
            eprintln!("omh hook enable: {err}");
            return ExitCode::FAILURE;
        }
        if let Err(err) = setup::set_user_antigravity_hooks_enabled(true) {
            eprintln!("omh hook enable (antigravity): {err}");
            return ExitCode::FAILURE;
        }
        println!("hooks armed (removed {})", slash(&sentinel));
        ExitCode::SUCCESS
    }
}

fn run_hook_selftest() -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("omh hook test: cannot determine current executable: {err}");
            return ExitCode::FAILURE;
        }
    };
    match selftest::verify_binary(&exe) {
        Ok(count) => {
            println!(
                "omh hook test: ok ({count} subprocess contract checks passed across antigravity, claude, cursor)"
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("omh hook test: FAILED — {err}");
            ExitCode::FAILURE
        }
    }
}

fn dialect_name() -> &'static str {
    match harness_core::dialect() {
        harness_core::Dialect::Claude => "claude",
        harness_core::Dialect::Cursor => "cursor",
        harness_core::Dialect::Antigravity => "antigravity",
    }
}

fn run_hook_log(limit: usize, clear: bool, as_json: bool) -> ExitCode {
    let project = paths::project();
    let state_dir = paths::state_dir_for(&project);
    if clear {
        if let Err(err) = harness_core::events::clear(&state_dir) {
            eprintln!("omh hook log --clear: {err}");
            return ExitCode::FAILURE;
        }
        if as_json {
            println!("{{\"cleared\":true}}");
        } else {
            println!("cleared hook event log");
        }
        return ExitCode::SUCCESS;
    }

    let entries = harness_core::events::recent(&state_dir, limit);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into())
        );
        return ExitCode::SUCCESS;
    }
    if entries.is_empty() {
        println!("no recorded hook events");
        return ExitCode::SUCCESS;
    }
    for e in entries {
        let sess = e.session_id.as_deref().unwrap_or("-");
        let tool = e.tool.as_deref().unwrap_or("-");
        let target = e.target.as_deref().unwrap_or("-");
        println!(
            "[{}] {:?} dialect={} hook={} session={} tool={} target={} — {}",
            e.at, e.kind, e.dialect, e.hook, sess, tool, target, e.reason
        );
    }
    ExitCode::SUCCESS
}

fn run_lease(action: LeaseAction) -> ExitCode {
    let project = paths::project();
    let state_dir = paths::state_dir_for(&project);
    match action {
        LeaseAction::Claim {
            paths,
            owner,
            ttl,
            note,
            json,
        } => match harness_core::leases::claim(&state_dir, &project, &owner, &paths, ttl, note) {
            Ok(Ok(lease)) => {
                let now = harness_core::leases::now_unix_secs();
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "claimed": true, "lease": lease.to_json_at(now) })
                    );
                } else {
                    let ttl_label = match lease.remaining_secs_at(now) {
                        Some(secs) => format!("{secs}s"),
                        None => "permanent".to_string(),
                    };
                    println!(
                        "leased {} path(s) for `{}` ({ttl_label}): {}",
                        lease.paths.len(),
                        lease.owner,
                        lease.paths.join(", ")
                    );
                }
                ExitCode::SUCCESS
            }
            Ok(Err(conflicts)) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "claimed": false, "conflicts": conflicts })
                    );
                } else {
                    for c in &conflicts {
                        eprintln!("conflict: {}", c.reason());
                    }
                }
                ExitCode::FAILURE
            }
            Err(err) => {
                eprintln!("omh lease claim: {err}");
                ExitCode::FAILURE
            }
        },
        LeaseAction::Release {
            paths,
            owner,
            force,
            json,
        } => {
            let filter = (!paths.is_empty()).then_some(paths.as_slice());
            let owner_opt = match owner.as_deref() {
                Some(explicit) => Some(explicit),
                None if force => None,
                None => Some(harness_core::leases::USER_OWNER),
            };
            match harness_core::leases::release(&state_dir, &project, owner_opt, filter, force) {
                Ok(count) => {
                    if json {
                        println!("{}", serde_json::json!({ "released_rules": count }));
                    } else {
                        println!("released {count} leased path rule(s)");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("omh lease release: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        LeaseAction::List { json } => {
            let now = harness_core::leases::now_unix_secs();
            let active = harness_core::leases::list_at(&state_dir, now);
            if json {
                let items: Vec<Value> = active.iter().map(|l| l.to_json_at(now)).collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into())
                );
                return ExitCode::SUCCESS;
            }
            if active.is_empty() {
                println!("no active file leases");
                return ExitCode::SUCCESS;
            }
            for lease in active {
                let ttl_label = match lease.remaining_secs_at(now) {
                    Some(secs) => format!("expires in {secs}s"),
                    None => "permanent".to_string(),
                };
                let note = lease
                    .note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                println!(
                    "{} [{}]{}: {}",
                    lease.owner,
                    ttl_label,
                    note,
                    lease.paths.join(", ")
                );
            }
            ExitCode::SUCCESS
        }
    }
}

/// Read the event, run the role, and swallow anything that goes wrong.
fn run_hook(role: Role) -> ExitCode {
    match role {
        Role::Test => return run_hook_selftest(),
        Role::Disable => return run_hook_toggle(true),
        Role::Enable => return run_hook_toggle(false),
        Role::Log { limit, clear, json } => return run_hook_log(limit, clear, json),
        // Capture works on the raw bytes: an event it cannot parse is exactly
        // the event worth recording.
        Role::Capture => {
            capture();
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let default_event = role.default_event_name();
    if hooks_globally_disabled() {
        harness_core::finish_hook_stdout_for(default_event);
        return ExitCode::SUCCESS;
    }

    let started = std::time::Instant::now();
    let mut observed_state_dir: Option<PathBuf> = None;
    let mut observed_session_id: Option<String> = None;

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(mut input) = HookInput::from_stdin() else {
            harness_core::finish_hook_stdout_for(default_event);
            return ExitCode::SUCCESS;
        };
        if input.hook_event_name.is_empty() {
            input.hook_event_name = default_event.to_string();
        }
        observed_state_dir = Some(input.state_dir());
        observed_session_id.clone_from(&input.session_id);

        match role {
            Role::SessionStart => {
                session_start(&input);
                ExitCode::SUCCESS
            }
            Role::UserPrompt => {
                user_prompt(&input);
                ExitCode::SUCCESS
            }
            Role::PreTool => pre_tool(&input),
            Role::PostTool => {
                post_tool(&input);
                ExitCode::SUCCESS
            }
            Role::PostToolFailure => {
                post_tool_failure(&input);
                ExitCode::SUCCESS
            }
            Role::Stop => {
                stop(&input);
                ExitCode::SUCCESS
            }
            Role::PreCompact => {
                pre_compact(&input);
                ExitCode::SUCCESS
            }
            Role::SubagentStart => {
                subagent(&input, true);
                ExitCode::SUCCESS
            }
            Role::SubagentStop => {
                subagent(&input, false);
                ExitCode::SUCCESS
            }
            Role::SessionEnd => {
                session_end(&input);
                ExitCode::SUCCESS
            }
            Role::Capture | Role::Test | Role::Disable | Role::Enable | Role::Log { .. } => {
                unreachable!("handled above")
            }
        }
    }));

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let fallback_state_dir =
        observed_state_dir.unwrap_or_else(|| paths::state_dir_for(&paths::project()));

    let code = match outcome {
        Ok(code) => {
            if elapsed_ms >= harness_core::events::SLOW_HOOK_THRESHOLD_MS
                && fallback_state_dir.is_dir()
            {
                harness_core::events::record(
                    &fallback_state_dir,
                    harness_core::events::HookEventRecord {
                        at: harness_core::text::now(),
                        kind: harness_core::events::EventKind::SlowHook,
                        dialect: dialect_name().to_string(),
                        hook: default_event.to_string(),
                        session_id: observed_session_id,
                        tool: None,
                        target: None,
                        reason: format!("hook {default_event} took {elapsed_ms} ms"),
                        duration_ms: Some(elapsed_ms),
                    },
                );
            }
            code
        }
        Err(_) => {
            eprintln!("[omh] hook {default_event} panicked; failing open");
            if fallback_state_dir.is_dir() {
                harness_core::events::record(
                    &fallback_state_dir,
                    harness_core::events::HookEventRecord {
                        at: harness_core::text::now(),
                        kind: harness_core::events::EventKind::HookPanic,
                        dialect: dialect_name().to_string(),
                        hook: default_event.to_string(),
                        session_id: observed_session_id,
                        tool: None,
                        target: None,
                        reason: format!("hook {default_event} panicked and failed open"),
                        duration_ms: Some(elapsed_ms),
                    },
                );
            }
            ExitCode::SUCCESS
        }
    };

    harness_core::finish_hook_stdout_for(default_event);
    code
}

fn foreign_leases_section(
    state_dir: &Path,
    session_id: Option<&str>,
    now_secs: i64,
) -> Option<String> {
    let foreign_leases: Vec<String> = harness_core::leases::list_at(state_dir, now_secs)
        .into_iter()
        .filter(|lease| {
            lease
                .owner
                .eq_ignore_ascii_case(harness_core::leases::USER_OWNER)
                || session_id.map(str::trim) != Some(lease.owner.as_str())
        })
        .map(|lease| {
            let note = lease
                .note
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            format!("- [{}]{}: {}", lease.owner, note, lease.paths.join(", "))
        })
        .collect();
    (!foreign_leases.is_empty()).then(|| {
        format!(
            "Active file leases held by user or sibling sessions (do NOT edit or overwrite these paths):\n{}",
            foreign_leases.join("\n")
        )
    })
}
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Feed project notes and recent activity back into the model at session start.
///
/// Silence is the correct answer when there is nothing to say: an absent notes
/// file is the normal case, not a problem worth reporting into context.
fn session_start(input: &HookInput) {
    refresh_status_line_binary();

    let project = input.project_root();
    let state_dir = input.state_dir();
    let now = now_unix_secs();
    let _ = State::update(&state_dir, |state| {
        state
            .session_mut(input.session_id.as_deref())
            .mark_notes_refreshed(now);
    });

    let mut sections = Vec::new();

    let notes_path = state_dir.join("notes.md");
    if let Ok(raw) = fs::read_to_string(&notes_path) {
        let notes = raw.trim();
        if !notes.is_empty() {
            sections.push(format!(
                "Project notes from {}:\n\n{}",
                slash(&notes_path),
                clamp(notes, NOTES_LIMIT)
            ));
        }
    }

    if let Some(recorded) = remembered(&project, &state_dir) {
        sections.push(recorded);
    }

    if let Some(leases_block) = foreign_leases_section(&state_dir, input.session_id.as_deref(), now)
    {
        sections.push(leases_block);
    }

    // Only worth surfacing when picking a session back up; on a cold start the
    // previous run's file list is noise.
    if matches!(input.source(), Some("resume") | Some("clear")) {
        let recent = State::load(&state_dir).recent_files;
        if !recent.is_empty() {
            let listed: Vec<String> = recent
                .iter()
                .take(RECENT_FILES_SHOWN)
                .map(|path| format!("- {path}"))
                .collect();
            sections.push(format!(
                "Files touched in the previous session:\n{}",
                listed.join("\n")
            ));
        }
    }

    if sections.is_empty() {
        return;
    }

    // Emitting is best-effort: a closed stdout is not worth a nonzero exit.
    let _ = HookOutput::context(&input.hook_event_name, sections.join("\n\n")).emit();
}

/// Project-scoped memory, as a block for the model to start from.
///
/// Only `workspace` records: those were written to be seen by every session in
/// this project. Session- and topic-scoped ones are found on purpose with
/// `memory_search`, not pushed at everyone.
///
/// Silent on any failure. Memory is an improvement on having none; a session
/// that cannot open the database should still start.
fn remembered(project: &Path, state_dir: &Path) -> Option<String> {
    let has_local = harness_core::memory::database(state_dir).is_file();
    let has_external =
        harness_core::memory::external_fs_mcp_database_path().is_some_and(|p| p.is_file());
    if !has_local && !has_external {
        return None;
    }

    // Blocking here is fine: a hook is a short-lived process with nothing else
    // to do, and this runs once per session rather than per tool call.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let ext_db = harness_core::memory::external_fs_mcp_database_path();
    let found = runtime
        .block_on(harness_core::memory::federated_search(
            harness_core::memory::FederatedQuery {
                project,
                state_dir,
                external_db: ext_db.as_deref(),
                session_id: None,
                query: "",
                item_types: Vec::new(),
                tags: Vec::new(),
                visibility: vec![mem_rs::Visibility::Workspace],
                limit: REMEMBERED_SHOWN,
            },
        ))
        .ok()?;

    if found.is_empty() {
        return None;
    }

    let lines: Vec<String> = found
        .iter()
        .map(|hit| {
            let title = hit.item.title.as_deref().unwrap_or("(untitled)");
            let origin = if hit.source == "filesystem-mcp" {
                " [fs-mcp]"
            } else {
                ""
            };
            format!(
                "- [{}{origin}] {title}: {}",
                hit.item.item_type.as_str(),
                hit.text
            )
        })
        .collect();

    Some(format!(
        "Recorded about this project (search the rest with memory_search):\n{}",
        clamp(&lines.join("\n"), NOTES_LIMIT)
    ))
}

/// Keep the status line's stable binary in step with the installed plugin.
///
/// Only when a stable copy already exists, i.e. the status line was installed:
/// users who never asked for it should not get a copy of the binary written
/// into their data directory. After a plugin update this is what moves the
/// status line onto the new version, with no path in settings to rewrite.
fn refresh_status_line_binary() {
    let Some(data) = paths::plugin_data() else {
        return;
    };
    if install::stable_binary(&data).exists() {
        // Best effort: a failed refresh leaves the previous, working copy.
        let _ = install::sync_binary(&data);
    }
}

fn effective_compact_for(state_dir: &Path, config: &Config, session_id: Option<&str>) -> f64 {
    let active_plan = harness_core::ultragoal::status(state_dir, None).filter(|p| !p.is_complete());
    let mode_active = harness_core::store::continuation(state_dir).is_some()
        || active_plan.is_some()
        || modes::active(state_dir, modes::Scope::from_session(session_id))
            .is_ok_and(|m| !m.is_empty());
    active_plan
        .and_then(|p| p.compact_percent)
        .unwrap_or_else(|| config.effective_compact_percent(mode_active))
}

fn failure_loop_message(tool: &str, count: u32) -> String {
    format!(
        "{tool} has now failed the same way {count} times in a row. Stop retrying: \
         re-read the error, form a hypothesis about the cause, and test that with a \
         single targeted check (never run the full test suite in a loop). If stuck, \
         escalate to an independent advisor via `omh ask` or `mcp__omh__ask` with \
         `role: \"critic\"` or `\"architect\"` and `--strip-comments` (`strip_comments: true`), \
         or tell the user what is blocking you."
    )
}

/// Match the prompt against user-defined keywords and inject what they carry.
///
/// Under `Dialect::Antigravity` (`PreInvocation`), also delivers any pending
/// failure-loop escalation, periodic `notes.md` anti-drift refresh, or context
/// compaction directive accumulated during `PostToolUse` (whose Antigravity
/// response schema only allows `overwriteResult` and drops advisory context).
fn user_prompt(input: &HookInput) {
    let is_antigravity = harness_core::dialect() == harness_core::Dialect::Antigravity;
    let prompt = input.prompt();
    if prompt.is_none() && !is_antigravity {
        return;
    }

    let state_dir = input.state_dir();
    let config = Config::load(&state_dir);
    let now = now_unix_secs();

    let mut sections: Vec<String> = prompt
        .map(|p| {
            config
                .keywords_for(p)
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let session_id = input.session_id.as_deref();
    let effective_compact =
        is_antigravity.then(|| effective_compact_for(&state_dir, &config, session_id));
    let mut pending_failure: Option<String> = None;
    let mut should_refresh = false;
    let mut nudge_compact: Option<(f64, f64)> = None;

    if prompt.is_some() || state_dir.is_dir() {
        let _ = State::update(&state_dir, |state| {
            let stats = state.session_mut(input.session_id.as_deref());
            if prompt.is_some() {
                stats.prompt_at = Some(now);
            }
            if let Some(compact_threshold) = effective_compact {
                if stats.should_refresh_notes(
                    now,
                    config.continuation.refresh_interval_secs,
                    config.continuation.refresh_every_tools,
                ) {
                    stats.mark_notes_refreshed(now);
                    should_refresh = true;
                }
                if let Some(used) = stats.last_context_percent
                    && used >= compact_threshold
                    && stats
                        .compaction_nudged_at_tools
                        .is_none_or(|last| stats.tools.saturating_sub(last) >= 20)
                {
                    stats.compaction_nudged_at_tools = Some(stats.tools);
                    nudge_compact = Some((used, compact_threshold));
                }
                if let Some(failure) = &mut stats.last_failure
                    && State::is_failure_loop(failure.count)
                    && failure.notified_count < failure.count
                {
                    failure.notified_count = failure.count;
                    pending_failure = Some(failure_loop_message(&failure.tool, failure.count));
                }
            }
        });
    }

    if let Some(msg) = pending_failure {
        sections.push(msg);
    }
    if should_refresh
        && let Some(compact_threshold) = effective_compact
        && let Ok(raw) = fs::read_to_string(harness_core::store::notes_file(&state_dir))
    {
        let notes = raw.trim();
        if !notes.is_empty() {
            sections.push(format!(
                "[Periodic Instruction Refresh — anti-drift heartbeat]\n{}\n\nReminder: Run ONLY targeted unit tests during iteration (`cargo test -p <crate> <test_name> --quiet`); compact context at {:.0}%.",
                clamp(notes, NOTES_LIMIT),
                compact_threshold
            ));
        }
    }
    if let Some((used, threshold)) = nudge_compact {
        sections.push(format!(
            "[Context Compaction Directive]: Context window is {used:.0}% full (threshold: {threshold:.0}%). Discard volatile intermediate logs and compact context (`/compact`) at this unit boundary before starting the next task."
        ));
    }

    if sections.is_empty() {
        return;
    }

    let _ = HookOutput::context(&input.hook_event_name, sections.join("\n\n")).emit();
}

fn deny_pre_tool(
    input: &HookInput,
    state_dir: &Path,
    target: Option<String>,
    reason: String,
) -> ExitCode {
    harness_core::events::record(
        state_dir,
        harness_core::events::HookEventRecord {
            at: harness_core::text::now(),
            kind: harness_core::events::EventKind::PreToolDenied,
            dialect: dialect_name().to_string(),
            hook: input.hook_event_name.clone(),
            session_id: input.session_id.clone(),
            tool: input.effective_tool_name().map(str::to_string),
            target,
            reason: reason.clone(),
            duration_ms: None,
        },
    );
    let _ = HookOutput::permission(
        &input.hook_event_name,
        PermissionDecision::Deny,
        reason.clone(),
    )
    .emit();
    eprintln!("[omh] blocked: {reason}");

    // Antigravity parses `{"decision":"deny","reason":...}` from stdout on
    // exit 0; Claude Code and Cursor rely on `EXIT_BLOCK` (2) as the hard gate.
    if harness_core::dialect() == harness_core::Dialect::Antigravity {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_BLOCK as u8)
    }
}

/// Refuse tampered pinned files, forbidden tools, protected file edits, sibling
/// file-lease conflicts, irreversible commands, and excessive consecutive
/// full-suite test runs before they execute.
///
/// Both halves of the refusal are sent: the JSON verdict is what the model
/// reads and learns from, while [`EXIT_BLOCK`] is what actually stops the call
/// and cannot be overridden.
fn pre_tool(input: &HookInput) -> ExitCode {
    let state_dir = input.state_dir();
    let project_root = input.project_root();
    let config = Config::load(&state_dir);

    if let Err(hit) = config.verify_pinned_files(&project_root) {
        return deny_pre_tool(input, &state_dir, Some(hit.target), hit.reason);
    }

    if let Some(tool_name) = input.effective_tool_name()
        && let Some(hit) = config.tool_guard_for(tool_name)
    {
        return deny_pre_tool(input, &state_dir, Some(tool_name.to_string()), hit.reason);
    }

    let paths = input.target_paths();
    let texts = input.written_texts();
    if (!paths.is_empty() || !texts.is_empty())
        && let Some(hit) = config.file_guard_for(&project_root, &paths, &texts)
    {
        return deny_pre_tool(input, &state_dir, Some(hit.target), hit.reason);
    }

    if !paths.is_empty()
        && let Some(conflict) = harness_core::leases::check_access(
            &state_dir,
            &project_root,
            input.session_id.as_deref(),
            &paths,
        )
    {
        return deny_pre_tool(
            input,
            &state_dir,
            Some(conflict.target.clone()),
            conflict.reason(),
        );
    }

    if let Some(command) = input.command() {
        if let Some(hit) = config.guard_for(&command) {
            return deny_pre_tool(input, &state_dir, Some(command), hit.reason);
        }

        if harness_core::store::is_broad_test_command(&command)
            && config.continuation.max_broad_test_streak > 0
        {
            let loaded = State::load(&state_dir);
            let streak = loaded
                .session(input.session_id.as_deref())
                .map_or(0, |s| s.broad_test_streak);
            if streak >= config.continuation.max_broad_test_streak {
                return deny_pre_tool(
                    input,
                    &state_dir,
                    Some(command),
                    format!(
                        "Blocked unscoped full-suite test run ({streak} consecutive broad runs). \
                         Run ONLY the specific test(s) for the code you changed \
                         (e.g. `cargo test -p <crate> <test_name> --quiet`) while iterating, \
                         and reserve the full test suite for the final completion gate."
                    ),
                );
            }
        }
    }

    ExitCode::SUCCESS
}

fn has_tool_error(input: &HookInput) -> bool {
    match input.field("error") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(err)) => !err.trim().is_empty(),
        Some(_) => true,
    }
}

/// Count the call, remember touched files, and note that things work again.
///
/// Runs on every successful tool call, not just file writes: the status line
/// counts all of them, and clearing a failure streak is the other half of
/// detecting one - without it a success between two identical failures would
/// still read as a loop.
fn post_tool(input: &HookInput) {
    // Antigravity sends failed tool calls to `PostToolUse` with a non-null
    // `"error"` field (string or structured object) instead of a separate
    // `PostToolUseFailure` event.
    if has_tool_error(input) {
        post_tool_failure(input);
        return;
    }

    let is_antigravity = harness_core::dialect() == harness_core::Dialect::Antigravity;
    let state_dir = input.state_dir();
    let config = Config::load(&state_dir);
    let now = now_unix_secs();
    let session_id = input.session_id.as_deref();
    let effective_compact = effective_compact_for(&state_dir, &config, session_id);

    let touched_paths: Vec<String> = input
        .target_paths()
        .into_iter()
        .map(|path| slash(Path::new(&path)))
        .collect();
    let command = input.command();
    let broad_test = command
        .as_deref()
        .is_some_and(harness_core::store::is_broad_test_command);
    let targeted_test = command
        .as_deref()
        .is_some_and(harness_core::store::is_targeted_test_command);

    // The Skill tool names its target in `tool_input.skill`.
    let skill = (input.tool_name() == Some("Skill"))
        .then(|| {
            input
                .tool_input()?
                .get("skill")?
                .as_str()
                .map(str::to_string)
        })
        .flatten();

    let mut current_streak = 0u32;
    let mut should_refresh = false;
    let mut nudge_compact: Option<(f64, f64)> = None;

    // A state file that cannot be written is not worth failing a tool call over.
    let _ = State::update(&state_dir, |state| {
        let stats = state.session_mut(input.session_id.as_deref());
        stats.tools = stats.tools.saturating_add(1);
        stats.tools_since_refresh = stats.tools_since_refresh.saturating_add(1);
        if let Some(name) = &skill {
            stats.skills = stats.skills.saturating_add(1);
            stats.last_skill = Some(name.clone());
        }
        if targeted_test {
            stats.broad_test_streak = 0;
        } else if broad_test {
            stats.broad_test_streak = stats.broad_test_streak.saturating_add(1);
        }
        current_streak = stats.broad_test_streak;

        // Under Antigravity, `PostToolUse` cannot inject advisory context; keep
        // the refresh and compaction markers pending so `PreInvocation` emits them.
        if !is_antigravity {
            if stats.should_refresh_notes(
                now,
                config.continuation.refresh_interval_secs,
                config.continuation.refresh_every_tools,
            ) {
                stats.mark_notes_refreshed(now);
                should_refresh = true;
            }

            if let Some(used) = stats.last_context_percent
                && used >= effective_compact
                && stats
                    .compaction_nudged_at_tools
                    .is_none_or(|last| stats.tools.saturating_sub(last) >= 20)
            {
                stats.compaction_nudged_at_tools = Some(stats.tools);
                nudge_compact = Some((used, effective_compact));
            }
        }

        stats.clear_failure();
        for path in &touched_paths {
            state.touch_file(path);
        }
    });

    if !touched_paths.is_empty()
        && let Some(sid) = session_id
    {
        harness_core::leases::touch_owner(&state_dir, sid);
    }

    let mut context_parts: Vec<String> = Vec::new();
    if broad_test {
        context_parts.push(format!(
            "[SELECTIVE TEST DISCIPLINE]: You ran an unscoped full test suite (`{}`). Do NOT run all tests after every edit. Run ONLY the targeted test(s) covering the code you modified (e.g. `cargo test -p <crate> <test_name> --quiet`), and run the full test suite only once at the final gate (streak: {}/{}).",
            command.as_deref().unwrap_or("test"),
            current_streak,
            config.continuation.max_broad_test_streak
        ));
    }
    if should_refresh
        && let Ok(raw) = fs::read_to_string(harness_core::store::notes_file(&state_dir))
    {
        let notes = raw.trim();
        if !notes.is_empty() {
            context_parts.push(format!(
                "[Periodic Instruction Refresh — anti-drift heartbeat]\n{}\n\nReminder: Run ONLY targeted unit tests during iteration (`cargo test -p <crate> <test_name> --quiet`); compact context at {:.0}%.",
                clamp(notes, NOTES_LIMIT),
                effective_compact
            ));
        }
    }
    if let Some((used, threshold)) = nudge_compact {
        context_parts.push(format!(
            "[Context Compaction Directive]: Context window is {used:.0}% full (threshold: {threshold:.0}%). Discard volatile intermediate logs and compact context (`/compact`) at this unit boundary before starting the next task."
        ));
    }

    if !context_parts.is_empty() {
        let _ = HookOutput::context(&input.hook_event_name, context_parts.join("\n\n")).emit();
    }
}

/// Notice when the same tool keeps failing the same way.
///
/// The value is not the individual failure - the model already sees that - but
/// the pattern across turns, which it does not: by the third identical failure
/// the approach is wrong, and retrying is the expensive way to find out.
fn post_tool_failure(input: &HookInput) {
    let Some(tool) = input
        .effective_tool()
        .map(|(name, _)| name)
        .or_else(|| input.tool_name())
    else {
        return;
    };

    let project = input.project_root();
    let state_dir = input.state_dir();
    let signature = failure_signature(input);
    let Ok(count) = State::update(&state_dir, |state| {
        let stats = state.session_mut(input.session_id.as_deref());
        stats.tools = stats.tools.saturating_add(1);
        stats.record_failure(tool, &signature)
    }) else {
        return;
    };

    if !State::is_failure_loop(count) {
        return;
    }

    let message = failure_loop_message(tool, count);

    // The verdict goes out before the notification. A channel is on a ten
    // second budget and this hook has five, so a slow webhook would eat the
    // budget and the model would never receive the warning - which is the one
    // thing this hook exists to deliver.
    let _ = HookOutput::context(&input.hook_event_name, message).emit();

    // Worth interrupting someone for: the session is stuck and will keep
    // burning turns until a person looks at it.
    notifycmd::notify_event(
        Some(&project),
        &state_dir,
        harness_core::notify::Event::FailureLoop,
        &format!("{tool} is stuck"),
        &format!("The same failure {count} times in a row: {signature}"),
    );
}

/// Drive zellij for `omh session`.
///
/// Reports the missing-multiplexer case up front, so the user is told to
/// install zellij rather than shown a failure from whichever subcommand they
/// happened to run first.
/// Sessions belonging to other projects are counted, not listed: their names
/// are not ours to show, but hiding them entirely would make `zellij
/// list-sessions` disagree with us for no visible reason.
fn others_note(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "
({count} live session{plural} belong to other projects)"
    )
}

fn run_session(action: SessionAction) -> ExitCode {
    use harness_core::session;

    if !session::available() {
        eprintln!(
            "session: zellij is not on PATH. Install it from https://zellij.dev; \
             on Windows, winget install zellij-org.zellij."
        );
        return ExitCode::FAILURE;
    }

    // Session names are qualified by project: zellij's sessions are
    // machine-global, so two checkouts both starting `build` would otherwise
    // share one. The caller keeps saying `build`; only zellij sees the rest.
    // A name that is already addressable - ours, or one the PSM skill wrote -
    // is used as it stands.
    let project = paths::project_id(&paths::project());

    let outcome = match action {
        SessionAction::Create { name } => {
            let full = session::address(&project, &name);
            session::create(&full).map(|()| format!("session {full}"))
        }
        SessionAction::Run {
            name,
            pane,
            cwd,
            command,
        } => {
            let full = session::address(&project, &name);
            session::run(&full, pane.as_deref(), cwd.as_deref(), &command)
                .map(|()| format!("started {} in {full}", command.join(" ")))
        }
        // Live sessions only. zellij keeps exited ones in its listing so they
        // can be resurrected, and reporting those would answer "what is
        // running" with a list of things that are not.
        SessionAction::List => session::list().map(|sessions| {
            let (live, exited) = session::partition(sessions);
            let mine: Vec<_> = live
                .iter()
                .filter(|s| session::belongs_to(&project, &s.name))
                .collect();
            // PSM names its sessions its own way, so they are neither ours nor
            // another project's. Shown by their full name, which is how they
            // are addressed.
            let psm: Vec<&str> = live
                .iter()
                .map(|s| s.name.as_str())
                .filter(|name| name.starts_with(session::PSM_PREFIX))
                .collect();
            let others = live.len() - mine.len() - psm.len();

            let mut out = if mine.is_empty() && psm.is_empty() {
                "no live sessions".to_string()
            } else {
                mine.iter()
                    .map(|s| session::unscoped(&project, &s.name).to_string())
                    .chain(psm.iter().map(|name| format!("{name} (psm)")))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if others > 0 {
                out.push_str(&others_note(others));
            }
            if !exited.is_empty() {
                out.push_str(&format!(
                    "\n({} exited session{} not shown; zellij keeps them to resurrect)",
                    exited.len(),
                    if exited.len() == 1 { "" } else { "s" }
                ));
            }
            out
        }),
        SessionAction::Kill { name } => {
            let full = session::address(&project, &name);
            session::kill(&full).map(|()| format!("killed {full}"))
        }
        SessionAction::Delete { name, force } => {
            let full = session::address(&project, &name);
            session::delete(&full, force).map(|()| format!("deleted {full}"))
        }
    };

    match outcome {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("session: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Tell the configured channels the session has come to rest.
///
/// Stop fires at the end of every turn, so this is the noisiest event there is
/// and is off unless someone asks for it by name. It exists for the case of
/// watching a long unattended run from a phone.
fn notify_stop(project: &Path, state_dir: &Path) {
    notifycmd::notify_event(
        Some(project),
        state_dir,
        harness_core::notify::Event::Stop,
        "Session idle",
        "The agent has finished responding and is waiting for you.",
    );
}

/// Fingerprint a failure so repeats of the *same* problem can be recognized.
///
/// Built from the tool's own inputs rather than its error text: the message
/// often carries a timestamp, a path or a pid that differs every run, which
/// would make every failure look new.
fn failure_signature(input: &HookInput) -> String {
    input
        .command()
        .or_else(|| input.file_path().map(str::to_string))
        .unwrap_or_else(|| "<no input>".to_string())
}

fn has_background_activity(input: &HookInput) -> bool {
    input.field("fullyIdle").and_then(Value::as_bool) == Some(false)
        || input
            .field("background_tasks")
            .and_then(Value::as_array)
            .is_some_and(|tasks| !tasks.is_empty())
}

fn check_before_stop(
    project_root: &Path,
    state_dir: &Path,
    mode_verify_cmd: Option<&str>,
) -> Option<String> {
    let config = Config::load(state_dir);

    if let Err(hit) = config.verify_pinned_files(project_root) {
        return Some(format!(
            "[PINNED FILE TAMPERED] {}\nRestore `{}` before stopping.",
            hit.reason, hit.target
        ));
    }

    let verify_cmd = match (
        mode_verify_cmd,
        config.continuation.verify_command.as_deref(),
    ) {
        (Some(cmd), _) => Some(cmd.to_string()),
        (None, Some(cmd)) => Some(cmd.to_string()),
        (None, None) => harness_core::ultragoal::status(state_dir, None)
            .filter(|p| {
                !p.is_complete()
                    && p.stories
                        .iter()
                        .any(|s| s.status == harness_core::ultragoal::Status::InProgress)
            })
            .and_then(|p| p.verify_command),
    }
    .filter(|cmd| !cmd.trim().is_empty());

    if let Some(cmd) = verify_cmd {
        let outcome = harness_core::store::run_oracle(
            &cmd,
            project_root,
            config.continuation.verify_timeout_secs,
        );
        if !outcome.passed {
            return Some(format!(
                "[ORACLE FAIL] Verification command `{cmd}` failed (exit {:?}). Fix the regression before stopping:\n\n{}",
                outcome.exit_code, outcome.output_tail
            ));
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopVerify {
    Passed,
    Continued,
    StoppedAtCapOrError,
}

fn verify_before_stop(
    input: &HookInput,
    state_dir: &Path,
    session_id: Option<&str>,
    mode_verify_cmd: Option<&str>,
) -> StopVerify {
    let project_root = input.project_root();
    let Some(failure_message) = check_before_stop(&project_root, state_dir, mode_verify_cmd) else {
        return StopVerify::Passed;
    };

    harness_core::events::record(
        state_dir,
        harness_core::events::HookEventRecord {
            at: harness_core::text::now(),
            kind: harness_core::events::EventKind::StopBlocked,
            dialect: dialect_name().to_string(),
            hook: input.hook_event_name.clone(),
            session_id: input.session_id.clone(),
            tool: None,
            target: mode_verify_cmd.map(str::to_string),
            reason: failure_message.clone(),
            duration_ms: None,
        },
    );

    let cap = Config::load(state_dir).continuation.max_iterations;
    let Ok(granted) = State::update(state_dir, |state| {
        let stats = state.session_mut(session_id);
        let granted = stats.grant_continuation(cap);
        if granted.is_none() {
            stats.continuations = 0;
        }
        granted
    }) else {
        eprintln!(
            "[omh] state is unwritable, so the stop-verification retry cap cannot be enforced. Not continuing."
        );
        return StopVerify::StoppedAtCapOrError;
    };

    let Some(iteration) = granted else {
        eprintln!(
            "[omh] stop verification failed after {cap} iterations; allowing stop to prevent an unbounded loop."
        );
        return StopVerify::StoppedAtCapOrError;
    };

    let _ = HookOutput::context(
        &input.hook_event_name,
        format!("{failure_message}\n\n(Verification retry {iteration} of at most {cap}.)"),
    )
    .emit();
    StopVerify::Continued
}

/// Feed continuation instructions back when the model tries to stop.
///
/// Active only while `.omh/continue.md` exists, so the mode cannot outlive
/// the user's intent by accident - deleting the file ends it.
///
/// `additionalContext` here really does resume the session; this was verified
/// against a live session rather than taken from the docs, which disagree with
/// each other about the shape (see AGENTS.md). Two findings from that test
/// shape the code below:
///
/// - Claude Code does **not** stop the loop. `stop_hook_active` is set from the
///   second Stop onward but the session continues for as long as this hook
///   keeps answering, so the cap below is the only thing bounding a runaway.
/// - A top-level `continue: false` suppresses the reply altogether, which is
///   why nothing here emits one.
fn stop(input: &HookInput) {
    // Subagents or background commands are still in flight (e.g. Antigravity
    // `fullyIdle: false` or non-empty `background_tasks`); the turn is paused
    // awaiting their wakeup, not idle.
    if has_background_activity(input) {
        return;
    }

    let project = input.project_root();
    let state_dir = input.state_dir();
    let session_id = input.session_id.as_deref();

    // Some stops are not ours to argue with, whatever any mode says.
    if let Some(reason) = unarguable_stop(input) {
        eprintln!("[omh] not continuing: the turn ended with {reason:?}");
        return;
    }

    // An active workflow outranks continue.md: it is a skill mid-run, while the
    // file is a standing instruction that outlives any one of them.
    if continue_active_mode(input, &state_dir, session_id) {
        return;
    }

    let Some(instructions) = harness_core::store::continuation(&state_dir) else {
        match verify_before_stop(input, &state_dir, session_id, None) {
            StopVerify::Continued => return,
            StopVerify::StoppedAtCapOrError => {
                notify_stop(&project, &state_dir);
                return;
            }
            StopVerify::Passed => {}
        }

        // Mode over: reset so the next activation starts from one. Only when
        // there is something to reset - Stop fires on every turn.
        let ran = State::update(&state_dir, |state| {
            let stats = state.session_mut(session_id);
            let ran = stats.continuations;
            if ran > 0 {
                stats.continuations = 0;
            }
            ran
        });

        // A mode that was running and now is not has finished - the moment a
        // long unattended run is worth reporting.
        if matches!(ran, Ok(count) if count > 0) {
            notifycmd::notify_event(
                Some(&project),
                &state_dir,
                harness_core::notify::Event::ModeComplete,
                "Workflow finished",
                "The active workflow mode has ended and the session is idle.",
            );
        }

        notify_stop(&project, &state_dir);
        return;
    };

    let cap = Config::load(&state_dir).continuation.max_iterations;
    let Ok(granted) = State::update(&state_dir, |state| {
        state.session_mut(session_id).grant_continuation(cap)
    }) else {
        // State is unwritable, so the loop could not be bounded. Stopping is
        // the safe direction.
        return;
    };

    let Some(iteration) = granted else {
        // Say why on stderr, where it reaches the hook log: emitting context
        // here is exactly what would continue the session we mean to end.
        eprintln!(
            "[omh] continuation stopped after {cap} iterations. Delete {} \
             or raise continuation.max_iterations in .omh/config.json.",
            slash(&harness_core::store::continuation_file(&state_dir))
        );
        return;
    };

    let message = format!(
        "Continuation mode is active ({}), iteration {iteration} of at most {cap}. \
         Outstanding instructions:\n\n{}\n\n\
         If they are genuinely complete, delete that file and say so. Otherwise keep going.",
        slash(&harness_core::store::continuation_file(&state_dir)),
        clamp(&instructions, NOTES_LIMIT)
    );
    let _ = HookOutput::context(&input.hook_event_name, message).emit();
}

/// Why this stop must be left alone, if it must.
///
/// Two kinds: the user asked to stop, and the context window ran out. Fighting
/// either would be obnoxious in the first case and futile in the second - a
/// continuation cannot fit where the turn already did not.
///
/// The field names come from oh-my-claudecode, which reads all four spellings.
/// None appeared in the `Stop` payloads captured here, so this may be dead
/// weight on current Claude Code - but it costs nothing and the alternative is
/// a loop that ignores a cancellation.
fn unarguable_stop(input: &HookInput) -> Option<String> {
    const CONTEXT: [&str; 12] = [
        "context_limit",
        "context_window",
        "context_exceeded",
        "context_full",
        "max_context",
        "token_limit",
        "max_tokens",
        "max_token_budget_exceeded",
        "max_invocations",
        "max_forced_invocations",
        "conversation_too_long",
        "input_too_long",
    ];
    const CANCELLED_EXACT: [&str; 7] = [
        "abort",
        "aborted",
        "cancel",
        "interrupt",
        "error",
        "terminal_custom_hook",
        "injected_response",
    ];
    const CANCELLED_PART: [&str; 5] = [
        "user_cancel",
        "user_interrupt",
        "ctrl_c",
        "manual_stop",
        "user_canceled",
    ];

    [
        "stop_reason",
        "stopReason",
        "terminationReason",
        "end_turn_reason",
        "reason",
    ]
    .iter()
    .filter_map(|key| input.field(key)?.as_str())
    .map(str::to_lowercase)
    .find(|reason| {
        CONTEXT.iter().any(|needle| reason.contains(needle))
            || CANCELLED_EXACT.contains(&reason.as_str())
            || CANCELLED_PART.iter().any(|needle| reason.contains(needle))
    })
}

/// Continue the highest-priority active mode, if one is running.
///
/// Returns whether this handled the stop. The iteration counter lives in the
/// mode's own state as `iteration`, where the skills already keep it, and the
/// ceiling is the mode's `max_iterations` when it set one - a skill knows its
/// own shape of work better than a global default does.
///
/// At the ceiling the mode is switched off rather than merely ignored, so it
/// cannot keep firing on every later turn of the session.
fn continue_active_mode(input: &HookInput, state_dir: &Path, session_id: Option<&str>) -> bool {
    // Shared state plus this session's, never another session's: continuing a
    // mode that belongs to a different session would hijack its work.
    let scope = match session_id {
        Some(session) => modes::Scope::Here(session),
        None => modes::Scope::Shared,
    };

    let Ok(active) = modes::active(state_dir, scope) else {
        return false;
    };
    let Some((mode, state)) = active.into_iter().next() else {
        return false;
    };

    let Some(document) = state.value.as_object().cloned() else {
        return false;
    };
    // Read everything wanted from the document before mutating it.
    let number = |key: &str| document.get(key).and_then(Value::as_u64);
    let text = |key: &str| {
        document
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };

    let cap = number("max_iterations")
        .unwrap_or_else(|| u64::from(Config::load(state_dir).continuation.max_iterations));
    let mode_verify_cmd = text("verify_command");
    let detail = [
        text("current_phase").map(|phase| format!("Phase: {phase}")),
        text("task_description")
            .or_else(|| text("prompt"))
            .map(|task| format!("Task: {task}")),
        mode_verify_cmd
            .as_ref()
            .map(|cmd| format!("Verify command: {cmd}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n");

    // Re-read and write the counter under a lock, rather than writing back the
    // document read earlier: a cancel landing in that gap would be undone by
    // this write. The counter has to be on disk before the decision, so a mode
    // that is switched off stays off even if this process dies immediately
    // after.
    let committed = modes::update(state_dir, &mode, state.session.as_deref(), |current| {
        // The file is gone: `state_clear` cancelled the mode while this hook was
        // running. Writing back the copy read earlier would resurrect it.
        let mut document = current?;

        // Someone cleared `active` while this hook was running. Their decision
        // is newer than ours; leave it alone and stop.
        if document.get("active").and_then(Value::as_bool) == Some(false) {
            return None;
        }

        let iteration = document
            .get("iteration")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        document.insert("iteration".to_string(), Value::from(iteration));
        if iteration > cap {
            document.insert("active".to_string(), Value::Bool(false));
        }
        Some((document, iteration))
    });

    let iteration = match committed {
        Ok(Some(iteration)) => iteration,
        // The mode was switched off underneath us.
        Ok(None) => {
            if verify_before_stop(input, state_dir, session_id, mode_verify_cmd.as_deref())
                != StopVerify::Continued
            {
                let project = input.project_root();
                notify_stop(&project, state_dir);
            }
            return true;
        }
        Err(_) => {
            // Without the counter on disk the cap can never be reached, so
            // continuing here is how a mode runs forever. `stop()` takes the
            // same position when state is unwritable: stopping is safe.
            eprintln!(
                "[omh] {mode} state is unwritable, so its iteration cap cannot be \
                 enforced. Not continuing."
            );
            return true;
        }
    };

    if iteration > cap {
        eprintln!(
            "[omh] {mode} stopped after {cap} iterations and was disabled. \
             Raise max_iterations in its state, or start it again."
        );
        return true;
    }

    let message = format!(
        "[{} - iteration {iteration} of at most {cap}] This mode is active and its work is \
         not finished. Keep going.\n{detail}\n\n\
         When it is genuinely complete, run /oh-my-harness:cancel to clear the state and exit \
         the mode - that is what ends the loop.",
        mode.to_uppercase()
    );
    let _ = HookOutput::context(&input.hook_event_name, message).emit();
    true
}

/// Re-state the durable facts before the conversation is compacted away.
///
/// Compaction is where hard-won context dies: the notes and the file list are
/// cheap to restate and expensive to rediscover.
fn pre_compact(input: &HookInput) {
    let project = input.project_root();
    let state_dir = input.state_dir();
    let mut sections = Vec::new();

    if let Ok(raw) = fs::read_to_string(harness_core::store::notes_file(&state_dir)) {
        let notes = raw.trim();
        if !notes.is_empty() {
            sections.push(format!("Project notes:\n\n{}", clamp(notes, NOTES_LIMIT)));
        }
    }

    if let Some(recorded) = remembered(&project, &state_dir) {
        sections.push(recorded);
    }

    if let Some(leases_block) =
        foreign_leases_section(&state_dir, input.session_id.as_deref(), now_unix_secs())
    {
        sections.push(leases_block);
    }
    if let Some(instructions) = harness_core::store::continuation(&state_dir) {
        sections.push(format!(
            "Continuation mode is active. Outstanding instructions:\n\n{}",
            clamp(&instructions, NOTES_LIMIT)
        ));
    }

    // Compaction is the last moment anything learned this turn still exists.
    // A hook cannot judge what was worth keeping, so it asks rather than
    // guessing - auto-capturing every session would fill memory with noise.
    sections.push(
        "Anything learned this session that should outlive it - a decision and why, a fact about \
         this project, a dead end worth not repeating - record it with memory_save now, before \
         this context is compacted away."
            .to_string(),
    );

    let recent = State::load(&state_dir).recent_files;
    if !recent.is_empty() {
        let listed: Vec<String> = recent
            .iter()
            .take(RECENT_FILES_SHOWN)
            .map(|path| format!("- {path}"))
            .collect();
        sections.push(format!("Files touched so far:\n{}", listed.join("\n")));
    }

    if sections.is_empty() {
        return;
    }

    let _ = HookOutput::context(&input.hook_event_name, sections.join("\n\n")).emit();
}

/// Keep the running-agent list current for the status line.
///
/// Start and stop are paired by `agent_id`, verified present on both events.
fn subagent(input: &HookInput, started: bool) {
    let Some(id) = input.field("agent_id").and_then(|value| value.as_str()) else {
        return;
    };
    let kind = input.agent_type.as_deref().unwrap_or("agent");

    let _ = State::update(&input.state_dir(), |state| {
        let stats = state.session_mut(input.session_id.as_deref());
        if started {
            stats.agent_started(id, kind);
        } else {
            stats.agent_stopped(id);
        }
    });
}

/// Close the session out: remove transient per-session failure/counters and
/// auto-release any file-ownership leases claimed by this session.
fn session_end(input: &HookInput) {
    let state_dir = input.state_dir();
    let project_root = input.project_root();
    let session_id = input.session_id.as_deref();
    if state_dir.join("state.json").is_file() {
        let _ = State::update(&state_dir, |state| {
            state.remove_session(session_id);
        });
    }
    harness_core::leases::release_session(&state_dir, &project_root, session_id);
}

/// Record one raw event, named after the event and the process that saw it.
fn capture() {
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return;
    }

    // Parse only to name the file; an unparseable event still gets written.
    let event = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("hook_event_name")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "unparsed".to_string());

    let dir = paths::state_dir().join("capture");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }

    let _ = fs::write(
        dir.join(format!("{event}-{}.json", std::process::id())),
        raw,
    );
}

/// Truncate on a char boundary, telling the reader that it happened.
fn clamp(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }

    let cut = text
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index <= limit)
        .last()
        .unwrap_or(0);

    format!("{}\n\n[notes truncated at {limit} bytes]", &text[..cut])
}

/// Run the diagnosis and render it, for `omh doctor`.
///
/// The report itself lives in [`doctor::report_for`] so that the `doctor` MCP tool,
/// the only form a skill can actually invoke, answers with exactly what is
/// printed here.
fn run_doctor(as_json: bool) {
    let project = paths::project();
    let report = doctor::report_for(&project, &paths::state_dir_for(&project));

    if as_json {
        println!("{report:#}");
        return;
    }

    println!("harness {}", text(&report["version"]));
    println!("target:      {}", text(&report["target"]));
    println!("executable:  {}", text(&report["runtime"]["executable"]));
    for key in [
        "plugin_root",
        "plugin_data",
        "project_dir",
        "claude_project_dir",
        "omh_state_dir",
        "claude_config",
        "state_dir",
    ] {
        println!("{key:<19} {}", text(&report["paths"][key]));
    }

    for install in report["installed_versions"]["installs"]
        .as_array()
        .into_iter()
        .flatten()
    {
        println!(
            "installed (claude): {} {}",
            text(&install["marketplace"]),
            text(&install["versions"]),
        );
    }
    for install in report["installed_versions"]["other_hosts"]["codex"]["installs"]
        .as_array()
        .into_iter()
        .flatten()
    {
        println!(
            "installed (codex):  {} {}",
            text(&install["marketplace"]),
            text(&install["versions"]),
        );
    }
    for install in report["installed_versions"]["other_hosts"]["antigravity"]
        .as_array()
        .into_iter()
        .flatten()
    {
        println!(
            "installed (agy):    {} {} ({})",
            text(&install["root"]),
            text(&install["version"]),
            text(&install["path"]),
        );
    }

    // A host updates by version number, so a newer build under an unchanged
    // number is invisible to it. Said plainly here, with the fix, because the
    // symptom is "nothing I changed has any effect" and that is a bad thing to
    // have to guess at.
    if report["installed_versions"]["stale"] == true {
        println!(
            "             none of those is {}, the version running here - the host \n\
             \x20            updates by version number, so bump it and re-run \n\
             \x20            `claude plugin marketplace update` + `claude plugin update`",
            env!("CARGO_PKG_VERSION"),
        );
    }

    let installed = report["status_line"]
        .as_array()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope["installed"] == true));
    let missing_status_bin = report["status_line"].as_array().is_some_and(|scopes| {
        scopes
            .iter()
            .any(|scope| scope["installed"] == true && scope["binary_exists"] == false)
    });
    let stale_status_bin = report["status_line"].as_array().is_some_and(|scopes| {
        scopes
            .iter()
            .any(|scope| scope["installed"] == true && scope["binary_current"] == false)
    });
    println!(
        "status line: {}",
        match (installed, missing_status_bin, stale_status_bin) {
            (true, true, _) => "installed (binary MISSING - run `omh install` to restore)",
            (true, false, true) => "installed (binary stale - run `omh install` to refresh)",
            (true, false, false) => "installed",
            (false, _, _) => "not installed",
        }
    );

    if let Some(agy_scopes) = report["antigravity_hooks"].as_array() {
        let agy_installed = agy_scopes.iter().any(|s| s["installed"] == true);
        let agy_missing = agy_scopes
            .iter()
            .any(|s| s["installed"] == true && s["binary_exists"] == false);
        let agy_stale = agy_scopes
            .iter()
            .any(|s| s["installed"] == true && s["binary_current"] == false);
        println!(
            "agy hooks:   {}",
            match (agy_installed, agy_missing, agy_stale) {
                (true, true, _) => "installed (binary MISSING - run `omh install` to restore)",
                (true, false, true) => "installed (binary stale - run `omh install` to refresh)",
                (true, false, false) => "installed",
                (false, _, _) => "not installed",
            }
        );
    }

    if report["hooks_disabled"] == true {
        println!("hooks:       DISABLED (run `omh hook enable` to re-arm)");
    }

    let config = &report["config"];
    if config["parses"] == false {
        println!(
            "config:      UNREADABLE, running on defaults ({})",
            text(&config["file"])
        );
    } else {
        println!(
            "config:      {} guards, {} keywords, ask {}",
            text(&config["guards"]),
            text(&config["keywords"]),
            if config["ask_enabled"] == true {
                "enabled"
            } else {
                "disabled"
            },
        );
    }

    let memory = &report["memory"];
    let ext_mem = &memory["external_fs_mcp"];
    let ext_suffix = if ext_mem["opens"] == true {
        " (+ fs-mcp memory2.db)"
    } else {
        ""
    };
    if memory["exists"] == false {
        if ext_mem["opens"] == true {
            println!(
                "memory:      bridged read-only to {}",
                text(&ext_mem["database"])
            );
        } else {
            println!("memory:      none yet");
        }
    } else if memory["opens"] == true {
        println!("memory:      {}{ext_suffix}", text(&memory["database"]));
    } else {
        println!("memory:      FAILED TO OPEN - {}", text(&memory["error"]));
    }

    if let Some(leases) = report["leases"].as_array()
        && !leases.is_empty()
    {
        println!("leases:      {} active", leases.len());
    }
    if let Some(events) = report["recent_hook_events"].as_array()
        && !events.is_empty()
    {
        println!(
            "hook events: {} recent (latest: {} — {})",
            events.len(),
            text(&events[0]["hook"]),
            text(&events[0]["reason"])
        );
    }

    let active: Vec<String> = report["modes"]
        .as_array()
        .map(|modes| {
            modes
                .iter()
                .filter(|mode| mode["active"] == true)
                .map(|mode| text(&mode["mode"]))
                .collect()
        })
        .unwrap_or_default();
    if !active.is_empty() {
        println!("active modes: {}", active.join(", "));
    }
}

/// Render a report field for a terminal, spelling absence rather than `null`.
fn text(value: &Value) -> String {
    match value {
        Value::Null => "<unset>".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_short_text_intact() {
        assert_eq!(clamp("short", 64), "short");
    }

    /// Slicing a multi-byte string by a raw byte offset panics; notes are
    /// user-written prose and will contain such characters.
    #[test]
    fn clamp_respects_char_boundaries() {
        let text = "\u{43f}\u{440}\u{43e}\u{435}\u{43a}\u{442}".repeat(20);
        let clamped = clamp(&text, 10);

        assert!(clamped.contains("truncated"));
        assert!(text.starts_with(clamped.split("\n\n").next().unwrap()));
    }

    #[test]
    fn background_activity_and_tool_error_detection_handle_host_payload_variants() {
        let not_idle: HookInput =
            serde_json::from_str(r#"{"hookEventName":"Stop","fullyIdle":false}"#).unwrap();
        assert!(has_background_activity(&not_idle));

        let with_bg: HookInput =
            serde_json::from_str(r#"{"hook_event_name":"Stop","background_tasks":["t1"]}"#)
                .unwrap();
        assert!(has_background_activity(&with_bg));

        let idle: HookInput = serde_json::from_str(
            r#"{"hookEventName":"Stop","fullyIdle":true,"background_tasks":[]}"#,
        )
        .unwrap();
        assert!(!has_background_activity(&idle));

        let str_err: HookInput =
            serde_json::from_str(r#"{"hookEventName":"PostToolUse","error":"exit 1"}"#).unwrap();
        assert!(has_tool_error(&str_err));

        let obj_err: HookInput = serde_json::from_str(
            r#"{"hookEventName":"PostToolUse","error":{"code":"DENIED","message":"blocked"}}"#,
        )
        .unwrap();
        assert!(has_tool_error(&obj_err));

        let null_err: HookInput =
            serde_json::from_str(r#"{"hookEventName":"PostToolUse","error":null}"#).unwrap();
        assert!(!has_tool_error(&null_err));

        let blank_err: HookInput =
            serde_json::from_str(r#"{"hookEventName":"PostToolUse","error":"   "}"#).unwrap();
        assert!(!has_tool_error(&blank_err));
    }

    #[test]
    fn dormant_ultragoal_does_not_fire_verify_command_until_a_story_is_in_progress() {
        let dir = std::env::temp_dir().join(format!("omh-stop-ug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state_dir = dir.join(".omh");
        fs::create_dir_all(&state_dir).unwrap();

        harness_core::ultragoal::create_with_options(
            &state_dir,
            "Test brief",
            &["Story 1::Do work".to_string()],
            harness_core::ultragoal::GoalMode::Aggregate,
            None,
            Some("exit 1"),
            None,
        )
        .unwrap();

        // Pending story (not started): stop check must ignore the plan's verify_command.
        assert!(check_before_stop(&dir, &state_dir, None).is_none());

        // Started story (`InProgress`): stop check must run the plan's verify_command.
        harness_core::ultragoal::start(&state_dir, None, false, None).unwrap();
        let failed = check_before_stop(&dir, &state_dir, None);
        assert!(failed.is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
