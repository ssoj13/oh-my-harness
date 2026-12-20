//! Durable multi-story goal tracking that survives session restarts.
//!
//! Claude Code's own `/goal` is a session-scoped Stop hook: it keeps one
//! session working until a condition holds, then clears. That is the right
//! primitive for one sitting and the wrong one for an initiative spanning
//! several, because nothing of it survives a restart or a fresh worktree.
//!
//! This module adds what `/goal` has no place storing: an ordered list of
//! stories, an attempt count per story, the evidence each one produced, and an
//! append-only ledger of what happened. It deliberately does **not** try to
//! drive `/goal` - nothing outside the session can set or clear it. The agent
//! reads a handoff from here and asks the user to type `/goal` itself.
//!
//! # Layout
//!
//! ```text
//! .omh/ultragoal/plan.json            # the shared, single-plan case
//! .omh/ultragoal/ledger.jsonl
//! .omh/ultragoal/plans/<id>/plan.json # when a plan id isolates a session
//! .omh/ultragoal/plans/<id>/ledger.jsonl
//! ```
//!
//! Two sessions in one workspace would otherwise write the same `plan.json`
//! and lose each other's stories, which is what plan ids exist to prevent.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

static PLAN_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Directory holding every ultragoal plan for a project.
pub fn root(state_dir: &Path) -> PathBuf {
    state_dir.join("ultragoal")
}

fn sanitize_plan_id(plan_id: Option<&str>) -> Option<String> {
    let trimmed = plan_id?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cleaned: String = trimmed
        .chars()
        .filter(|c| {
            !c.is_ascii_control()
                && !matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "");
    }
    let cleaned = cleaned.trim_matches(['.', '-', ' ']);
    if cleaned.is_empty() {
        Some(format!("plan-{}", &crate::text::digest(trimmed)[..8]))
    } else {
        Some(cleaned.to_string())
    }
}

/// Directory holding one plan's files.
///
/// Without a plan id this is the shared root, which is what a single session
/// in a single repository wants. With one, the plan is isolated under
/// `plans/<id>/` so concurrent sessions cannot clobber each other.
pub fn plan_dir(state_dir: &Path, plan_id: Option<&str>) -> PathBuf {
    match sanitize_plan_id(plan_id) {
        Some(id) => root(state_dir).join("plans").join(id),
        None => root(state_dir),
    }
}

/// How the run maps onto Claude Code's `/goal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum GoalMode {
    /// One `/goal` covers the whole run.
    #[default]
    Aggregate,
    /// Each story gets its own `/goal`.
    PerStory,
}

/// Where a story stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// Not started.
    #[default]
    Pending,
    /// Started, not finished.
    InProgress,
    /// Finished, with evidence.
    Complete,
    /// Attempted and abandoned; retryable only on request.
    Failed,
    /// Finished the work but failed the final review gate.
    ReviewBlocked,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::InProgress => "in-progress",
            Status::Complete => "complete",
            Status::Failed => "failed",
            Status::ReviewBlocked => "review-blocked",
        }
    }
}

/// One unit of work in the plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Story {
    /// Stable story identifier within the plan (e.g. `"goal-1"`).
    pub id: String,
    /// Concise story headline.
    pub title: String,
    /// Concrete acceptance objective for completing this story.
    pub objective: String,
    /// Current lifecycle status (`pending`, `in-progress`, `complete`, `failed`, `review-blocked`).
    #[serde(default)]
    pub status: Status,
    /// How many times this story has been started. Distinguishes "hard" from
    /// "not tried yet" when a run has to be picked up later.
    #[serde(default)]
    pub attempts: u32,
    /// Verification notes or artifact references recorded at checkpoint time.
    #[serde(default)]
    pub evidence: Vec<String>,
    /// The final story's gate results, once it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_gate: Option<Value>,
    /// Optional shell command that must exit 0 before this story may complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
}

impl Story {
    /// True once this story needs no further work (completed, or permanently
    /// superseded by a remediation story via [`Status::ReviewBlocked`]).
    pub fn is_settled(&self) -> bool {
        matches!(self.status, Status::Complete | Status::ReviewBlocked)
    }
}

/// An ordered set of stories pursuing one brief.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    /// Optional isolation key storing this plan under `.omh/ultragoal/plans/<id>/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// Overall initiative brief decomposed into [`Self::stories`].
    pub brief: String,
    /// How `/goal` prompts are scoped (`aggregate` across the whole plan or `per-story`).
    #[serde(default)]
    pub claude_goal_mode: GoalMode,
    /// RFC 3339 timestamp when the plan was created.
    pub created_at: String,
    /// Optional plan-wide shell verification oracle run before completing stories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    /// Optional context-window percentage at which hooks emit compaction guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_percent: Option<f64>,
    /// Ordered stories making up the plan.
    pub stories: Vec<Story>,
}

impl Plan {
    /// Index of the story currently in progress, if any.
    pub fn active(&self) -> Option<usize> {
        self.stories
            .iter()
            .position(|story| story.status == Status::InProgress)
    }

    /// Index of the first story that has not been started.
    pub fn first_pending(&self) -> Option<usize> {
        self.stories
            .iter()
            .position(|story| story.status == Status::Pending)
    }

    fn index_of(&self, goal_id: &str) -> Option<usize> {
        self.stories.iter().position(|story| story.id == goal_id)
    }

