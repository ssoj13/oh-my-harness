//! Isolated git worktrees, one per issue, pull request or feature.
//!
//! Working on two things in one checkout means stashing, or branch-switching
//! with a dirty tree, or discovering halfway through a review that the branch
//! moved. A worktree per task removes the question entirely.
//!
//! # What a reference may look like
//!
//! `#123`, `owner/repo#123`, a GitHub issue or pull URL, or a plain feature
//! name. Parsing is [`Reference::parse`] and is pure, so the naming rules are
//! testable without a repository - which matters, because a wrong branch name
//! is only noticed after the worktree exists.
//!
//! # Layout
//!
//! ```text
//! <root>/issue/<repo>-123/     branch issue/<repo>-123
//! <root>/pr/<repo>-456/        branch pr/<repo>-456
//! <root>/feat/<repo>-<name>/   branch feat/<repo>-<name>
//! ```
//!
//! The branch and the directory carry the same name on purpose: `git worktree
//! list` and a directory listing then say the same thing.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// What a task reference turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Issue reference (`#123`, `owner/repo#123`, or `/issues/123` URL).
    Issue,
    /// Pull request reference (`--pr #123` or `/pull/123` URL).
    Pull,
    /// Free-form feature name slugged into `feat/<repo>-<slug>`.
    Feature,
}

impl Kind {
    /// Directory and branch prefix for this kind.
    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Issue => "issue",
            Kind::Pull => "pr",
            Kind::Feature => "feat",
        }
    }
}

/// A parsed task reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Classification determining the `issue/`, `pr/`, or `feat/` prefix.
    pub kind: Kind,
    /// Repository the reference names, when it named one.
    ///
    /// `None` means "this repository", which is what a bare `#123` means.
    pub repo: Option<String>,
    /// The issue or pull number, or the slugged feature name.
    pub slug: String,
}

impl Reference {
    /// Read a reference the way a person would write one.
    ///
    /// A bare `#123` cannot be told from a pull request without asking GitHub.
    /// Rather than make a network call - and require a `gh` login - it is taken
    /// as an issue, and `force_pull` covers the other case. A URL says which it
    /// is outright and is believed.
    pub fn parse(raw: &str, force_pull: bool) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }

        if let Some(rest) = raw
            .strip_prefix("https://")
            .or_else(|| raw.strip_prefix("http://"))
        {
            return Self::from_url(rest);
        }

        // `owner/repo#123` and `#123`.
        if let Some((left, number)) = raw.rsplit_once('#')
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
        {
            let repo = left
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            return Some(Reference {
                kind: if force_pull { Kind::Pull } else { Kind::Issue },
                repo,
                slug: number.to_string(),
            });
        }

        let slug = slug(raw);
        (!slug.is_empty()).then_some(Reference {
            kind: if force_pull {
                Kind::Pull
            } else {
                Kind::Feature
            },
            repo: None,
            slug,
        })
    }

    /// `github.com/owner/repo/issues/42` and its pull-request sibling.
    fn from_url(rest: &str) -> Option<Self> {
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        let position = (2..parts.len()).find(|&pos| {
            matches!(parts[pos], "issues" | "pull" | "pulls")
                && parts
                    .get(pos + 1)
                    .is_some_and(|num| !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()))
        })?;
        let number = parts[position + 1];
        let repo = parts
            .get(position - 1)
            .filter(|name| !slug(name).is_empty())
            .map(|name| (*name).to_string())?;

        Some(Reference {
            kind: if parts[position] == "issues" {
                Kind::Issue
            } else {
                Kind::Pull
            },
            repo: Some(repo),
            slug: number.to_string(),
        })
    }

    /// Branch and directory name, given the repository this runs in.
    ///
    /// The reference's own repository wins when it named one, so a worktree for
    /// `other-repo#12` is not filed under the current repository's name.
    pub fn name(&self, current_repo: &str) -> String {
        let repo_slug = self
            .repo
            .as_deref()
            .map(slug)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let current = slug(current_repo);
                (!current.is_empty()).then_some(current)
            })
            .unwrap_or_else(|| "repo".to_string());
        format!("{}/{repo_slug}-{}", self.kind.prefix(), self.slug)
    }
}

