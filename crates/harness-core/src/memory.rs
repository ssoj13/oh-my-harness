//! Project memory store (`.omh/memory.db`) and read-only federation bridge to
//! `filesystem-mcp-rs` (`~/.filesystem-mcp-rs/memory2.db`).
//!
//! Both `oh-my-harness` and `filesystem-mcp-rs` store typed records through
//! [`mem_rs`], but under different default scopes:
//!
//! - `oh-my-harness` writes project-local records to `<state_dir>/memory.db`
//!   under `tenant_id = "local"`, `app_id = "oh-my-harness"`, and canonical
//!   project path `workspace_id`.
//! - `filesystem-mcp-rs` writes machine-wide records to
//!   `$FS_MCP_MEMORY_DB` (default `~/.filesystem-mcp-rs/memory2.db`) under
//!   `tenant_id = "default"`, `app_id = "default"`, and `workspace_id` equal to
//!   either the repository basename (e.g. `"oh-my-harness"`) or the checkout
//!   path.
//!
//! [`federated_search`] bridges the two without cross-process write contention:
//! writes from `omh` always go to `<state_dir>/memory.db`, while reads
//! (`SessionStart`, `PreCompact`, and `memory_search`) query `<state_dir>/memory.db`
//! plus matching workspace scopes from `filesystem-mcp-rs`'s SQLite store when
//! that file exists on disk, deduplicating and extracting readable text even
//! when external records stored structured JSON in `content_json` with no
//! `summary_text`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mem_rs::{
    ActorContext, ActorType, MemoryAccessMode, MemoryItem, MemoryItemType, ScopeRef, SearchRequest,
    SqliteMemoryStore, Visibility,
};
use serde_json::Value;

/// Identifies this plugin as the writer of a record.
const ACTOR_ID: &str = "oh-my-harness";
const APP_ID: &str = "oh-my-harness";
/// Single-tenant: the concept exists in the store, not in a local plugin.
const TENANT_ID: &str = "local";

/// Default tenant and app identifiers used by `filesystem-mcp-rs` `mem_put`.
const FS_MCP_TENANT_ID: &str = "default";
const FS_MCP_APP_ID: &str = "default";

const MAX_FALLBACK_CONTENT_CHARS: usize = 800;

/// Parameters for [`federated_search`].
#[derive(Debug, Clone)]
pub struct FederatedQuery<'a> {
    /// Workspace checkout directory.
    pub project: &'a Path,
    /// Project `.omh/` state directory.
    pub state_dir: &'a Path,
    /// Optional explicit external `filesystem-mcp-rs` SQLite path (`None` = skip external bridge).
    pub external_db: Option<&'a Path>,
    /// Optional session identifier for session-scoped local records.
    pub session_id: Option<&'a str>,
    /// FTS / substring search query (`""` lists most-recent items).
    pub query: &'a str,
    /// Optional item-type filter.
    pub item_types: Vec<MemoryItemType>,
    /// Optional tag filter.
    pub tags: Vec<String>,
    /// Optional visibility filter (`Vec::new()` searches default visibilities).
    pub visibility: Vec<Visibility>,
    /// Maximum number of merged hits to return.
    pub limit: usize,
}

/// One memory hit returned by [`federated_search`], tagged with the store it came from.
#[derive(Debug, Clone)]
pub struct FederatedMemoryItem {
    /// Underlying `mem-rs` record.
    pub item: MemoryItem,
    /// `"omh"` for `.omh/memory.db` or `"filesystem-mcp"` for `memory2.db`.
    pub source: &'static str,
    /// Human-readable summary derived from `summary_text` or `content_json`.
    pub text: String,
}

/// Database holding this project's own memory, beside its other state.
pub fn database(state_dir: &Path) -> PathBuf {
    state_dir.join("memory.db")
}