    /// True when completing `index` requires passing the final quality gate
    /// (either it is the last story in order or every other story is already settled).
    pub fn requires_final_gate(&self, index: usize) -> bool {
        index + 1 == self.stories.len()
            || self
                .stories
                .iter()
                .enumerate()
                .all(|(i, story)| i == index || story.is_settled())
    }

    /// Whether every story is settled (with at least one completed), so the run itself is done.
    pub fn is_complete(&self) -> bool {
        !self.stories.is_empty()
            && self
                .stories
                .iter()
                .any(|story| story.status == Status::Complete)
            && self.stories.iter().all(Story::is_settled)
    }

    /// The objective a single `/goal` should carry for the whole run.
    pub fn aggregate_objective(&self) -> String {
        format!(
            "{} ({} stories: {})",
            self.brief,
            self.stories.len(),
            self.stories
                .iter()
                .map(|story| story.title.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )
    }

    /// Serialize the plan to a [`serde_json::Value`] for CLI and MCP responses.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// What went wrong, in terms a caller can act on.
///
/// Every variant means nothing was written: a rejected request must leave the
/// plan exactly as it was, or a retry would compound the mistake.
#[derive(Debug)]
pub enum Error {
    /// No `plan.json` exists yet at the resolved plan directory.
    NoPlan,
    /// No story in `plan.json` carries the requested ID.
    UnknownGoal(String),
    /// A different story is in progress; finishing or failing it comes first.
    OtherStoryActive {
        /// Story ID currently marked `in-progress`.
        active: String,
        /// Story ID the caller attempted to start or checkpoint.
        requested: String,
    },
    /// The story cannot be started from the state it is in.
    NotStartable {
        /// Story ID that could not be started.
        goal: String,
        /// Wire name of the story's current status.
        status: &'static str,
    },
    /// A failed story was named without `--retry-failed`.
    FailedNeedsRetry(String),
    /// The final story cannot complete without all three gates clean.
    QualityGate(String),
    /// Every story is already settled (or failed without retry), leaving nothing pending to start.
    NothingToDo,
    /// Filesystem I/O or JSON serialization failure while reading or saving plan state.
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoPlan => write!(f, "no ultragoal plan here; run create-goals first"),
            Error::UnknownGoal(id) => write!(f, "no story with id {id}"),
            Error::OtherStoryActive { active, requested } => write!(
                f,
                "story {active} is in progress; checkpoint it before starting {requested}"
            ),
            Error::NotStartable { goal, status } => {
                write!(f, "story {goal} is {status} and cannot be started")
            }
            Error::FailedNeedsRetry(id) => {
                write!(
                    f,
                    "story {id} failed; pass retry_failed to attempt it again"
                )
            }
            Error::QualityGate(detail) => write!(f, "quality gate not satisfied: {detail}"),
            Error::NothingToDo => write!(f, "every story is finished"),
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}

/// The three gates the final story must clear before the run may complete.
///
/// Named rather than counted: a caller that passes two of them and a typo
/// should be told which one is missing, not that "2 != 3".
const GATES: [&str; 3] = ["aiSlopCleaner", "verification", "codeReview"];

/// Build a plan and write it.
///
/// `goals` entries are `Title::Objective` (or `Title::Objective::VerifyCommand`);
/// an entry without `::` becomes a story whose title and objective are the same
/// text.
pub fn create(
    state_dir: &Path,
    brief: &str,
    goals: &[String],
    mode: GoalMode,
    plan_id: Option<&str>,
) -> Result<Plan, Error> {
    create_with_options(state_dir, brief, goals, mode, plan_id, None, None)
}

/// Build a plan with optional oracle `verify_command` and early
/// `compact_percent` preferences, and write it.
pub fn create_with_options(
    state_dir: &Path,
    brief: &str,
    goals: &[String],
    mode: GoalMode,
    plan_id: Option<&str>,
    verify_command: Option<&str>,
    compact_percent: Option<f64>,
) -> Result<Plan, Error> {
    let plan_verify = verify_command
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let stories: Vec<Story> = goals
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let (title, objective, story_verify) = match raw.split_once("::") {
                Some((title, rest)) => match rest.split_once("::") {
                    Some((objective, verify)) => {
                        let verify = verify.trim();
                        (
                            title.trim(),
                            objective.trim(),
                            (!verify.is_empty())
                                .then(|| verify.to_string())
                                .or_else(|| plan_verify.clone()),
                        )
                    }
                    None => (title.trim(), rest.trim(), plan_verify.clone()),
                },
                None => (raw.trim(), raw.trim(), plan_verify.clone()),
            };
            Story {
                id: format!("G{:03}-{}", index + 1, slug(title)),
                title: title.to_string(),
                objective: objective.to_string(),
                status: Status::Pending,
                attempts: 0,
                evidence: Vec::new(),
                quality_gate: None,
                verify_command: story_verify,
            }
        })
        .collect();

    let clean_plan_id = sanitize_plan_id(plan_id);
    let plan = Plan {
        plan_id: clean_plan_id,
        brief: brief.to_string(),
        claude_goal_mode: mode,
        created_at: crate::text::now(),
        verify_command: plan_verify,
        compact_percent: compact_percent
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(1.0, 100.0)),
        stories,
    };

    let dir = plan_dir(state_dir, plan_id);
    let _lock = lock(&dir)?;
    save(&dir, &plan)?;
    append_event(
        &dir,
        "plan-created",
        None,
        json!({ "stories": plan.stories.len() }),
    )?;

    Ok(plan)
}

