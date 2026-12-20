//! Hook event contract, multi-host verdict dialects, and shared runtime state
//! for `oh-my-harness`.
//!
//! Coding agents invoke hooks as plain OS processes: an event arrives as JSON on
//! stdin, a verdict leaves as JSON on stdout, and the exit code or verdict
//! fields decide whether the action is blocked or augmented with context.
//! `harness-core` models that wire contract across all three supported dialects
//! ([`Dialect::Claude`], [`Dialect::Cursor`], and [`Dialect::Antigravity`]) and
//! houses the pure/file-backed subsystems ([`events`], [`graph`], [`handles`],
//! [`leases`], [`memory`], [`modes`], [`notify`], [`paths`], [`session`],
//! [`store`], [`text`], [`ultragoal`], [`worktree`]) consumed by the `omh`
//! binary in `harness-cli` (hook roles, status line, and 34-tool MCP server).

#![warn(missing_docs)]

pub mod events;
pub mod graph;
pub mod handles;
pub mod leases;
pub mod memory;
pub mod modes;
pub mod notify;
pub mod paths;
pub mod session;
pub mod store;
pub mod text;
pub mod ultragoal;
pub mod worktree;

use std::borrow::Cow;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

static EMPTY_JSON_OBJECT: LazyLock<Value> = LazyLock::new(|| Value::Object(Map::new()));

fn is_mcp_proxy_tool(raw_name: &str) -> bool {
    let lower = raw_name.trim().to_ascii_lowercase();
    canonical_tool_tail(&lower, "call_mcp_tool") || canonical_tool_tail(&lower, "callmcptool")
}

/// True when `raw_name` resolves to a mutating file tool or `blob_append` staging tool.
pub fn is_mutating_file_or_blob_tool(raw_name: &str) -> bool {
    let lower = raw_name.trim().to_ascii_lowercase();
    canonical_mutating_file_tool(&lower).is_some() || canonical_tool_tail(&lower, "blob_append")
}

/// Exit code that blocks the action outright.
///
/// Documented as overriding any JSON verdict on stdout — even an explicit
/// `"allow"` — with the reason taken from stderr. Reserve it for hard denials;
/// everything softer belongs in [`HookOutput`] with exit 0.
pub const EXIT_BLOCK: i32 = 2;

/// One hook event as delivered on stdin.
///
/// Only the fields common to every event are named. Event-specific payloads
/// (`tool_name`, `tool_input`, `prompt`, `source`, ...) land in [`Self::extra`]
/// so a new upstream event never turns into a deserialization failure — which,
/// on a `PreToolUse` hook, would stall a tool call rather than merely log.
#[derive(Debug, Clone, Deserialize)]
pub struct HookInput {
    /// Identifies the session across every event it emits (`session_id` in
    /// Claude/Cursor, `conversationId` in Antigravity).
    #[serde(alias = "conversationId")]
    pub session_id: Option<String>,
    /// Path to the session transcript (JSONL), for hooks that mine history.
    #[serde(alias = "transcriptPath")]
    pub transcript_path: Option<PathBuf>,
    /// Working directory the host agent is operating in.
    pub cwd: Option<PathBuf>,
    /// `default`, `plan`, `acceptEdits`, `auto`, `dontAsk`, `bypassPermissions`.
    pub permission_mode: Option<String>,
    /// Event name, e.g. `SessionStart`. Echoed back in `hookSpecificOutput`.
    /// Defaults to empty when a host (e.g. Cursor) omits `hook_event_name` in stdin;
    /// the CLI populates it from the invoked hook subcommand role.
    #[serde(default, alias = "hookEventName")]
    pub hook_event_name: String,
    /// Set only when the event came from a subagent.
    #[serde(alias = "agentType")]
    pub agent_type: Option<String>,
    /// Every field this struct does not name explicitly.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    #[serde(skip)]
    parsed_input_cache: OnceLock<Option<Value>>,
    #[serde(skip)]
    effective_cache: OnceLock<Option<(String, Value)>>,
}

impl HookInput {
    /// Read and parse one event from stdin.
    ///
    /// Claude Code closes stdin after writing the payload, so a plain read to
    /// EOF terminates; no timeout handling is needed on our side.
    pub fn from_stdin() -> io::Result<Self> {
        let mut raw = String::new();
        io::stdin().read_to_string(&mut raw)?;
        serde_json::from_str(&raw).map_err(io::Error::other)
    }

