# Diagrams

How oh-my-harness is wired. ASCII versions of the same things live in
[AGENTS.md](AGENTS.md); these are for reading in a browser.

Everything here was checked against the code, not drawn from memory. Where a
diagram states a rule (what stops a loop, what refuses a write), the rule is
enforced at the file and line named beside it.

---

## 1. The three surfaces, and who gets which

One binary. A host reaches it up to three different ways, each with a different
contract - and which ways depend on how the plugin got there.

```mermaid
graph LR
    CC[Claude Code]
    CX[Codex]
    CU[Cursor]
    AG["Antigravity / agy"]
    OT["23 other MCP agents"]

    CC -->|"event JSON on stdin<br/>hooks/hooks.json"| HOOK["omh hook &lt;role&gt;<br/><i>10 roles</i>"]
    CX -->|"hooks/hooks.json<br/><i>reads Claude Code plugins</i>"| HOOK
    CU -->|"hooks/hooks-cursor.json<br/><i>--dialect cursor</i>"| HOOK
    AG -->|"hooks.json<br/><i>--dialect antigravity</i>"| HOOK

    CC -->|"JSON-RPC on stdio<br/>mcp-servers.json"| MCP["omh mcp<br/><i>34 tools</i>"]
    CX --> MCP
    CU -->|"mcp.json<br/><i>Agent Plugins 1.0</i>"| MCP
    AG -->|"mcp_config.json / mcp.json<br/><i>or omh install</i>"| MCP
    OT -->|"entry written by<br/>omh install"| MCP

    CC -->|"payload on stdin<br/>settings.json statusLine"| HUD["omh hud"]

    HOOK -->|"verdict JSON on stdout<br/>or exit 2 to block"| CC
    MCP -->|"tool results"| CC
    HUD -->|"one line"| CC

    HOOK --> CORE[harness-core]
    MCP --> CORE
    HUD --> CORE

    CORE --> STATE[("state directory")]

    classDef surface fill:#1f2937,stroke:#60a5fa,color:#e5e7eb
    classDef store fill:#111827,stroke:#34d399,color:#e5e7eb
    classDef host fill:#0b1220,stroke:#a78bfa,color:#e5e7eb
    class HOOK,MCP,HUD surface
    class STATE store
    class CC,CX,CU,AG,OT host
```

**Why three and not one.** A skill cannot run the binary: the plugin's `bin/`
is not on the Bash tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset there. So the
CLI serves a person at a terminal and MCP serves the agent, over one
implementation in `harness-core`.

**Why only Claude Code has a status line.** No other host offers one to
register. Hooks reach Claude Code, Codex, Cursor and Antigravity (via root
`hooks.json` with `--dialect antigravity`); the remaining twenty-three hosts get
the MCP surface and linked skills.

---

## 1b. One verdict, three dialects

The protocol is identical everywhere - JSON in, JSON out. The *shape* of the
answer is not: Cursor blocks the action outright on a shape it cannot parse, and
Antigravity unmarshals `protojson` on exit 0, so this fork is load-bearing rather
than cosmetic.

```mermaid
graph TD
    MAKE["HookOutput::permission(...)<br/>HookOutput::context(...)"]
    MAKE --> RENDER["render(dialect)<br/><i>harness_core::Dialect</i>"]

    RENDER -->|claude| CLAUDE["{ hookSpecificOutput:<br/>{ permissionDecision, ... } }"]
    RENDER -->|cursor| CURSOR["{ permission, agent_message,<br/>additional_context / followup_message }"]
    RENDER -->|"cursor, event with<br/>no shape for it"| NONE["None<br/><i>print nothing</i>"]
    RENDER -->|antigravity| AGY["PreToolUse: { decision: allow | deny, reason? }<br/>SessionStart/PreInvocation: { injectSteps } or {}<br/>Stop: { decision: continue, reason } or {}<br/>(exit 0, verified by omh hook test)"]

    CLAUDE --> EXIT["exit 2 blocks in Claude / Cursor"]
    CURSOR --> EXIT
    NONE --> EXIT

    classDef surface fill:#1f2937,stroke:#60a5fa,color:#e5e7eb
    classDef warn fill:#1f2937,stroke:#fbbf24,color:#e5e7eb
    class CLAUDE,CURSOR,AGY surface
    class NONE warn
```

The dialect is passed in with `--dialect`, written into each generated hooks
file, never detected at run time: the host that will read the answer is already
known when the command line is generated.

---

## 1c. `omh install` picks a channel