/// What the agent must do next.
#[derive(Debug)]
pub struct Handoff {
    /// Identifier of the started or resumed story.
    pub goal_id: String,
    /// Story headline.
    pub title: String,
    /// Story acceptance objective.
    pub objective: String,
    /// 1-based attempt number for this story execution.
    pub attempt: u32,
    /// The text to put in `/goal`, which only the user can type.
    pub claude_goal: String,
    /// True when completing this story requires passing the final quality gate.
    pub is_final: bool,
    /// True when an already `in-progress` story was resumed without incrementing [`Self::attempt`].
    pub resumed: bool,
    /// Objective verification command configured for this story, if any.
    pub verify_command: Option<String>,
    /// Escalation guidance populated when a story is retried (`attempt >= 2`).
    pub escalation_hint: Option<String>,
}

impl Handoff {
    /// Serialize this handoff instruction block to JSON for CLI and MCP callers.
    pub fn to_json(&self) -> Value {
        json!({
            "goal_id": self.goal_id,
            "title": self.title,
            "objective": self.objective,
            "attempt": self.attempt,
            "claude_goal": self.claude_goal,
            "is_final": self.is_final,
            "resumed": self.resumed,
            "verify_command": self.verify_command,
            "escalation_hint": self.escalation_hint,
        })
    }
}

/// Start or resume a story and describe what to do with it.
///
/// With no `goal_id` this resumes whatever is active, else starts the first
/// pending story - the behaviour of simply "carrying on". With one, it targets
/// exactly that story and never falls through to another: a caller that names a
/// story and silently gets a different one has been told a lie about what it is
/// working on.
pub fn start(
    state_dir: &Path,
    goal_id: Option<&str>,
    retry_failed: bool,
    plan_id: Option<&str>,
) -> Result<Handoff, Error> {
    let dir = plan_dir(state_dir, plan_id);
    let _lock = lock(&dir)?;
    let mut plan = load(&dir).ok_or(Error::NoPlan)?;

    let (index, resumed) = match goal_id {
        Some(id) => {
            let index = plan
                .index_of(id)
                .ok_or_else(|| Error::UnknownGoal(id.to_string()))?;

            // An unrelated story in progress is the one case where naming a
            // story is not enough: two active stories would make the attempt
            // counts meaningless.
            if let Some(active) = plan.active()
                && active != index
            {
                return Err(Error::OtherStoryActive {
                    active: plan.stories[active].id.clone(),
                    requested: id.to_string(),
                });
            }

            match plan.stories[index].status {
                Status::InProgress => (index, true),
                Status::Pending => (index, false),
                Status::Failed if retry_failed => (index, false),
                Status::Failed => return Err(Error::FailedNeedsRetry(id.to_string())),
                status => {
                    return Err(Error::NotStartable {
                        goal: id.to_string(),
                        status: status.as_str(),
                    });
                }
            }
        }
        None => match plan.active() {
            Some(index) => (index, true),
            None => (plan.first_pending().ok_or(Error::NothingToDo)?, false),
        },
    };

    // Resuming must not inflate the attempt count: the story was started once
    // and is still that same attempt, however many times the session restarts.
    if !resumed {
        plan.stories[index].attempts += 1;
        plan.stories[index].status = Status::InProgress;
    }

    let is_final = plan.requires_final_gate(index);
    let story = plan.stories[index].clone();
    let claude_goal = match plan.claude_goal_mode {
        GoalMode::Aggregate => plan.aggregate_objective(),
        GoalMode::PerStory => story.objective.clone(),
    };
    let verify_command = story
        .verify_command
        .clone()
        .or_else(|| plan.verify_command.clone())
        .or_else(|| {
            crate::store::Config::load(state_dir)
                .continuation
                .verify_command
        });
    let escalation_hint = (story.attempts >= 2).then(|| {
        format!(
            "This story is on attempt #{}. Do NOT repeat the same failing approach or run the full test suite in a loop: run only targeted tests (`cargo test -p <crate> <test_name> --quiet`), and escalate root-cause analysis to an advisor via `omh ask` / `mcp__omh__ask` with `role: \"critic\"` or `\"architect\"`.",
            story.attempts
        )
    });

    save(&dir, &plan)?;
    append_event(
        &dir,
        if resumed {
            "story-resumed"
        } else {
            "story-started"
        },
        Some(&story.id),
        json!({ "attempt": story.attempts }),
    )?;

    Ok(Handoff {
        goal_id: story.id,
        title: story.title,
        objective: story.objective,
        attempt: story.attempts,
        claude_goal,
        is_final,
        resumed,
        verify_command,
        escalation_hint,
    })
}

/// Parameters for recording one story transition via [`checkpoint`].
#[derive(Debug, Clone, Copy)]
pub struct Checkpoint<'a> {
    /// Story identifier (e.g. `"G001-..."`) to update.
    pub goal_id: &'a str,
    /// New lifecycle status for the story.
    pub status: Status,
    /// Optional verification or failure note appended to the story ledger.
    pub evidence: Option<&'a str>,
    /// Optional quality-gate map required when completing the final remaining story.
    pub quality_gate: Option<&'a Value>,
    /// Optional `.claude/goal.md` sync override (`false` skips writing).
    pub claude_goal: Option<&'a Value>,
    /// Optional named plan identifier (defaults to the active root plan).
    pub plan_id: Option<&'a str>,
}

