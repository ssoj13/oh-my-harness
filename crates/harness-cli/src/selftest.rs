//! End-to-end subprocess contract verification for `omh hook`.
//!
//! Spawns a real `omh` binary over stdio pipes across all three verdict
//! dialects (`antigravity`, `claude`, `cursor`) and validates exit codes plus
//! strict per-event JSON schemas before any hook configuration is shipped or
//! wired into a host's `hooks.json`.
//!
//! Called by `omh hook test` (`main.rs`), by `setup::run_antigravity_hooks`
//! as a mandatory pre-install interlock before writing Antigravity `hooks.json`,
//! by `bootstrap.py c`, and by `crates/harness-cli/tests/hook_selftest.rs`.
//! Uses `harness_core` (`EXIT_BLOCK`, `handles::seal_std_handles`,
//! `paths::project_id`, `text::slash`) and `serde_json` streaming deserialization
//! to prove stdout emits exactly one valid JSON verdict object per Antigravity event.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use harness_core::EXIT_BLOCK;
use harness_core::text::slash;
use serde_json::Value;

struct CaseResult {
    code: i32,
    stdout: String,
}

fn run_hook_subprocess(
    omh_bin: &Path,
    dialect: &str,
    role: &str,
    stdin_payload: &str,
    state_root: &Path,
    hooks_disabled_env: &str,
) -> Result<CaseResult, String> {
    harness_core::handles::seal_std_handles();

    let mut child = Command::new(omh_bin)
        .args(["hook", "--dialect", dialect, role])
        .env("OMH_STATE_DIR", state_root)
        .env("OMH_HOOKS_DISABLED", hooks_disabled_env)
        .env(
            "FS_MCP_MEMORY_DB",
            state_root.join("isolated-nonexistent-fs-mcp.db"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn {} hook {role}: {err}", omh_bin.display()))?;

    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(stdin_payload.as_bytes());
    }
    let mut stdout_bytes = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_end(&mut stdout_bytes)
            .map_err(|err| format!("failed reading stdout from hook {role}: {err}"))?;
    }
    let mut stderr_bytes = Vec::new();
    if let Some(mut err_pipe) = child.stderr.take() {
        let _ = err_pipe.read_to_end(&mut stderr_bytes);
    }
    let status = child
        .wait()
        .map_err(|err| format!("failed waiting for hook {role}: {err}"))?;

    Ok(CaseResult {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).trim().to_string(),
    })
}

/// Parse stdout as a single JSON object and enforce Antigravity's exact
/// `protojson` field whitelist for `event_name`.
fn parse_antigravity_verdict(
    label: &str,
    event_name: &str,
    res: &CaseResult,
) -> Result<serde_json::Map<String, Value>, String> {
    if res.code != 0 {
        return Err(format!(
            "[{label}] Antigravity hook must exit 0, got {} (stdout={:?})",
            res.code, res.stdout
        ));
    }
    if res.stdout.is_empty() {
        return Err(format!(
            "[{label}] Antigravity hook emitted empty stdout (breaks protojson.Unmarshal)"
        ));
    }
    let mut stream = serde_json::Deserializer::from_str(&res.stdout).into_iter::<Value>();
    let first = stream
        .next()
        .ok_or_else(|| format!("[{label}] missing JSON object on stdout"))?
        .map_err(|err| format!("[{label}] invalid JSON on stdout ({:?}): {err}", res.stdout))?;
    if stream.next().is_some() {
        return Err(format!(
            "[{label}] multiple JSON values emitted on stdout: {:?}",
            res.stdout
        ));
    }
    let Value::Object(obj) = first else {
        return Err(format!(
            "[{label}] stdout must be a JSON object, got {:?}",
            res.stdout
        ));
    };

    let allowed_keys: &[&str] = match event_name {
        "PreToolUse" => &["decision", "reason", "permissionOverrides", "overwrite"],
        "PostToolUse" => &["overwriteResult"],
        "SessionStart" => &["injectSteps"],
        "PreInvocation" => &["injectSteps", "terminationBehavior"],
        "Stop" => &["decision", "reason"],
        other => return Err(format!("[{label}] unknown Antigravity event {other:?}")),
    };

    for key in obj.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            return Err(format!(
                "[{label}] illegal protojson field {key:?} for Antigravity {event_name} (stdout={:?})",
                res.stdout
            ));
        }
    }

    if event_name == "PreToolUse" {
        let dec = obj.get("decision").and_then(Value::as_str).ok_or_else(|| {
            format!(
                "[{label}] Antigravity PreToolUse requires explicit string `decision`, got {:?}",
                res.stdout
            )
        })?;
        if !matches!(dec, "allow" | "deny" | "ask" | "force_ask") {
            return Err(format!(
                "[{label}] invalid Antigravity PreToolUse decision {dec:?}"
            ));
        }
    }

    if let Some(steps) = obj.get("injectSteps") {
        let arr = steps
            .as_array()
            .ok_or_else(|| format!("[{label}] injectSteps must be an array"))?;
        for step in arr {
            if let Some(sys) = step.get("systemMessage")
                && !sys.get("systemMessage").is_some_and(Value::is_string)
            {
                return Err(format!(
                    "[{label}] Antigravity systemMessage requires nested object {{\"systemMessage\": \"...\"}}, got {step}"
                ));
            }
        }
    }

    Ok(obj)
}

