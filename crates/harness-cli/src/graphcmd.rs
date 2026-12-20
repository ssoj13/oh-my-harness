//! Executing the graphs that [`harness_core::graph`] describes.
//!
//! The scheduler, the journal and the validation live in the core module and
//! are pure; this half runs processes, holds the run lock, and maps outcomes to
//! the normative exit codes.
//!
//! # Why a separate process at all
//!
//! Crash recovery has to be real: the way to test it is to kill the runner and
//! start it again. That only means anything if the run is a process of its own,
//! rather than a loop inside an agent's turn.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use harness_core::graph::{self, Descriptor, Node, NodeKind, Outcome, Run, exit};

/// How long to wait for a killed child to actually die.
const REAP_GRACE: Duration = Duration::from_millis(500);

/// Run a descriptor, returning the process exit code.
pub fn run(descriptor_path: &Path, runs_root: Option<PathBuf>, project: &Path) -> i32 {
    let raw = match fs::read_to_string(descriptor_path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("[fail] cannot read {}: {error}", descriptor_path.display());
            return exit::CRASH;
        }
    };

    let descriptor: Descriptor = match serde_json::from_str(&raw) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            eprintln!(
                "[fail] {} is not a valid descriptor: {error}",
                descriptor_path.display()
            );
            return exit::CRASH;
        }
    };

    if let Err(problems) = graph::validate(&descriptor) {
        eprintln!("[fail] the descriptor is not runnable:");
        for problem in problems {
            eprintln!("  - {problem}");
        }
        return exit::CRASH;
    }

    let runs_root =
        runs_root.unwrap_or_else(|| harness_core::paths::state_dir_for(project).join("graph-runs"));
    let dir = graph::run_dir(&runs_root, &descriptor.run_id);

    if let Err(error) = fs::create_dir_all(&dir) {
        eprintln!("[fail] cannot create {}: {error}", dir.display());
        return exit::CRASH;
    }

    // Two runners on one journal would interleave transitions and lose each
    // other's updates, so the second is turned away rather than queued.
    let _lock = match acquire_lock(&dir) {
        Ok(lock) => lock,
        Err(owner) => {
            eprintln!("[fail] another writer owns this run ({owner})");
            return exit::BUSY;
        }
    };

    if let Err(detail) = graph::check_drift(&dir, &descriptor) {
        eprintln!("[fail] {detail}");
        return exit::DRIFT;
    }

    let entries = match graph::read_journal(&dir) {
        Ok(entries) => entries,
        Err(detail) => {
            eprintln!("[fail] {detail}");
            return exit::CORRUPT;
        }
    };

    let mut state = Run::replay(&entries);
    let resumed = !entries.is_empty();
    println!(
        "[run] {} - {} ({} nodes{})",
        descriptor.run_id,
        descriptor.goal,
        descriptor.nodes.len(),
        if resumed {
            format!(", resuming with {} done", state.succeeded.len())
        } else {
            String::new()
        }
    );

    execute(&descriptor, &mut state, &dir, project)
}

/// Drive the graph until it finishes or cannot continue.
fn execute(descriptor: &Descriptor, state: &mut Run, dir: &Path, project: &Path) -> i32 {
    loop {
        if state.is_complete(descriptor) {
            write_snapshot(dir, descriptor, state);
            println!("[done] every node succeeded");
            return exit::SUCCEEDED;
        }
        if state.is_stuck(descriptor) {
            write_snapshot(dir, descriptor, state);
            let blocked: Vec<&str> = state.failed.iter().map(String::as_str).collect();
            println!("[done] stopped; blocked by {}", blocked.join(", "));
            return exit::FAILED;
        }

        // Only as many as the descriptor allows: a concurrency limit exists to
        // keep a graph from saturating the machine it runs on.
        let batch: Vec<Node> = state
            .ready(descriptor)
            .into_iter()
            .take(descriptor.concurrency_limit.max(1))
            .cloned()
            .collect();

        // Approval nodes take the operator's terminal, so they are never run
        // alongside anything else - two prompts sharing one stdin is a lottery.
        let batch = match batch
            .iter()
            .position(|node| node.kind == NodeKind::HumanApproval)
        {
            Some(index) if batch.len() > 1 => vec![batch[index].clone()],
            _ => batch,
        };

        let results = run_batch(&batch, descriptor, state, project);

        for (node, outcome, detail) in results {
            let attempt = state.attempts.get(&node.id).copied().unwrap_or(0) + 1;
            state.seq += 1;

            if let Err(error) = graph::append(dir, state.seq, &node.id, attempt, outcome, &detail) {
                // Without a journal entry the transition is not committed, and
                // continuing would build on state that cannot be recovered.
                eprintln!("[fail] cannot write the journal: {error}");
                return exit::CRASH;
            }

            state.attempts.insert(node.id.clone(), attempt);
            match outcome {
                Outcome::Succeeded => {
                    state.succeeded.insert(node.id.clone());
                    state.failed.remove(&node.id);
                    println!("[ok] {} ({})", node.id, detail);
                }
                Outcome::Denied => {
                    state.failed.insert(node.id.clone());
                    println!("[fail] {} denied", node.id);
                }
                Outcome::Failed => {
                    if attempt < node.max_attempts {
                        // Retryable: leave it unfinished so the scheduler offers
                        // it again on the next pass.
                        println!(
                            "[fail] {} attempt {attempt}/{} - {detail}",
                            node.id, node.max_attempts
                        );
                    } else {
                        state.failed.insert(node.id.clone());
                        println!("[fail] {} - {detail}", node.id);
                    }
                }
            }
        }

        write_snapshot(dir, descriptor, state);
    }
}