    /// Borrow an event-specific field that this struct does not name.
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.extra.get(key)
    }

    /// Tool under inspection on `PreToolUse` / `PostToolUse` and their variants.
    ///
    /// Claude Code and Cursor pass `tool_name` at the top level; Antigravity
    /// wraps the invocation in `toolCall: { id, name, args }`.
    pub fn tool_name(&self) -> Option<&str> {
        self.field("tool_name")
            .and_then(Value::as_str)
            .or_else(|| self.field("toolCall")?.get("name")?.as_str())
    }

    /// Raw prompt text on `UserPromptSubmit` / `PreInvocation`.
    pub fn prompt(&self) -> Option<&str> {
        self.field("prompt")
            .or_else(|| self.field("lastUserInput"))?
            .as_str()
    }

    /// Start reason on `SessionStart`: `startup`, `resume`, `clear` or `fork`.
    pub fn source(&self) -> Option<&str> {
        self.field("source")?.as_str()
    }

    /// Arguments the tool was called with, shape depending on the tool.
    pub fn tool_input(&self) -> Option<&Value> {
        self.field("tool_input")
            .or_else(|| self.field("toolCall")?.get("args"))
    }

    /// Arguments the tool was called with, parsing a JSON-stringified object
    /// when a host delivers `tool_input` or `toolCall.args` as a JSON string.
    pub fn parsed_tool_input(&self) -> Option<Cow<'_, Value>> {
        self.parsed_tool_input_ref().map(Cow::Borrowed)
    }

    fn parsed_tool_input_ref(&self) -> Option<&Value> {
        let raw = self.tool_input()?;
        if matches!(raw, Value::String(s) if s.trim_start().starts_with('{')) {
            let cached = self
                .parsed_input_cache
                .get_or_init(|| try_parse_json_object_str(raw));
            if let Some(parsed) = cached.as_ref() {
                return Some(parsed);
            }
        }
        Some(raw)
    }

    /// Resolve the underlying tool name and argument object, unwrapping proxy
    /// wrappers such as `call_mcp_tool` (`ToolName` + `Arguments`) up to depth 4
    /// and parsing JSON-stringified argument objects.
    ///
    /// Lazy-loaded MCP servers route every tool call through a host wrapper
    /// whose `tool_name` is `call_mcp_tool` (or `mcp__...__call_mcp_tool`) and
    /// whose real tool name and arguments live inside `tool_input`. Guards that
    /// only inspect the outer name or outer `tool_input` would miss every
    /// lazy-loaded `write_file`, `edit_file`, or `run_command` call.
    pub fn effective_tool(&self) -> Option<(&str, Cow<'_, Value>)> {
        self.effective_tool_ref()
            .map(|(name, val)| (name, Cow::Borrowed(val)))
    }

    fn effective_tool_ref(&self) -> Option<(&str, &Value)> {
        let mut name = self.tool_name()?;
        let mut input = self.parsed_tool_input_ref().unwrap_or(&EMPTY_JSON_OBJECT);

        let mut needs_owned = false;
        for _ in 0..4 {
            if !is_mcp_proxy_tool(name) {
                break;
            }
            let inner_name = input
                .get("ToolName")
                .or_else(|| input.get("tool_name"))
                .or_else(|| input.get("toolName"))
                .and_then(Value::as_str);
            let inner_args = input
                .get("Arguments")
                .or_else(|| input.get("arguments"))
                .filter(|v| !v.is_null());
            match (inner_name, inner_args) {
                (Some(n), Some(a)) => {
                    if matches!(a, Value::String(s) if s.trim_start().starts_with('{')) {
                        needs_owned = true;
                        break;
                    }
                    name = n;
                    input = a;
                }
                (Some(n), None) => {
                    name = n;
                    input = &EMPTY_JSON_OBJECT;
                }
                _ => break,
            }
        }
        if !needs_owned {
            return Some((name, input));
        }

        let cached = self.effective_cache.get_or_init(|| {
            let mut cur_name = self.tool_name()?.to_string();
            let mut cur_input = self
                .parsed_tool_input_ref()
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            for _ in 0..4 {
                if !is_mcp_proxy_tool(&cur_name) {
                    break;
                }
                let inner_name = cur_input
                    .get("ToolName")
                    .or_else(|| cur_input.get("tool_name"))
                    .or_else(|| cur_input.get("toolName"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let inner_args = cur_input
                    .get("Arguments")
                    .or_else(|| cur_input.get("arguments"))
                    .filter(|v| !v.is_null())
                    .map(|a| try_parse_json_object_str(a).unwrap_or_else(|| a.clone()));
                match (inner_name, inner_args) {
                    (Some(n), Some(a)) => {
                        cur_name = n;
                        cur_input = a;
                    }
                    (Some(n), None) => {
                        cur_name = n;
                        cur_input = Value::Object(Map::new());
                    }
                    _ => break,
                }
            }
            Some((cur_name, cur_input))
        });
        cached.as_ref().map(|(n, v)| (n.as_str(), v))
    }

    /// Underlying tool name after unwrapping `call_mcp_tool` proxy wrappers.
    pub fn effective_tool_name(&self) -> Option<&str> {
        self.effective_tool_ref()
            .map(|(name, _)| name)
            .or_else(|| self.tool_name())
    }

    /// Command line of a shell call.
    ///
    /// The full command line, with any separate `args` folded back in.
    ///
    /// Covers the built-in `Bash` tool and MCP shell tools alike - both name
    /// the field `command`. That matters for guarding: a rule that only looked
    /// at `Bash` would wave the same command through an MCP server untouched,
    /// and a rule that read `command` without `args` would wave through
    /// anything sent as a program plus an argument list.
    ///
    /// Field names here were read off real events rather than the reference
    /// docs, which mark several as inferred and get two of them wrong.
    pub fn command(&self) -> Option<String> {
        let effective = self.effective_tool();
        let tool_name = effective
            .as_ref()
            .map(|(name, _)| *name)
            .or_else(|| self.tool_name());
        if tool_name.is_some_and(|name| canonical_tool_tail(name, "guard_check")) {
            return None;
        }

        fn cmd_in(map: &Value) -> Option<String> {
            let val = map.get("command").or_else(|| map.get("CommandLine"))?;
            match val {
                Value::String(s) => Some(s.clone()),
                Value::Array(items) => {
                    let parts: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                    (!parts.is_empty()).then(|| parts.join(" "))
                }
                _ => None,
            }
        }
        let eff_input = effective.map(|(_, input)| input);
        let parsed_input = self.parsed_tool_input();
        let (command, args_val) = if let Some(ref input) = eff_input
            && let Some(cmd) = cmd_in(input)
        {
            (cmd, input.get("args"))
        } else if let Some(ref input) = parsed_input
            && let Some(cmd) = cmd_in(input)
        {
            (cmd, input.get("args"))
        } else {
            let raw_val = self
                .field("command")
                .or_else(|| self.field("CommandLine"))?;
            let cmd = match raw_val {
                Value::String(s) => s.clone(),
                Value::Array(items) => {
                    let parts: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                    if parts.is_empty() {
                        return None;
                    }
                    parts.join(" ")
                }
                _ => return None,
            };
            (cmd, self.field("args"))
        };

        // Some MCP shell tools take the program and its arguments separately,
        // so `command` alone is just `git` and the guard patterns - which match
        // a whole command line - never fire. Splitting argv was a working way
        // to get `git reset --hard` past a guard that blocks it as one string.
        // Verified against filesystem-mcp-rs, whose `run_command` appends
        // `args` to `command`.
        let args = match args_val {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            Some(Value::String(raw)) => serde_json::from_str::<Vec<Value>>(raw)
                .ok()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default(),
            _ => String::new(),
        };

        Some(if args.is_empty() {
            command
        } else {
            format!("{command} {args}")
        })
    }

    /// Target of a file-writing call.
    ///
    /// The built-in `Edit`/`Write` tools use `file_path` and pass the
    /// platform's own separators; MCP filesystem tools use `path` and tend to
    /// pass forward slashes; Antigravity built-in tools use `Path` or
    /// `TargetFile`. Callers that care about identity should normalize.
    pub fn file_path(&self) -> Option<&str> {
        fn path_in(map: &Value) -> Option<&Value> {
            map.get("file_path")
                .or_else(|| map.get("path"))
                .or_else(|| map.get("Path"))
                .or_else(|| map.get("TargetFile"))
        }
        self.effective_tool_ref()
            .and_then(|(_, input)| path_in(input))
            .or_else(|| self.parsed_tool_input_ref().and_then(path_in))
            .or_else(|| {
                self.field("file_path")
                    .or_else(|| self.field("path"))
                    .or_else(|| self.field("Path"))
                    .or_else(|| self.field("TargetFile"))
            })?
            .as_str()
    }

    /// Extract every file or directory path mutated by this tool invocation,
    /// deduplicated in encounter order.
    ///
    /// Gated strictly to mutating file, archive, and download tools so
    /// read-only tools (`read_text_file`, `read_file`, `view_file`, `grep_files`,
    /// `search_files`, `list_directory`, `get_file_info`, `tail_file`,
    /// `file_hash`, etc.) return an empty vector — reading a protected or
    /// pinned file is never blocked, and `recent_files` records only mutations.
    pub fn target_paths(&self) -> Vec<String> {
        let effective = self.effective_tool();
        let tool_name = effective
            .as_ref()
            .map(|(name, _)| *name)
            .or_else(|| self.tool_name());
        let Some(bare_tool) = tool_name.and_then(canonical_mutating_file_tool) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        let parsed_raw = self.parsed_tool_input();
        let eff_map = effective.as_ref().and_then(|(_, input)| input.as_object());
        let raw_map = parsed_raw.as_ref().and_then(|input| input.as_object());

        if let Some(map) = eff_map {
            collect_target_paths_from_map(map, bare_tool, &mut out);
        }
        if let Some(map) = raw_map
            && eff_map.is_none_or(|eff| !std::ptr::eq(eff, map))
        {
            collect_target_paths_from_map(map, bare_tool, &mut out);
        }
        collect_target_paths_from_map(&self.extra, bare_tool, &mut out);
        out
    }

    /// Extract every text payload written or staged by this tool invocation.
    ///
    /// Covers direct string fields (`content`, `Content`, `CodeContent`,
    /// `ReplacementContent`, `new_string`, `new_source`, `Replacement`),
    /// `filesystem-mcp-rs` `ContentRef` objects (`inline` text, `base64`
    /// decoded UTF-8, and `path` files read up to 1 MiB), `edits` / `Edits` /
    /// `ReplacementChunks` arrays (both native JSON arrays and stringified JSON
    /// arrays), and `blob_append` staging payloads (`text` and `dataBase64`).
    pub fn written_texts(&self) -> Vec<String> {
        let effective = self.effective_tool();
        let tool_name = effective
            .as_ref()
            .map(|(name, _)| *name)
            .or_else(|| self.tool_name());
        let bare_tool = match tool_name {
            Some(raw) => match canonical_mutating_file_tool(raw)
                .or_else(|| canonical_tool_tail(raw, "blob_append").then_some("blob_append"))
            {
                Some(tool) => tool,
                None => return Vec::new(),
            },
            None => "",
        };

        let mut out = Vec::new();
        let root = self.project_root();
        let parsed_raw = self.parsed_tool_input();
        let eff_map = effective.as_ref().and_then(|(_, input)| input.as_object());
        let raw_map = parsed_raw.as_ref().and_then(|input| input.as_object());

        if let Some(map) = eff_map {
            collect_written_texts_from_map(map, bare_tool, &root, &mut out);
        }
        if let Some(map) = raw_map
            && eff_map.is_none_or(|eff| !std::ptr::eq(eff, map))
        {
            collect_written_texts_from_map(map, bare_tool, &root, &mut out);
        }
        collect_written_texts_from_map(&self.extra, bare_tool, &root, &mut out);
        out
    }

    /// Effective workspace root for this hook event.
    ///
    /// Prefers non-empty `cwd`, then the first entry of Antigravity's
    /// `workspacePaths`, and finally [`paths::project`].
    pub fn project_root(&self) -> PathBuf {
        self.cwd
            .clone()
            .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty())
            .or_else(|| {
                self.field("workspacePaths")?
                    .as_array()?
                    .first()?
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(paths::project)
    }

    /// Directory the hook should keep its state in.
    ///
    /// The event's `cwd` (or `workspacePaths[0]`) is the project here;
    /// `CLAUDE_PROJECT_DIR` is not exported to every hook. Where that lands is
    /// [`paths::state_dir_for`]'s decision, not this method's, so a hook and
    /// the CLI cannot disagree about where a session's state lives.
    pub fn state_dir(&self) -> PathBuf {
        paths::state_dir_for(&self.project_root())
    }
}

/// Permission verdict a `PreToolUse` hook returns.
///
/// The protocol defines exactly these two. Abstaining is not a third value: a
/// hook abstains by not setting the field at all, which is what happens when
/// nothing calls [`HookOutput::permission`]. An unrecognised value would be
/// dropped silently rather than reported, so there is no safe way to guess one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionDecision {
    /// Run the tool without prompting the user.
    Allow,
    /// Refuse the call; the reason is surfaced to the model.
    Deny,
}

/// The `hookSpecificOutput` object.
///
/// `hook_event_name` is mandatory and must echo the incoming event — Claude
/// Code routes the payload by it, and a mismatch is silently dropped rather
/// than reported.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSpecificOutput {
    /// Name of the hook event being answered (must match the incoming event).
    pub hook_event_name: String,
    /// Context text injected into the model's turn or continuation loop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,
    /// Permission verdict (`allow` or `deny`) for `PreToolUse` hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_decision: Option<PermissionDecision>,
    /// Human- and model-readable explanation attached to [`Self::permission_decision`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_decision_reason: Option<String>,
    /// Replacement prompt text when a prompt-submit hook rewrites user input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_prompt: Option<String>,
    /// Optional system notice surfaced by the host alongside the verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
}