/// Record the outcome of a story.
///
/// Completing the **final** story (or the last remaining incomplete story when
/// stories run out of order) completes the run, so that is where the quality
/// gate is enforced: without it the gate would be a suggestion, and a run
/// could be declared finished having never been reviewed.
pub fn checkpoint(
    project_root: &Path,
    state_dir: &Path,
    req: Checkpoint<'_>,
) -> Result<Plan, Error> {
    let Checkpoint {
        goal_id,
        status,
        evidence,
        quality_gate,
        claude_goal,
        plan_id,
    } = req;
    let project_root = if project_root.as_os_str().to_string_lossy().trim().is_empty() {
        Path::new(".")
    } else {
        project_root
    };

    let dir = plan_dir(state_dir, plan_id);
    let _lock = lock(&dir)?;
    let mut plan = load(&dir).ok_or(Error::NoPlan)?;
    let index = plan
        .index_of(goal_id)
        .ok_or_else(|| Error::UnknownGoal(goal_id.to_string()))?;
    let requires_gate = plan.requires_final_gate(index);

    if status == Status::Complete {
        if requires_gate {
            check_gate(quality_gate)?;
        }

        let config = crate::store::Config::load(state_dir);
        if let Err(hit) = config.verify_pinned_files(project_root) {
            append_event(
                &dir,
                "oracle-failed",
                Some(goal_id),
                json!({
                    "reason": hit.reason,
                    "target": hit.target,
                }),
            )?;
            return Err(Error::QualityGate(format!(
                "pinned file check failed: {}",
                hit.reason
            )));
        }

        let effective_verify = plan.stories[index]
            .verify_command
            .as_deref()
            .or(plan.verify_command.as_deref())
            .or(config.continuation.verify_command.as_deref())
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty());

        if let Some(cmd) = effective_verify {
            let outcome = crate::store::run_oracle(
                cmd,
                project_root,
                config.continuation.verify_timeout_secs,
            );
            if !outcome.passed {
                append_event(
                    &dir,
                    "oracle-failed",
                    Some(goal_id),
                    json!({
                        "command": outcome.command,
                        "exit_code": outcome.exit_code,
                        "output_tail": outcome.output_tail,
                    }),
                )?;
                return Err(Error::QualityGate(format!(
                    "oracle command `{cmd}` failed (exit {:?}):\n{}",
                    outcome.exit_code, outcome.output_tail
                )));
            }
        }
    }

    let story = &mut plan.stories[index];
    story.status = status;
    if let Some(evidence) = evidence {
        story.evidence.push(evidence.to_string());
    }
    if let Some(gate) = quality_gate {
        story.quality_gate = Some(gate.clone());
    }

    save(&dir, &plan)?;
    append_event(
        &dir,
        "story-checkpoint",
        Some(goal_id),
        json!({
            "status": status.as_str(),
            "evidence": evidence,
            "claude_goal": claude_goal,
        }),
    )?;

    Ok(plan)
}

/// Mark a story review-blocked and append the follow-up story that fixes it.
///
/// The blocked story is never quietly completed. A new story carries the
/// findings, so the run cannot finish until someone has actually addressed
/// them - which is the whole point of having a gate.
pub fn record_review_blockers(
    state_dir: &Path,
    goal_id: &str,
    title: &str,
    objective: &str,
    evidence: Option<&str>,
    claude_goal: Option<&Value>,
    plan_id: Option<&str>,
) -> Result<Plan, Error> {
    let dir = plan_dir(state_dir, plan_id);
    let _lock = lock(&dir)?;
    let mut plan = load(&dir).ok_or(Error::NoPlan)?;
    let index = plan
        .index_of(goal_id)
        .ok_or_else(|| Error::UnknownGoal(goal_id.to_string()))?;

    plan.stories[index].status = Status::ReviewBlocked;
    if let Some(evidence) = evidence {
        plan.stories[index].evidence.push(evidence.to_string());
    }

    let follow_up_verify = plan.stories[index]
        .verify_command
        .clone()
        .or_else(|| plan.verify_command.clone());
    let follow_up = Story {
        id: format!("G{:03}-{}", plan.stories.len() + 1, slug(title)),
        title: title.to_string(),
        objective: objective.to_string(),
        status: Status::Pending,
        attempts: 0,
        evidence: evidence.map(str::to_string).into_iter().collect(),
        quality_gate: None,
        verify_command: follow_up_verify,
    };
    let follow_up_id = follow_up.id.clone();
    plan.stories.push(follow_up);

    save(&dir, &plan)?;
    append_event(
        &dir,
        "review-blocked",
        Some(goal_id),
        json!({ "follow_up": follow_up_id, "claude_goal": claude_goal }),
    )?;

    Ok(plan)
}

/// The plan as it stands, or `None` when there is none.
pub fn status(state_dir: &Path, plan_id: Option<&str>) -> Option<Plan> {
    load(&plan_dir(state_dir, plan_id))
}

/// Plan ids under `plans/`, oldest name first.
///
/// The shared plan has no id and so never appears here; `status` with no id
/// reaches it.
pub fn list_plans(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root(state_dir).join("plans")) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().join("plan.json").is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    ids.sort();
    ids
}

/// A plan id derived from the brief, unique enough for concurrent sessions.
pub fn auto_plan_id(brief: &str) -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis())
        .unwrap_or_default();
    format!("{millis}-{}", slug(brief))
}