/// One worktree as git reports it.
#[derive(Debug, Clone)]
pub struct Worktree {
    /// Filesystem path of the checked-out worktree root.
    pub path: PathBuf,
    /// Checked-out branch name without `refs/heads/`, or `None` when detached.
    pub branch: Option<String>,
    /// Commit SHA currently checked out at `HEAD`.
    pub head: Option<String>,
}

impl Worktree {
    /// Serialize this worktree entry to JSON with forward-slash normalized paths.
    pub fn to_json(&self) -> Value {
        json!({
            "path": crate::text::slash(&self.path),
            "branch": self.branch,
            "head": self.head,
        })
    }
}

/// Failure modes when parsing task references or managing git worktrees.
#[derive(Debug)]
pub enum Error {
    /// The starting directory is not inside a git repository.
    NotARepo,
    /// The raw reference string was empty or contained no usable slug characters.
    BadReference(String),
    /// A worktree for this task already exists; its path is returned so the
    /// caller can simply use it.
    Exists(PathBuf),
    /// A `git` subprocess exited with a non-zero status.
    Git {
        /// Git subcommand that failed (e.g. `"worktree add"`).
        command: String,
        /// Diagnostic message captured from `git`.
        message: String,
    },
    /// Filesystem or process-spawn I/O failure.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotARepo => write!(f, "not inside a git repository"),
            Error::BadReference(raw) => write!(
                f,
                "cannot read {raw:?} as an issue, pull request or feature name"
            ),
            Error::Exists(path) => write!(f, "a worktree already exists at {}", path.display()),
            Error::Git { command, message } => write!(f, "git {command} failed: {message}"),
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

/// Where worktrees go unless told otherwise.
///
/// Deliberately outside the repository: a worktree nested inside its own
/// checkout shows up in every `git status`, every glob and every build scan.
pub fn default_root() -> PathBuf {
    // `env::home_dir` rather than a hand-rolled HOME/USERPROFILE lookup: the
    // standard one already knows the per-platform rules, and `paths` resolves
    // the Claude config directory through it, so both agree.
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Workspace")
        .join("harness-worktrees")
}

/// Create a worktree for `reference`, or report the one already there.
pub fn create(
    repo: &Path,
    reference: &Reference,
    root: &Path,
    base: Option<&str>,
) -> Result<PathBuf, Error> {
    let name = reference.name(&repo_name(repo)?);
    let path = root.join(&name);

    if path.exists() {
        return Err(Error::Exists(path));
    }

    // An existing branch is checked out rather than recreated: re-running after
    // deleting a worktree directory should get the branch's work back, not
    // fail or silently start from the base branch again.
    let args: Vec<String> = if branch_exists(repo, &name)? {
        vec![
            "worktree".into(),
            "add".into(),
            path.display().to_string(),
            name.clone(),
        ]
    } else {
        let base = match base {
            Some(base) => base.to_string(),
            None => default_base(repo)?,
        };
        vec![
            "worktree".into(),
            "add".into(),
            "-b".into(),
            name.clone(),
            path.display().to_string(),
            base,
        ]
    };

    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    git(repo, &args)?;
    Ok(path)
}

/// Every worktree of this repository.
pub fn list(repo: &Path) -> Result<Vec<Worktree>, Error> {
    let raw = git(
        repo,
        &["worktree".into(), "list".into(), "--porcelain".into()],
    )?;
    Ok(parse_list(&raw))
}

/// Remove a worktree by branch name or path.
///
/// Uncommitted work makes git refuse, which is the right default: `force` is
/// the caller saying it knows the work is disposable.
pub fn remove(repo: &Path, target: &str, root: &Path, force: bool) -> Result<PathBuf, Error> {
    let direct = PathBuf::from(target);
    let path = if direct.is_dir() {
        direct
    } else {
        root.join(target)
    };

    let mut args = vec!["worktree".into(), "remove".into()];
    if force {
        args.push("--force".into());
    }
    args.push(path.display().to_string());

    git(repo, &args)?;
    Ok(path)
}

/// The repository root containing `start`, if any.
pub fn repo_root(start: &Path) -> Option<PathBuf> {
    crate::handles::seal_std_handles();
    let output = Command::new("git")
        .current_dir(start)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;

    output
        .status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

fn repo_slug_from_common_dir(raw_common: PathBuf) -> Result<String, Error> {
    let common = std::fs::canonicalize(&raw_common).unwrap_or(raw_common);
    let root = if common.file_name() == Some(OsStr::new(".git")) {
        common.parent().map(Path::to_path_buf).unwrap_or(common)
    } else {
        common
    };

    let raw_name = root.file_name().ok_or(Error::NotARepo)?.to_string_lossy();
    let trimmed = raw_name.strip_suffix(".git").unwrap_or(&raw_name);
    let name = slug(trimmed);

    Ok(if name.is_empty() {
        "repo".to_string()
    } else {
        name
    })
}

/// Directory name of the repository, used to name branches.
fn repo_name(repo: &Path) -> Result<String, Error> {
    crate::handles::seal_std_handles();
    let abs = Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string()))
        .filter(|path| !path.as_os_str().is_empty());

