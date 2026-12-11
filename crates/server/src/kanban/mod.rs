//! Kanban board: shared logic between the REST surface ([`routes`]) and the
//! MCP tool handlers (`crate::mcp::server`) — the ticket wire shape,
//! frontmatter mutation helpers, and the `kanban/` note-id prefix used by
//! ticket creation (explicit REST/MCP create, and the `#aitodo`
//! quick-capture hook in [`aitodo`] / `notes::routes`). See `docs/kanban.md`
//! for the full data contract this module implements.

pub mod aitodo;
pub mod cache;
pub mod routes;
pub mod scheduler;

use rust_note_core::frontmatter::Frontmatter;
use rust_note_core::kanban::{Actor, KanbanConfig, KanbanTicket, Priority};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::{AppError, AppResult};
use crate::notes::fs_store::{is_valid_note_id, note_id_to_path};
use crate::notes::metadata::extract_title;
use crate::state::AppState;

/// Note-id prefix every ticket created via an explicit create path (REST
/// `POST /api/kanban/tickets`, MCP `create_kanban_ticket`, and the
/// `#aitodo` quick-capture hook, see [`aitodo`]) lives under — mirrors the
/// removed pipeline tracker's `pipeline/` convention. A ticket promoted from
/// an *existing* note elsewhere in the vault (by hand-adding `kanban_stage`
/// frontmatter) is of course not under this prefix at all.
pub const KANBAN_NOTE_PREFIX: &str = "kanban/";

/// The current instant as RFC3339, used for every `kanban_updated_at` /
/// `kanban_stage_history` timestamp this module writes.
pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Which [`Actor`] a caller's user id maps to for transition-graph checks:
/// the stubbed AI-worker identity is [`Actor::Ai`]; every other
/// authenticated user (human OAuth login, REST session/device token) is
/// [`Actor::Human`].
pub fn actor_for(user_id: &str) -> Actor {
    if user_id == crate::config::KANBAN_AI_WORKER_USER_ID {
        Actor::Ai
    } else {
        Actor::Human
    }
}

/// `Actor` rendered as the lowercase string stored in `kanban_last_actor` /
/// `kanban_stage_history`.
pub fn actor_str(actor: Actor) -> &'static str {
    match actor {
        Actor::Human => "human",
        Actor::Ai => "ai",
    }
}

/// The wire shape for one ticket — shared by the REST board/create/patch
/// responses (`docs/kanban.md`'s "REST wire format") and the MCP
/// `list_kanban_tickets`/`read_kanban_ticket` tools.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TicketWire {
    pub id: String,
    pub title: String,
    pub stage: String,
    pub repo: Option<String>,
    pub blocked_reason: Option<String>,
    pub urgent: bool,
    pub priority: Priority,
    pub trigger_on_quota: bool,
    pub last_actor: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub updated_at: Option<OffsetDateTime>,
    pub stage_description: String,
}

/// Build the wire representation of `ticket`: resolves the display title
/// fallback (heading / id, same as [`extract_title`]) and renders the
/// ticket's current swimlane description against its own fields.
pub fn build_ticket_wire(
    ticket: &KanbanTicket,
    content: &str,
    config: &KanbanConfig,
) -> TicketWire {
    let title = ticket
        .title
        .clone()
        .unwrap_or_else(|| extract_title(&ticket.id, content));
    TicketWire {
        id: ticket.id.clone(),
        title,
        stage: ticket.stage.clone(),
        repo: ticket.repo.clone(),
        blocked_reason: ticket.blocked_reason.clone(),
        urgent: ticket.urgent,
        priority: ticket.priority,
        trigger_on_quota: ticket.trigger_on_quota,
        last_actor: ticket.last_actor.clone(),
        updated_at: ticket.updated_at,
        stage_description: ticket.render_stage_description(config).unwrap_or_default(),
    }
}

/// Build the wire representation of a cached ticket row — the fast path
/// used by `get_board`/`list_kanban_tickets`, which don't read the note body
/// off disk at all (see `cache`'s module doc: the cache already carries a
/// display-resolved title). Renders the stage description the same way
/// [`build_ticket_wire`] does, just against the cache's fields instead of a
/// freshly parsed [`KanbanTicket`].
pub fn build_ticket_wire_from_cache(
    cached: &cache::CachedTicket,
    config: &KanbanConfig,
) -> TicketWire {
    use std::collections::HashMap;

    let urgent_str = cached.urgent.to_string();
    let trigger_str = cached.trigger_on_quota.to_string();
    let priority = Priority::parse(&cached.priority);
    let stage_description = config
        .swimlane(&cached.stage)
        .map(|lane| {
            let mut vars: HashMap<&str, &str> = HashMap::new();
            vars.insert("id", &cached.note_id);
            vars.insert("stage", &cached.stage);
            vars.insert("title", &cached.title);
            vars.insert("urgent", &urgent_str);
            vars.insert("priority", priority.as_str());
            vars.insert("trigger_on_quota", &trigger_str);
            if let Some(repo) = &cached.repo {
                vars.insert("repo", repo);
            }
            if let Some(reason) = &cached.blocked_reason {
                vars.insert("blocked_reason", reason);
            }
            rust_note_core::kanban::render_description(&lane.description, &vars)
        })
        .unwrap_or_default();

    TicketWire {
        id: cached.note_id.clone(),
        title: cached.title.clone(),
        stage: cached.stage.clone(),
        repo: cached.repo.clone(),
        blocked_reason: cached.blocked_reason.clone(),
        urgent: cached.urgent,
        priority,
        trigger_on_quota: cached.trigger_on_quota,
        last_actor: cached.last_actor.clone(),
        updated_at: cached
            .updated_at
            .as_deref()
            .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok()),
        stage_description,
    }
}