/// Resolve `filesystem-mcp-rs`'s global SQLite memory path (`$FS_MCP_MEMORY_DB`,
/// `$FS_MCP_STATE_DIR/memory2.db`, or `~/.filesystem-mcp-rs/memory2.db`).
pub fn external_fs_mcp_database_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("FS_MCP_MEMORY_DB") {
        let trimmed = explicit.to_string_lossy();
        if !trimmed.trim().is_empty() {
            return Some(PathBuf::from(trimmed.trim()));
        }
    }
    if let Some(state_root) = std::env::var_os("FS_MCP_STATE_DIR") {
        let trimmed = state_root.to_string_lossy();
        if !trimmed.trim().is_empty() {
            return Some(PathBuf::from(trimmed.trim()).join("memory2.db"));
        }
    }
    std::env::home_dir().map(|home| home.join(".filesystem-mcp-rs").join("memory2.db"))
}

/// Open the project's local memory database, creating it on first write.
///
/// `EnforceVisibility` ensures a session-scoped record stays in its session
/// instead of leaking into every later one.
pub fn open(state_dir: &Path) -> anyhow::Result<SqliteMemoryStore> {
    std::fs::create_dir_all(state_dir)?;
    SqliteMemoryStore::new(database(state_dir), MemoryAccessMode::EnforceVisibility)
}

/// Open an existing SQLite memory file without creating parent directories or
/// touching missing files.
pub fn open_existing(db_path: &Path) -> Option<anyhow::Result<SqliteMemoryStore>> {
    db_path
        .is_file()
        .then(|| SqliteMemoryStore::new(db_path.to_path_buf(), MemoryAccessMode::EnforceVisibility))
}

/// Scope for records belonging to `project`, optionally to one session.
///
/// The workspace is the project's own path, so two checkouts of the same
/// repository keep their local memories apart.
pub fn scope(project: &Path, session_id: Option<&str>) -> ScopeRef {
    let resolved = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut workspace_id = crate::text::slash(&resolved);
    if workspace_id.len() > 1 {
        workspace_id = workspace_id.trim_end_matches('/').to_string();
    }
    if cfg!(windows) {
        workspace_id = workspace_id.to_lowercase();
    }

    ScopeRef {
        tenant_id: TENANT_ID.to_string(),
        app_id: APP_ID.to_string(),
        workspace_id,
        topic_id: None,
        session_id: session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        run_id: None,
    }
}

/// Candidate `filesystem-mcp-rs` (`tenant="default"`, `app="default"`) scopes
/// matching `project` by canonical path or repository directory basename.
pub fn external_fs_mcp_scopes(project: &Path) -> Vec<ScopeRef> {
    let resolved = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut raw_slash = crate::text::slash(&resolved);
    if raw_slash.len() > 1 {
        raw_slash = raw_slash.trim_end_matches('/').to_string();
    }

    let mut workspace_ids = Vec::new();
    let mut push_unique = |candidate: String| {
        let trimmed = candidate.trim().to_string();
        if !trimmed.is_empty() && !workspace_ids.contains(&trimmed) {
            workspace_ids.push(trimmed);
        }
    };

    push_unique(raw_slash.clone());
    push_unique(raw_slash.to_lowercase());
    if cfg!(windows) {
        let win_back = raw_slash.replace('/', "\\");
        push_unique(win_back.clone());
        push_unique(win_back.to_lowercase());
    }

    if let Some(name) = resolved
        .file_name()
        .or_else(|| project.file_name())
        .and_then(|n| n.to_str())
    {
        push_unique(name.to_string());
        push_unique(name.to_lowercase());
    }

    workspace_ids
        .into_iter()
        .map(|workspace_id| ScopeRef {
            tenant_id: FS_MCP_TENANT_ID.to_string(),
            app_id: FS_MCP_APP_ID.to_string(),
            workspace_id,
            topic_id: None,
            session_id: None,
            run_id: None,
        })
        .collect()
}

/// Actor context for records this plugin writes or reads.
pub fn actor() -> ActorContext {
    ActorContext {
        actor_id: ACTOR_ID.to_string(),
        actor_type: ActorType::Agent,
        tenant_user_id: None,
        host_user: None,
        environment: None,
        impersonated_user_id: None,
    }
}