    let raw_common = abs
        .or_else(|| {
            let output = Command::new("git")
                .current_dir(repo)
                .args(["rev-parse", "--git-common-dir"])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if trimmed.is_empty() {
                return None;
            }
            let rel = PathBuf::from(trimmed);
            Some(if rel.is_absolute() {
                rel
            } else {
                repo.join(rel)
            })
        })
        .ok_or(Error::NotARepo)?;

    repo_slug_from_common_dir(raw_common)
}

fn origin_head_branch(symbolic_ref: &str) -> Option<&str> {
    symbolic_ref
        .trim()
        .strip_prefix("refs/remotes/origin/")
        .filter(|branch| !branch.is_empty())
}

/// The branch a new worktree starts from.
///
/// Read from the remote's HEAD rather than assumed to be `main`: plenty of
/// repositories still use `master`, and branching a feature off the wrong base
/// is discovered at merge time.
fn default_base(repo: &Path) -> Result<String, Error> {
    if let Ok(head) = git(
        repo,
        &["symbolic-ref".into(), "refs/remotes/origin/HEAD".into()],
    ) && let Some(branch) = origin_head_branch(&head)
    {
        if branch_exists(repo, branch)? {
            return Ok(branch.to_string());
        }
        let remote = format!("origin/{branch}");
        if branch_exists(repo, &remote)? {
            return Ok(remote);
        }
    }

    for candidate in ["main", "master", "origin/main", "origin/master"] {
        if branch_exists(repo, candidate)? {
            return Ok(candidate.to_string());
        }
    }

    git(
        repo,
        &["rev-parse".into(), "--abbrev-ref".into(), "HEAD".into()],
    )
    .map(|head| head.trim().to_string())
}

fn branch_exists(repo: &Path, branch: &str) -> Result<bool, Error> {
    crate::handles::seal_std_handles();
    let full_ref = if branch.starts_with("origin/") {
        format!("refs/remotes/{branch}")
    } else {
        format!("refs/heads/{branch}")
    };
    let output = Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--verify", "--quiet", &full_ref])
        .output()?;

    Ok(output.status.success())
}