impl HookSpecificOutput {
    fn new(event: &str) -> Self {
        Self {
            hook_event_name: event.to_string(),
            additional_context: None,
            permission_decision: None,
            permission_decision_reason: None,
            updated_prompt: None,
            system_message: None,
        }
    }
}

/// Which host's verdict dialect to speak.
///
/// The hook *protocol* is the same everywhere - JSON event on stdin, verdict on
/// stdout, exit 2 to block - but the verdict's shape is not. Claude Code and
/// Codex read `hookSpecificOutput`; Cursor reads a flat object with
/// `permission` and `additional_context`. Cursor documents that a permission
/// hook answering with JSON it cannot parse **blocks the action**, so guessing
/// one shape and hoping is not an option: a Claude-shaped verdict on Cursor
/// would refuse every tool call.
///
/// Which dialect to speak is not detected at runtime. The hook command line is
/// written by `omh manifest`, one file per host, so the host that will read the
/// answer is already known when the command is generated - it is passed in
/// rather than inferred from environment variables that may or may not be set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Dialect {
    /// `hookSpecificOutput`. Claude Code, and Codex, which copied it verbatim.
    #[default]
    Claude,
    /// Flat object: `permission` / `additional_context` / `followup_message`.
    Cursor,
    /// Antigravity (`agy` / Antigravity IDE / Antigravity 2.0) camelCase
    /// `protojson` contract (`decision`, `injectSteps`, always JSON on stdout).
    Antigravity,
}

/// Dialect for this process, set once from the command line before any hook runs.
///
/// A parameter instead would thread through ten functions that have no other
/// reason to know about it, and every verdict in one process must agree anyway:
/// the dialect is a property of the invocation, like the subcommand itself.
static DIALECT: OnceLock<Dialect> = OnceLock::new();
static EMITTED: AtomicBool = AtomicBool::new(false);

/// Fix the dialect for this process. Later calls are ignored, so the first
/// caller - `main`, reading the flag - wins over anything else.
pub fn set_dialect(dialect: Dialect) {
    let _ = DIALECT.set(dialect);
}

/// Return the verdict dialect configured for this process (defaults to [`Dialect::Claude`]).
pub fn dialect() -> Dialect {
    DIALECT.get().copied().unwrap_or_default()
}

