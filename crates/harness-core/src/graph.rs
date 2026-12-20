//! Deterministic DAG pipelines that survive being killed.
//!
//! A graph is a sealed JSON descriptor - nodes, edges, an entry set - executed
//! against an append-only journal. Killing the process and rerunning the same
//! command replays the committed transitions and carries on; nodes that already
//! finished never run twice.
//!
//! # What is pure and why
//!
//! [`validate`] and [`Run::ready`] never touch the filesystem. The scheduler is
//! the part where a mistake is expensive and invisible - a node released one
//! dependency early runs against a half-built tree - so it is decided by a
//! function that a test can interrogate directly.
//!
//! # The journal
//!
//! One JSON object per line, each carrying the hash of the line before it. A
//! truncated file loses only its last entry; an *edited* one breaks the chain
//! and is refused outright rather than resumed from. Resuming from a journal
//! someone has rewritten would silently skip work the graph believes is done.
//!
//! # Recovery guarantee
//!
//! At-least-once, deliberately. A crash between a command's side effect and the
//! journal append re-runs that command on resume. Exactly-once would need a
//! transaction spanning an external system, which nothing here has.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

static JOURNAL_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exit codes, normative: a caller scripts against these.
pub mod exit {
    /// Every node reached a terminal success.
    pub const SUCCEEDED: i32 = 0;
    /// A node failed and the graph cannot continue.
    pub const FAILED: i32 = 1;
    /// Another process holds this run's lock.
    pub const BUSY: i32 = 19;
    /// The journal's hash chain does not verify.
    pub const CORRUPT: i32 = 20;
    /// The descriptor changed since the run started.
    pub const DRIFT: i32 = 21;
    /// Anything unmapped.
    pub const CRASH: i32 = 70;
}

/// What a node does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    /// A shell command line.
    Command,
    /// A read-only agent pass.
    Agent,
    /// A y/n question for the person running the graph.
    HumanApproval,
}

/// How an edge releases its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// Target is released when the source succeeds.
    Fixed,
    /// One source releases several targets.
    FanOut,
    /// Target waits for every source.
    Join,
    /// Target is chosen by the source's route. Needs a custom executor.
    Conditional,
    /// Loops back for a bounded number of traversals. Needs a custom executor.
    BackEdge,
}

/// What a node is allowed to do twice.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EffectPolicy {
    /// Replay safety classification (`"side_effect_free"`, `"idempotent"`, or `"reconcile"`).
    #[serde(default = "side_effect_free")]
    pub policy: String,
    /// Template for the key handed to an idempotent command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

fn side_effect_free() -> String {
    "side_effect_free".to_string()
}

/// One default, shared with the serde attribute above.
///
/// `derive(Default)` would give `policy` an empty string, which no policy check
/// recognises - so a value built in Rust and one parsed from JSON would disagree
/// about what a node is allowed to do.
impl Default for EffectPolicy {
    fn default() -> Self {
        Self {
            policy: side_effect_free(),
            idempotency_key: None,
        }
    }
}

/// The effect policies a node may declare.
///
/// `reconcile` is in the schema and refused by the built-in executor, which
/// would need an external reconciliation authority it does not have. Rejecting
/// it here instead would make the descriptor unwritable for a custom executor
/// that can honour it.
const POLICIES: [&str; 3] = ["side_effect_free", "idempotent", "reconcile"];

/// One executable step in a [`Descriptor`] DAG.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Node {
    /// Unique identifier referenced by [`Edge`] endpoints and [`Descriptor::entry_node_ids`].
    pub id: String,
    /// Execution mechanism (`command`, `agent`, or `human-approval`).
    pub kind: NodeKind,
    /// Human-readable label shown in runner progress logs.
    #[serde(default)]
    pub title: String,
    /// Per-attempt execution timeout in milliseconds (defaults to `60_000`).
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    /// Maximum execution attempts before this node is marked permanently failed.
    #[serde(default = "one")]
    pub max_attempts: u32,
    /// Side-effect classification governing retries and crash recovery.
    #[serde(default)]
    pub effect_policy: EffectPolicy,
    /// The shell line, for a command node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The prompt, for an agent node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The question, for a human-approval node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

fn default_timeout() -> u64 {
    60_000
}

/// Serde's `default` takes the path of a concrete function, so a generic one
/// cannot be named there. These three exist because the types differ, not
/// because anyone forgot to merge them.
fn one() -> u32 {
    1
}