/// Run one batch, in parallel when it holds more than one node.
fn run_batch(
    batch: &[Node],
    descriptor: &Descriptor,
    state: &Run,
    project: &Path,
) -> Vec<(Node, Outcome, String)> {
    if batch.len() == 1 {
        let node = &batch[0];
        println!("[node] {} - {}", node.id, node.title);
        let (outcome, detail) = run_node(node, descriptor, state, project);
        return vec![(node.clone(), outcome, detail)];
    }

    println!(
        "[join] running {} in parallel: {}",
        batch.len(),
        batch
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let (sender, receiver) = mpsc::channel();
    std::thread::scope(|scope| {
        for node in batch {
            let sender = sender.clone();
            let attempt = state.attempts.get(&node.id).copied().unwrap_or(0) + 1;
            let run_id = descriptor.run_id.clone();
            scope.spawn(move || {
                let (outcome, detail) = run_isolated(node, &run_id, attempt, project);
                let _ = sender.send((node.clone(), outcome, detail));
            });
        }
    });
    drop(sender);

    receiver.iter().collect()
}

fn run_node(
    node: &Node,
    descriptor: &Descriptor,
    state: &Run,
    project: &Path,
) -> (Outcome, String) {
    let attempt = state.attempts.get(&node.id).copied().unwrap_or(0) + 1;
    run_isolated(node, &descriptor.run_id, attempt, project)
}

/// Execute one node. Nothing here touches shared state.
fn run_isolated(node: &Node, run_id: &str, attempt: u32, project: &Path) -> (Outcome, String) {
    match node.kind {
        NodeKind::Command => run_command(node, run_id, attempt, project),
        NodeKind::Agent => run_agent(node, project),
        NodeKind::HumanApproval => ask_operator(node),
    }
}

fn run_command(node: &Node, run_id: &str, attempt: u32, project: &Path) -> (Outcome, String) {
    let Some(line) = node.command.as_deref() else {
        return (Outcome::Failed, "no command".to_string());
    };

    let mut extra = BTreeMap::from([
        ("GRAPH_RUN_ID".to_string(), run_id.to_string()),
        ("GRAPH_NODE_ID".to_string(), node.id.clone()),
        ("GRAPH_ATTEMPT".to_string(), attempt.to_string()),
    ]);

    // An idempotent command is told its key *before* it runs, so it can dedupe
    // its own side effect after an at-least-once replay.
    if node.effect_policy.policy == "idempotent" {
        let key = node
            .effect_policy
            .idempotency_key
            .clone()
            .unwrap_or_else(|| format!("{run_id}:{}", node.id));
        extra.insert("GRAPH_IDEMPOTENCY_KEY".to_string(), key);
    }
    if node.effect_policy.policy == "reconcile" {
        return (
            Outcome::Failed,
            "reconcile needs a custom executor with a real reconciliation authority".to_string(),
        );
    }

    let (program, flag) = shell();
    let mut command = Command::new(program);
    command
        .arg(flag)
        .arg(line)
        .current_dir(project)
        .env_clear()
        .envs(graph::child_env(&extra))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (Outcome::Failed, format!("cannot start: {error}")),
    };

    match wait_with_timeout(child, None, Duration::from_millis(node.timeout_ms)) {
        Ok(Some(output)) if output.status.success() => (Outcome::Succeeded, "exit 0".to_string()),
        Ok(Some(output)) => {
            let code = output
                .status
                .code()
                .map_or_else(|| "signal".to_string(), |code| format!("exit {code}"));
            let stderr = String::from_utf8_lossy(&output.stderr);
            (Outcome::Failed, format!("{code}: {}", last_line(&stderr)))
        }
        Ok(None) => (
            Outcome::Failed,
            format!("timed out after {}ms", node.timeout_ms),
        ),
        Err(error) => (Outcome::Failed, error),
    }
}