/// Ensure hosts whose hook decoder requires a JSON object on stdout (Antigravity's
/// `protojson.Unmarshal`) receive a valid no-op verdict when a hook role finishes silently.
///
/// Antigravity's `PreToolUse` contract requires an explicit `"decision": "allow"`
/// and treats `{}` (`decision == ""`) as a hard denial, whereas `SessionStart`,
/// `PreInvocation`, `PostToolUse`, and `Stop` treat `{}` as no-op.
pub fn finish_hook_stdout_for(event_name: &str) {
    if dialect() == Dialect::Antigravity && !EMITTED.swap(true, Ordering::SeqCst) {
        if matches!(event_name, "PreToolUse" | "preToolUse" | "pre-tool") {
            println!("{{\"decision\":\"allow\"}}");
        } else {
            println!("{{}}");
        }
    }
}

/// Emit `{}` for non-`PreToolUse` Antigravity hook roles that finish silently.
pub fn finish_hook_stdout() {
    finish_hook_stdout_for("");
}

/// The JSON verdict written to stdout.
///
/// Every field is optional: an empty output is the "no opinion" answer, and
/// emitting nothing at all is equally valid.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HookOutput {
    /// Optional top-level continuation flag in Claude Code's legacy output schema.
    #[serde(rename = "continue", skip_serializing_if = "Option::is_none")]
    pub continue_: Option<bool>,
    /// Event-specific payload carrying context injection or permission verdicts.
    #[serde(rename = "hookSpecificOutput", skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,
}

impl HookOutput {
    /// Inject text into the model's context for this event.
    pub fn context(event: &str, text: impl Into<String>) -> Self {
        let mut specific = HookSpecificOutput::new(event);
        specific.additional_context = Some(text.into());
        Self {
            continue_: None,
            hook_specific_output: Some(specific),
        }
    }

    /// Answer a `PreToolUse` event with a permission verdict.
    pub fn permission(
        event: &str,
        decision: PermissionDecision,
        reason: impl Into<String>,
    ) -> Self {
        let mut specific = HookSpecificOutput::new(event);
        specific.permission_decision = Some(decision);
        specific.permission_decision_reason = Some(reason.into());
        Self {
            continue_: None,
            hook_specific_output: Some(specific),
        }
    }

    /// Render this verdict in `dialect`.
    ///
    /// `None` means "this host has no way to express that": the caller stays
    /// silent rather than printing something the host would reject. Cursor, for
    /// instance, documents `additional_context` on `sessionStart` and
    /// `postToolUse` but not on its prompt-submission event, so context offered
    /// there is dropped instead of guessed at.
    pub fn render(&self, dialect: Dialect) -> serde_json::Result<Option<String>> {
        match dialect {
            Dialect::Claude => serde_json::to_string(self).map(Some),
            Dialect::Cursor => match self.as_cursor() {
                Some(value) => serde_json::to_string(&value).map(Some),
                None => Ok(None),
            },
            Dialect::Antigravity => serde_json::to_string(&self.as_antigravity()).map(Some),
        }
    }

    /// Translate to Antigravity's `protojson` verdict object.
    fn as_antigravity(&self) -> Value {
        let Some(specific) = self.hook_specific_output.as_ref() else {
            return json!({});
        };

        if let Some(decision) = specific.permission_decision {
            let mut out = serde_json::Map::new();
            out.insert(
                "decision".to_string(),
                Value::from(match decision {
                    PermissionDecision::Allow => "allow",
                    PermissionDecision::Deny => "deny",
                }),
            );
            if let Some(reason) = &specific.permission_decision_reason {
                out.insert("reason".to_string(), Value::from(reason.clone()));
            }
            return Value::Object(out);
        }

        if let Some(text) = &specific.additional_context {
            match specific.hook_event_name.as_str() {
                "Stop" | "stop" => {
                    return json!({
                        "decision": "continue",
                        "reason": text,
                    });
                }
                "SessionStart" | "UserPromptSubmit" | "PreInvocation" | "PostInvocation" => {
                    return json!({
                        "injectSteps": [{
                            "systemMessage": {
                                "systemMessage": text,
                            }
                        }]
                    });
                }
                // Antigravity's `PostToolUse` response schema defines only
                // `overwriteResult` (replacing the tool output wholesale); drop
                // advisory nudges rather than feed unknown fields to protojson.
                _ => {}
            }
        }

        if matches!(
            specific.hook_event_name.as_str(),
            "PreToolUse" | "preToolUse"
        ) {
            return json!({ "decision": "allow" });
        }

        json!({})
    }

    /// Translate to Cursor's flat verdict object.
    fn as_cursor(&self) -> Option<serde_json::Value> {
        let specific = self.hook_specific_output.as_ref()?;
        let mut out = serde_json::Map::new();

        if let Some(decision) = specific.permission_decision {
            out.insert(
                "permission".to_string(),
                Value::from(match decision {
                    PermissionDecision::Allow => "allow",
                    PermissionDecision::Deny => "deny",
                }),
            );
            if let Some(reason) = &specific.permission_decision_reason {
                // `agent_message` reaches the model; `user_message` only the
                // human. A refusal the model cannot read would leave it
                // retrying the same blocked command.
                out.insert("agent_message".to_string(), Value::from(reason.clone()));
            }
        }

        // Cursor's `beforeSubmitPrompt` (`UserPromptSubmit`) and `preCompact`
        // (`PreCompact`) define no context field, while `stop` / `subagentStop`
        // resume the turn via `followup_message` rather than `additional_context`.
        if let Some(text) = &specific.additional_context {
            match specific.hook_event_name.as_str() {
                "UserPromptSubmit" | "beforeSubmitPrompt" | "PreCompact" | "preCompact" => {}
                "Stop" | "stop" | "SubagentStop" | "subagentStop" => {
                    out.insert("followup_message".to_string(), Value::from(text.clone()));
                }
                _ => {
                    out.insert("additional_context".to_string(), Value::from(text.clone()));
                }
            }
        }

        if out.is_empty() {
            None
        } else {
            Some(Value::Object(out))
        }
    }

    /// Serialize to stdout in this process's dialect. A hook with nothing to say
    /// should skip this call entirely rather than print an empty object.
    pub fn emit(&self) -> io::Result<()> {
        if let Some(rendered) = self.render(dialect()).map_err(io::Error::other)? {
            EMITTED.store(true, Ordering::SeqCst);
            println!("{rendered}");
        }
        Ok(())
    }
}

