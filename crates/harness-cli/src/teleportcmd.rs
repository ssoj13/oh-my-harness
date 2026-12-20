//! Command-line surface for [`harness_core::worktree`].
//!
//! `harness teleport <ref>` makes an isolated worktree for an issue, pull
//! request or feature; `list` and `remove` manage them. The same operations are
//! MCP tools, which is how a skill reaches them.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;
use harness_core::text::slash;
use harness_core::worktree::{self, Reference};

#[derive(Subcommand)]
pub enum Action {
    /// List this repository's worktrees.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Remove a worktree by branch name or path.
    Remove {
        /// Branch name, such as `issue/my-repo-123`, or a path.
        target: String,
        /// Remove it even with uncommitted work in it.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

/// Create a worktree, or run one of the management actions.
///
/// `reference` and `action` are mutually exclusive; clap enforces that through
/// the subcommand being optional and the reference being positional.
pub fn run(
    start: &std::path::Path,
    reference: Option<String>,
    action: Option<Action>,
    root: Option<PathBuf>,
    base: Option<String>,
    pull: bool,
    json: bool,
) -> ExitCode {
    let Some(repo) = worktree::repo_root(start) else {
        eprintln!("teleport: not inside a git repository");
        return ExitCode::FAILURE;
    };
    let root = root.unwrap_or_else(worktree::default_root);

    match action {
        Some(Action::List { json }) => match worktree::list(&repo) {
            Ok(trees) => {
                if json {
                    let rendered: Vec<_> = trees.iter().map(worktree::Worktree::to_json).collect();
                    println!("{}", serde_json::json!({ "worktrees": rendered }));
                } else {
                    for tree in &trees {
                        println!(
                            "{:<28} {}",
                            tree.branch.as_deref().unwrap_or("(detached)"),
                            slash(&tree.path)
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            Err(error) => fail(error),
        },

        Some(Action::Remove {
            target,
            force,
            path,
        }) => {
            let root = path.unwrap_or(root);
            match worktree::remove(&repo, &target, &root, force) {
                Ok(path) => {
                    println!("removed {}", slash(&path));
                    ExitCode::SUCCESS
                }
                Err(error) => fail(error),
            }
        }

        None => {
            let Some(raw) = reference else {
                eprintln!("teleport: give a reference, or the list or remove subcommand");
                return ExitCode::FAILURE;
            };
            let Some(reference) = Reference::parse(&raw, pull) else {
                eprintln!(
                    "teleport: cannot read {raw:?} as an issue, pull request or feature name"
                );
                return ExitCode::FAILURE;
            };

            match worktree::create(&repo, &reference, &root, base.as_deref()) {
                Ok(path) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({ "path": slash(&path), "created": true })
                        );
                    } else {
                        println!("{}", slash(&path));
                    }
                    ExitCode::SUCCESS
                }
                // An existing worktree is what the caller wanted anyway, so it
                // is reported and succeeds rather than failing a second run.
                Err(worktree::Error::Exists(path)) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({ "path": slash(&path), "created": false })
                        );
                    } else {
                        println!("{}", slash(&path));
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => fail(error),
            }
        }
    }
}

fn fail(error: worktree::Error) -> ExitCode {
    eprintln!("teleport: {error}");
    ExitCode::FAILURE
}