/// Directed dependency between two [`Node`] entries in a [`Descriptor`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Edge {
    /// Unique identifier of this edge within the descriptor.
    pub id: String,
    /// Release semantics (`fixed`, `fan_out`, `join`, `conditional`, `back_edge`).
    pub kind: EdgeKind,
    /// Source node ID that must finish before [`Self::to`] can be released.
    pub from: String,
    /// Target node ID gated by [`Self::from`].
    pub to: String,
}

/// Sealed JSON DAG pipeline definition validated by [`validate`] and replayed via [`Run`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Descriptor {
    /// Schema version of the descriptor format (must be `1`).
    #[serde(default = "one_u32")]
    pub descriptor_version: u32,
    /// Stable identifier naming the run directory and append-only journal.
    pub run_id: String,
    /// Optional caller-supplied revision tag for auditing descriptor edits.
    #[serde(default)]
    pub revision_id: String,
    /// High-level objective statement describing what the pipeline accomplishes.
    #[serde(default)]
    pub goal: String,
    /// All nodes belonging to the DAG.
    pub nodes: Vec<Node>,
    /// Directed dependency edges connecting [`Self::nodes`].
    #[serde(default)]
    pub edges: Vec<Edge>,
    /// Initial nodes eligible to start without upstream dependencies.
    pub entry_node_ids: Vec<String>,
    /// Maximum number of ready nodes the runner may execute in parallel.
    #[serde(default = "one_usize")]
    pub concurrency_limit: usize,
    /// Optional final verification node that must succeed for the run to pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_verification_node_id: Option<String>,
}

fn one_u32() -> u32 {
    1
}

fn one_usize() -> usize {
    1
}

impl Descriptor {
    /// Look up a node in [`Self::nodes`] by its unique `id`.
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.id == id)
    }

    /// A stable fingerprint of what this graph will do.
    ///
    /// Computed from the descriptor's own JSON with `run_id` removed, so a run
    /// is identified by its structure. Changing a command between two runs of
    /// the same `run_id` is drift; renaming the run is a different run.
    pub fn fingerprint(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("run_id");
        }
        crate::text::digest(&value.to_string())
    }
}

