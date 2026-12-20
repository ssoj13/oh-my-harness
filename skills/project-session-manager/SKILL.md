---
name: project-session-manager
description: Worktree-first dev environment manager for issues, PRs, and features with optional zellij sessions
level: 2
---

# Project Session Manager (PSM) Skill

> **Quick Start (worktree-first):** Start with the `teleport` MCP tool when you want an isolated issue/PR/feature worktree before adding any session orchestration:
> ```text
> teleport(reference="#123")          # Create worktree for issue/PR
> teleport(reference="my-feature")    # Create worktree for feature
> worktree_list()                     # List worktrees
> ```
> See [Teleport](#teleport) below for details.

Automate isolated development environments using git worktrees and zellij sessions with Claude Code. Enables parallel work across multiple tasks, projects, and repositories.

Slash command: `/oh-my-harness:project-session-manager`. The commands below are its arguments; `psm` in shell examples is this skill's own `psm.sh`.

## Commands

| Command | Description | Example |
|---------|-------------|---------|
| `review <ref>` | PR review session | `/oh-my-harness:project-session-manager review harness#123` |
| `fix <ref>` | Issue fix session | `/oh-my-harness:project-session-manager fix harness#42` |
| `feature <proj> <name>` | Feature development | `/oh-my-harness:project-session-manager feature harness add-webhooks` |
| `list [project]` | List active sessions | `/oh-my-harness:project-session-manager list` |
| `attach <session>` | Attach to session | `/oh-my-harness:project-session-manager attach harness:pr-123` |
| `kill <session>` | Kill session | `/oh-my-harness:project-session-manager kill harness:pr-123` |
| `cleanup` | Clean merged/closed | `/oh-my-harness:project-session-manager cleanup` |
| `status` | Current session info | `/oh-my-harness:project-session-manager status` |

## Project References

Supported formats:
- **Alias**: `harness#123` (requires `~/.psm/projects.json`)
- **Full**: `owner/repo#123`
- **URL**: `https://github.com/owner/repo/pull/123`
- **Current**: `#123` (uses current directory's repo)

## Configuration

### Project Aliases (`~/.psm/projects.json`)

```json
{
  "aliases": {
    "harness": {
      "repo": "ssoj13/oh-my-harness",
      "local": "~/Workspace/oh-my-harness",
      "default_base": "main"
    }
  },
  "defaults": {
    "worktree_root": "~/.psm/worktrees",
    "cleanup_after_days": 14
  }
}
```

## Providers

PSM supports multiple issue tracking providers:

| Provider | CLI Required | Reference Formats | Commands |
|----------|--------------|-------------------|----------|
| GitHub (default) | `gh` | `owner/repo#123`, `alias#123`, GitHub URLs | review, fix, feature |
| Jira | `jira` | `PROJ-123` (if PROJ configured), `alias#123` | fix, feature |

### Jira Configuration

To use Jira, add an alias with `jira_project` and `provider: "jira"`:

```json
{
  "aliases": {
    "mywork": {
      "jira_project": "MYPROJ",
      "repo": "mycompany/my-project",
      "local": "~/Workspace/my-project",
      "default_base": "develop",
      "provider": "jira"
    }
  }
}
```

**Important:** The `repo` field is still required for cloning the git repository. Jira tracks issues, but you work in a git repo.

For non-GitHub repos, use `clone_url` instead:
```json
{
  "aliases": {
    "private": {
      "jira_project": "PRIV",
      "clone_url": "git@gitlab.internal:team/repo.git",
      "local": "~/Workspace/repo",
      "provider": "jira"
    }
  }
}
```

### Jira Reference Detection

PSM only recognizes `PROJ-123` format as Jira when `PROJ` is explicitly configured as a `jira_project` in your aliases. This prevents false positives from branch names like `FIX-123`.

### Jira Examples

```bash
# Fix a Jira issue (MYPROJ must be configured)
psm fix MYPROJ-123

# Fix using alias (recommended)
psm fix mywork#123

# Feature development (works same as GitHub)
psm feature mywork add-webhooks

# Note: 'psm review' is not supported for Jira (no PR concept)
# Use 'psm fix' for Jira issues
```

### Jira CLI Setup

Install the Jira CLI:
```bash
# macOS
brew install ankitpokhrel/jira-cli/jira-cli

# Linux
# See: https://github.com/ankitpokhrel/jira-cli#installation

# Configure (interactive)
jira init
```

The Jira CLI handles authentication separately from PSM.

## Directory Structure

```
~/.psm/
├── projects.json       # Project aliases
├── sessions.json       # Active session registry
└── worktrees/          # Worktree storage
    └── <project>/
        └── <type>-<id>/
```

## Session Naming

The **public session ID** (colon form, e.g. `harness:pr-123`) is the human-facing
identifier stored in `sessions.json` and used with `psm attach`/`psm kill`. The
reserves `:` and `.` for its `session:window.pane` target syntax and silently
**actual session name** uses a safe form where
those characters become `_` (issue #3528). PSM translates the public ID to the
safe name at every multiplexer boundary; attach directly with the safe name.

| Type | Public ID (`psm attach`/`kill`) | Session (`zellij attach`) | Worktree Dir |
|------|---------------------------------|---------------------------------|--------------|
| PR Review | `harness:pr-123` | `psm_omh_pr-123` | `~/.psm/worktrees/harness/pr-123` |
| Issue Fix | `harness:issue-42` | `psm_omh_issue-42` | `~/.psm/worktrees/harness/issue-42` |
| Feature | `harness:feat-auth` | `psm_omh_feat-auth` | `~/.psm/worktrees/harness/feat-auth` |

---

## Implementation Protocol

When the user invokes a PSM command, follow this protocol:

### Parse Arguments

Parse `{{ARGUMENTS}}` to determine:
1. **Subcommand**: review, fix, feature, list, attach, kill, cleanup, status
2. **Reference**: project#number, URL, or session ID
3. **Options**: --branch, --base, --no-claude, --no-mux, etc.

### Subcommand: `review <ref>`

**Purpose**: Create PR review session

**Steps**:

1. **Resolve reference**:
   ```bash
   # Read project aliases
   cat ~/.psm/projects.json 2>/dev/null || echo '{"aliases":{}}'

   # Parse ref format: alias#num, owner/repo#num, or URL
   # Extract: project_alias, repo (owner/repo), pr_number, local_path
   ```

2. **Fetch PR info**:
   ```bash
   gh pr view <pr_number> --repo <repo> --json number,title,author,headRefName,baseRefName,body,files,url
   ```

3. **Ensure local repo exists**:
   ```bash
   # If local path doesn't exist, clone
   if [[ ! -d "$local_path" ]]; then
     git clone "https://github.com/$repo.git" "$local_path"
   fi
   ```

4. **Create worktree**:
   ```bash
   worktree_path="$HOME/.psm/worktrees/$project_alias/pr-$pr_number"

   # Fetch PR branch
   cd "$local_path"
   git fetch origin "pull/$pr_number/head:pr-$pr_number-review"

   # Create worktree
   git worktree add "$worktree_path" "pr-$pr_number-review"
   ```

5. **Create session metadata**:
   ```bash
   cat > "$worktree_path/.psm-session.json" << EOF
   {
     "id": "$project_alias:pr-$pr_number",
     "type": "review",
     "project": "$project_alias",
     "ref": "pr-$pr_number",
     "branch": "<head_branch>",
     "base": "<base_branch>",
     "created_at": "$(date -Iseconds)",
     "mux_session": "psm_${project_alias}_pr-$pr_number",
     "worktree_path": "$worktree_path",
     "source_repo": "$local_path",
     "github": {
       "pr_number": $pr_number,
       "pr_title": "<title>",
       "pr_author": "<author>",
       "pr_url": "<url>"
     },
     "state": "active"
   }
   EOF
   ```

6. **Update sessions registry**:
   ```bash
   # Add to ~/.psm/sessions.json
   ```

7. **Create the session** (safe name; `:`/`.` are translated to `_`):
   ```bash
   # The shell argument is required: with no command zellij exits 0 and
   # creates nothing. Redirect stdout, or a $(...) caller waits forever on the
   # pipe the session server keeps open.
   zellij attach --create-background "psm_${project_alias}_pr-$pr_number" -- "${SHELL:-sh}" >/dev/null 2>&1
   ```

8. **Launch Claude Code** (unless --no-claude):
   ```bash
   # --dangerously-skip-permissions prevents the "Do you trust this directory?" prompt
   # and repeated tool-approval prompts from stalling the session (issue #2508).
   zellij --session "psm_${project_alias}_pr-$pr_number" run --cwd "$worktree_path" -- claude --dangerously-skip-permissions

   # After claude boots (PSM_CLAUDE_STARTUP_DELAY, default 5s), deliver the task.
   # write-chars types the text literally; write 13 is the Enter that submits it.
   sleep "${PSM_CLAUDE_STARTUP_DELAY:-5}"
   zellij --session "psm_${project_alias}_pr-$pr_number" action write-chars \
     "Review PR #$pr_number: \"$pr_title\" by @$pr_author ($head_branch → $base_branch). URL: $pr_url." Enter
   ```

9. **Output session info**:
   ```
   Session ready!

     ID: harness:pr-123
     Worktree: ~/.psm/worktrees/harness/pr-123
     Session: psm_omh_pr-123

   To attach: zellij attach psm_omh_pr-123   (or: psm attach harness:pr-123)
   ```

### Subcommand: `fix <ref>`

**Purpose**: Create issue fix session

**Steps**:

1. **Resolve reference** (same as review)

2. **Fetch issue info**:
   ```bash
   gh issue view <issue_number> --repo <repo> --json number,title,body,labels,url
   ```

3. **Create feature branch**:
   ```bash
   cd "$local_path"
   git fetch origin main
   branch_name="fix/$issue_number-$(echo "$title" | tr ' ' '-' | tr '[:upper:]' '[:lower:]' | head -c 30)"
   git checkout -b "$branch_name" origin/main
   ```

4. **Create worktree**:
   ```bash
   worktree_path="$HOME/.psm/worktrees/$project_alias/issue-$issue_number"
   git worktree add "$worktree_path" "$branch_name"
   ```

5. **Create session metadata** (similar to review, type="fix")

6. **Update registry, create the session, launch claude**:
   Same as review, but pass issue context as the initial task prompt:
   ```bash
   zellij --session "psm_${project_alias}_issue-$issue_number" run --cwd "$worktree_path" -- claude --dangerously-skip-permissions
   # After claude boots, deliver the task (see PSM_CLAUDE_STARTUP_DELAY):
   zellij --session "psm_${project_alias}_issue-$issue_number" action write-chars \
     "Fix issue #$issue_number: \"$issue_title\". URL: $issue_url. Branch: $branch_name." Enter
   ```

### Subcommand: `feature <project> <name>`

**Purpose**: Start feature development

**Steps**:

1. **Resolve project** (from alias or path)

2. **Create feature branch**:
   ```bash
   cd "$local_path"
   git fetch origin main
   branch_name="feature/$feature_name"
   git checkout -b "$branch_name" origin/main
   ```

3. **Create worktree**:
   ```bash
   worktree_path="$HOME/.psm/worktrees/$project_alias/feat-$feature_name"
   git worktree add "$worktree_path" "$branch_name"
   ```

4. **Create session and launch claude** with feature context as initial prompt:
   ```bash
   zellij --session "psm_${project_alias}_feat-$feature_name" run --cwd "$worktree_path" -- claude --dangerously-skip-permissions
   zellij --session "psm_${project_alias}_feat-$feature_name" action write-chars \
     "Implement feature \"$feature_name\" for project $project. Branch: $branch_name." Enter
   ```

### Subcommand: `list [project]`

**Purpose**: List active sessions

**Steps**:

1. **Read sessions registry**:
   ```bash
   cat ~/.psm/sessions.json 2>/dev/null || echo '{"sessions":{}}'
   ```

2. **Check sessions**:
   ```bash
   # The long form, filtered: `list-sessions` includes exited sessions and
   # `--short` gives no way to tell them from live ones.
   zellij list-sessions --no-formatting 2>/dev/null | grep -v '(EXITED' | awk '{print $1}' | grep "^psm_"
   ```

3. **Check worktrees**:
   ```bash
   ls -la ~/.psm/worktrees/*/ 2>/dev/null
   ```

4. **Format output**:
   ```
   Active PSM Sessions:

   ID                 | Type    | Status   | Worktree
   -------------------|---------|----------|---------------------------
   harness:pr-123        | review  | active   | ~/.psm/worktrees/harness/pr-123
   harness:issue-42      | fix     | detached | ~/.psm/worktrees/harness/issue-42
   ```

### Subcommand: `attach <session>`

**Purpose**: Attach to existing session

**Steps**:

1. **Parse session ID**: `project:type-number`

2. **Verify session exists**:
   ```bash
   # translate the public id to the safe name, and count only live sessions
   zellij list-sessions --no-formatting 2>/dev/null | grep -v '(EXITED' | awk '{print $1}' \
     | grep -Fxq "psm_${session_id//[.:]/_}"
   ```

3. **Attach**:
   ```bash
   zellij attach "psm_${session_id//[.:]/_}"
   ```

### Subcommand: `kill <session>`

**Purpose**: Kill session and cleanup

**Steps**:

1. **Kill the session**:
   ```bash
   zellij kill-session "psm_${session_id//[.:]/_}" 2>/dev/null
   ```

2. **Remove worktree**:
   ```bash
   worktree_path=$(jq -r ".sessions[\"$session_id\"].worktree" ~/.psm/sessions.json)
   source_repo=$(jq -r ".sessions[\"$session_id\"].source_repo" ~/.psm/sessions.json)

   cd "$source_repo"
   git worktree remove "$worktree_path" --force
   ```

3. **Update registry**:
   ```bash
   # Remove from sessions.json
   ```

### Subcommand: `cleanup`

**Purpose**: Clean up merged PRs and closed issues

**Steps**:

1. **Read all sessions**

2. **For each PR session, check if merged**:
   ```bash
   gh pr view <pr_number> --repo <repo> --json merged,state
   ```

3. **For each issue session, check if closed**:
   ```bash
   gh issue view <issue_number> --repo <repo> --json closed,state
   ```

4. **Clean up merged/closed sessions**:
   - Kill the session
   - Remove worktree
   - Update registry

5. **Report**:
   ```
   Cleanup complete:
     Removed: harness:pr-123 (merged)
     Removed: harness:issue-42 (closed)
     Kept: harness:feat-auth (active)
   ```

### Subcommand: `status`

**Purpose**: Show current session info

**Steps**:

1. **Detect current session** from the environment or cwd:
   ```bash
   printf '%s' "${ZELLIJ_SESSION_NAME:-}"   # zellij exports this to every process it starts
   # or check if cwd is inside a worktree
   ```

2. **Read session metadata**:
   ```bash
   cat .psm-session.json 2>/dev/null
   ```

3. **Show status**:
   ```
   Current Session: harness:pr-123
   Type: review
   PR: #123 - Add webhook support
   Branch: feature/webhooks
   Created: 2 hours ago
   ```

---

## Error Handling

| Error | Resolution |
|-------|------------|
| Worktree exists | Offer: attach, recreate, or abort |
| PR not found | Verify URL/number, check permissions |
| No zellij | Warn and skip session creation |
| No gh CLI | Error with install instructions |

## PSM and the `session_*` tools

Both drive zellij, and each is for a different job:

| | `psm.sh` (this skill) | `session_run` / `session_list` / `session_kill` |
|---|---|---|
| What it is | The workflow: look a PR or issue up with `gh`, make the worktree, start Claude Code in it, remember it in `~/.psm/sessions.json`, clean up merged work | The primitive: start a command in a pane, list, stop |
| How it is reached | `bash {skill_dir}/psm.sh ...` | MCP tools, from any host |
| Session naming | `psm_<alias>_<type>-<id>` (its registry has used this since the tmux version) | `<project-id>--<name>`, scoped so two checkouts cannot share a session |

Because the two naming schemes differ, the runtime recognises PSM's: a listing
reports those sessions in full under `psm_sessions`, and passing such a name to
`session_run` or `session_kill` addresses it as it stands. Use PSM when the job
starts from a PR, an issue or a feature branch; use the tools for a plain worker
pane.

## Teleport

The `teleport` MCP tool is a lightweight alternative to full PSM sessions. It
creates git worktrees without session management - ideal for quick, isolated
development. (The same thing exists as `omh teleport` for a person at a
terminal; the Bash tool cannot reach it, because the plugin's `bin/` is not on
its PATH.)

### Usage

```text
# Create worktree for an issue or PR
teleport(reference="#123")
teleport(reference="#123", pull_request=true)
teleport(reference="owner/repo#123")
teleport(reference="https://github.com/owner/repo/issues/42")

# Create worktree for a feature
teleport(reference="my-feature")

# List existing worktrees
worktree_list()

# Remove a worktree
worktree_remove(target="issue/my-repo-123")
worktree_remove(target="feat/my-repo-my-feature", force=true)
```

### Parameters

| Parameter | Description | Default |
|------|-------------|---------|
| `reference` | `#123`, `owner/repo#123`, an issue or pull URL, or a feature name | required |
| `pull_request` | Treat a bare `#123` as a pull request | `false` |
| `root` | Where worktrees live | `~/Workspace/harness-worktrees/` |
| `base` | Branch to start from | the remote's default branch |

An existing worktree is returned (`created: false`) rather than recreated.

### Worktree Layout

```
~/Workspace/harness-worktrees/
├── issue/
│   └── my-repo-123/        # Issue worktrees
├── pr/
│   └── my-repo-456/        # PR review worktrees
└── feat/
    └── my-repo-my-feature/ # Feature worktrees
```

### PSM vs Teleport

| Feature | PSM | Teleport |
|---------|-----|----------|
| Git worktree | Yes | Yes |
| zellij session | Yes | No |
| Claude Code launch | Yes | No |
| Session registry | Yes | No |
| Auto-cleanup | Yes | No |
| Project aliases | Yes | No (uses current repo) |

Use **PSM** for full managed sessions. Use **teleport** for quick worktree creation.

---

## Requirements

Required:
- `git` - Version control (with worktree support v2.5+)
- `jq` - JSON parsing
- `zellij` - Session management (optional, but recommended). Native builds for Linux, macOS and Windows

Optional (per provider):
- `gh` - GitHub CLI (for GitHub workflows)
- `jira` - Jira CLI (for Jira workflows)

## Initialization

On first run, create default config:

```bash
mkdir -p ~/.psm/worktrees ~/.psm/logs

# Create default projects.json if not exists
if [[ ! -f ~/.psm/projects.json ]]; then
  cat > ~/.psm/projects.json << 'EOF'
{
  "aliases": {
    "harness": {
      "repo": "ssoj13/oh-my-harness",
      "local": "~/Workspace/oh-my-harness",
      "default_base": "main"
    }
  },
  "defaults": {
    "worktree_root": "~/.psm/worktrees",
    "cleanup_after_days": 14,
    "auto_cleanup_merged": true
  }
}
EOF
fi

# Create sessions.json if not exists
if [[ ! -f ~/.psm/sessions.json ]]; then
  echo '{"version":1,"sessions":{},"stats":{"total_created":0,"total_cleaned":0}}' > ~/.psm/sessions.json
fi
```
