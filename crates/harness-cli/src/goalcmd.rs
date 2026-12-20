//! Command-line surface for [`harness_core::ultragoal`].
//!
//! Kept apart from `main.rs` because this one subcommand has six actions and a
//! dozen flags - inlining it would bury the hook dispatch that is the binary's
//! actual job.
//!
//! Every action here is also an MCP tool (see `mcp.rs`). That is not
//! duplication for its own sake: a skill cannot run this binary at all, since
//! the plugin's `bin/` never reaches the Bash tool's PATH, so the CLI serves a
//! human at a terminal and the tools serve the agent. Both call the same core.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Subcommand, ValueEnum};
use harness_core::ultragoal::{self, GoalMode, Status};

#[derive(Subcommand)]
pub enum Action {
    /// Break a brief into ordered stories and write the plan.
    CreateGoals {
        /// The brief, in one line.
        #[arg(long)]
        brief: Option<String>,
        /// A file holding the brief, when it is longer than a line.
        #[arg(long)]
        brief_file: Option<PathBuf>,
        /// One story, as `Title::Objective`. Repeatable.
        #[arg(long = "goal")]
        goals: Vec<String>,
        /// Whether one `/goal` covers the run, or each story gets its own.
        #[arg(long, value_enum, default_value_t = GoalModeArg::Aggregate)]
        claude_goal_mode: GoalModeArg,
        /// Isolate this plan so concurrent sessions do not share one file.
        #[arg(long)]
        plan_id: Option<String>,
        /// Derive the plan id from the brief.
        #[arg(long)]
        auto_plan_id: bool,
        /// Verification oracle command run before completing a story or mode.
        #[arg(long, short = 'V')]
        verify_command: Option<String>,
        /// Context compaction warning threshold percentage for this plan.
        #[arg(long, short = 'c')]
        compact_percent: Option<f64>,
    },
    /// Start or resume a story and print what to do with it.
    CompleteGoals {
        /// Target exactly this story instead of carrying on with the run.
        goal_id: Option<String>,
        /// Allow restarting a story that previously failed.
        #[arg(long)]
        retry_failed: bool,
        #[arg(long)]
        plan_id: Option<String>,
    },
    /// Record the outcome of a story.
    Checkpoint {
        #[arg(long)]
        goal_id: String,
        #[arg(long, value_enum)]
        status: StatusArg,
        /// What proves it: tests, files, a PR.
        #[arg(long)]
        evidence: Option<String>,
        /// The final story's gate results, as JSON.
        #[arg(long)]
        quality_gate_json: Option<String>,
        /// A snapshot of the active `/goal`, as JSON.
        #[arg(long)]
        claude_goal_json: Option<String>,
        #[arg(long)]
        plan_id: Option<String>,
    },
    /// Mark a story review-blocked and queue the story that fixes it.
    RecordReviewBlockers {
        #[arg(long)]
        goal_id: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        objective: String,
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        claude_goal_json: Option<String>,
        #[arg(long)]
        plan_id: Option<String>,
    },
    /// Print the plan as it stands.
    Status {
        #[arg(long)]
        plan_id: Option<String>,
        /// Emit the raw plan instead of the rendered summary.
        #[arg(long)]
        json: bool,
    },
    /// List the isolated plan ids.
    ListPlans,
}

/// `GoalMode` for argv.
///
/// A separate type because the core enum is serialized into `plan.json` and
/// should not grow a `clap` dependency to suit the command line.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum GoalModeArg {
    Aggregate,
    PerStory,
}