/// Everything wrong with a descriptor, rather than only the first thing.
///
/// A caller authoring a graph wants the whole list: fixing one error at a time
/// through repeated runs is what makes hand-written descriptors painful.
pub fn validate(descriptor: &Descriptor) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();

    let run_id = descriptor.run_id.trim();
    if run_id.is_empty() {
        problems.push("run_id must not be empty".to_string());
    } else if run_id == "."
        || run_id == ".."
        || run_id.ends_with('.')
        || run_id.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || run_id != descriptor.run_id
        || run_id.chars().any(char::is_control)
    {
        problems.push(format!(
            "run_id {:?} must be a single safe path segment",
            descriptor.run_id
        ));
    }
    if descriptor.nodes.is_empty() {
        problems.push("a graph needs at least one node".to_string());
    }
    if descriptor.entry_node_ids.is_empty() {
        problems.push("entry_node_ids must name at least one node".to_string());
    }
    if descriptor.concurrency_limit == 0 {
        problems.push("concurrency_limit must be at least 1".to_string());
    }

    let mut seen = BTreeSet::new();
    for node in &descriptor.nodes {
        if !seen.insert(node.id.as_str()) {
            problems.push(format!("duplicate node id {:?}", node.id));
        }
        if node.max_attempts == 0 {
            problems.push(format!("node {:?} has max_attempts 0", node.id));
        }
        // An unrecognised policy would otherwise be treated as side_effect_free
        // at run time with no diagnostic anywhere - the silent fallback this
        // project prefers a loud error to.
        if !POLICIES.contains(&node.effect_policy.policy.as_str()) {
            problems.push(format!(
                "node {:?} has effect policy {:?}; expected one of {}",
                node.id,
                node.effect_policy.policy,
                POLICIES.join(", ")
            ));
        }

        match node.kind {
            NodeKind::Command if node.command.as_deref().unwrap_or("").trim().is_empty() => {
                problems.push(format!("command node {:?} has no command", node.id));
            }
            NodeKind::Agent if node.instructions.as_deref().unwrap_or("").trim().is_empty() => {
                problems.push(format!("agent node {:?} has no instructions", node.id));
            }
            NodeKind::HumanApproval if node.prompt.as_deref().unwrap_or("").trim().is_empty() => {
                problems.push(format!("human-approval node {:?} has no prompt", node.id));
            }
            _ => {}
        }
    }

    for id in &descriptor.entry_node_ids {
        if descriptor.node(id).is_none() {
            problems.push(format!("entry_node_ids names unknown node {id:?}"));
        }
    }

    let mut edge_ids = BTreeSet::new();
    for edge in &descriptor.edges {
        if !edge_ids.insert(edge.id.as_str()) {
            problems.push(format!("duplicate edge id {:?}", edge.id));
        }
        if descriptor.node(&edge.from).is_none() {
            problems.push(format!(
                "edge {:?} comes from unknown node {:?}",
                edge.id, edge.from
            ));
        }
        if descriptor.node(&edge.to).is_none() {
            problems.push(format!(
                "edge {:?} goes to unknown node {:?}",
                edge.id, edge.to
            ));
        }
        // Routed edges need an executor that emits a route, and the built-in
        // ones never do. Failing here beats guessing a branch at run time.
        if matches!(edge.kind, EdgeKind::Conditional | EdgeKind::BackEdge) {
            problems.push(format!(
                "edge {:?} is {:?}, which needs a custom executor that emits a route (route_required)",
                edge.id, edge.kind
            ));
        }
    }

    if let Some(terminal) = &descriptor.terminal_verification_node_id
        && descriptor.node(terminal).is_none()
    {
        problems.push(format!(
            "terminal_verification_node_id names unknown node {terminal:?}"
        ));
    }

    for node in &descriptor.nodes {
        let is_entry = descriptor.entry_node_ids.iter().any(|id| id == &node.id);
        let has_incoming = descriptor.edges.iter().any(|edge| edge.to == node.id);
        if !is_entry && !has_incoming {
            problems.push(format!(
                "node {:?} is neither in entry_node_ids nor reachable by any incoming edge",
                node.id
            ));
        }
    }

    if problems.is_empty() && has_cycle(descriptor) {
        problems.push("the graph has a cycle; a DAG cannot contain one".to_string());
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Whether the fixed/fan-out/join edges form a cycle.
fn has_cycle(descriptor: &Descriptor) -> bool {
    let mut incoming: BTreeMap<&str, usize> = descriptor
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), 0))
        .collect();
    for edge in &descriptor.edges {
        if let Some(count) = incoming.get_mut(edge.to.as_str()) {
            *count += 1;
        }
    }

    let mut queue: Vec<&str> = incoming
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = 0;

    while let Some(id) = queue.pop() {
        visited += 1;
        for edge in descriptor.edges.iter().filter(|edge| edge.from == id) {
            if let Some(count) = incoming.get_mut(edge.to.as_str()) {
                *count -= 1;
                if *count == 0 {
                    queue.push(edge.to.as_str());
                }
            }
        }
    }

    visited != descriptor.nodes.len()
}

/// How a node ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The node exited 0 or was approved.
    Succeeded,
    /// The node exited non-zero, timed out, or failed to spawn.
    Failed,
    /// A human-approval node the operator denied.
    Denied,
}

/// One committed transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Monotonically increasing 1-based sequence number in `journal.jsonl`.
    pub seq: u64,
    /// RFC 3339 timestamp when the transition was committed.
    pub at: String,
    /// Identifier of the [`Node`] whose attempt finished.
    pub node_id: String,
    /// 1-based attempt number recorded for [`Self::node_id`].
    pub attempt: u32,
    /// Terminal or retryable result of this attempt.
    pub outcome: Outcome,
    /// Trimmed diagnostic summary or exit detail captured from the attempt.
    #[serde(default)]
    pub detail: String,
    /// Hash of the previous line, chaining the journal together.
    pub prev: String,
}

/// The state a run has reached.
#[derive(Debug, Default)]
pub struct Run {
    /// IDs of nodes whose latest committed outcome is [`Outcome::Succeeded`].
    pub succeeded: BTreeSet<String>,
    /// IDs of nodes whose latest committed outcome is failed or denied.
    pub failed: BTreeSet<String>,
    /// Latest attempt count recorded per node ID.
    pub attempts: BTreeMap<String, u32>,
    /// Sequence number of the last replayed journal entry (`0` before any entry).
    pub seq: u64,
}

impl Run {
    /// Rebuild state by replaying entries.
    pub fn replay(entries: &[Entry]) -> Self {
        let mut run = Run::default();
        for entry in entries {
            run.seq = entry.seq;
            run.attempts.insert(entry.node_id.clone(), entry.attempt);
            match entry.outcome {
                Outcome::Succeeded => {
                    run.succeeded.insert(entry.node_id.clone());
                    // A node that failed and was retried into success is no
                    // longer failed; the journal is ordered, so the last word
                    // about a node wins.
                    run.failed.remove(&entry.node_id);
                }
                Outcome::Failed | Outcome::Denied => {
                    run.failed.insert(entry.node_id.clone());
                }
            }
        }
        run
    }

