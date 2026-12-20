#!/usr/bin/env bash
# PSM multiplexer layer - zellij.
#
# oh-my-claudecode drove tmux here. oh-my-harness uses zellij, so this file
# replaces lib/tmux.sh wholesale rather than wrapping it. The function names say
# "mux" rather than naming the multiplexer, because every caller only cares that
# there is one.
#
# Everything is driven from outside the multiplexer, never by attaching:
#
#   zellij attach -b <name> -- <cmd>                  create it, headless
#   zellij --session <name> run --cwd <dir> -- <cmd>  a command in its own pane
#   zellij --session <name> action write-chars <text> type into the focused pane
#   zellij --session <name> action write 13           press Enter
#   zellij --session <name> action dump-screen --path capture the pane
#   zellij list-sessions --no-formatting              what exists, live or not
#   zellij kill-session <name>                        stop it
#
# Three behaviours below were found by running zellij 0.45.1, not by reading
# its documentation, and each fails silently:
#
#   1. `attach -b <name>` with no command exits 0 and creates nothing. A
#      background session needs something to run in its first pane.
#   2. The background server inherits whatever stdout it was given and never
#      closes it, so a caller capturing stdout - `x=$(...)`, a pipe - waits
#      forever. Every creating call therefore redirects stdout to /dev/null.
#   3. `list-sessions` includes exited sessions. `--short` gives no way to tell
#      them apart, so the long form is used and `(EXITED` filtered out.
#
# The `--session` flag targets a named session from any other terminal, which is
# what makes this scriptable: PSM never has to be inside zellij to drive it.
#
# zellij ships native builds for Linux, macOS and Windows, so PSM needs no
# platform-specific path here.

# Check if the multiplexer is available
psm_has_mux() {
    command -v zellij &> /dev/null
}

# Canonical mux-safe session-name contract.
#
# Inherited from the tmux implementation and kept deliberately: PSM ids are of
# the form "alias:type-id", and a registry written by an older version still
# holds names translated this way. Keeping the same translation means those
# entries still resolve. It is idempotent, so applying it to an already-safe
# name is a no-op.
psm_mux_safe_name() {
    local name="$1"
    printf '%s' "${name//[.:]/_}"
}

# Build the canonical session name for a PSM public session id
# (e.g. "omh:pr-123" -> "psm_omh_pr-123"). The colon form remains the
# human-facing identifier in sessions.json and on the CLI.
psm_mux_name_from_id() {
    psm_mux_safe_name "psm:${1}"
}

# Create a detached session
# Usage: psm_create_mux_session <session_name> <working_dir>
psm_create_mux_session() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local working_dir="$2"

    if ! psm_has_mux; then
        echo "error|zellij not found"
        return 1
    fi

    if psm_mux_session_exists "$session_name"; then
        echo "exists|$session_name"
        return 1
    fi

    # --create-background rather than a plain attach: attaching would take over
    # the terminal PSM itself is running in, which is the one place the session
    # must not appear.
    #
    # The shell argument is not decoration: without a command zellij exits 0 and
    # creates nothing. stdout goes to /dev/null because callers capture this
    # function's output with $(...), and the session server would hold that pipe
    # open forever.
    local session_shell="${SHELL:-sh}"
    ( cd "$working_dir" 2>/dev/null || cd "$PWD"
      zellij attach --create-background "$session_name" -- "$session_shell" ) >/dev/null 2>&1 || {
        echo "error|Failed to create zellij session"
        return 1
    }

    # Fail closed: verify the session exists under the exact name PSM will use
    # for every later lookup. If it was rewritten, each later run / kill /
    # attach would silently miss.
    if ! psm_mux_session_exists "$session_name"; then
        echo "error|zellij session not found after create: $session_name"
        return 1
    fi

    echo "created|$session_name"
    return 0
}

# Launch Claude Code in a session, optionally injecting either a context-file
# trigger prompt or a literal initial prompt.
# Usage: psm_launch_claude <session_name> [initial_context] [working_dir]
# initial_context may be either:
#   - a path relative to the worktree root (e.g. .psm/review.md), or
#   - a literal prompt string to send after Claude boots.
#
# Passes --dangerously-skip-permissions so the session does not stall on
# directory-trust or repeated tool-approval prompts.
# Set PSM_CLAUDE_STARTUP_DELAY (default: 5s) to tune literal-prompt delivery.
psm_launch_claude() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local initial_context="${2:-}"
    local working_dir="${3:-}"

    if ! psm_mux_session_exists "$session_name"; then
        echo "error|Session not found: $session_name"
        return 1
    fi

    # --dangerously-skip-permissions bypasses both the directory-trust prompt
    # and every per-tool approval prompt. Without it an unattended session can
    # block indefinitely on its first tool call.
    local -a run_args=(--session "$session_name" run --name claude)
    if [[ -n "$working_dir" ]]; then
        run_args+=(--cwd "$working_dir")
    fi
    # `--` stops zellij reading Claude's own flags as its own.
    run_args+=(-- claude --dangerously-skip-permissions)

    zellij "${run_args[@]}" >/dev/null 2>&1 || {
        echo "error|Failed to start Claude in $session_name"
        return 1
    }

    if [[ -n "$initial_context" ]]; then
        if [[ -n "$working_dir" && -f "$working_dir/$initial_context" ]]; then
            psm_inject_prompt "$session_name" "$initial_context"
        else
            local startup_delay="${PSM_CLAUDE_STARTUP_DELAY:-5}"
            (
                sleep "$startup_delay"
                psm_mux_send_line "$session_name" "$initial_context"
            ) &
        fi
    fi

    echo "launched|$session_name"
    return 0
}