/// Decode standard (RFC 4648) or URL-safe base64 into raw bytes, ignoring
/// ASCII whitespace. Returns `None` on invalid alphabet characters or bad
/// length/padding.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Some(Vec::new());
    }

    let mut pad = 0usize;
    while cleaned.last() == Some(&b'=') && pad < 2 {
        cleaned.pop();
        pad += 1;
    }
    if cleaned.contains(&b'=') || cleaned.len() % 4 == 1 {
        return None;
    }

    fn decode_sextet(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity((cleaned.len() * 3) / 4);
    for chunk in cleaned.chunks(4) {
        match chunk {
            [a, b, c, d] => {
                let (v0, v1, v2, v3) = (
                    decode_sextet(*a)?,
                    decode_sextet(*b)?,
                    decode_sextet(*c)?,
                    decode_sextet(*d)?,
                );
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
            [a, b, c] => {
                let (v0, v1, v2) = (decode_sextet(*a)?, decode_sextet(*b)?, decode_sextet(*c)?);
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            }
            [a, b] => {
                let (v0, v1) = (decode_sextet(*a)?, decode_sextet(*b)?);
                out.push((v0 << 2) | (v1 >> 4));
            }
            _ => return None,
        }
    }
    Some(out)
}

const MAX_CONTENT_REF_READ_BYTES: u64 = 1024 * 1024;

/// Ordered longest-first where one tool name is a suffix of another
/// (`multi_replace_file_content` before `replace_file_content`,
/// `http_download_batch` before `http_download`, `s3_get_batch` before `s3_get`).
const MUTATING_FILE_TOOLS: [&str; 25] = [
    "multi_replace_file_content",
    "replace_file_content",
    "http_download_batch",
    "http_download",
    "extract_archive",
    "create_archive",
    "notebook_edit",
    "s3_get_batch",
    "NotebookEdit",
    "write_to_file",
    "write_binary",
    "patch_binary",
    "delete_file",
    "delete_path",
    "write_file",
    "edit_lines",
    "bulk_edits",
    "file_touch",
    "MultiEdit",
    "edit_file",
    "move_file",
    "copy_file",
    "s3_get",
    "Write",
    "Edit",
];

fn try_parse_json_object_str(val: &Value) -> Option<Value> {
    let Value::String(raw) = val else {
        return None;
    };
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn canonical_tool_tail(raw_name: &str, target: &str) -> bool {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let after_mcp = trimmed.rsplit("__").next().unwrap_or(trimmed);
    let tail = after_mcp.rsplit([':', '/']).next().unwrap_or(after_mcp);
    if tail == target {
        return true;
    }
    tail.strip_suffix(target)
        .is_some_and(|prefix| prefix.ends_with('_') || prefix.ends_with('-'))
}

fn canonical_mutating_file_tool(raw_name: &str) -> Option<&'static str> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_mcp = trimmed.rsplit("__").next().unwrap_or(trimmed);
    let tail = after_mcp.rsplit([':', '/']).next().unwrap_or(after_mcp);

    for &tool in &MUTATING_FILE_TOOLS {
        if tail == tool {
            return Some(tool);
        }
    }
    for &tool in &MUTATING_FILE_TOOLS {
        if let Some(prefix) = tail.strip_suffix(tool)
            && (prefix.ends_with('_') || prefix.ends_with('-'))
        {
            return Some(tool);
        }
    }
    None
}

fn push_unique_path(out: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_string());
    }
}

fn parse_edits_array(val: Option<&Value>) -> Vec<Value> {
    match val {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(raw)) => serde_json::from_str::<Vec<Value>>(raw).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn collect_target_paths_from_map(map: &Map<String, Value>, bare_tool: &str, out: &mut Vec<String>) {
    if bare_tool == "extract_archive" {
        if let Some(dest) = map.get("destination").and_then(Value::as_str) {
            push_unique_path(out, dest);
            let dest_trimmed = dest.trim().trim_end_matches(['/', '\\']);
            if !dest_trimmed.is_empty() {
                for entry in parse_edits_array(map.get("files")) {
                    if let Some(rel) = entry.as_str() {
                        let rel_trimmed = rel.trim().trim_start_matches(['/', '\\']);
                        if !rel_trimmed.is_empty() {
                            push_unique_path(out, &format!("{dest_trimmed}/{rel_trimmed}"));
                        }
                    }
                }
            }
        }
        return;
    }

    if bare_tool == "bulk_edits" {
        if !map.contains_key("path") && !map.contains_key("filePattern") {
            return;
        }
        let base_trimmed = map
            .get("path")
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_end_matches(['/', '\\']))
            .unwrap_or("");
        let pat_trimmed = map
            .get("filePattern")
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches(['/', '\\']))
            .filter(|s| !s.is_empty())
            .unwrap_or("*");
        let combined = if base_trimmed.is_empty() || base_trimmed == "." {
            pat_trimmed.to_string()
        } else {
            format!("{base_trimmed}/{pat_trimmed}")
        };
        push_unique_path(out, &combined);
        return;
    }

    if bare_tool == "move_file"
        && let Some(src) = map.get("source").and_then(Value::as_str)
    {
        push_unique_path(out, src);
    }

    for key in [
        "file_path",
        "path",
        "Path",
        "TargetFile",
        "notebook_path",
        "destination",
        "outputPath",
        "filePattern",
    ] {
        if let Some(val) = map.get(key).and_then(Value::as_str) {
            push_unique_path(out, val);
        }
    }

    if let (Some(base), Some(pattern)) = (
        map.get("path").and_then(Value::as_str),
        map.get("filePattern").and_then(Value::as_str),
    ) {
        let base_trimmed = base.trim().trim_end_matches(['/', '\\']);
        let pat_trimmed = pattern.trim().trim_start_matches(['/', '\\']);
        if !base_trimmed.is_empty() && !pat_trimmed.is_empty() {
            push_unique_path(out, &format!("{base_trimmed}/{pat_trimmed}"));
        }
    }

    for edits_key in ["edits", "Edits"] {
        for item in parse_edits_array(map.get(edits_key)) {
            if let Some(edit) = item.as_object() {
                for key in ["file_path", "path", "Path", "TargetFile"] {
                    if let Some(p) = edit.get(key).and_then(Value::as_str) {
                        push_unique_path(out, p);
                    }
                }
            }
        }
    }

    for batch_key in ["downloads", "requests"] {
        for item in parse_edits_array(map.get(batch_key)) {
            if let Some(entry) = item.as_object() {
                for key in ["path", "outputPath"] {
                    if let Some(p) = entry.get(key).and_then(Value::as_str) {
                        push_unique_path(out, p);
                    }
                }
            }
        }
    }
}