/// Load `note_id`'s content and parse it as a kanban ticket.
///
/// Does **not** perform ACL — mirrors
/// [`crate::collab::write::edit_note_through_room`]'s contract; callers are
/// responsible for authorizing first. `NotFound` if the note doesn't exist
/// on disk; `BadRequest` if it exists but carries no (valid) `kanban_stage`
/// frontmatter.
pub async fn load_ticket(
    state: &AppState,
    note_id: &str,
) -> AppResult<(KanbanTicket, String, Frontmatter)> {
    if !is_valid_note_id(note_id) {
        return Err(AppError::BadRequest("invalid note id".to_string()));
    }
    let rel_path = note_id_to_path(note_id);
    let content = state
        .notes_repo
        .read_file(&rel_path)
        .map_err(AppError::Internal)?
        .ok_or(AppError::NotFound)?;
    let fm = Frontmatter::parse(&content);
    let ticket = KanbanTicket::from_frontmatter(note_id, &fm).ok_or_else(|| {
        AppError::BadRequest(format!(
            "{note_id} is not a kanban ticket (no kanban_stage frontmatter)"
        ))
    })?;
    Ok((ticket, content, fm))
}

/// Append a short dated status line to the ticket body and bump
/// `kanban_updated_at`/`kanban_last_actor`. Shared by `append_kanban_status`
/// and [`apply_move`] (which also appends a transition note).
pub fn append_status_line(fm: &mut Frontmatter, text: &str, actor: &str, now: &str) {
    let date = now.get(0..10).unwrap_or(now);
    if !fm.body.is_empty() && !fm.body.ends_with('\n') {
        fm.body.push('\n');
    }
    fm.body.push_str(&format!("- {date}: {text}\n"));
    fm.set("kanban_updated_at", now);
    fm.set("kanban_last_actor", actor);
}

/// Append a `"<to_stage>@<actor>@<rfc3339>"` entry to `kanban_stage_history`.
pub fn append_stage_history(fm: &mut Frontmatter, to_stage: &str, actor: &str, now: &str) {
    let entry = format!("{to_stage}@{actor}@{now}");
    let existing = fm
        .get("kanban_stage_history")
        .unwrap_or("")
        .trim()
        .to_string();
    let new_value = if existing.is_empty() {
        entry
    } else {
        format!("{existing}, {entry}")
    };
    fm.set("kanban_stage_history", &new_value);
}

/// Mutate a ticket for a stage move: sets `kanban_stage`, bumps
/// `kanban_updated_at`/`kanban_last_actor`, appends a `kanban_stage_history`
/// entry, and appends a short dated "moved to <stage>" body line.
///
/// Does **not** validate the transition itself — the MCP `move_kanban_ticket`
/// tool checks the transition graph before calling this; the REST `PATCH`
/// path is deliberately free-form (see `docs/kanban.md`'s "Enforcement
/// split") and never validates at all.
pub fn apply_move(fm: &mut Frontmatter, to_stage: &str, actor: &str, note: Option<&str>) {
    let now = now_rfc3339();
    fm.set("kanban_stage", to_stage);
    append_stage_history(fm, to_stage, actor, &now);
    let line = match note.map(str::trim) {
        Some(n) if !n.is_empty() => format!("moved to {to_stage}: {n}"),
        _ => format!("moved to {to_stage}"),
    };
    append_status_line(fm, &line, actor, &now);
}