    /// Nodes whose dependencies are all satisfied and which have not finished.
    ///
    /// An entry node is ready when nothing incoming blocks it. Every other node
    /// needs **all** of its incoming edges satisfied - join semantics - which is
    /// also what a plain fixed edge means when there is only one.
    pub fn ready<'a>(&self, descriptor: &'a Descriptor) -> Vec<&'a Node> {
        descriptor
            .nodes
            .iter()
            .filter(|node| !self.succeeded.contains(&node.id))
            .filter(|node| !self.failed.contains(&node.id))
            .filter(|node| {
                let incoming: Vec<&Edge> = descriptor
                    .edges
                    .iter()
                    .filter(|edge| edge.to == node.id)
                    .collect();

                if incoming.is_empty() {
                    descriptor.entry_node_ids.contains(&node.id)
                } else {
                    incoming
                        .iter()
                        .all(|edge| self.succeeded.contains(&edge.from))
                }
            })
            .collect()
    }

    /// Whether every node has succeeded.
    pub fn is_complete(&self, descriptor: &Descriptor) -> bool {
        descriptor
            .nodes
            .iter()
            .all(|node| self.succeeded.contains(&node.id))
    }

    /// Whether the run can still make progress.
    ///
    /// A graph with a failed node is not finished but cannot continue past it;
    /// saying so is what turns a stall into exit code 1 rather than a hang.
    pub fn is_stuck(&self, descriptor: &Descriptor) -> bool {
        !self.is_complete(descriptor) && self.ready(descriptor).is_empty()
    }
}

/// Where a run's files live.
pub fn run_dir(runs_root: &Path, run_id: &str) -> PathBuf {
    runs_root.join(run_id)
}

/// Read the journal, verifying its chain.
///
/// A trailing partial line is dropped: that is a crash mid-append, and the
/// transition it described was never committed. A *broken chain* is different -
/// someone edited history - and is an error.
pub fn read_journal(dir: &Path) -> Result<Vec<Entry>, String> {
    let path = dir.join("journal.jsonl");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("cannot read journal: {err}")),
    };

    let mut entries: Vec<Entry> = Vec::new();
    let mut prev = String::from("genesis");

    let non_empty: Vec<(usize, &str)> = raw
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let non_empty_count = non_empty.len();

    for (pos, (index, line)) in non_empty.into_iter().enumerate() {
        let Ok(entry) = serde_json::from_str::<Entry>(line) else {
            // Only the final non-empty line may be half-written.
            if pos + 1 == non_empty_count {
                break;
            }
            return Err(format!("journal line {} is not readable", index + 1));
        };

        if entry.prev != prev {
            return Err(format!(
                "journal line {} does not follow the one before it; the file has been edited",
                index + 1
            ));
        }
        prev = crate::text::digest(line);
        entries.push(entry);
    }

    Ok(entries)
}

/// Append one transition and return it.
pub fn append(
    dir: &Path,
    seq: u64,
    node_id: &str,
    attempt: u32,
    outcome: Outcome,
    detail: &str,
) -> std::io::Result<Entry> {
    fs::create_dir_all(dir)?;
    let path = dir.join("journal.jsonl");

    let mut valid_lines: Vec<String> = Vec::new();
    let mut expected_prev = String::from("genesis");
    let mut needs_rewrite = false;

    match fs::read_to_string(&path) {
        Ok(raw) => {
            if !raw.is_empty() && !raw.ends_with('\n') {
                needs_rewrite = true;
            }
            let non_empty: Vec<(usize, &str)> = raw
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.trim().is_empty())
                .collect();
            let count = non_empty.len();
            for (pos, (index, line)) in non_empty.into_iter().enumerate() {
                match serde_json::from_str::<Entry>(line) {
                    Ok(entry) => {
                        if entry.prev != expected_prev {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "journal line {} does not follow the one before it; the file has been edited",
                                    index + 1
                                ),
                            ));
                        }
                        expected_prev = crate::text::digest(line);
                        valid_lines.push(line.to_string());
                    }
                    Err(_) if pos + 1 == count => {
                        needs_rewrite = true;
                    }
                    Err(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("journal line {} is corrupt", index + 1),
                        ));
                    }
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let entry = Entry {
        seq,
        at: crate::text::now(),
        node_id: node_id.to_string(),
        attempt,
        outcome,
        detail: detail.to_string(),
        prev: expected_prev,
    };

    let line = serde_json::to_string(&entry).map_err(std::io::Error::other)?;

    if needs_rewrite {
        let mut cleaned = String::new();
        for existing in &valid_lines {
            cleaned.push_str(existing);
            cleaned.push('\n');
        }
        cleaned.push_str(&line);
        cleaned.push('\n');

        let tmp_seq = JOURNAL_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(
            "journal.jsonl.{}.{tmp_seq}.tmp",
            std::process::id()
        ));
        fs::write(&temp, cleaned)?;
        if let Err(err) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
    } else {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(file, "{line}")?;
    }

    Ok(entry)
}