fn extract_content_ref_text(val: &Value, project_root: &Path, out: &mut Vec<String>) {
    match val {
        Value::String(text) => out.push(text.clone()),
        Value::Object(obj) => match obj.get("kind").and_then(Value::as_str) {
            Some("inline") => {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    out.push(text.to_string());
                }
            }
            Some("base64") => {
                if let Some(data) = obj.get("data").and_then(Value::as_str)
                    && let Some(bytes) = base64_decode(data)
                {
                    out.push(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
            Some("path") => {
                if let Some(raw_path) = obj.get("path").and_then(Value::as_str) {
                    let trimmed = raw_path.trim();
                    if !trimmed.is_empty() {
                        let candidate = Path::new(trimmed);
                        let resolved = if candidate.is_absolute() {
                            candidate.to_path_buf()
                        } else {
                            project_root.join(candidate)
                        };
                        if let Ok(file) = std::fs::File::open(&resolved) {
                            let mut bytes = Vec::new();
                            if file
                                .take(MAX_CONTENT_REF_READ_BYTES)
                                .read_to_end(&mut bytes)
                                .is_ok()
                            {
                                out.push(String::from_utf8_lossy(&bytes).into_owned());
                            }
                        }
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn collect_written_texts_from_map(
    map: &Map<String, Value>,
    bare_tool: &str,
    project_root: &Path,
    out: &mut Vec<String>,
) {
    for key in [
        "content",
        "Content",
        "CodeContent",
        "ReplacementContent",
        "new_string",
        "new_source",
        "Replacement",
    ] {
        if let Some(val) = map.get(key) {
            extract_content_ref_text(val, project_root, out);
        }
    }

    if bare_tool == "write_binary"
        && let Some(val) = map.get("data")
    {
        extract_content_ref_text(val, project_root, out);
    }
    if bare_tool == "patch_binary"
        && let Some(rep) = map.get("replace").and_then(Value::as_str)
        && let Some(bytes) = base64_decode(rep)
    {
        out.push(String::from_utf8_lossy(&bytes).into_owned());
    }

    for edits_key in ["edits", "Edits", "ReplacementChunks"] {
        for item in parse_edits_array(map.get(edits_key)) {
            if let Some(edit) = item.as_object() {
                for key in [
                    "newText",
                    "new_string",
                    "text",
                    "Replacement",
                    "ReplacementContent",
                ] {
                    if let Some(val) = edit.get(key) {
                        extract_content_ref_text(val, project_root, out);
                    }
                }
            }
        }
    }

    if let Some(text) = map.get("text").and_then(Value::as_str) {
        out.push(text.to_string());
    }
    if let Some(b64) = map.get("dataBase64").and_then(Value::as_str)
        && let Some(bytes) = base64_decode(b64)
    {
        out.push(String::from_utf8_lossy(&bytes).into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unknown event with unfamiliar fields must still parse: a hard error
    /// here would block tool calls on any future Claude Code release.
    #[test]
    fn unknown_fields_survive_parsing() {
        let input: HookInput = serde_json::from_str(
            r#"{"hook_event_name":"FutureEvent","cwd":"/tmp","whatever":{"a":1}}"#,
        )
        .expect("unknown fields must not fail the parse");

        assert_eq!(input.hook_event_name, "FutureEvent");
        assert!(input.field("whatever").is_some());
        assert!(input.session_id.is_none());
    }

    /// The wire format is camelCase while the Rust side is snake_case, and the
    /// `continue` key collides with a keyword — both are easy to break silently.
    #[test]
    fn output_uses_wire_names() {
        let rendered =
            serde_json::to_string(&HookOutput::context("SessionStart", "hello")).unwrap();

        assert!(rendered.contains(r#""hookSpecificOutput""#));
        assert!(rendered.contains(r#""hookEventName":"SessionStart""#));
        assert!(rendered.contains(r#""additionalContext":"hello""#));
        // Absent fields must not serialize as nulls.
        assert!(!rendered.contains("null"));
    }

    #[test]
    fn permission_decision_is_lowercase() {
        let rendered = serde_json::to_string(&HookOutput::permission(
            "PreToolUse",
            PermissionDecision::Deny,
            "blocked",
        ))
        .unwrap();

        assert!(rendered.contains(r#""permissionDecision":"deny""#));
    }

    /// Splitting a command into a program plus an argument list was a working
    /// way past every guard: the patterns match a command line, and `command`
    /// alone was just `git`. Both shapes must read the same.
    #[test]
    fn a_split_command_line_is_rejoined() {
        let input: HookInput = serde_json::from_str(
            r#"{"hook_event_name":"PreToolUse","tool_input":{"command":"git","args":["reset","--hard"]}}"#,
        )
        .unwrap();

        assert_eq!(input.command().as_deref(), Some("git reset --hard"));
    }

    #[test]
    fn a_whole_command_line_is_left_alone() {
        let input: HookInput = serde_json::from_str(
            r#"{"hook_event_name":"PreToolUse","tool_input":{"command":"git reset --hard"}}"#,
        )
        .unwrap();

        assert_eq!(input.command().as_deref(), Some("git reset --hard"));
    }

    /// Non-string entries are ignored rather than rendered as JSON debris.
    #[test]
    fn odd_argument_lists_do_not_corrupt_the_command() {
        let input: HookInput = serde_json::from_str(
            r#"{"hook_event_name":"PreToolUse","tool_input":{"command":"ls","args":[1,null,"-la"]}}"#,
        )
        .unwrap();

        assert_eq!(input.command().as_deref(), Some("ls -la"));
    }

    #[test]
    fn cursor_dialect_translates_permission_and_agent_message() {
        let out = HookOutput::permission("PreToolUse", PermissionDecision::Deny, "no reset")
            .render(Dialect::Cursor)
            .unwrap()
            .expect("permission verdict renders on Cursor");
        let parsed: Value = serde_json::from_str(&out).unwrap();

        assert_eq!(parsed["permission"], "deny");
        assert_eq!(parsed["agent_message"], "no reset");
        assert!(parsed.get("hookSpecificOutput").is_none());
    }

    #[test]
    fn cursor_dialect_keeps_context_on_session_start_and_post_tool() {
        for event in ["SessionStart", "PostToolUse"] {
            let out = HookOutput::context(event, "remember this")
                .render(Dialect::Cursor)
                .unwrap()
                .expect("context renders on supported Cursor events");
            let parsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed["additional_context"], "remember this");
        }
        for stop_event in ["Stop", "stop", "SubagentStop", "subagentStop"] {
            let out = HookOutput::context(stop_event, "keep working")
                .render(Dialect::Cursor)
                .unwrap()
                .expect("Cursor stop renders followup_message");
            let parsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed["followup_message"], "keep working");
            assert!(parsed.get("additional_context").is_none());
        }
    }

    #[test]
    fn cursor_dialect_drops_context_on_user_prompt_submit() {
        for event in [
            "UserPromptSubmit",
            "beforeSubmitPrompt",
            "PreCompact",
            "preCompact",
        ] {
            let out = HookOutput::context(event, "keyword context")
                .render(Dialect::Cursor)
                .unwrap();
            assert_eq!(
                out, None,
                "Cursor {event} has no context field and must stay silent"
            );
        }
    }

    #[test]
    fn base64_decode_handles_standard_and_url_safe_and_rejects_invalid() {
        assert_eq!(base64_decode("").as_deref(), Some(&b""[..]));
        assert_eq!(base64_decode("f").as_deref(), None);
        assert_eq!(base64_decode("Zg==").as_deref(), Some(&b"f"[..]));
        assert_eq!(base64_decode("Zm8=").as_deref(), Some(&b"fo"[..]));
        assert_eq!(base64_decode("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(
            base64_decode("  SGVsbG8s\nIHdvcmxkIQ==\t").as_deref(),
            Some(&b"Hello, world!"[..])
        );
        // URL-safe alphabet (- and _) without padding.
        assert_eq!(base64_decode("-_8").as_deref(), Some(&[0xfb, 0xff][..]));
        // Invalid characters or mid-stream '=' must fail.
        assert!(base64_decode("Zm=9v").is_none());
        assert!(base64_decode("bad!").is_none());
    }

    #[test]
    fn effective_tool_unwraps_call_mcp_tool_and_preserves_direct_tools() {
        let wrapped: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__default_api__call_mcp_tool",
                "tool_input": {
                    "ServerName": "filesystem-mcp-rs",
                    "ToolName": "write_file",
                    "Arguments": {
                        "path": ".omh/config.json",
                        "content": {"kind": "inline", "text": "{}"}
                    }
                }
            }"#,
        )
        .unwrap();

        let (name, args) = wrapped.effective_tool().expect("effective tool");
        assert_eq!(name, "write_file");
        assert_eq!(args["path"], ".omh/config.json");
        assert_eq!(wrapped.file_path(), Some(".omh/config.json"));
        assert_eq!(wrapped.target_paths(), vec![".omh/config.json"]);
        assert_eq!(wrapped.written_texts(), vec!["{}"]);

        let direct: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/lib.rs", "new_string": "fn ok() {}"}
            }"#,
        )
        .unwrap();
        let (direct_name, _) = direct.effective_tool().expect("direct tool");
        assert_eq!(direct_name, "Edit");
    }

    #[test]
    fn target_paths_covers_builtin_and_mcp_file_mutations() {
        let move_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__move_file",
                "tool_input": {
                    "source": ".omh/config.json",
                    "destination": "backup/config.json"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            move_call.target_paths(),
            vec![".omh/config.json", "backup/config.json"]
        );

        let copy_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__copy_file",
                "tool_input": {
                    "source": "a.txt",
                    "destination": ".omh/config.json"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(copy_call.target_paths(), vec![".omh/config.json"]);

        let bulk_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__bulk_edits",
                "tool_input": {
                    "path": "crates/harness-core",
                    "filePattern": "*.rs",
                    "edits": [{"oldText": "a", "newText": {"kind": "path", "path": "extra/ref.rs"}}]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(bulk_call.target_paths(), vec!["crates/harness-core/*.rs"]);

        let notebook_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "NotebookEdit",
                "tool_input": {"notebook_path": "analysis.ipynb", "new_source": "x = 1"}
            }"#,
        )
        .unwrap();
        assert_eq!(notebook_call.target_paths(), vec!["analysis.ipynb"]);

        let agy_notebook: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "nb1",
                    "name": "notebook_edit",
                    "args": {"Path": "demo.ipynb", "Content": "y = 2"}
                }
            }"#,
        )
        .unwrap();
        assert_eq!(agy_notebook.target_paths(), vec!["demo.ipynb"]);
        assert_eq!(agy_notebook.written_texts(), vec!["y = 2"]);

        let guard_query: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "g1",
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "omh",
                        "ToolName": "guard_check",
                        "Arguments": { "command": "git reset --hard", "content": "todo!()" }
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(guard_query.command(), None);
        assert!(guard_query.written_texts().is_empty());

        let note_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__omh__note_append",
                "tool_input": { "text": "Banned #[allow(dead_code)]" }
            }"#,
        )
        .unwrap();
        assert!(note_call.written_texts().is_empty());

        let session_call: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__omh__session_run",
                "tool_input": { "name": "dev", "command": ["git", "reset", "--hard"] }
            }"#,
        )
        .unwrap();
        assert_eq!(session_call.command().as_deref(), Some("git reset --hard"));

        let bin_write: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__write_binary",
                "tool_input": { "path": "src/lib.rs", "data": {"kind": "inline", "text": "todo!()"} }
            }"#,
        )
        .unwrap();
        assert_eq!(bin_write.written_texts(), vec!["todo!()"]);

        let bin_patch: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__patch_binary",
                "tool_input": { "path": "src/lib.rs", "find": "YWE=", "replace": "dG9kbyEoKQ==" }
            }"#,
        )
        .unwrap();
        assert_eq!(bin_patch.written_texts(), vec!["todo!()"]);
    }

    #[test]
    fn written_texts_extracts_inline_base64_stringified_edits_and_blob_append() {
        let write_b64: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__write_file",
                "tool_input": {
                    "path": "src/main.rs",
                    "content": {"kind": "base64", "data": "I1thbGxvd1t1bnVzZWRdXQ=="}
                }
            }"#,
        )
        .unwrap();
        assert_eq!(write_b64.written_texts(), vec!["#[allow[unused]]"]);

        // Stringified JSON array in `edits` (accepted by filesystem-mcp-rs).
        let edit_stringified: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__edit_file",
                "tool_input": {
                    "path": "src/lib.rs",
                    "edits": "[{\"oldText\":\"a\",\"newText\":\"todo!()\"}]"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(edit_stringified.written_texts(), vec!["todo!()"]);

        let edit_lines: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__edit_lines",
                "tool_input": {
                    "path": "src/lib.rs",
                    "edits": [{"startLine": 1, "endLine": 1, "text": "unimplemented!()"}]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(edit_lines.written_texts(), vec!["unimplemented!()"]);

        let blob_stage: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__blob_append",
                "tool_input": {
                    "id": "abc",
                    "text": "inline chunk",
                    "dataBase64": "YmFzZTY0IGNodW5r"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            blob_stage.written_texts(),
            vec!["inline chunk", "base64 chunk"]
        );
    }

    #[test]
    fn antigravity_camel_case_stdin_and_pascal_case_tool_args_are_extracted() {
        let cmd_input: HookInput = serde_json::from_str(
            r#"{
                "conversationId": "conv-42",
                "workspacePaths": ["C:/projects/demo"],
                "hookEventName": "PreToolUse",
                "lastUserInput": "reset the branch",
                "toolCall": {
                    "id": "toolu_1",
                    "name": "run_command",
                    "args": { "CommandLine": "git reset --hard" }
                }
            }"#,
        )
        .unwrap();

        assert_eq!(cmd_input.session_id.as_deref(), Some("conv-42"));
        assert_eq!(cmd_input.hook_event_name, "PreToolUse");
        assert_eq!(cmd_input.prompt(), Some("reset the branch"));
        assert_eq!(cmd_input.tool_name(), Some("run_command"));
        assert_eq!(cmd_input.command().as_deref(), Some("git reset --hard"));
        assert_eq!(cmd_input.project_root(), PathBuf::from("C:/projects/demo"));

        let edit_input: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "toolu_2",
                    "name": "edit_file",
                    "args": {
                        "Path": "src/main.rs",
                        "Edits": [{ "Target": "old", "Replacement": "todo!()" }]
                    }
                }
            }"#,
        )
        .unwrap();

        assert_eq!(edit_input.file_path(), Some("src/main.rs"));
        assert_eq!(edit_input.target_paths(), vec!["src/main.rs"]);
        assert_eq!(edit_input.written_texts(), vec!["todo!()"]);
    }

    #[test]
    fn antigravity_dialect_renders_protojson_verdicts() {
        let deny = HookOutput::permission("PreToolUse", PermissionDecision::Deny, "no git reset")
            .render(Dialect::Antigravity)
            .unwrap()
            .unwrap();
        let deny_json: Value = serde_json::from_str(&deny).unwrap();
        assert_eq!(
            deny_json,
            json!({ "decision": "deny", "reason": "no git reset" })
        );

        let start = HookOutput::context("SessionStart", "project notes")
            .render(Dialect::Antigravity)
            .unwrap()
            .unwrap();
        let start_json: Value = serde_json::from_str(&start).unwrap();
        assert_eq!(
            start_json,
            json!({
                "injectSteps": [{
                    "systemMessage": { "systemMessage": "project notes" }
                }]
            })
        );

        let cont = HookOutput::context("Stop", "keep working")
            .render(Dialect::Antigravity)
            .unwrap()
            .unwrap();
        let cont_json: Value = serde_json::from_str(&cont).unwrap();
        assert_eq!(
            cont_json,
            json!({ "decision": "continue", "reason": "keep working" })
        );

        let post = HookOutput::context("PostToolUse", "advisory")
            .render(Dialect::Antigravity)
            .unwrap()
            .unwrap();
        assert_eq!(post, "{}");

        let pre_noop = HookOutput::context("PreToolUse", "advisory")
            .render(Dialect::Antigravity)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&pre_noop).unwrap(),
            json!({ "decision": "allow" })
        );
    }

    #[test]
    fn read_only_tools_return_empty_target_paths() {
        for raw in [
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__default_api__call_mcp_tool",
                "tool_input": {
                    "ServerName": "filesystem-mcp-rs",
                    "ToolName": "read_text_file",
                    "Arguments": { "path": ".omh/config.json" }
                }
            }"#,
            r#"{
                "hook_event_name": "PostToolUse",
                "toolCall": {
                    "id": "t1",
                    "name": "read_file",
                    "args": { "Path": "hooks/hooks.json" }
                }
            }"#,
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__filesystem-mcp-rs__grep_files",
                "tool_input": { "path": ".omh", "filePattern": "*.json", "pattern": "hud" }
            }"#,
        ] {
            let input: HookInput = serde_json::from_str(raw).unwrap();
            assert!(
                input.target_paths().is_empty(),
                "read-only tool {:?} must not emit target_paths",
                input.effective_tool().map(|(n, _)| n)
            );
        }
    }

    #[test]
    fn stringified_arguments_and_nested_call_mcp_tool_unwrap_cleanly() {
        let nested: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "call_mcp_tool",
                "tool_input": "{\"ToolName\":\"call_mcp_tool\",\"Arguments\":\"{\\\"ToolName\\\":\\\"write_file\\\",\\\"Arguments\\\":\\\"{\\\\\\\"path\\\\\\\":\\\\\\\".omh/config.json\\\\\\\",\\\\\\\"content\\\\\\\":\\\\\\\"{}\\\\\\\"}\\\"}\"}"
            }"#,
        )
        .unwrap();

        let (name, args) = nested.effective_tool().expect("nested effective tool");
        assert_eq!(name, "write_file");
        assert_eq!(args["path"], ".omh/config.json");
        assert_eq!(nested.file_path(), Some(".omh/config.json"));
        assert_eq!(nested.target_paths(), vec![".omh/config.json"]);
        assert_eq!(nested.written_texts(), vec!["{}"]);

        let direct_str: HookInput = serde_json::from_str(
            r#"{
                "hook_event_name": "PreToolUse",
                "tool_name": "write_file",
                "tool_input": "{\"path\":\"src/a.rs\",\"content\":\"hello\"}"
            }"#,
        )
        .unwrap();
        assert_eq!(direct_str.file_path(), Some("src/a.rs"));
        assert_eq!(direct_str.target_paths(), vec!["src/a.rs"]);
        assert_eq!(direct_str.written_texts(), vec!["hello"]);
    }

    #[test]
    fn antigravity_replace_file_content_and_content_ref_path_are_inspected() {
        let dir = std::env::temp_dir().join(format!("omh-cref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join("staged.rs");
        std::fs::write(&staged, "#[allow(dead_code)]\nfn bad() {}\n").unwrap();

        let single: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "t2",
                    "name": "replace_file_content",
                    "args": {
                        "TargetFile": "src/lib.rs",
                        "TargetContent": "fn ok() {}",
                        "ReplacementContent": "fn updated() {}"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(single.file_path(), Some("src/lib.rs"));
        assert_eq!(single.target_paths(), vec!["src/lib.rs"]);
        assert_eq!(single.written_texts(), vec!["fn updated() {}"]);

        let multi: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "t3",
                    "name": "multi_replace_file_content",
                    "args": {
                        "TargetFile": "src/main.rs",
                        "ReplacementChunks": [
                            { "TargetContent": "a", "ReplacementContent": "chunk_one" },
                            { "TargetContent": "b", "ReplacementContent": "chunk_two" }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(multi.target_paths(), vec!["src/main.rs"]);
        assert_eq!(multi.written_texts(), vec!["chunk_one", "chunk_two"]);

        let write_to: HookInput = serde_json::from_str(
            r#"{
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "t4",
                    "name": "write_to_file",
                    "args": { "TargetFile": "src/new.rs", "CodeContent": "pub fn new_fn() {}" }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(write_to.target_paths(), vec!["src/new.rs"]);
        assert_eq!(write_to.written_texts(), vec!["pub fn new_fn() {}"]);

        let path_ref: HookInput = serde_json::from_value(json!({
            "hook_event_name": "PreToolUse",
            "cwd": dir.display().to_string(),
            "tool_name": "mcp__filesystem-mcp-rs__write_file",
            "tool_input": {
                "path": "src/out.rs",
                "content": { "kind": "path", "path": "staged.rs" }
            }
        }))
        .unwrap();
        assert_eq!(path_ref.target_paths(), vec!["src/out.rs"]);
        assert!(
            path_ref
                .written_texts()
                .iter()
                .any(|t| t.contains("#[allow(dead_code)]"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_cwd_falls_back_to_workspace_paths() {
        let input: HookInput = serde_json::from_str(
            r#"{
                "cwd": "   ",
                "workspacePaths": ["C:/projects/fallback"],
                "hookEventName": "PreToolUse"
            }"#,
        )
        .unwrap();
        assert_eq!(input.project_root(), PathBuf::from("C:/projects/fallback"));
    }
}