impl From<GoalModeArg> for GoalMode {
    fn from(value: GoalModeArg) -> Self {
        match value {
            GoalModeArg::Aggregate => GoalMode::Aggregate,
            GoalModeArg::PerStory => GoalMode::PerStory,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum StatusArg {
    Complete,
    Failed,
    InProgress,
    ReviewBlocked,
}

impl From<StatusArg> for Status {
    fn from(value: StatusArg) -> Self {
        match value {
            StatusArg::Complete => Status::Complete,
            StatusArg::Failed => Status::Failed,
            StatusArg::InProgress => Status::InProgress,
            StatusArg::ReviewBlocked => Status::ReviewBlocked,
        }
    }
}

/// Run one action against `state_dir`.
///
/// Unlike the hook roles, a failure here is reported and exits non-zero: this
/// is a person at a terminal asking for something, and silently doing nothing
/// would be worse than an error.
pub fn run(project: &std::path::Path, state_dir: &std::path::Path, action: Action) -> ExitCode {
    match dispatch(project, state_dir, action) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("ultragoal: {error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(
    project: &std::path::Path,
    state_dir: &std::path::Path,
    action: Action,
) -> Result<String, Box<dyn std::error::Error>> {
    match action {
        Action::CreateGoals {
            brief,
            brief_file,
            goals,
            claude_goal_mode,
            plan_id,
            auto_plan_id,
            verify_command,
            compact_percent,
        } => {
            let brief = match (brief, brief_file) {
                (Some(brief), _) => brief,
                (None, Some(path)) => std::fs::read_to_string(path)?,
                (None, None) => return Err("give --brief or --brief-file".into()),
            };
            // When the stories come out of the brief, the brief itself is only
            // the prose above the list. Keeping the whole file would repeat
            // every story inside the `/goal` text the user has to type.
            let (headline, goals) = if goals.is_empty() {
                (headline_of(&brief), stories_from(&brief))
            } else {
                (brief.trim().to_string(), goals)
            };
            if goals.is_empty() {
                return Err("no stories: pass --goal, or a brief with a bulleted list".into());
            }

            let derived = auto_plan_id.then(|| ultragoal::auto_plan_id(&headline));
            let plan_id = plan_id.or(derived);
            let plan = ultragoal::create_with_options(
                state_dir,
                &headline,
                &goals,
                claude_goal_mode.into(),
                plan_id.as_deref(),
                verify_command.as_deref(),
                compact_percent,
            )?;

            let mut out = String::new();
            if let Some(id) = &plan.plan_id {
                out.push_str(&format!("plan {id}\n"));
            }
            out.push_str(&format!("{} stories:\n", plan.stories.len()));
            for story in &plan.stories {
                out.push_str(&format!("  {}  {}\n", story.id, story.title));
            }
            out.push_str("\nNext: harness ultragoal complete-goals");
            Ok(out)
        }

        Action::CompleteGoals {
            goal_id,
            retry_failed,
            plan_id,
        } => {
            let handoff = ultragoal::start(
                state_dir,
                goal_id.as_deref(),
                retry_failed,
                plan_id.as_deref(),
            )?;
            Ok(handoff_text(&handoff))
        }

        Action::Checkpoint {
            goal_id,
            status,
            evidence,
            quality_gate_json,
            claude_goal_json,
            plan_id,
        } => {
            let gate = parse_json(quality_gate_json.as_deref(), "--quality-gate-json")?;
            let goal = parse_json(claude_goal_json.as_deref(), "--claude-goal-json")?;
            let plan = ultragoal::checkpoint(
                project,
                state_dir,
                ultragoal::Checkpoint {
                    goal_id: &goal_id,
                    status: status.into(),
                    evidence: evidence.as_deref(),
                    quality_gate: gate.as_ref(),
                    claude_goal: goal.as_ref(),
                    plan_id: plan_id.as_deref(),
                },
            )?;

            Ok(if plan.is_complete() {
                format!("{goal_id} recorded. Every story is complete.")
            } else {
                format!("{goal_id} recorded. Next: omh ultragoal complete-goals")
            })
        }

        Action::RecordReviewBlockers {
            goal_id,
            title,
            objective,
            evidence,
            claude_goal_json,
            plan_id,
        } => {
            let goal = parse_json(claude_goal_json.as_deref(), "--claude-goal-json")?;
            let plan = ultragoal::record_review_blockers(
                state_dir,
                &goal_id,
                &title,
                &objective,
                evidence.as_deref(),
                goal.as_ref(),
                plan_id.as_deref(),
            )?;
            let added = plan.stories.last().map(|s| s.id.as_str()).unwrap_or("?");
            Ok(format!("{goal_id} is review-blocked. Added {added}."))
        }

        Action::Status { plan_id, json } => {
            let Some(plan) = ultragoal::status(state_dir, plan_id.as_deref()) else {
                return Err("no ultragoal plan here; run create-goals first".into());
            };
            if json {
                return Ok(serde_json::to_string_pretty(&plan.to_json())?);
            }

            let mut out = format!("{}\n", plan.brief);
            for story in &plan.stories {
                let mark = match story.status {
                    Status::Complete => "x",
                    Status::InProgress => ">",
                    Status::Failed => "!",
                    Status::ReviewBlocked => "?",
                    Status::Pending => " ",
                };
                out.push_str(&format!(
                    "  [{mark}] {}  {}  (attempt {})\n",
                    story.id, story.title, story.attempts
                ));
            }
            if plan.is_complete() {
                out.push_str("\nEvery story is complete.");
            }
            Ok(out)
        }

        Action::ListPlans => {
            let ids = ultragoal::list_plans(state_dir);
            Ok(if ids.is_empty() {
                "no isolated plans".to_string()
            } else {
                ids.join("\n")
            })
        }
    }
}

/// Render the handoff for a person reading a terminal.
///
/// It says plainly that only the user can set `/goal`, because that is the step
/// every reader gets wrong: nothing outside the session can set it, so an agent
/// that tries will simply stall.
fn handoff_text(handoff: &ultragoal::Handoff) -> String {
    let verb = if handoff.resumed {
        "Resuming"
    } else {
        "Starting"
    };
    let mut out = format!(
        "{verb} {} - {} (attempt {})\n\n{}\n\n",
        handoff.goal_id, handoff.title, handoff.attempt, handoff.objective
    );
    out.push_str(&format!(
        "Set the session goal by typing:\n  /goal {}\n",
        handoff.claude_goal
    ));
    if let Some(cmd) = &handoff.verify_command {
        out.push_str(&format!("Verify command: {cmd}\n"));
    }
    if let Some(hint) = &handoff.escalation_hint {
        out.push_str(&format!("\n{hint}"));
    }
    if handoff.is_final {
        out.push_str(
            "\nThis is the final story: completing it needs aiSlopCleaner, verification \
             and codeReview evidence in --quality-gate-json.",
        );
    }
    out
}

fn parse_json(raw: Option<&str>, flag: &str) -> Result<Option<serde_json::Value>, String> {
    match raw {
        None => Ok(None),
        Some(raw) => serde_json::from_str(raw)
            .map(Some)
            .map_err(|error| format!("{flag} is not valid JSON: {error}")),
    }
}

/// The prose a brief opens with, before its list of stories.
///
/// Falls back to the whole text when there is no list, which is the shape of a
/// brief whose stories were given as `--goal` flags instead.
fn headline_of(brief: &str) -> String {
    let lead: Vec<&str> = brief
        .lines()
        .take_while(|line| !is_list_item(line.trim()))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if lead.is_empty() {
        brief.trim().to_string()
    } else {
        lead.join(" ")
    }
}

/// Whether a line is a markdown list item, bulleted or numbered.
fn is_list_item(line: &str) -> bool {
    item_of(line).is_some()
}

/// The text of a list item, or `None` when the line is not one.
fn item_of(line: &str) -> Option<&str> {
    line.strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| {
            let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
            (rest.len() < line.len())
                .then(|| rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")))
                .flatten()
        })
}

/// Pull stories out of a written brief.
///
/// A brief is usually a markdown list, and retyping it as `--goal` flags is
/// busywork that invites transcription errors. Numbered and bulleted items both
/// count; anything else is prose and is left alone.
fn stories_from(brief: &str) -> Vec<String> {
    brief
        .lines()
        .filter_map(|line| {
            let item = item_of(line.trim())?.trim();
            (!item.is_empty()).then(|| item.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bulleted_brief_becomes_stories() {
        let brief = "Ship the migration\n\n- Schema::Add columns\n* Backfill rows\n1. Cutover\n2) Clean up\n\nNot a story.";

        assert_eq!(
            stories_from(brief),
            [
                "Schema::Add columns",
                "Backfill rows",
                "Cutover",
                "Clean up"
            ]
        );
    }

    /// Prose must not be mistaken for a list, or a paragraph turns into a plan.
    #[test]
    fn prose_yields_no_stories() {
        assert!(stories_from("Just make the thing work, please.").is_empty());
    }

    /// The brief that reaches `/goal` is the headline, not the whole file: the
    /// user has to type that text, and repeating every story in it is noise.
    #[test]
    fn the_headline_stops_at_the_first_story() {
        let brief = "Ship the column migration\n\n- Schema::Add columns\n- Cutover::Switch reads";

        assert_eq!(headline_of(brief), "Ship the column migration");
    }

    #[test]
    fn a_brief_with_no_list_is_its_own_headline() {
        assert_eq!(headline_of("  Ship it  "), "Ship it");
    }

    /// A multi-line preamble is one headline, not just its first line.
    #[test]
    fn a_multi_line_preamble_joins_into_one_headline() {
        let brief = "Ship the migration\nwithout downtime\n\n- Schema::Add columns";

        assert_eq!(headline_of(brief), "Ship the migration without downtime");
    }

    #[test]
    fn malformed_json_names_the_flag_that_was_wrong() {
        let error = parse_json(Some("{nope"), "--quality-gate-json").unwrap_err();
        assert!(error.contains("--quality-gate-json"));
    }
}