/// Run a read-only agent pass through the Claude CLI.
///
/// Read-only is enforced by the tools it is allowed, not by asking politely:
/// anything that mutates the tree belongs in a command node, where the
/// descriptor says outright what will happen.
fn run_agent(node: &Node, project: &Path) -> (Outcome, String) {
    let Some(instructions) = node.instructions.as_deref() else {
        return (Outcome::Failed, "no instructions".to_string());
    };

    let mut command = Command::new("claude");
    command
        .args([
            "-p",
            "--allowed-tools",
            "Read,Glob,Grep",
            "--permission-mode",
            "dontAsk",
        ])
        .current_dir(project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Outcome::Failed, "the claude CLI is not on PATH".to_string());
        }
        Err(error) => return (Outcome::Failed, format!("cannot start claude: {error}")),
    };

    // Over stdin rather than argv: instructions are prose, often multiline, and
    // a leading `-` would otherwise be read as a flag. Streamed on a background
    // thread inside `wait_with_timeout` so >4 KB prompts never deadlock on OS
    // pipe buffers.
    match wait_with_timeout(
        child,
        Some(instructions.as_bytes().to_vec()),
        Duration::from_millis(node.timeout_ms),
    ) {
        Ok(Some(output)) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            (Outcome::Succeeded, last_line(&stdout))
        }
        Ok(Some(output)) => (
            Outcome::Failed,
            last_line(&String::from_utf8_lossy(&output.stderr)),
        ),
        Ok(None) => (
            Outcome::Failed,
            format!("timed out after {}ms", node.timeout_ms),
        ),
        Err(error) => (Outcome::Failed, error),
    }
}

/// Ask the operator, failing closed.
///
/// With no terminal there is no one to ask, and reading EOF as "yes" would let
/// a graph approve its own deployment when run from a script.
fn ask_operator(node: &Node) -> (Outcome, String) {
    let question = node.prompt.as_deref().unwrap_or("Proceed?");

    if !std::io::stdin().is_terminal() {
        return (
            Outcome::Denied,
            "no interactive terminal; run it with `! omh graph run <file>`".to_string(),
        );
    }

    print!("[node] {question} [y/N] ");
    let _ = std::io::stdout().flush();

    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return (Outcome::Denied, "could not read an answer".to_string());
    }

    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => (Outcome::Succeeded, "approved".to_string()),
        _ => (Outcome::Denied, "declined".to_string()),
    }
}

/// Wait for a child, streaming optional `stdin_bytes` and killing it past `timeout`.
///
/// `Ok(None)` means it was killed for running too long. The kill is followed by
/// a wait: without one the child becomes a zombie and its output pipes stay
/// open, which would hang the collection below.
fn wait_with_timeout(
    mut child: std::process::Child,
    stdin_bytes: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Option<std::process::Output>, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400));

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdin_handle = std::thread::spawn(move || {
        if let (Some(bytes), Some(mut pipe)) = (stdin_bytes, stdin_pipe) {
            let _ = pipe.write_all(&bytes);
        }
    });
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = std::io::Read::read_to_end(&mut out, &mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let _ = std::io::Read::read_to_end(&mut err, &mut buf);
        }
        buf
    });

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = stdin_handle.join();
                let stdout = stdout_handle.join().unwrap_or_default();
                let stderr = stderr_handle.join().unwrap_or_default();
                return Ok(Some(std::process::Output {
                    status,
                    stdout,
                    stderr,
                }));
            }
            Ok(None) if Instant::now() >= deadline => {
                #[cfg(windows)]
                {
                    let _ = Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &child.id().to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                #[cfg(unix)]
                {
                    let _ = Command::new("kill")
                        .args(["-KILL", &format!("-{}", child.id())])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = child.kill();
                let reap = Instant::now() + REAP_GRACE;
                while Instant::now() < reap {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = stdin_handle.join();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Ok(None);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Hold the run's lock for as long as the returned guard lives.
///
/// Uses an OS advisory file lock on `run.lock` rather than a `create_new` +
/// `tasklist` check so there is no TOCTOU window and the operating system
/// releases the lock automatically when the runner exits or crashes.
fn acquire_lock(dir: &Path) -> Result<RunLock, String> {
    let path = dir.join("run.lock");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| error.to_string())?;

    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0));
            let _ = write!(file, "pid {}", std::process::id());
            let _ = file.flush();
            Ok(RunLock { file: Some(file) })
        }
        Err(fs::TryLockError::WouldBlock) => {
            let owner = fs::read_to_string(&path).unwrap_or_default();
            match owner_pid(&owner) {
                Some(pid) => Err(format!("pid {pid}")),
                None => Err("active runner pid".to_string()),
            }
        }
        Err(fs::TryLockError::Error(error)) => Err(error.to_string()),
    }
}