/// Verify that `omh_bin` satisfies all hook contracts across Antigravity,
/// Claude Code, and Cursor dialects in an isolated temporary workspace.
///
/// Returns the number of verified subprocess scenarios on success.
pub fn verify_binary(omh_bin: &Path) -> Result<usize, String> {
    if !omh_bin.is_file() {
        return Err(format!("binary does not exist: {}", omh_bin.display()));
    }

    let scratch = std::env::temp_dir().join(format!(
        "omh-selftest-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let ws = scratch.join("ws");
    let empty_ws = scratch.join("empty_ws");
    let state_root = scratch.join("state_root");
    fs::create_dir_all(&ws).map_err(|e| e.to_string())?;
    fs::create_dir_all(&empty_ws).map_err(|e| e.to_string())?;
    fs::create_dir_all(&state_root).map_err(|e| e.to_string())?;

    let result = verify_in_workspace(omh_bin, &ws, &empty_ws, &state_root);
    let _ = fs::remove_dir_all(&scratch);
    result
}

fn verify_in_workspace(
    omh_bin: &Path,
    ws: &Path,
    empty_ws: &Path,
    state_root: &Path,
) -> Result<usize, String> {
    let ws_state = state_root.join(harness_core::paths::project_id(ws));
    fs::create_dir_all(&ws_state).map_err(|e| e.to_string())?;
    fs::write(ws_state.join("notes.md"), "SELFTEST_NOTE_TOKEN_101").map_err(|e| e.to_string())?;
    fs::write(
        ws_state.join("config.json"),
        r#"{"keywords":[{"pattern":"\\bselftestkw\\b","context":"KW_INJECTED_202"}]}"#,
    )
    .map_err(|e| e.to_string())?;

    let ws_slash = slash(ws);
    let empty_slash = slash(empty_ws);
    let mut checks = 0usize;

    // 1. Antigravity PreToolUse — allowed shell command MUST return `{"decision":"allow"}`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"run_command","args":{{"CommandLine":"echo ok"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-allow-cmd", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("allow") {
        return Err(format!("expected allow on echo ok, got {:?}", r.stdout));
    }
    checks += 1;

    // 2. Antigravity PreToolUse — read-only MCP `read_text_file` on protected `hooks.json` MUST return `"allow"`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"call_mcp_tool","args":{{"ServerName":"filesystem-mcp-rs","ToolName":"read_text_file","Arguments":{{"path":"{ws_slash}/hooks.json"}}}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-allow-mcp-read", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("allow") {
        return Err(format!(
            "expected allow on read_text_file hooks.json, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 3. Antigravity PreToolUse — normal file write MUST return `"allow"`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"write_file","args":{{"Path":"src/lib.rs","Content":"pub fn ok() {{}}"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-allow-write", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("allow") {
        return Err(format!(
            "expected allow on src/lib.rs write, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 4 & 5. Antigravity PreToolUse — empty and malformed stdin MUST fail open with `"allow"`.
    for (label, bad_in) in [
        ("agy-pre-empty-stdin", ""),
        ("agy-pre-corrupt-stdin", "{not json"),
    ] {
        let r = run_hook_subprocess(omh_bin, "antigravity", "pre-tool", bad_in, state_root, "0")?;
        let obj = parse_antigravity_verdict(label, "PreToolUse", &r)?;
        if obj.get("decision").and_then(Value::as_str) != Some("allow") {
            return Err(format!(
                "[{label}] must fail open with allow, got {:?}",
                r.stdout
            ));
        }
        checks += 1;
    }

    // 6. Antigravity PreToolUse — blocked `git reset --hard` MUST return `"deny"` + reason.
    let reset_payload = format!(
        r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"run_command","args":{{"CommandLine":"git -C . reset --hard"}}}}}}"#
    );
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &reset_payload,
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-reset", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny")
        || obj
            .get("reason")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(format!(
            "expected deny+reason on git reset, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 7. Emergency kill-switch `OMH_HOOKS_DISABLED=1` MUST disarm even a blocked payload with `"allow"`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &reset_payload,
        state_root,
        "1",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-killswitch", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("allow") {
        return Err(format!(
            "expected allow when OMH_HOOKS_DISABLED=1, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 8. Antigravity PreToolUse — mutating `edit_file` on `hooks.json` MUST return `"deny"`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"call_mcp_tool","args":{{"ServerName":"filesystem-mcp-rs","ToolName":"edit_file","Arguments":{{"path":"hooks.json","edits":[]}}}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-hooks-json", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!(
            "expected deny on mutating hooks.json, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 9 & 10. Antigravity SessionStart (populated notes vs empty workspace).
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "session-start",
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"st1","workspacePaths":["{ws_slash}"]}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-session-start-notes", "SessionStart", &r)?;
    if !r.stdout.contains("SELFTEST_NOTE_TOKEN_101") || !obj.contains_key("injectSteps") {
        return Err(format!(
            "expected notes in SessionStart injectSteps, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "session-start",
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"st2","workspacePaths":["{empty_slash}"]}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-session-start-empty", "SessionStart", &r)?;
    if !obj.is_empty() {
        return Err(format!(
            "expected {{}} on empty SessionStart, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 11. Antigravity PreInvocation (`user-prompt`) with keyword match.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "user-prompt",
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"st1","workspacePaths":["{ws_slash}"],"lastUserInput":"please test selftestkw now"}}"#
        ),
        state_root,
        "0",
    )?;
    let _ = parse_antigravity_verdict("agy-pre-invocation-kw", "PreInvocation", &r)?;
    if !r.stdout.contains("KW_INJECTED_202") {
        return Err(format!(
            "expected keyword injection in PreInvocation, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 12. Antigravity PostToolUse — valid `{}` with zero illegal fields.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "post-tool",
        &format!(
            r#"{{"hookEventName":"PostToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"write_file","args":{{"Path":"src/lib.rs"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-post-tool", "PostToolUse", &r)?;
    if !obj.is_empty() {
        return Err(format!("expected {{}} on PostToolUse, got {:?}", r.stdout));
    }
    checks += 1;

    // 13 & 14. Antigravity Stop (idle `{}` vs active `.omh/continue.md` `{"decision":"continue"}`).
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "stop",
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"st1","workspacePaths":["{ws_slash}"],"fullyIdle":true}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-stop-idle", "Stop", &r)?;
    if !obj.is_empty() {
        return Err(format!("expected {{}} on idle Stop, got {:?}", r.stdout));
    }
    checks += 1;

    fs::write(
        ws_state.join("continue.md"),
        "Finish remaining selftest items",
    )
    .map_err(|e| e.to_string())?;
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "stop",
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"st1","workspacePaths":["{ws_slash}"],"fullyIdle":true}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-stop-continue", "Stop", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("continue") {
        return Err(format!(
            "expected decision=continue on active continue.md, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 15. Cursor Stop — MUST emit `followup_message` (not `additional_context`).
    let r = run_hook_subprocess(
        omh_bin,
        "cursor",
        "stop",
        &format!(r#"{{"hook_event_name":"stop","session_id":"st-cur","cwd":"{ws_slash}"}}"#),
        state_root,
        "0",
    )?;
    if r.code != 0 {
        return Err(format!("Cursor stop exited {}", r.code));
    }
    let cur_stop: Value =
        serde_json::from_str(&r.stdout).map_err(|e| format!("Cursor stop bad JSON: {e}"))?;
    if !cur_stop
        .get("followup_message")
        .is_some_and(Value::is_string)
    {
        return Err(format!(
            "Cursor stop missing followup_message: {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 16 & 17. Claude PreToolUse (allow -> exit 0 empty; block -> exit 2 + deny).
    let r = run_hook_subprocess(
        omh_bin,
        "claude",
        "pre-tool",
        &format!(
            r#"{{"hook_event_name":"PreToolUse","cwd":"{ws_slash}","tool_name":"Bash","tool_input":{{"command":"echo ok"}}}}"#
        ),
        state_root,
        "0",
    )?;
    if r.code != 0 || !r.stdout.is_empty() {
        return Err(format!(
            "Claude pre-tool allow must exit 0 with empty stdout, got code={} stdout={:?}",
            r.code, r.stdout
        ));
    }
    checks += 1;

    let r = run_hook_subprocess(
        omh_bin,
        "claude",
        "pre-tool",
        &format!(
            r#"{{"hook_event_name":"PreToolUse","cwd":"{ws_slash}","tool_name":"Bash","tool_input":{{"command":"git reset --hard"}}}}"#
        ),
        state_root,
        "0",
    )?;
    if r.code != EXIT_BLOCK {
        return Err(format!(
            "Claude pre-tool block must exit {EXIT_BLOCK}, got {}",
            r.code
        ));
    }
    let cl_deny: Value =
        serde_json::from_str(&r.stdout).map_err(|e| format!("Claude deny bad JSON: {e}"))?;
    if cl_deny["hookSpecificOutput"]["permissionDecision"] != "deny" {
        return Err(format!("Claude deny wrong shape: {:?}", r.stdout));
    }
    checks += 1;

    // 18. Cursor PreToolUse block -> exit 2 + `permission == "deny"`.
    let r = run_hook_subprocess(
        omh_bin,
        "cursor",
        "pre-tool",
        &format!(
            r#"{{"hook_event_name":"preToolUse","cwd":"{ws_slash}","tool_name":"Bash","tool_input":{{"command":"git reset --hard"}}}}"#
        ),
        state_root,
        "0",
    )?;
    if r.code != EXIT_BLOCK {
        return Err(format!(
            "Cursor pre-tool block must exit {EXIT_BLOCK}, got {}",
            r.code
        ));
    }
    let cu_deny: Value =
        serde_json::from_str(&r.stdout).map_err(|e| format!("Cursor deny bad JSON: {e}"))?;
    if cu_deny["permission"] != "deny" {
        return Err(format!("Cursor deny wrong shape: {:?}", r.stdout));
    }
    checks += 1;

    // 19. Antigravity PreToolUse — forbidden `extract_symbols` tool via `call_mcp_tool` MUST return `"deny"`.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"call_mcp_tool","args":{{"ServerName":"filesystem-mcp-rs","ToolName":"extract_symbols","Arguments":{{"path":"src/lib.rs"}}}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-extract-symbols", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!(
            "expected deny on extract_symbols, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 20. Antigravity PreToolUse — `git clean -fd` denied, `git clean -n` allowed.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"run_command","args":{{"CommandLine":"git clean -fd"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-git-clean", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!(
            "expected deny on git clean -fd, got {:?}",
            r.stdout
        ));
    }
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"run_command","args":{{"CommandLine":"git clean -n"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-allow-git-clean-dry", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("allow") {
        return Err(format!(
            "expected allow on git clean -n, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    // 21. Antigravity PreToolUse — file lease held by `worker-a` blocks `worker-b` and logs hook-events.jsonl.
    let _ = harness_core::leases::claim(
        &ws_state,
        ws,
        "worker-a",
        &["src/leased.rs".to_string()],
        Some(300),
        Some("owned by worker-a".to_string()),
    )
    .map_err(|e| e.to_string())?;
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"worker-b","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"write_file","args":{{"Path":"src/leased.rs","Content":"bad"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-lease", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!("expected deny on leased file, got {:?}", r.stdout));
    }
    if harness_core::events::recent(&ws_state, 5).is_empty() {
        return Err("expected hook-events.jsonl to record PreToolUse denials".into());
    }
    checks += 1;

    // 22. Antigravity PreToolUse — direct eager `extract_symbols` and Win32 drive-relative `C:hooks.json` denied.
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"filesystem-mcp-rs:extract_symbols","args":{{"path":"src/lib.rs"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-direct-extract-symbols", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!(
            "expected deny on direct extract_symbols, got {:?}",
            r.stdout
        ));
    }
    let r = run_hook_subprocess(
        omh_bin,
        "antigravity",
        "pre-tool",
        &format!(
            r#"{{"hookEventName":"PreToolUse","conversationId":"st1","workspacePaths":["{ws_slash}"],"toolCall":{{"name":"write_file","args":{{"Path":"C:hooks.json","Content":"{{}}"}}}}}}"#
        ),
        state_root,
        "0",
    )?;
    let obj = parse_antigravity_verdict("agy-pre-deny-drive-rel-hooks", "PreToolUse", &r)?;
    if obj.get("decision").and_then(Value::as_str) != Some("deny") {
        return Err(format!(
            "expected deny on drive-relative C:hooks.json, got {:?}",
            r.stdout
        ));
    }
    checks += 1;

    Ok(checks)
}