# Type a line into the session's focused pane and press Enter.
# Usage: psm_mux_send_line <session_name> <text>
#
# write-chars types the text literally, so nothing in a prompt is interpreted as
# a key name; `write 13` is the carriage return that submits it.
psm_mux_send_line() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local text="$2"

    zellij --session "$session_name" action write-chars "$text" 2>/dev/null || return 1
    sleep 0.15
    zellij --session "$session_name" action write 13 2>/dev/null || return 1
    return 0
}

# Render a PSM template file by substituting {{KEY}} placeholders.
# Usage: psm_render_template <template_file> [KEY=VALUE ...]
# Outputs rendered content to stdout; returns 1 if template not found.
psm_render_template() {
    local template_file="$1"
    shift

    if [[ ! -f "$template_file" ]]; then
        echo "error|Template not found: $template_file" >&2
        return 1
    fi

    local content
    content=$(cat "$template_file")

    for assignment in "$@"; do
        local key="${assignment%%=*}"
        local value="${assignment#*=}"
        # Avoid `${content//"$placeholder"/"$value"}`: bash 5.2 requires quotes
        # to suppress `&` replacement, whereas macOS bash 3.2 emits those quotes
        # literally. Splitting into `out` handles both versions and prevents
        # infinite loops if `value` itself contains `placeholder`.
        local placeholder="{{${key}}}"
        local out="" rest="$content"
        while [[ "$rest" == *"$placeholder"* ]]; do
            out+="${rest%%"$placeholder"*}${value}"
            rest="${rest#*"$placeholder"}"
        done
        content="${out}${rest}"
    done

    printf '%s\n' "$content"
}

# Returns 0 if the captured pane text shows Claude's interactive input prompt.
# Matches '>' (standard prompt) or '?' (trust prompt) as the sole content of a line.
# Usage: _psm_pane_has_claude_prompt <pane_text>
_psm_pane_has_claude_prompt() {
    local pane_text="$1"
    printf '%s' "$pane_text" | grep -qE '^[[:space:]]*(>|\?)[[:space:]]*$'
}

# Capture the focused pane's visible text.
# Usage: psm_mux_capture <session_name>
psm_mux_capture() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local dump
    dump=$(mktemp) || return 1

    if zellij --session "$session_name" action dump-screen --path "$dump" 2>/dev/null; then
        cat "$dump"
        rm -f "$dump"
        return 0
    fi

    rm -f "$dump"
    return 1
}

# Poll the pane until Claude's REPL prompt appears.
# Usage: psm_wait_for_claude_prompt <session_name> [max_seconds]
# Returns 0 when prompt detected; 1 on timeout.
psm_wait_for_claude_prompt() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local max_wait="${2:-30}"
    local waited=0

    while [[ $waited -lt $max_wait ]]; do
        local pane_content
        pane_content=$(psm_mux_capture "$session_name") || return 1
        if _psm_pane_has_claude_prompt "$pane_content"; then
            return 0
        fi
        sleep 1
        (( waited++ )) || true
    done

    return 1
}

# Wait for Claude's REPL to be ready then inject a context-file trigger prompt.
# Non-fatal: warns on timeout but does not fail the session creation.
# Usage: psm_inject_prompt <session_name> <context_file_relative_path>
psm_inject_prompt() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")
    local context_file="$2"

    if ! psm_wait_for_claude_prompt "$session_name"; then
        echo "warn|Timed out waiting for Claude prompt; task context not injected" >&2
        return 0
    fi

    psm_mux_send_line "$session_name" "Read ${context_file} for full task context, then begin."
    return 0
}

# Kill a session
# Usage: psm_kill_mux_session <session_name>
psm_kill_mux_session() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")

    if ! psm_mux_session_exists "$session_name"; then
        echo "not_found|$session_name"
        return 0
    fi

    zellij kill-session "$session_name" 2>/dev/null || {
        echo "error|Failed to kill session"
        return 1
    }

    echo "killed|$session_name"
    return 0
}

# List live PSM sessions
#
# Exited sessions are filtered out: zellij keeps them so they can be
# resurrected, and PSM reporting one as a session would point the user at a
# session that cannot run anything.
psm_list_mux_sessions() {
    if ! psm_has_mux; then
        return 0
    fi

    zellij list-sessions --no-formatting 2>/dev/null \
        | grep -v '(EXITED' \
        | awk '{print $1}' \
        | grep "^psm_" || true
}

# Check if a **live** session exists
# Usage: psm_mux_session_exists <session_name>
#
# An exited session is still listed, and treating one as present would send
# work to a session that cannot run it.
psm_mux_session_exists() {
    local session_name
    session_name=$(psm_mux_safe_name "$1")

    psm_has_mux || return 1
    zellij list-sessions --no-formatting 2>/dev/null \
        | grep -v '(EXITED' \
        | awk '{print $1}' \
        | grep -Fxq "$session_name"
}

# Get the current session name, when running inside one.
#
# zellij exports ZELLIJ_SESSION_NAME to every process it starts, so this needs
# no round trip through the multiplexer.
psm_current_mux_session() {
    if [[ -n "${ZELLIJ:-}" ]]; then
        printf '%s' "${ZELLIJ_SESSION_NAME:-}"
    fi
}

# Generate a session name
# Usage: psm_mux_session_name <alias> <type> <id>
psm_mux_session_name() {
    local alias="$1"
    local type="$2"
    local id="$3"

    psm_mux_name_from_id "${alias}:${type}-${id}"
}
