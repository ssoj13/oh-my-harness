---
name: ask
description: Put a question to another model's CLI - Claude, Codex, Gemini, Antigravity, Grok or Cursor - and capture the answer as an artifact
---

# Ask

Route a prompt to another model's local CLI and persist the exchange.

## Usage

```text
/oh-my-harness:ask <claude|codex|gemini|antigravity|grok|cursor> <question>
```

Examples:

```text
/oh-my-harness:ask codex "review this patch from a security perspective"
/oh-my-harness:ask gemini "suggest UX improvements for this flow"
/oh-my-harness:ask claude "draft an implementation plan for issue #123"
```

## Routing

**Call the `ask` MCP tool** from this plugin's server:

| Argument | Value |
|---|---|
| `provider` | the first word of the arguments (`claude`, `codex`, `gemini`, `antigravity`, `grok`, `cursor`) |
| `prompt` | the rest of the arguments |
| `role` | only when the caller asked for one (see below) |
| `model` | optional model ID/tier (e.g. `gemini-4-neon-high`, `gemini-4-hydrogen-high`, `claude-sonnet-5-5-high`) |
| `strip_comments` | `true` for zero-trust adversarial review passes that strip inline justification comments |

Do **not** run `omh ask` in a shell. The plugin's `bin/` is not on the Bash
tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset there - both exist only inside the
hook process. The MCP tool is the only way a skill reaches the runtime.

Do **not** invoke `codex`, `claude`, `gemini`, `agy`, `grok` or `cursor-agent`
directly either. The runtime knows which flags each CLI takes, which of them can
read a prompt from stdin, and which are unusable on this platform; a
hand-assembled command line gets those wrong silently.

The provider sees **only** the prompt passed here - it has none of this
conversation. Include the context it needs to answer: the code in question, the
constraint, what was already tried.

### The `role` argument

`role` prefixes the prompt with "You are acting as the ...". Pass it when the
caller wants a specific pass - `critic`, `architect`, `reviewer` - as the
`plan`, `ralph` and `team` skills do. Otherwise leave it out.

## Requirements

The selected CLI must be installed and authenticated on this machine.

Providers other than `claude` are **refused unless `ask.enabled` is set** in
`.omh/config.json`. Reaching one runs that agent's CLI with its approval
prompts bypassed, which is a real grant of tool access on this machine, so it is
off until asked for. If the tool returns that refusal, tell the user what the
setting does and let them decide - do not enable it for them.

`antigravity` invokes the native `agy` CLI (`--dangerously-skip-permissions [--model <id>] -p <prompt>`) across Windows, macOS, and Linux.

## Artifacts

Every exchange is written to `.omh/artifacts/ask/`, and the tool returns the
path. Cite it when reporting the answer, so the full response can be read
without re-running the provider.

Report the answer as another model's opinion, attributed - not as a finding of
your own. It has no access to this repository and may be confidently wrong.

Task: {{ARGUMENTS}}