fn git(repo: &Path, args: &[String]) -> Result<String, Error> {
    crate::handles::seal_std_handles();
    let output = Command::new("git").current_dir(repo).args(args).output()?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Git {
            command: args.join(" "),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

/// Read `git worktree list --porcelain`.
///
/// Porcelain rather than the human format because the latter aligns columns
/// with spaces, and a path containing a space then cannot be recovered.
fn parse_list(raw: &str) -> Vec<Worktree> {
    let mut out = Vec::new();
    let mut current: Option<Worktree> = None;

    for line in raw.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(done) = current.take() {
                out.push(done);
            }
            current = Some(Worktree {
                path: PathBuf::from(path),
                branch: None,
                head: None,
            });
        } else if let Some(head) = line.strip_prefix("HEAD ")
            && let Some(entry) = current.as_mut()
        {
            entry.head = Some(head.to_string());
        } else if let Some(branch) = line.strip_prefix("branch ")
            && let Some(entry) = current.as_mut()
        {
            entry.branch = Some(branch.trim_start_matches("refs/heads/").to_string());
        }
    }

    out.extend(current);
    out
}

/// Lowercase, dash-separated, safe as both a branch segment and a directory.
///
/// Uncapped: a branch name is not a display string, and truncating one would
/// make two different features collide on the same branch. An empty result is
/// how `Reference::parse` recognises input with nothing usable in it.
fn slug(text: &str) -> String {
    crate::text::slug(text, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_number_is_an_issue_in_this_repo() {
        let reference = Reference::parse("#123", false).unwrap();

        assert_eq!(reference.kind, Kind::Issue);
        assert_eq!(reference.repo, None);
        assert_eq!(reference.slug, "123");
        assert_eq!(reference.name("my-repo"), "issue/my-repo-123");
    }

    /// A bare number cannot be told from a pull request without asking GitHub,
    /// so the caller says which it wanted rather than the code guessing.
    #[test]
    fn a_bare_number_can_be_forced_to_a_pull_request() {
        let reference = Reference::parse("#123", true).unwrap();

        assert_eq!(reference.kind, Kind::Pull);
        assert_eq!(reference.name("my-repo"), "pr/my-repo-123");
    }

    /// A reference naming its own repository must not be filed under the
    /// current one, or two repositories' issue 12 collide.
    #[test]
    fn an_explicit_repo_wins_over_the_current_one() {
        let reference = Reference::parse("owner/other-repo#12", false).unwrap();

        assert_eq!(reference.repo.as_deref(), Some("other-repo"));
        assert_eq!(reference.name("my-repo"), "issue/other-repo-12");
    }

    #[test]
    fn a_url_says_which_kind_it_is() {
        let issue = Reference::parse("https://github.com/owner/repo/issues/42", false).unwrap();
        assert_eq!(issue.kind, Kind::Issue);
        assert_eq!(issue.name("ignored"), "issue/repo-42");

        // A pull URL is a pull request even when nothing forced it.
        let pull = Reference::parse("https://github.com/owner/repo/pull/7", false).unwrap();
        assert_eq!(pull.kind, Kind::Pull);
        assert_eq!(pull.name("ignored"), "pr/repo-7");
    }

    #[test]
    fn a_plain_name_is_a_feature() {
        let reference = Reference::parse("Add Webhooks!", false).unwrap();

        assert_eq!(reference.kind, Kind::Feature);
        assert_eq!(reference.slug, "add-webhooks");
        assert_eq!(reference.name("my-repo"), "feat/my-repo-add-webhooks");
    }

    /// `v2` is a feature name, not the number 2: only a `#` or a URL makes a
    /// reference numeric.
    #[test]
    fn a_name_containing_digits_stays_a_feature() {
        let reference = Reference::parse("release-v2", false).unwrap();

        assert_eq!(reference.kind, Kind::Feature);
        assert_eq!(reference.slug, "release-v2");
    }

    #[test]
    fn unusable_references_are_rejected() {
        assert!(Reference::parse("", false).is_none());
        assert!(Reference::parse("   ", false).is_none());
        assert!(Reference::parse("!!!", false).is_none());
        // A URL with no issue or pull segment names no task.
        assert!(Reference::parse("https://github.com/owner/repo", false).is_none());
    }

    /// `#abc` is not a number, so it is a feature branch named `abc`, not a
    /// malformed issue reference.
    #[test]
    fn a_hash_without_digits_is_a_feature() {
        let reference = Reference::parse("feature#abc", false).unwrap();

        assert_eq!(reference.kind, Kind::Feature);
        assert_eq!(reference.slug, "feature-abc");
    }

    #[test]
    fn porcelain_output_parses_into_worktrees() {
        let raw = "worktree /repo\nHEAD abc123\nbranch refs/heads/main\n\n\
                   worktree /wt/issue/repo-12\nHEAD def456\nbranch refs/heads/issue/repo-12\n\n\
                   worktree /wt/detached\nHEAD 999\ndetached\n";

        let list = parse_list(raw);

        assert_eq!(list.len(), 3);
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        assert_eq!(list[1].path, PathBuf::from("/wt/issue/repo-12"));
        assert_eq!(list[1].branch.as_deref(), Some("issue/repo-12"));
        // A detached worktree has a HEAD and no branch; it must still be listed.
        assert_eq!(list[2].branch, None);
        assert_eq!(list[2].head.as_deref(), Some("999"));
    }

    /// A path with a space survives the porcelain format, which is why the
    /// human-readable one is not used.
    #[test]
    fn paths_with_spaces_survive() {
        let raw = "worktree /my repo/wt\nHEAD a\nbranch refs/heads/feat/x\n";

        assert_eq!(parse_list(raw)[0].path, PathBuf::from("/my repo/wt"));
    }

    #[test]
    fn empty_output_is_no_worktrees() {
        assert!(parse_list("").is_empty());
    }

    #[test]
    fn url_with_query_or_fragment_and_repo_named_issues_or_pull_parses_cleanly() {
        let with_query = Reference::parse(
            "https://github.com/owner/repo/issues/42?tab=1#issuecomment-99",
            false,
        )
        .unwrap();
        assert_eq!(with_query.kind, Kind::Issue);
        assert_eq!(with_query.name("ignored"), "issue/repo-42");

        let repo_named_issues =
            Reference::parse("https://github.com/owner/issues/pull/7#discussion", false).unwrap();
        assert_eq!(repo_named_issues.kind, Kind::Pull);
        assert_eq!(repo_named_issues.name("ignored"), "pr/issues-7");

        // Fallback when repo name slugifies to empty.
        let r = Reference {
            kind: Kind::Issue,
            repo: Some("!!!".to_string()),
            slug: "9".to_string(),
        };
        assert_eq!(r.name("fallback-repo"), "issue/fallback-repo-9");
        assert_eq!(r.name("!!!"), "issue/repo-9");
    }

    #[test]
    fn bare_repos_submodules_slashed_origin_head_and_non_repo_cleanup() {
        assert_eq!(
            repo_slug_from_common_dir(PathBuf::from("/work/my-app/.git")).unwrap(),
            "my-app"
        );
        assert_eq!(
            repo_slug_from_common_dir(PathBuf::from("/srv/repos/my-app.git")).unwrap(),
            "my-app"
        );
        assert_eq!(
            repo_slug_from_common_dir(PathBuf::from("/work/super/.git/modules/sub-mod")).unwrap(),
            "sub-mod"
        );
        assert_eq!(
            origin_head_branch("refs/remotes/origin/release/v2\n"),
            Some("release/v2")
        );

        let non_repo = std::env::temp_dir().join(format!("omh-not-a-repo-{}", std::process::id()));
        let wt_root = non_repo.join("wt-out");
        let _ = std::fs::remove_dir_all(&non_repo);
        std::fs::create_dir_all(&non_repo).unwrap();

        let reference = Reference::parse("demo-feature", false).unwrap();
        let err = create(&non_repo, &reference, &wt_root, None).unwrap_err();
        assert!(matches!(err, Error::NotARepo), "{err:?}");
        assert!(
            !wt_root.exists(),
            "failed worktree creation outside a repo must not leak directories"
        );

        let _ = std::fs::remove_dir_all(&non_repo);
    }
}