/// Compare the descriptor against the one this run started with.
///
/// Returns the stored fingerprint when it differs. Resuming a run whose
/// commands have changed would mark nodes complete that never ran in their
/// current form.
pub fn check_drift(dir: &Path, descriptor: &Descriptor) -> Result<(), String> {
    let path = dir.join("fingerprint.txt");
    let current = descriptor.fingerprint();

    match fs::read_to_string(&path) {
        Ok(stored) if stored.trim() == current => Ok(()),
        Ok(stored) => {
            let stored_short: String = stored.trim().chars().take(8).collect();
            let current_short: String = current.chars().take(8).collect();
            Err(format!(
                "the descriptor changed since this run started ({stored_short} then, {current_short} now); \
                 use a new run_id, or delete {}",
                dir.display()
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|err| err.to_string())?;
            fs::write(&path, &current).map_err(|err| err.to_string())
        }
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

/// Environment a command node may see.
///
/// An allowlist rather than the parent's environment: a descriptor is often
/// written by an agent, and handing every child process the host's API tokens
/// is a larger grant than running a build step needs.
pub fn child_env(extra: &BTreeMap<String, String>) -> Vec<(String, String)> {
    const ALLOWED: [&str; 25] = [
        "PATH",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "TZ",
        "USER",
        "USERNAME",
        "SystemRoot",
        "COMSPEC",
        "ComSpec",
        "PATHEXT",
        "SystemDrive",
        "WINDIR",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "CommonProgramFiles",
        "CARGO_HOME",
        "RUSTUP_HOME",
    ];

    let mut env: Vec<(String, String)> = Vec::new();
    let upsert = |env: &mut Vec<(String, String)>, key: String, val: String, overwrite: bool| {
        if let Some(pos) = env.iter().position(|(existing, _)| {
            if cfg!(windows) {
                existing.eq_ignore_ascii_case(&key)
            } else {
                existing == &key
            }
        }) {
            if overwrite {
                env[pos] = (key, val);
            }
        } else {
            env.push((key, val));
        }
    };

    for name in ALLOWED {
        if let Ok(value) = std::env::var(name) {
            upsert(&mut env, name.to_string(), value, false);
        }
    }
    for (key, value) in extra {
        upsert(&mut env, key.clone(), value.clone(), true);
    }
    env
}

/// The run's projected state, for `.omh/graph-runs/<id>/state.json`.
pub fn snapshot(descriptor: &Descriptor, run: &Run) -> Value {
    json!({
        "run_id": descriptor.run_id,
        "goal": descriptor.goal,
        "complete": run.is_complete(descriptor),
        "succeeded": run.succeeded.iter().collect::<Vec<_>>(),
        "failed": run.failed.iter().collect::<Vec<_>>(),
        "pending": descriptor
            .nodes
            .iter()
            .filter(|node| !run.succeeded.contains(&node.id) && !run.failed.contains(&node.id))
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, kind: NodeKind) -> Node {
        Node {
            id: id.to_string(),
            kind,
            title: id.to_string(),
            timeout_ms: 1000,
            max_attempts: 1,
            effect_policy: EffectPolicy::default(),
            command: matches!(kind, NodeKind::Command).then(|| "true".to_string()),
            instructions: matches!(kind, NodeKind::Agent).then(|| "look".to_string()),
            prompt: matches!(kind, NodeKind::HumanApproval).then(|| "ok?".to_string()),
        }
    }

    fn edge(id: &str, kind: EdgeKind, from: &str, to: &str) -> Edge {
        Edge {
            id: id.to_string(),
            kind,
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    /// build -> test -> deploy, the shape most graphs actually have.
    fn chain() -> Descriptor {
        Descriptor {
            descriptor_version: 1,
            run_id: "r1".into(),
            revision_id: "rev-1".into(),
            goal: "ship".into(),
            nodes: vec![
                node("build", NodeKind::Command),
                node("test", NodeKind::Command),
                node("deploy", NodeKind::Command),
            ],
            edges: vec![
                edge("e1", EdgeKind::Fixed, "build", "test"),
                edge("e2", EdgeKind::Fixed, "test", "deploy"),
            ],
            entry_node_ids: vec!["build".into()],
            concurrency_limit: 2,
            terminal_verification_node_id: None,
        }
    }

    /// One source releasing two branches that rejoin.
    fn diamond() -> Descriptor {
        Descriptor {
            nodes: vec![
                node("start", NodeKind::Command),
                node("left", NodeKind::Command),
                node("right", NodeKind::Command),
                node("join", NodeKind::Command),
            ],
            edges: vec![
                edge("e1", EdgeKind::FanOut, "start", "left"),
                edge("e2", EdgeKind::FanOut, "start", "right"),
                edge("e3", EdgeKind::Join, "left", "join"),
                edge("e4", EdgeKind::Join, "right", "join"),
            ],
            entry_node_ids: vec!["start".into()],
            ..chain()
        }
    }

    fn ids(nodes: &[&Node]) -> Vec<String> {
        let mut out: Vec<String> = nodes.iter().map(|node| node.id.clone()).collect();
        out.sort();
        out
    }

    #[test]
    fn a_fresh_run_offers_only_the_entry_nodes() {
        let run = Run::default();

        assert_eq!(ids(&run.ready(&chain())), ["build"]);
    }

    #[test]
    fn a_node_is_released_when_its_dependency_succeeds() {
        let mut run = Run::default();
        run.succeeded.insert("build".into());

        assert_eq!(ids(&run.ready(&chain())), ["test"]);
    }

    /// The expensive mistake this scheduler could make: releasing a join before
    /// every branch is in. `join` must wait for both.
    #[test]
    fn a_join_waits_for_every_branch() {
        let graph = diamond();
        let mut run = Run::default();
        run.succeeded.insert("start".into());

        assert_eq!(ids(&run.ready(&graph)), ["left", "right"]);

        run.succeeded.insert("left".into());
        assert_eq!(ids(&run.ready(&graph)), ["right"], "join must not run yet");

        run.succeeded.insert("right".into());
        assert_eq!(ids(&run.ready(&graph)), ["join"]);
    }

    #[test]
    fn a_finished_node_is_never_offered_again() {
        let mut run = Run::default();
        run.succeeded.insert("build".into());
        run.succeeded.insert("test".into());
        run.succeeded.insert("deploy".into());

        assert!(run.ready(&chain()).is_empty());
        assert!(run.is_complete(&chain()));
        assert!(!run.is_stuck(&chain()));
    }

    /// A failed node blocks everything downstream, and the run is stuck rather
    /// than quietly idle - that distinction is exit code 1 instead of a hang.
    #[test]
    fn a_failure_blocks_the_rest_and_the_run_is_stuck() {
        let mut run = Run::default();
        run.succeeded.insert("build".into());
        run.failed.insert("test".into());

        assert!(run.ready(&chain()).is_empty());
        assert!(!run.is_complete(&chain()));
        assert!(run.is_stuck(&chain()));
    }

    /// The journal is ordered, so a retry that succeeds clears the earlier
    /// failure; otherwise max_attempts could never help.
    #[test]
    fn a_retry_that_succeeds_clears_the_failure() {
        let entries = vec![
            Entry {
                seq: 1,
                at: "t".into(),
                node_id: "build".into(),
                attempt: 1,
                outcome: Outcome::Failed,
                detail: String::new(),
                prev: "genesis".into(),
            },
            Entry {
                seq: 2,
                at: "t".into(),
                node_id: "build".into(),
                attempt: 2,
                outcome: Outcome::Succeeded,
                detail: String::new(),
                prev: "x".into(),
            },
        ];

        let run = Run::replay(&entries);

        assert!(run.succeeded.contains("build"));
        assert!(!run.failed.contains("build"));
        assert_eq!(run.attempts.get("build"), Some(&2));
    }

    #[test]
    fn validation_reports_every_problem_at_once() {
        let mut graph = chain();
        graph.nodes[0].command = Some(String::new());
        graph.entry_node_ids = vec!["nope".into()];
        graph
            .edges
            .push(edge("bad", EdgeKind::Fixed, "build", "ghost"));

        let problems = validate(&graph).unwrap_err();

        assert!(problems.iter().any(|p| p.contains("has no command")));
        assert!(problems.iter().any(|p| p.contains("unknown node \"nope\"")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("unknown node \"ghost\""))
        );
    }

    /// Routed edges need an executor that emits a route; the built-in ones
    /// never do, so this must fail at authoring time rather than mid-run.
    #[test]
    fn routed_edges_are_refused_as_route_required() {
        let mut graph = chain();
        graph
            .edges
            .push(edge("c1", EdgeKind::Conditional, "test", "deploy"));

        let problems = validate(&graph).unwrap_err();

        assert!(problems.iter().any(|p| p.contains("route_required")));
    }

    #[test]
    fn a_cycle_is_refused() {
        let mut graph = chain();
        graph
            .edges
            .push(edge("back", EdgeKind::Fixed, "deploy", "build"));

        let problems = validate(&graph).unwrap_err();

        assert!(problems.iter().any(|p| p.contains("cycle")));
    }

    #[test]
    fn a_valid_graph_validates() {
        assert!(validate(&chain()).is_ok());
        assert!(validate(&diamond()).is_ok());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-graph-{name}"));
        fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn the_journal_round_trips() {
        let dir = scratch("journal");
        append(&dir, 1, "build", 1, Outcome::Succeeded, "ok").unwrap();
        append(&dir, 2, "test", 1, Outcome::Failed, "boom").unwrap();

        let entries = read_journal(&dir).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].prev, "genesis");
        let run = Run::replay(&entries);
        assert!(run.succeeded.contains("build"));
        assert!(run.failed.contains("test"));

        fs::remove_dir_all(&dir).ok();
    }

    /// An edited journal must be refused. Resuming from one would skip work the
    /// graph believes is already done.
    #[test]
    fn an_edited_journal_breaks_the_chain() {
        let dir = scratch("tamper");
        append(&dir, 1, "build", 1, Outcome::Succeeded, "ok").unwrap();
        append(&dir, 2, "test", 1, Outcome::Failed, "boom").unwrap();

        let path = dir.join("journal.jsonl");
        let raw = fs::read_to_string(&path).unwrap();
        // Flip the first entry's outcome, leaving the second line's `prev` stale.
        fs::write(
            &path,
            raw.replacen("\"outcome\":\"succeeded\"", "\"outcome\":\"failed\"", 1),
        )
        .unwrap();

        let error = read_journal(&dir).unwrap_err();

        assert!(error.contains("edited"));

        fs::remove_dir_all(&dir).ok();
    }

    /// A half-written final line is a crash mid-append: that transition was
    /// never committed, so it is dropped rather than treated as corruption.
    #[test]
    fn a_truncated_last_line_is_dropped_not_rejected() {
        let dir = scratch("truncated");
        append(&dir, 1, "build", 1, Outcome::Succeeded, "ok").unwrap();

        let path = dir.join("journal.jsonl");
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("{\"seq\":2,\"node_id\":\"te");
        fs::write(&path, raw).unwrap();

        let entries = read_journal(&dir).unwrap();

        assert_eq!(entries.len(), 1);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_journal_is_an_empty_run() {
        let dir = scratch("empty");

        assert!(read_journal(&dir).unwrap().is_empty());
    }

    /// Changing a command under the same run_id must be caught: the journal
    /// says those nodes are done, but not in their current form.
    #[test]
    fn a_changed_descriptor_is_drift() {
        let dir = scratch("drift");
        let graph = chain();
        check_drift(&dir, &graph).unwrap();
        check_drift(&dir, &graph).expect("an unchanged descriptor is not drift");

        let mut changed = chain();
        changed.nodes[0].command = Some("rm -rf /".to_string());

        assert!(check_drift(&dir, &changed).is_err());

        fs::remove_dir_all(&dir).ok();
    }

    /// The fingerprint ignores run_id, so the same pipeline under a new id is
    /// a fresh run rather than drift.
    #[test]
    fn the_fingerprint_ignores_the_run_id() {
        let mut other = chain();
        other.run_id = "r2".into();

        assert_eq!(chain().fingerprint(), other.fingerprint());
    }

    /// A child must not inherit the host's secrets just to run a build step.
    #[test]
    fn the_child_environment_is_an_allowlist() {
        // SAFETY: single-threaded test, variable unique to this test.
        unsafe { std::env::set_var("HARNESS_GRAPH_SECRET", "do-not-leak") };

        let env = child_env(&BTreeMap::from([("GRAPH_NODE_ID".into(), "build".into())]));
        let names: Vec<&str> = env.iter().map(|(name, _)| name.as_str()).collect();

        assert!(!names.contains(&"HARNESS_GRAPH_SECRET"));
        assert!(names.contains(&"GRAPH_NODE_ID"));
        assert!(names.contains(&"PATH"));

        unsafe { std::env::remove_var("HARNESS_GRAPH_SECRET") };
    }

    /// A typo in the policy silently became side_effect_free, so a command that
    /// declared itself idempotent ran without its key and nothing said so.
    #[test]
    fn an_unknown_effect_policy_is_refused() {
        let mut graph = chain();
        graph.nodes[0].effect_policy.policy = "idempotant".to_string();

        let problems = validate(&graph).unwrap_err();

        assert!(
            problems.iter().any(|p| p.contains("effect policy")),
            "{problems:?}"
        );
    }

    #[test]
    fn the_known_policies_are_accepted() {
        for policy in ["side_effect_free", "idempotent", "reconcile"] {
            let mut graph = chain();
            graph.nodes[0].effect_policy.policy = policy.to_string();
            assert!(validate(&graph).is_ok(), "{policy} should be valid");
        }
    }

    /// `derive(Default)` gave an empty policy, which no check recognises: a
    /// value built in Rust and one parsed from JSON disagreed about what the
    /// node was allowed to do.
    #[test]
    fn the_default_policy_matches_the_parsed_one() {
        let built = EffectPolicy::default();
        let parsed: EffectPolicy = serde_json::from_str("{}").unwrap();

        assert_eq!(built.policy, "side_effect_free");
        assert_eq!(built.policy, parsed.policy);
    }

    #[test]
    fn validate_rejects_traversal_run_id_and_unreachable_nodes() {
        let mut bad_id = chain();
        bad_id.run_id = "../escape".into();
        let problems = validate(&bad_id).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("safe path segment")));

        let mut orphan = chain();
        orphan.nodes.push(node("island", NodeKind::Command));
        let problems = validate(&orphan).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("\"island\"")));
    }

    #[test]
    fn append_after_truncated_line_repairs_journal_and_preserves_chain() {
        let dir = scratch("append-repair");
        append(&dir, 1, "build", 1, Outcome::Succeeded, "ok").unwrap();

        let path = dir.join("journal.jsonl");
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("{\"seq\":2,\"node_id\":\"partial\n   \n");
        fs::write(&path, raw).unwrap();

        assert_eq!(read_journal(&dir).unwrap().len(), 1);

        append(&dir, 2, "test", 1, Outcome::Succeeded, "ok").unwrap();
        let entries = read_journal(&dir).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].node_id, "test");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn check_drift_handles_multibyte_corrupted_fingerprint_without_panicking() {
        let dir = scratch("drift-utf8");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fingerprint.txt"), "🚀🚀🚀🚀").unwrap();

        let err = check_drift(&dir, &chain()).unwrap_err();
        assert!(err.contains("🚀🚀🚀🚀"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn append_refuses_tampered_chain_and_validate_checks_win32_run_id_and_human_prompt() {
        let dir = scratch("append-tamper");
        append(&dir, 1, "build", 1, Outcome::Succeeded, "ok").unwrap();
        append(&dir, 2, "test", 1, Outcome::Succeeded, "ok").unwrap();

        let path = dir.join("journal.jsonl");
        let raw = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            raw.replacen("\"detail\":\"ok\"", "\"detail\":\"tampered\"", 1),
        )
        .unwrap();

        let err = append(&dir, 3, "deploy", 1, Outcome::Succeeded, "ok").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).ok();

        for bad_run_id in ["bad<id", "bad|id", "bad?id", "bad*id", "trailing."] {
            let mut g = chain();
            g.run_id = bad_run_id.into();
            assert!(validate(&g).is_err(), "run_id {bad_run_id:?} must fail");
        }

        let mut g_approval = chain();
        let mut approval = node("approve", NodeKind::HumanApproval);
        approval.prompt = Some("   ".into());
        g_approval.nodes = vec![approval];
        g_approval.edges.clear();
        g_approval.entry_node_ids = vec!["approve".into()];
        let problems = validate(&g_approval).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("has no prompt")));

        if cfg!(windows) {
            let env = child_env(&BTreeMap::from([("path".into(), "C:/custom".into())]));
            let path_count = env
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("path"))
                .count();
            assert_eq!(path_count, 1);
            let comspec_count = env
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("comspec"))
                .count();
            assert!(comspec_count <= 1);
        }
    }
}