/// The pid a lock file names, if it names one.
fn owner_pid(contents: &str) -> Option<u32> {
    contents.trim().strip_prefix("pid ")?.trim().parse().ok()
}

/// Releases the OS file lock when the runner finishes.
///
/// `run.lock` is kept on disk rather than unlinked on drop so POSIX advisory
/// locks never suffer the unlink/new-inode race with a concurrent runner.
#[derive(Debug)]
struct RunLock {
    file: Option<fs::File>,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            drop(file);
        }
    }
}

fn write_snapshot(dir: &Path, descriptor: &Descriptor, state: &Run) {
    let snapshot = graph::snapshot(descriptor, state);
    if let Ok(body) = serde_json::to_string_pretty(&snapshot) {
        let _ = fs::write(dir.join("state.json"), body);
    }
}

/// The shell a command node runs in.
fn shell() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    }
}

/// The last non-empty line, which is where a failing tool usually puts the
/// reason. Journal entries are read by people, so they stay one line.
fn last_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("(no output)")
        .chars()
        .take(200)
        .collect()
}

/// `harness graph validate`: check a descriptor without running it.
pub fn validate(descriptor_path: &Path) -> i32 {
    let raw = match fs::read_to_string(descriptor_path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("cannot read {}: {error}", descriptor_path.display());
            return exit::CRASH;
        }
    };

    let descriptor: Descriptor = match serde_json::from_str(&raw) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            eprintln!("not a valid descriptor: {error}");
            return exit::CRASH;
        }
    };

    match graph::validate(&descriptor) {
        Ok(()) => {
            println!(
                "ok: {} nodes, {} edges, entry {}",
                descriptor.nodes.len(),
                descriptor.edges.len(),
                descriptor.entry_node_ids.join(", ")
            );
            exit::SUCCEEDED
        }
        Err(problems) => {
            for problem in problems {
                eprintln!("  - {problem}");
            }
            exit::CRASH
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_is_what_a_journal_entry_shows() {
        assert_eq!(last_line("warning\n\nerror: boom\n"), "error: boom");
        assert_eq!(last_line(""), "(no output)");
        assert_eq!(last_line("   \n  \n"), "(no output)");
        assert!(last_line(&"x".repeat(500)).len() <= 200);
    }

    /// A second live runner must be turned away rather than share the journal.
    #[test]
    fn the_run_lock_admits_one_writer() {
        let dir = std::env::temp_dir().join("harness-graph-lock");
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();

        let first = acquire_lock(&dir).expect("the first runner takes the lock");
        let second = acquire_lock(&dir);
        assert!(second.is_err(), "a second runner must be refused");
        assert!(second.unwrap_err().contains("pid"));

        drop(first);
        assert!(acquire_lock(&dir).is_ok(), "the lock is released on drop");

        fs::remove_dir_all(&dir).ok();
    }

    /// A killed runner cannot delete its own lock. Resuming after a crash is
    /// the feature, so a lock whose owner is gone must be taken over rather
    /// than reported as a second writer.
    #[test]
    fn a_lock_left_by_a_dead_process_is_taken_over() {
        let dir = std::env::temp_dir().join("harness-graph-stale");
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();

        // A pid that cannot be running: process ids are bounded well below this.
        fs::write(dir.join("run.lock"), "pid 4294967294").unwrap();

        assert!(acquire_lock(&dir).is_ok());

        fs::remove_dir_all(&dir).ok();
    }

    /// A lock file that says nothing identifiable cannot prove anyone owns it.
    #[test]
    fn an_unreadable_lock_does_not_block_forever() {
        let dir = std::env::temp_dir().join("harness-graph-garbage-lock");
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("run.lock"), "").unwrap();

        assert_eq!(owner_pid(""), None);
        assert_eq!(owner_pid("pid 1234"), Some(1234));
        assert!(acquire_lock(&dir).is_ok());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wait_with_timeout_handles_huge_timeout_without_overflow() {
        let (program, flag) = shell();
        let child = Command::new(program)
            .arg(flag)
            .arg("echo ok")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let output = wait_with_timeout(child, None, Duration::from_millis(u64::MAX))
            .unwrap()
            .expect("process finished");
        assert!(output.status.success());
    }

    #[test]
    fn wait_with_timeout_streams_large_stdin_without_deadlocking() {
        let large = vec![b'Z'; 128 * 1024];
        #[cfg(windows)]
        let child = Command::new("powershell")
            .args(["-NoProfile", "-Command", "[Console]::In.ReadToEnd()"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let output = wait_with_timeout(child, Some(large.clone()), Duration::from_secs(15))
            .unwrap()
            .expect("process finished");
        assert!(output.status.success());
        assert!(output.stdout.len() >= large.len());
    }
}