```mermaid
graph TD
    RUN["omh install"] --> SPEC["setup::host_spec_install()"]
    SPEC --> APPLIES{"plugin::applies<br/>client has a plugin manager?<br/>scope is user?"}

    APPLIES -->|"yes: claude, codex"| PLUG["&lt;prog&gt; plugin marketplace add<br/>&lt;prog&gt; plugin add p@m"]
    APPLIES -->|"no: the other 25 (incl. Antigravity, Cursor),<br/>or project scope"| ENTRY["write the MCP entry<br/>into the client's config"]

    PLUG --> OWN1["ownership: ask the host<br/><i>plugin list</i>"]
    ENTRY --> OWN2["ownership: our stamp<br/><i>env.MCP_SETUP_INSTALL_ID</i><br/>+ manifest + backup"]
    ENTRY -->|"antigravity"| AGYH["selftest::verify_binary interlock<br/>then ~/.gemini/config/hooks.json<br/>(uninstall sets enabled: false)"]

    OWN1 --> DONE["uninstall removes only what is ours"]
    OWN2 --> DONE
    AGYH --> DONE

    classDef surface fill:#1f2937,stroke:#60a5fa,color:#e5e7eb
    class PLUG,ENTRY surface
```

The plugin channel **replaces** the MCP entry rather than joining it: Claude
Code already has the server from the plugin manifest, and writing both would
register it twice and show the model every tool twice.

---

## 2. Where state goes

The single decision, `paths::state_dir_for` (`crates/harness-core/src/paths.rs`).
Eleven call sites used to make it independently.

```mermaid
flowchart TD
    A["state_dir_for(project)"] --> B{"OMH_STATE_DIR set?"}
    B -->|no| C["&lt;project&gt;/.omh"]
    B -->|yes| D["git rev-parse --git-common-dir"]
    D --> E["identity = &lt;name&gt;-&lt;digest8&gt;"]
    E --> F["&lt;OMH_STATE_DIR&gt;/&lt;identity&gt;"]

    subgraph why ["why the git call"]
        G["main checkout"] --> I["same identity"]
        H["linked worktree<br/>(from teleport)"] --> I
    end

    F -.-> I

    classDef dec fill:#1f2937,stroke:#fbbf24,color:#e5e7eb
    class B dec
```

A linked worktree's `.omh/` would be deleted along with the worktree, taking
memory and notes with it. `--git-common-dir` resolves to the main repository's
`.git` even from inside a linked worktree, so every worktree of a repository
lands in one place.

---

## 3. The Stop hook: what keeps a session going, and what ends it

The only loop in the system. Every exit is deliberate.

```mermaid
flowchart TD
    S([Stop event]) --> U{"ended for a reason<br/>we must not argue with?"}
    U -->|"context limit,<br/>user cancelled"| STOP1([stop])
    U -->|no| M{"a workflow mode<br/>is active?"}

    M -->|yes| RE{"still there and active,<br/>re-read under modes.lock?"}
    RE -->|"no: cancelled<br/>while the hook ran"| STOP6([stop])
    RE -->|yes| INC["iteration + 1"]
    INC --> W{"counter written?"}
    W -->|"no"| STOP2([stop: the cap<br/>could not be enforced])
    W -->|yes| CAP{"iteration > cap?"}
    CAP -->|yes| OFF["active = false"] --> STOP3([stop])
    CAP -->|no| GO1([continue])

    M -->|no| C{"continue.md exists?"}
    C -->|no| RESET["reset the counter"] --> STOP4([stop])
    C -->|yes| GRANT{"under the cap?"}
    GRANT -->|no| STOP5([stop])
    GRANT -->|yes| GO2([continue])

    classDef stop fill:#7f1d1d,stroke:#f87171,color:#fee2e2
    classDef go fill:#14532d,stroke:#4ade80,color:#dcfce7
    class STOP1,STOP2,STOP3,STOP4,STOP5,STOP6 stop
    class GO1,GO2 go
```

`STOP2` is the one worth knowing about. Claude Code does **not** stop this loop
on its own - `stop_hook_active` is set from the second Stop onward but the
session continues for as long as the hook keeps answering. The iteration cap is
the only bound, and the cap lives on disk. If that write fails and the hook
continues anyway, the counter never advances and the session runs forever.

---

## 4. A graph run, and what surviving a kill means