/// Extract clean human-readable summary text from a [`MemoryItem`].
///
/// Prefers `summary_text` when non-empty; otherwise extracts `"text"` or
/// `"decision"` / `"context"` from `content_json` so records written via
/// `filesystem-mcp-rs` `mem_put` without `summaryText` never render blank.
pub fn display_text(item: &MemoryItem) -> String {
    display_text_from_parts(item.summary_text.as_deref(), &item.content_json)
}

fn display_text_from_parts(summary_text: Option<&str>, content_json: &Value) -> String {
    if let Some(summary) = summary_text {
        let trimmed = summary.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    let extracted = match content_json {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Object(map) => {
            let text_field = map
                .get("text")
                .or_else(|| map.get("Text"))
                .and_then(Value::as_str);
            let decision_field = map
                .get("decision")
                .or_else(|| map.get("Decision"))
                .and_then(Value::as_str);
            let context_field = map
                .get("context")
                .or_else(|| map.get("Context"))
                .and_then(Value::as_str);

            if let Some(text) = text_field
                && !text.trim().is_empty()
            {
                text.trim().to_string()
            } else if let Some(decision) = decision_field
                && !decision.trim().is_empty()
            {
                match context_field {
                    Some(ctx) if !ctx.trim().is_empty() => {
                        format!("{} — {}", ctx.trim(), decision.trim())
                    }
                    _ => decision.trim().to_string(),
                }
            } else {
                serde_json::to_string(content_json).unwrap_or_default()
            }
        }
        other => other.to_string(),
    };

    match extracted.char_indices().nth(MAX_FALLBACK_CONTENT_CHARS) {
        Some((byte_idx, _)) => format!("{}...", &extracted[..byte_idx]),
        None => extracted,
    }
}

/// Deduplicate federated hits, sorting by timestamp when `sort_by_recency` is
/// `true` (empty browse query) and preserving FTS relevance order otherwise.
pub fn merge_and_dedupe_items(
    raw_hits: Vec<(&'static str, MemoryItem)>,
    limit: usize,
    sort_by_recency: bool,
) -> Vec<FederatedMemoryItem> {
    if limit == 0 || raw_hits.is_empty() {
        return Vec::new();
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_fingerprints = BTreeSet::new();
    let mut merged = Vec::with_capacity(raw_hits.len());

    for (source, item) in raw_hits {
        if !seen_ids.insert(item.id) {
            continue;
        }
        let text = display_text(&item);
        let fp = format!(
            "{}\u{1f}{}\u{1f}{}",
            item.item_type.as_str(),
            item.title
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            text.to_lowercase()
        );
        if !seen_fingerprints.insert(fp) {
            continue;
        }
        merged.push(FederatedMemoryItem { item, source, text });
    }

    if sort_by_recency {
        merged.sort_by(|a, b| {
            let a_ts = a
                .item
                .updated_at
                .as_deref()
                .or(a.item.created_at.as_deref())
                .unwrap_or("");
            let b_ts = b
                .item
                .updated_at
                .as_deref()
                .or(b.item.created_at.as_deref())
                .unwrap_or("");
            b_ts.cmp(a_ts)
        });
    }
    merged.truncate(limit);
    merged
}

/// Search `.omh/memory.db` and (read-only, when present) `filesystem-mcp-rs`'s
/// `memory2.db` for records belonging to `req.project`.
///
/// Never creates `.omh/` or either database file when absent.
pub async fn federated_search(req: FederatedQuery<'_>) -> anyhow::Result<Vec<FederatedMemoryItem>> {
    if req.limit == 0 {
        return Ok(Vec::new());
    }

    let local_db = database(req.state_dir);
    let mut collected: Vec<(&'static str, MemoryItem)> = Vec::new();

    if let Some(store_res) = open_existing(&local_db) {
        let store = store_res?;
        let resp = store
            .search(SearchRequest {
                scope: scope(req.project, req.session_id),
                actor: actor(),
                query: req.query.to_string(),
                item_types: req.item_types.clone(),
                tags: req.tags.clone(),
                visibility: req.visibility.clone(),
                limit: req.limit,
            })
            .await?;
        collected.extend(resp.items.into_iter().map(|item| ("omh", item)));
    }

    // External filesystem-mcp-rs bridge: strictly read-only, non-fatal if absent
    // or busy, and restricted exclusively to `Visibility::Workspace` so records at
    // `App` / `Tenant` / `PublicRead` under shared `default` tenant/app never leak
    // across unrelated repositories.
    if let Some(ext_db) = req.external_db
        && ext_db != local_db
        && let Some(Ok(ext_store)) = open_existing(ext_db)
    {
        let wants_workspace =
            req.visibility.is_empty() || req.visibility.contains(&Visibility::Workspace);

        if wants_workspace {
            for ext_scope in external_fs_mcp_scopes(req.project) {
                if let Ok(resp) = ext_store
                    .search(SearchRequest {
                        scope: ext_scope,
                        actor: actor(),
                        query: req.query.to_string(),
                        item_types: req.item_types.clone(),
                        tags: req.tags.clone(),
                        visibility: vec![Visibility::Workspace],
                        limit: req.limit,
                    })
                    .await
                {
                    collected.extend(resp.items.into_iter().map(|item| ("filesystem-mcp", item)));
                }
            }
        }
    }

    Ok(merge_and_dedupe_items(
        collected,
        req.limit,
        req.query.trim().is_empty(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two checkouts of one repository are different working contexts and must
    /// not share a local workspace id.
    #[test]
    fn workspace_is_the_project_path() {
        let a = scope(Path::new("C:/src/one"), None);
        let b = scope(Path::new("C:/src/two"), None);

        assert_ne!(a.workspace_id, b.workspace_id);
        assert_eq!(
            a.workspace_id,
            if cfg!(windows) {
                "c:/src/one"
            } else {
                "C:/src/one"
            }
        );
        assert!(a.session_id.is_none());
        assert_eq!(
            scope(Path::new("C:/src/one"), Some("s1"))
                .session_id
                .as_deref(),
            Some("s1")
        );
    }

    #[test]
    fn workspace_id_is_invariant_to_separators_trailing_slashes_and_verbatim_prefix() {
        let base = scope(Path::new("C:/src/one"), None).workspace_id;
        assert_eq!(scope(Path::new(r"C:\src\one"), None).workspace_id, base);
        assert_eq!(scope(Path::new("C:/src/one/"), None).workspace_id, base);
        assert_eq!(scope(Path::new(r"\\?\C:\src\one"), None).workspace_id, base);
        if cfg!(windows) {
            assert_eq!(scope(Path::new(r"c:\SRC\One"), None).workspace_id, base);
        }
    }

    #[test]
    fn external_scopes_cover_both_path_and_repo_basename() {
        let scopes = external_fs_mcp_scopes(Path::new("C:/Projects/oh-my-harness"));
        let ids: Vec<&str> = scopes.iter().map(|s| s.workspace_id.as_str()).collect();
        assert!(ids.contains(&"oh-my-harness"));
        assert!(
            ids.iter()
                .any(|id| id.eq_ignore_ascii_case("c:/projects/oh-my-harness"))
        );
        assert!(
            scopes
                .iter()
                .all(|s| s.tenant_id == "default" && s.app_id == "default")
        );
    }

    #[test]
    fn display_text_extracts_structured_decision_when_summary_is_absent() {
        let structured = json!({
            "context": "Antigravity PreToolUse",
            "decision": "Emit {\"decision\":\"allow\"}"
        });
        assert_eq!(
            display_text_from_parts(None, &structured),
            "Antigravity PreToolUse — Emit {\"decision\":\"allow\"}"
        );
        assert_eq!(
            display_text_from_parts(Some("  explicit summary  "), &structured),
            "explicit summary"
        );
        assert_eq!(
            display_text_from_parts(None, &json!("plain fact")),
            "plain fact"
        );
    }

    #[test]
    fn database_sits_beside_the_other_state() {
        assert!(database(Path::new("/p/.omh")).ends_with("memory.db"));
    }
}