/// Events recorded for a plan, oldest first.
pub fn ledger(state_dir: &Path, plan_id: Option<&str>) -> Vec<Value> {
    let path = plan_dir(state_dir, plan_id).join("ledger.jsonl");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn is_satisfied_gate_value(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && v.is_finite()),
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => {
            !map.is_empty()
                && map.get("passed").and_then(Value::as_bool) != Some(false)
                && map.get("ok").and_then(Value::as_bool) != Some(false)
        }
    }
}

fn check_gate(gate: Option<&Value>) -> Result<(), Error> {
    let Some(gate) = gate else {
        return Err(Error::QualityGate(format!(
            "the final story needs {} evidence",
            GATES.join(", ")
        )));
    };

    let missing: Vec<&str> = GATES
        .into_iter()
        .filter(|name| !gate.get(name).is_some_and(is_satisfied_gate_value))
        .collect();

    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::QualityGate(format!(
            "missing {}",
            missing.join(", ")
        )))
    }
}

fn load(dir: &Path) -> Option<Plan> {
    let raw = fs::read_to_string(dir.join("plan.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write the plan by rename, so a reader never sees half of it.
fn save(dir: &Path, plan: &Plan) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let body = serde_json::to_string_pretty(plan)?;
    let seq = PLAN_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("plan.json.{}.{seq}.tmp", std::process::id()));
    fs::write(&temp, body)?;
    if let Err(err) = fs::rename(&temp, dir.join("plan.json")) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

/// Hold the plan's lock for the duration of a read-modify-write.
///
/// Two sessions checkpointing at once would otherwise each load, each mutate,
/// and the second write would erase the first - an atomic rename prevents a
/// torn file, not a lost update.
fn lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("plan.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Append one event. The ledger is the record of what happened, so it is only
/// ever added to.
fn append_event(dir: &Path, kind: &str, goal_id: Option<&str>, detail: Value) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let event =
        json!({ "at": crate::text::now(), "kind": kind, "goal_id": goal_id, "detail": detail });
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ledger.jsonl"))?;
    writeln!(file, "{event}")
}

/// A short, id-safe form of a title.
///
/// Bounded so a story id stays readable in a listing, and never empty: an id of
/// `G001-` would collide with every other untitled story.
fn slug(text: &str) -> String {
    let slug = crate::text::slug(text, 32);
    if slug.is_empty() {
        "story".to_string()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test gets its own directory: these functions write real files, and
    /// a shared one would make the tests depend on their running order.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-ultragoal-{name}"));
        fs::remove_dir_all(&dir).ok();
        dir
    }

    fn goals() -> Vec<String> {
        vec![
            "Schema::Add new columns".to_string(),
            "Backfill::Backfill rows in batches".to_string(),
            "Cutover::Drop old columns".to_string(),
        ]
    }

    fn plan_of(dir: &Path) -> Plan {
        status(dir, None).expect("plan should exist")
    }

    #[test]
    fn create_splits_title_from_objective() {
        let dir = scratch("create");
        let plan = create(&dir, "ship it", &goals(), GoalMode::Aggregate, None).unwrap();

        assert_eq!(plan.stories.len(), 3);
        assert_eq!(plan.stories[0].id, "G001-schema");
        assert_eq!(plan.stories[0].title, "Schema");
        assert_eq!(plan.stories[0].objective, "Add new columns");
        assert!(plan.stories.iter().all(|s| s.status == Status::Pending));

        fs::remove_dir_all(&dir).ok();
    }

    /// A goal without `::` is a story whose title is its objective - the common
    /// case when a brief is written as a bare list.
    #[test]
    fn a_goal_without_a_separator_is_its_own_objective() {
        let dir = scratch("nosep");
        let plan = create(
            &dir,
            "b",
            &["Just do it".to_string()],
            GoalMode::Aggregate,
            None,
        )
        .unwrap();

        assert_eq!(plan.stories[0].title, "Just do it");
        assert_eq!(plan.stories[0].objective, "Just do it");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn start_takes_the_first_pending_story_then_resumes_it() {
        let dir = scratch("start");
        create(&dir, "ship it", &goals(), GoalMode::Aggregate, None).unwrap();

        let first = start(&dir, None, false, None).unwrap();
        assert_eq!(first.goal_id, "G001-schema");
        assert_eq!(first.attempt, 1);
        assert!(!first.resumed);
        assert!(!first.is_final);

        // Calling again with nothing checkpointed must return the same story,
        // still on attempt 1: a restart is not another attempt.
        let again = start(&dir, None, false, None).unwrap();
        assert_eq!(again.goal_id, "G001-schema");
        assert_eq!(again.attempt, 1);
        assert!(again.resumed);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn aggregate_mode_carries_the_whole_brief_into_the_goal() {
        let dir = scratch("aggregate");
        create(
            &dir,
            "ship the migration",
            &goals(),
            GoalMode::Aggregate,
            None,
        )
        .unwrap();

        let handoff = start(&dir, None, false, None).unwrap();
        assert!(handoff.claude_goal.contains("ship the migration"));
        assert!(handoff.claude_goal.contains("Cutover"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn per_story_mode_carries_only_that_story() {
        let dir = scratch("perstory");
        create(
            &dir,
            "ship the migration",
            &goals(),
            GoalMode::PerStory,
            None,
        )
        .unwrap();

        let handoff = start(&dir, None, false, None).unwrap();
        assert_eq!(handoff.claude_goal, "Add new columns");

        fs::remove_dir_all(&dir).ok();
    }

    /// Naming a story while another is in progress must be refused, and must
    /// leave both untouched - the caller has to decide what happens to the
    /// story it abandoned.
    #[test]
    fn naming_a_story_while_another_runs_is_refused_without_mutating() {
        let dir = scratch("conflict");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();
        start(&dir, None, false, None).unwrap();

        let error = start(&dir, Some("G002-backfill"), false, None).unwrap_err();
        assert!(matches!(error, Error::OtherStoryActive { .. }));

        let plan = plan_of(&dir);
        assert_eq!(plan.stories[0].status, Status::InProgress);
        assert_eq!(plan.stories[1].status, Status::Pending);
        assert_eq!(plan.stories[1].attempts, 0);

        fs::remove_dir_all(&dir).ok();
    }

    /// A named pending story may be started out of order.
    #[test]
    fn a_named_pending_story_can_start_out_of_order() {
        let dir = scratch("outoforder");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();

        let handoff = start(&dir, Some("G003-cutover"), false, None).unwrap();
        assert_eq!(handoff.goal_id, "G003-cutover");
        assert!(handoff.is_final);
        assert_eq!(plan_of(&dir).stories[0].status, Status::Pending);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_story_is_refused() {
        let dir = scratch("unknown");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();

        assert!(matches!(
            start(&dir, Some("G999-nope"), false, None).unwrap_err(),
            Error::UnknownGoal(_)
        ));

        fs::remove_dir_all(&dir).ok();
    }

    fn cp(
        project_root: &Path,
        state_dir: &Path,
        goal_id: &str,
        status: Status,
        evidence: Option<&str>,
        quality_gate: Option<&Value>,
    ) -> Result<Plan, Error> {
        checkpoint(
            project_root,
            state_dir,
            Checkpoint {
                goal_id,
                status,
                evidence,
                quality_gate,
                claude_goal: None,
                plan_id: None,
            },
        )
    }

    /// A failed story is retryable, but only when the caller says so: silently
    /// restarting something that already failed hides the failure.
    #[test]
    fn a_failed_story_needs_an_explicit_retry() {
        let dir = scratch("retry");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();
        start(&dir, None, false, None).unwrap();
        cp(&dir, &dir, "G001-schema", Status::Failed, None, None).unwrap();

        assert!(matches!(
            start(&dir, Some("G001-schema"), false, None).unwrap_err(),
            Error::FailedNeedsRetry(_)
        ));

        let retried = start(&dir, Some("G001-schema"), true, None).unwrap();
        assert_eq!(retried.attempt, 2);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_completed_story_cannot_be_restarted() {
        let dir = scratch("done");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();
        start(&dir, None, false, None).unwrap();
        cp(
            &dir,
            &dir,
            "G001-schema",
            Status::Complete,
            Some("tests pass"),
            None,
        )
        .unwrap();

        assert!(matches!(
            start(&dir, Some("G001-schema"), false, None).unwrap_err(),
            Error::NotStartable { .. }
        ));

        fs::remove_dir_all(&dir).ok();
    }

    /// The gate exists so a run cannot be declared finished unreviewed. It
    /// applies to the last story, which is the one that completes the run.
    #[test]
    fn the_final_story_cannot_complete_without_every_gate() {
        let dir = scratch("gate");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();

        let bare = cp(&dir, &dir, "G003-cutover", Status::Complete, None, None);
        assert!(matches!(bare, Err(Error::QualityGate(_))));

        let partial = json!({ "aiSlopCleaner": "clean", "verification": "pass" });
        let error = cp(
            &dir,
            &dir,
            "G003-cutover",
            Status::Complete,
            None,
            Some(&partial),
        )
        .unwrap_err();
        assert!(error.to_string().contains("codeReview"));

        // The refusals must not have marked it complete.
        assert_eq!(plan_of(&dir).stories[2].status, Status::Pending);

        let full = json!({
            "aiSlopCleaner": "clean",
            "verification": "pass",
            "codeReview": "approved",
        });
        let plan = cp(
            &dir,
            &dir,
            "G003-cutover",
            Status::Complete,
            Some("PR #12"),
            Some(&full),
        )
        .unwrap();
        assert_eq!(plan.stories[2].status, Status::Complete);

        fs::remove_dir_all(&dir).ok();
    }

    /// A non-final story does not need the gate; only the run's completion is
    /// gated, not every step of it.
    #[test]
    fn an_earlier_story_completes_without_a_gate() {
        let dir = scratch("nogate");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();
        start(&dir, None, false, None).unwrap();

        let plan = cp(
            &dir,
            &dir,
            "G001-schema",
            Status::Complete,
            Some("migration applied"),
            None,
        )
        .unwrap();

        assert_eq!(plan.stories[0].status, Status::Complete);
        assert_eq!(plan.stories[0].evidence, vec!["migration applied"]);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn review_blockers_add_a_follow_up_story_and_block_the_run() {
        let dir = scratch("blocked");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();

        let plan = record_review_blockers(
            &dir,
            "G003-cutover",
            "Fix review findings",
            "Address the three findings and rerun the gates",
            Some("reviewer flagged N+1 queries"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(plan.stories[2].status, Status::ReviewBlocked);
        assert_eq!(plan.stories.len(), 4);
        assert_eq!(plan.stories[3].status, Status::Pending);
        assert!(plan.stories[3].evidence[0].contains("N+1"));
        assert!(!plan.is_complete());

        fs::remove_dir_all(&dir).ok();
    }

    /// Plan ids exist so two sessions do not share one plan.json.
    #[test]
    fn plan_ids_keep_concurrent_runs_apart() {
        let dir = scratch("plans");
        create(&dir, "one", &goals(), GoalMode::Aggregate, Some("alpha")).unwrap();
        create(
            &dir,
            "two",
            &["Solo".to_string()],
            GoalMode::Aggregate,
            Some("beta"),
        )
        .unwrap();

        assert_eq!(list_plans(&dir), vec!["alpha", "beta"]);
        assert_eq!(status(&dir, Some("alpha")).unwrap().stories.len(), 3);
        assert_eq!(status(&dir, Some("beta")).unwrap().stories.len(), 1);
        // The shared plan is a separate slot and was never written.
        assert!(status(&dir, None).is_none());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_ledger_records_what_happened_in_order() {
        let dir = scratch("ledger");
        create(&dir, "b", &goals(), GoalMode::Aggregate, None).unwrap();
        start(&dir, None, false, None).unwrap();
        start(&dir, None, false, None).unwrap();
        cp(
            &dir,
            &dir,
            "G001-schema",
            Status::Complete,
            Some("done"),
            None,
        )
        .unwrap();

        let kinds: Vec<String> = ledger(&dir, None)
            .iter()
            .filter_map(|event| event["kind"].as_str().map(str::to_string))
            .collect();

        assert_eq!(
            kinds,
            [
                "plan-created",
                "story-started",
                "story-resumed",
                "story-checkpoint"
            ]
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn operations_on_a_missing_plan_say_so() {
        let dir = scratch("noplan");
        assert!(matches!(
            start(&dir, None, false, None).unwrap_err(),
            Error::NoPlan
        ));
        assert!(status(&dir, None).is_none());
        assert!(list_plans(&dir).is_empty());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn slugs_stay_short_and_safe() {
        assert_eq!(slug("Schema"), "schema");
        assert_eq!(
            slug("Drop old columns & switch reads"),
            "drop-old-columns-switch-reads"
        );
        assert_eq!(slug("!!!"), "story");
        assert!(slug(&"x".repeat(100)).len() <= 32);
    }

    #[test]
    fn create_with_options_and_retry_escalation_hint() {
        let dir = scratch("options-escalation");
        let custom_goals = vec![
            "Parser::Parse AST::echo custom_story_verify".to_string(),
            "Codegen::Emit IR".to_string(),
        ];
        let plan = create_with_options(
            &dir,
            "build compiler",
            &custom_goals,
            GoalMode::PerStory,
            None,
            Some("echo plan_verify"),
            Some(42.0),
        )
        .unwrap();

        assert_eq!(plan.verify_command.as_deref(), Some("echo plan_verify"));
        assert_eq!(plan.compact_percent, Some(42.0));
        assert_eq!(
            plan.stories[0].verify_command.as_deref(),
            Some("echo custom_story_verify")
        );
        assert_eq!(
            plan.stories[1].verify_command.as_deref(),
            Some("echo plan_verify")
        );

        let first = start(&dir, None, false, None).unwrap();
        assert_eq!(first.attempt, 1);
        assert!(first.escalation_hint.is_none());
        assert_eq!(
            first.verify_command.as_deref(),
            Some("echo custom_story_verify")
        );

        cp(&dir, &dir, "G001-parser", Status::Failed, None, None).unwrap();

        let second = start(&dir, Some("G001-parser"), true, None).unwrap();
        assert_eq!(second.attempt, 2);
        let hint = second
            .escalation_hint
            .as_deref()
            .expect("attempt 2 must emit escalation hint");
        assert!(hint.contains("attempt #2"));
        assert!(hint.contains("omh ask"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn checkpoint_enforces_oracle_verify_command_and_pinned_files() {
        let root = scratch("oracle-gate");
        let state_dir = root.join(".omh");
        fs::create_dir_all(&state_dir).unwrap();

        let pinned_path = root.join("oracle.txt");
        fs::write(&pinned_path, "trusted-v1").unwrap();
        let digest = crate::store::sha256_file(&pinned_path).unwrap();

        fs::write(
            state_dir.join("config.json"),
            format!(
                r#"{{"pinned_files":[{{"path":"oracle.txt","sha256":"{digest}","reason":"oracle pinned"}}]}}"#
            ),
        )
        .unwrap();

        let story_goals = vec![
            "Step1::Failing oracle::echo fail_msg && exit 1".to_string(),
            "Step2::Passing oracle::echo pass_msg".to_string(),
        ];
        create_with_options(
            &state_dir,
            "oracle test",
            &story_goals,
            GoalMode::PerStory,
            None,
            None,
            None,
        )
        .unwrap();

        start(&state_dir, Some("G001-step1"), false, None).unwrap();
        let err = cp(
            &root,
            &state_dir,
            "G001-step1",
            Status::Complete,
            Some("claimed done"),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, Error::QualityGate(_)));
        assert!(err.to_string().contains("fail_msg"));
        assert_eq!(plan_of(&state_dir).stories[0].status, Status::InProgress);

        // Mark G001 failed so we can test G002 passing.
        cp(&root, &state_dir, "G001-step1", Status::Failed, None, None).unwrap();

        start(&state_dir, Some("G002-step2"), false, None).unwrap();
        let gate = json!({
            "aiSlopCleaner": "clean",
            "verification": "pass",
            "codeReview": "approved",
        });

        // Tamper with the pinned file first -> must fail QualityGate.
        fs::write(&pinned_path, "tampered").unwrap();
        let pin_err = cp(
            &root,
            &state_dir,
            "G002-step2",
            Status::Complete,
            Some("done"),
            Some(&gate),
        )
        .unwrap_err();
        assert!(pin_err.to_string().contains("oracle pinned"));

        // Restore pinned file -> oracle passes and story completes.
        fs::write(&pinned_path, "trusted-v1").unwrap();
        let completed = cp(
            &root,
            &state_dir,
            "G002-step2",
            Status::Complete,
            Some("done"),
            Some(&gate),
        )
        .unwrap();
        assert_eq!(completed.stories[1].status, Status::Complete);

        let events = ledger(&state_dir, None);
        assert!(events.iter().any(|e| e["kind"] == "oracle-failed"));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn plan_dir_sanitizes_traversal_and_empty_ids() {
        let base = Path::new("/tmp/omh");
        assert_eq!(plan_dir(base, Some("   ")), base.join("ultragoal"));
        let traversal_dir = plan_dir(base, Some("../.."));
        assert!(traversal_dir.starts_with(base.join("ultragoal").join("plans")));
        assert_ne!(traversal_dir, base.join("ultragoal"));
        assert_eq!(
            plan_dir(base, Some("../../alpha/beta")),
            base.join("ultragoal").join("plans").join("alphabeta")
        );
        assert_eq!(
            plan_dir(base, Some("run<>:\"|?*\x07-1")),
            base.join("ultragoal").join("plans").join("run-1")
        );
    }

    #[test]
    fn out_of_order_final_completion_and_falsy_gates_and_nan_compact_are_guarded() {
        let dir = scratch("out-of-order-gate");
        let nan_plan = create_with_options(
            &dir,
            "b",
            &goals(),
            GoalMode::Aggregate,
            None,
            None,
            Some(f64::NAN),
        )
        .unwrap();
        assert!(nan_plan.compact_percent.is_none());

        let valid_gate = json!({
            "aiSlopCleaner": "clean",
            "verification": "pass",
            "codeReview": "approved",
        });
        // Complete G003 and G002 first, leaving G001 as the last incomplete story.
        cp(
            &dir,
            &dir,
            "G003-cutover",
            Status::Complete,
            Some("cutover"),
            Some(&valid_gate),
        )
        .unwrap();
        cp(
            &dir,
            &dir,
            "G002-backfill",
            Status::Complete,
            Some("backfill"),
            None,
        )
        .unwrap();

        // Completing G001 now finishes the entire run and MUST enforce the quality gate.
        assert!(matches!(
            cp(&dir, &dir, "G001-schema", Status::Complete, None, None),
            Err(Error::QualityGate(_))
        ));

        for bad_gate in [
            json!({ "aiSlopCleaner": false, "verification": "ok", "codeReview": "ok" }),
            json!({ "aiSlopCleaner": "ok", "verification": "   ", "codeReview": "ok" }),
            json!({ "aiSlopCleaner": "ok", "verification": "ok", "codeReview": {} }),
            json!({ "aiSlopCleaner": [], "verification": "ok", "codeReview": "ok" }),
        ] {
            assert!(
                matches!(
                    cp(
                        Path::new(""),
                        &dir,
                        "G001-schema",
                        Status::Complete,
                        None,
                        Some(&bad_gate),
                    ),
                    Err(Error::QualityGate(_))
                ),
                "falsy/empty gate {bad_gate} must be rejected"
            );
        }

        let done = cp(
            Path::new(""),
            &dir,
            "G001-schema",
            Status::Complete,
            Some("schema"),
            Some(&valid_gate),
        )
        .unwrap();
        assert!(done.is_complete());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn start_is_final_and_review_blocked_settle_cleanly_out_of_order() {
        let dir = scratch("review-blocked-settle");
        let _ = create(&dir, "ship it", &goals(), GoalMode::Aggregate, None).unwrap();
        let valid_gate = json!({
            "aiSlopCleaner": "clean",
            "verification": "pass",
            "codeReview": "approved",
        });

        // Complete G003 first, mark G002 review-blocked (which appends G004), complete G004:
        // starting the only remaining incomplete story G001 must report `is_final = true`,
        // and completing G001 with `valid_gate` must mark the entire plan complete!
        cp(
            &dir,
            &dir,
            "G003-cutover",
            Status::Complete,
            Some("cutover"),
            Some(&valid_gate),
        )
        .unwrap();
        let blocked_plan = record_review_blockers(
            &dir,
            "G002-backfill",
            "Fix batch size",
            "Cap batch at 100",
            Some("review note"),
            None,
            None,
        )
        .unwrap();
        let rem_id = blocked_plan.stories.last().unwrap().id.clone();
        cp(
            &dir,
            &dir,
            &rem_id,
            Status::Complete,
            Some("remediated"),
            Some(&valid_gate),
        )
        .unwrap();

        let handoff = start(&dir, Some("G001-schema"), false, None).unwrap();
        assert!(
            handoff.is_final,
            "G001 is the last unsettled story and must require the final gate"
        );
        assert!(matches!(
            cp(
                &dir,
                &dir,
                "G001-schema",
                Status::Complete,
                Some("no gate"),
                None
            ),
            Err(Error::QualityGate(_))
        ));
        let finished = cp(
            &dir,
            &dir,
            "G001-schema",
            Status::Complete,
            Some("schema"),
            Some(&valid_gate),
        )
        .unwrap();
        assert!(finished.is_complete());

        fs::remove_dir_all(&dir).ok();
    }
}