```mermaid
sequenceDiagram
    participant U as caller
    participant R as omh graph run
    participant J as journal.jsonl
    participant N as node process

    U->>R: run descriptor.json
    R->>R: validate (every problem at once)
    R->>R: take run.lock
    R->>R: compare fingerprint (drift → 21)
    R->>J: read + verify the hash chain (edited → 20)
    J-->>R: committed transitions

    loop until complete or stuck
        R->>R: ready nodes (a join waits for all)
        R->>N: spawn, with a timeout
        N-->>R: exit status
        R->>J: append the transition
    end

    R-->>U: 0 succeeded · 1 failed · 19 busy · 20 corrupt · 21 drift
```

**At-least-once, not exactly-once.** A node killed between its side effect and
its journal append runs again on resume, because nothing recorded that it
finished. A crashed runner's lock is taken over rather than respected - it
cannot clean up after itself, and resuming after a crash is the entire feature.

---

## 5. Module dependencies

`harness-core` modules stay decoupled from each other apart from shared
primitives (`text`, `paths`, `handles`) and `ultragoal` reusing `store::run_oracle`.

```mermaid
graph TD
    subgraph cli ["harness-cli"]
        main[main.rs<br/>hook dispatch]
        mcpm[mcp.rs<br/>34 tools]
        hud[hud.rs]
        doctor[doctor.rs]
        goalcmd[goalcmd.rs]
        graphcmd[graphcmd.rs]
        teleportcmd[teleportcmd.rs]
        notifycmd[notifycmd.rs]
        ask[ask.rs]
        wiki[wiki.rs]
        install[install.rs]
        selftest["selftest.rs<br/><i>22-check hook verifier</i>"]
        setup["setup.rs<br/><i>what install tells mcp-setup-rs</i>"]
        manifest["manifest.rs<br/><i>cfg(test): the 10 manifests</i>"]
    end

    subgraph core ["harness-core"]
        text["text.rs<br/><i>slash · slug · now · digest</i>"]
        paths["paths.rs<br/><i>state_dir_for · project_id</i>"]
        handles["handles.rs<br/><i>the only FFI</i>"]
        store[store.rs]
        leases[leases.rs]
        events[events.rs]
        modes[modes.rs]
        memory[memory.rs]
        ultragoal[ultragoal.rs]
        graph[graph.rs]
        worktree[worktree.rs]
        session[session.rs]
        notify[notify.rs]
    end

    main --> store & leases & events & modes & paths & memory & notify & session & text & handles
    main --> selftest
    mcpm --> store & leases & modes & memory & ultragoal & worktree & session & notify & paths
    goalcmd --> ultragoal
    graphcmd --> graph
    teleportcmd --> worktree
    notifycmd --> notify
    hud --> store & paths
    doctor --> store & leases & events & modes & memory & paths
    install --> paths & text
    selftest --> handles & paths & text
    setup --> paths & install & selftest

    ultragoal --> text
    graph --> text
    worktree --> text
    session --> text
    session --> paths
    paths --> text

    setup --> EXT["mcp-setup-rs<br/><i>27 clients, by git</i>"]
    main --> EXT

    classDef shared fill:#1e3a8a,stroke:#93c5fd,color:#e5e7eb
    classDef ext fill:#111827,stroke:#f472b6,color:#e5e7eb
    class text,paths shared
    class EXT ext
```

`handles.rs` clears `HANDLE_FLAG_INHERIT` on this process's own stdio from `main`
and idempotently before internal child spawns (`paths`, `store`, `session`,
`worktree`, `ultragoal`, `ask`) so leaked handles can never wedge a caller's pipe.
`session.rs` depends on `paths` for the project id its session names carry -
zellij's sessions are machine-global and this runtime's are not.

`setup.rs` reuses `install::sync_binary` rather than copying the binary a second
way: the status line and the other agents both need a copy that outlives a
plugin update, and that is one problem, not two. `manifest.rs` is `#[cfg(test)]`
- nothing in the running binary reads it.

---

## 6. Guards: one answer, two doors

```mermaid
graph LR
    B["Bash / built-in Write & Edit"] --> P["PreToolUse hook"]
    M["MCP shell / file / CallMcpTool"] --> P
    P --> G["Config::guard_for<br/>Config::tool_guard_for<br/>Config::file_guard_for<br/>leases::check_write_access"]
    G -->|"matches"| D["deny + reason + hook-events.jsonl<br/><i>exit 2 or Antigravity decision:deny</i>"]
    G -->|"no match"| A["let it through<br/><i>or Antigravity decision:allow</i>"]

    Q["guard_check tool<br/><i>asked in advance</i>"] --> G

    classDef deny fill:#7f1d1d,stroke:#f87171,color:#fee2e2
    class D deny
```

`guard_check` and the hook answer through the same function on purpose. Two
implementations of "is this allowed" would eventually disagree, and the one
that disagreed quietly would be the guard.