/// Content for a freshly-created ticket note: `kanban_stage: inbox`
/// frontmatter (plus `kanban_title`/`kanban_repo` when given, and
/// `kanban_priority` when non-default) and a `# <title>` heading followed by
/// `body`.
pub fn new_ticket_content(
    title: &str,
    body: &str,
    repo: Option<&str>,
    priority: Priority,
    actor: &str,
) -> String {
    let mut fm = Frontmatter {
        fields: Vec::new(),
        raw_extra: Vec::new(),
        body: String::new(),
    };
    let title = title.trim();
    fm.set("kanban_stage", "inbox");
    if !title.is_empty() {
        fm.set("kanban_title", title);
    }
    if let Some(repo) = repo.map(str::trim).filter(|r| !r.is_empty()) {
        fm.set("kanban_repo", repo);
    }
    if priority != Priority::Medium {
        fm.set("kanban_priority", priority.as_str());
    }
    fm.set("kanban_last_actor", actor);
    fm.set("kanban_updated_at", &now_rfc3339());

    let heading = if title.is_empty() {
        String::new()
    } else {
        format!("# {title}\n\n")
    };
    fm.body = format!("{heading}{body}");
    if !fm.body.ends_with('\n') {
        fm.body.push('\n');
    }
    fm.render()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actor_for_recognizes_ai_worker_id() {
        assert_eq!(
            actor_for(crate::config::KANBAN_AI_WORKER_USER_ID),
            Actor::Ai
        );
        assert_eq!(actor_for("alice"), Actor::Human);
    }

    #[test]
    fn new_ticket_content_round_trips_as_a_ticket() {
        let content = new_ticket_content(
            "Fix login bug",
            "Something is broken.",
            Some("rust_note"),
            Priority::High,
            "human",
        );
        let fm = Frontmatter::parse(&content);
        let ticket =
            KanbanTicket::from_frontmatter("kanban/fix-login-bug", &fm).expect("is a ticket");
        assert_eq!(ticket.stage, "inbox");
        assert_eq!(ticket.title.as_deref(), Some("Fix login bug"));
        assert_eq!(ticket.repo.as_deref(), Some("rust_note"));
        assert_eq!(ticket.priority, Priority::High);
        assert_eq!(ticket.last_actor.as_deref(), Some("human"));
        assert!(content.contains("# Fix login bug"));
        assert!(content.contains("Something is broken."));
    }

    #[test]
    fn new_ticket_content_without_title_or_repo() {
        let content = new_ticket_content("", "just a body", None, Priority::Medium, "ai");
        let fm = Frontmatter::parse(&content);
        let ticket = KanbanTicket::from_frontmatter("kanban/x", &fm).unwrap();
        assert!(ticket.title.is_none());
        assert!(ticket.repo.is_none());
        // Default priority stays implicit (no frontmatter key), like the
        // default-false urgent flag.
        assert!(fm.get("kanban_priority").is_none());
        assert_eq!(ticket.priority, Priority::Medium);
        assert!(!content.starts_with("# "));
    }

    #[test]
    fn apply_move_sets_stage_history_and_body_line() {
        let mut fm = Frontmatter::parse("---\nkanban_stage: inbox\n---\nbody\n");
        apply_move(&mut fm, "planning", "ai", Some("scoped it out"));
        assert_eq!(fm.get("kanban_stage"), Some("planning"));
        assert_eq!(fm.get("kanban_last_actor"), Some("ai"));
        let history = fm.get("kanban_stage_history").unwrap();
        assert!(history.starts_with("planning@ai@"), "{history:?}");
        assert!(fm.body.contains("moved to planning: scoped it out"));
    }

    #[test]
    fn apply_move_appends_to_existing_history() {
        let mut fm = Frontmatter::parse(
            "---\nkanban_stage: planning\nkanban_stage_history: \"inbox@human@2026-12-01T09:00:00Z\"\n---\n",
        );
        apply_move(&mut fm, "doing", "human", None);
        let history = fm.get("kanban_stage_history").unwrap();
        assert!(history.starts_with("inbox@human@2026-12-01T09:00:00Z, doing@human@"));
    }

    #[test]
    fn append_status_line_bumps_metadata_and_preserves_body() {
        let mut fm = Frontmatter::parse("---\nkanban_stage: doing\n---\nexisting body\n");
        append_status_line(&mut fm, "made progress", "ai", "2026-12-05T10:00:00Z");
        assert!(fm.body.contains("existing body"));
        assert!(fm.body.contains("- 2026-12-05: made progress"));
        assert_eq!(fm.get("kanban_updated_at"), Some("2026-12-05T10:00:00Z"));
        assert_eq!(fm.get("kanban_last_actor"), Some("ai"));
    }

    #[tokio::test]
    async fn load_ticket_errors_distinguish_missing_from_not_a_ticket() {
        let notes_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let notes_repo =
            crate::notes::repo::NotesRepo::open_or_init(notes_dir.path().to_str().unwrap())
                .unwrap();
        let db = crate::db::init_pool(db_path.to_str().unwrap())
            .await
            .unwrap();
        let state = AppState {
            db,
            notes_repo: notes_repo.clone(),
            config: std::sync::Arc::new(crate::config::Config::from_env()),
            oidc: Default::default(),
            cookie_key: axum_extra::extract::cookie::Key::generate(),
            note_locks: crate::state::NoteLocks::new(),
            rooms: crate::collab::room::RoomRegistry::new(),
            kanban_config: std::sync::Arc::new(KanbanConfig::default()),
        };

        let missing = load_ticket(&state, "kanban/nope").await.unwrap_err();
        assert!(matches!(missing, AppError::NotFound));

        notes_repo
            .write_and_commit("not-a-ticket.md", "# Hello\nbody", "a", "a@e", "seed")
            .await
            .unwrap();
        let not_ticket = load_ticket(&state, "not-a-ticket").await.unwrap_err();
        assert!(matches!(not_ticket, AppError::BadRequest(_)));
    }
}
