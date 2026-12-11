//! `/api/kanban/*` — the human-facing REST surface for the kanban board.
//!
//! Exact wire shapes are pinned in `docs/kanban.md`'s "REST wire format"
//! section; this module must match that verbatim (a frontend is built
//! against it in parallel). Per that doc's "Enforcement split", this surface
//! is deliberately free-form: a human can move a ticket to any stage
//! through `PATCH`, the stage-transition graph is only enforced on the MCP
//! `move_kanban_ticket` tool.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use axum_extra::extract::WithRejection;
use serde::{Deserialize, Serialize};

use rust_note_core::frontmatter::Frontmatter;
use rust_note_core::kanban::{KanbanTicket, Priority};

use super::{build_ticket_wire, new_ticket_content, now_rfc3339, TicketWire, KANBAN_NOTE_PREFIX};
use crate::auth::session::RequireAuth;
use crate::error::{AppError, AppResult};
use crate::notes::acl;
use crate::notes::fs_store::{is_valid_note_id, note_id_to_path, slugify_note_id};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/kanban/board", get(get_board))
        .route("/api/kanban/tickets", post(create_ticket))
        .route("/api/kanban/tickets/{*id}", patch(patch_ticket))
        // Not nested under `/api/kanban/tickets/{*id}/status`: axum/matchit
        // can't route a literal subpath after a wildcard segment in the same
        // tree (same issue `crate::share` documents for `/api/notes/{*path}`)
        // — pass the ticket id in the body instead, same workaround.
        .route("/api/kanban/tickets/status", post(post_status))
}

// ---- GET /api/kanban/board ------------------------------------------------

#[derive(Debug, Serialize)]
struct SwimlaneWire {
    id: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct BoardResponse {
    swimlanes: Vec<SwimlaneWire>,
    tickets: Vec<TicketWire>,
}

async fn get_board(
    State(state): State<AppState>,
    RequireAuth(user_id): RequireAuth,
) -> AppResult<Json<BoardResponse>> {
    let swimlanes = state
        .kanban_config
        .swimlanes
        .iter()
        .map(|s| SwimlaneWire {
            id: s.id.clone(),
            name: s.name.clone(),
        })
        .collect();

    // Candidates come from `kanban_ticket_cache`, not a walk of every note in
    // the vault — see `crate::kanban::cache`'s module doc. ACL still isn't
    // cached, so each candidate (now just the actual tickets, not ~800
    // unrelated notes) still gets the same lazy-adopt + can_read gate the
    // note list/old pipeline board used.
    let cached = super::cache::candidates(&state.db, None)
        .await
        .map_err(AppError::Internal)?;
    let mut tickets = Vec::new();
    for row in cached {
        acl::adopt_if_orphaned(&state.db, &row.note_id, &user_id)
            .await
            .map_err(AppError::Internal)?;
        if !acl::can_read(&state.db, &row.note_id, &user_id)
            .await
            .map_err(AppError::Internal)?
        {
            continue;
        }
        tickets.push(super::build_ticket_wire_from_cache(
            &row,
            &state.kanban_config,
        ));
    }

    Ok(Json(BoardResponse { swimlanes, tickets }))
}

// ---- POST /api/kanban/tickets ---------------------------------------------

#[derive(Debug, Deserialize)]
struct CreateTicketRequest {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    repo: Option<String>,
    /// `low` | `medium` | `high`, case-insensitive; missing/invalid → medium.
    #[serde(default)]
    priority: Option<String>,
}

async fn create_ticket(
    State(state): State<AppState>,
    RequireAuth(user_id): RequireAuth,
    WithRejection(Json(req), _): WithRejection<Json<CreateTicketRequest>, AppError>,
) -> AppResult<Json<TicketWire>> {
    let slug = slugify_note_id(&req.title);
    if slug.is_empty() {
        return Err(AppError::BadRequest(
            "title must contain at least one alphanumeric character".to_string(),
        ));
    }
    let note_id = format!("{KANBAN_NOTE_PREFIX}{slug}");
    let priority = req
        .priority
        .as_deref()
        .map(Priority::parse)
        .unwrap_or_default();
    let content = new_ticket_content(
        &req.title,
        &req.body,
        req.repo.as_deref(),
        priority,
        "human",
    );

    // Reuses the existing create-note path (own lock, own commit, own ACL
    // registration) rather than reinventing it — see docs/kanban.md's
    // implementation guidance.
    let _ = crate::notes::routes::create_note(
        State(state.clone()),
        RequireAuth(user_id),
        WithRejection(
            Json(crate::notes::routes::CreateNoteRequest {
                id_or_title: note_id.clone(),
                content: Some(content.clone()),
            }),
            std::marker::PhantomData,
        ),
    )
    .await?;

    let fm = Frontmatter::parse(&content);
    let ticket = KanbanTicket::from_frontmatter(&note_id, &fm).ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!("freshly created ticket failed to parse"))
    })?;
    Ok(Json(build_ticket_wire(
        &ticket,
        &content,
        &state.kanban_config,
    )))
}

// ---- PATCH /api/kanban/tickets/:id -----------------------------------------

#[derive(Debug, Deserialize, Default)]
struct PatchTicketRequest {
    #[serde(default)]
    stage: Option<String>,
    #[serde(default)]
    urgent: Option<bool>,
    /// `low` | `medium` | `high`, case-insensitive; invalid → medium.
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    trigger_on_quota: Option<bool>,
    #[serde(default)]
    blocked_reason: Option<String>,
}

async fn patch_ticket(
    State(state): State<AppState>,
    RequireAuth(user_id): RequireAuth,
    Path(note_id): Path<String>,
    WithRejection(Json(patch), _): WithRejection<Json<PatchTicketRequest>, AppError>,
) -> AppResult<Json<TicketWire>> {
    if !is_valid_note_id(&note_id) {
        return Err(AppError::BadRequest("invalid note id".to_string()));
    }
    let rel_path = note_id_to_path(&note_id);

    // Hold the per-note lock across the whole read -> mutate -> write
    // sequence (see `state::NoteLocks`), same as the note PUT/DELETE routes.
    let _guard = state.note_locks.lock(&note_id).await;

    if !acl::note_exists(&state.db, &note_id)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::NotFound);
    }
    if !acl::can_write(&state.db, &note_id, &user_id)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::Forbidden);
    }

    let old = state
        .notes_repo
        .read_file(&rel_path)
        .map_err(AppError::Internal)?
        .ok_or(AppError::NotFound)?;
    let mut fm = Frontmatter::parse(&old);
    if KanbanTicket::from_frontmatter(&note_id, &fm).is_none() {
        return Err(AppError::BadRequest(format!(
            "{note_id} is not a kanban ticket"
        )));
    }

    let mut changed = false;
    if let Some(stage) = &patch.stage {
        // Reuse the same mutation `move_kanban_ticket` (MCP) uses — sets
        // `kanban_stage`, appends a `kanban_stage_history` entry, and a
        // "moved to <stage>" body line — so the audit trail exists
        // regardless of which path (human REST, AI MCP) moved the ticket.
        // No transition-graph validation here, per the "Enforcement split":
        // this is still the free-form human path.
        super::apply_move(&mut fm, stage, "human", None);
        changed = true;
    }
    if let Some(urgent) = patch.urgent {
        fm.set("kanban_urgent", if urgent { "true" } else { "false" });
        changed = true;
    }
    if let Some(priority) = &patch.priority {
        fm.set("kanban_priority", Priority::parse(priority).as_str());
        changed = true;
    }
    if let Some(trigger_on_quota) = patch.trigger_on_quota {
        fm.set(
            "kanban_trigger_on_quota",
            if trigger_on_quota { "true" } else { "false" },
        );
        changed = true;
    }
    if let Some(reason) = &patch.blocked_reason {
        fm.set("kanban_blocked_reason", reason);
        changed = true;
    }
    if changed {
        fm.set("kanban_updated_at", &now_rfc3339());
        fm.set("kanban_last_actor", "human");
    }

    let new_content = fm.render();
    let _ = crate::notes::routes::write_note(&state, &user_id, &note_id, &rel_path, &new_content)
        .await?;

    let ticket = KanbanTicket::from_frontmatter(&note_id, &fm)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("patched ticket failed to re-parse")))?;
    Ok(Json(build_ticket_wire(
        &ticket,
        &new_content,
        &state.kanban_config,
    )))
}

// ---- POST /api/kanban/tickets/status ---------------------------------------

#[derive(Debug, Deserialize)]
struct StatusRequest {
    id: String,
    text: String,
}

async fn post_status(
    State(state): State<AppState>,
    RequireAuth(user_id): RequireAuth,
    WithRejection(Json(req), _): WithRejection<Json<StatusRequest>, AppError>,
) -> AppResult<StatusCode> {
    let note_id = req.id.clone();
    if !is_valid_note_id(&note_id) {
        return Err(AppError::BadRequest("invalid note id".to_string()));
    }
    let rel_path = note_id_to_path(&note_id);

    let _guard = state.note_locks.lock(&note_id).await;

    if !acl::note_exists(&state.db, &note_id)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::NotFound);
    }
    if !acl::can_write(&state.db, &note_id, &user_id)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::Forbidden);
    }

    let old = state
        .notes_repo
        .read_file(&rel_path)
        .map_err(AppError::Internal)?
        .ok_or(AppError::NotFound)?;
    let mut fm = Frontmatter::parse(&old);
    if KanbanTicket::from_frontmatter(&note_id, &fm).is_none() {
        return Err(AppError::BadRequest(format!(
            "{note_id} is not a kanban ticket"
        )));
    }

    let now = now_rfc3339();
    super::append_status_line(&mut fm, req.text.trim(), "human", &now);
    let new_content = fm.render();
    let _ = crate::notes::routes::write_note(&state, &user_id, &note_id, &rel_path, &new_content)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::notes::repo::NotesRepo;
    use axum_extra::extract::cookie::Key;
    use std::sync::Arc;

    async fn test_state() -> (AppState, tempfile::TempDir, tempfile::TempDir) {
        let notes_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let notes_repo = NotesRepo::open_or_init(notes_dir.path().to_str().unwrap()).unwrap();
        let db = crate::db::init_pool(db_path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, created_at) \
             VALUES ('alice', 'alice@example.com', 'Alice', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await
        .unwrap();

        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/kanban.yaml"
        ))
        .unwrap();
        let kanban_config = rust_note_core::kanban::KanbanConfig::parse(&yaml).unwrap();

        let state = AppState {
            db,
            notes_repo,
            config: Arc::new(Config::from_env()),
            oidc: Default::default(),
            cookie_key: Key::generate(),
            note_locks: crate::state::NoteLocks::new(),
            rooms: crate::collab::room::RoomRegistry::new(),
            kanban_config: Arc::new(kanban_config),
        };
        (state, notes_dir, db_dir)
    }

    #[tokio::test]
    async fn create_then_board_round_trip() {
        let (state, _n, _d) = test_state().await;

        let created = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "Fix login bug".to_string(),
                    body: "Users can't log in on mobile.".to_string(),
                    repo: Some("rust_note".to_string()),
                    priority: Some("HIGH".to_string()),
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(created.id, "kanban/fix-login-bug");
        assert_eq!(created.stage, "inbox");
        assert_eq!(created.title, "Fix login bug");
        assert_eq!(created.repo.as_deref(), Some("rust_note"));
        assert_eq!(created.priority, Priority::High);
        assert!(!created.stage_description.is_empty());

        let board = get_board(State(state.clone()), RequireAuth("alice".to_string()))
            .await
            .unwrap()
            .0;
        assert_eq!(board.swimlanes.len(), 6);
        assert_eq!(board.swimlanes[0].id, "inbox");
        assert_eq!(board.tickets.len(), 1);
        assert_eq!(board.tickets[0].id, "kanban/fix-login-bug");
        // The cache-backed board path carries priority too.
        assert_eq!(board.tickets[0].priority, Priority::High);
    }

    #[tokio::test]
    async fn create_with_blank_title_is_bad_request() {
        let (state, _n, _d) = test_state().await;
        let err = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "   ".to_string(),
                    body: String::new(),
                    repo: None,
                    priority: None,
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
    }

    #[tokio::test]
    async fn priority_defaults_medium_and_invalid_degrades_to_medium() {
        let (state, _n, _d) = test_state().await;
        let created = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "Priority ticket".to_string(),
                    body: String::new(),
                    repo: None,
                    priority: None,
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(created.priority, Priority::Medium);

        let patched = patch_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            Path(created.id.clone()),
            WithRejection(
                Json(PatchTicketRequest {
                    priority: Some("nonsense".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(patched.priority, Priority::Medium);

        let patched = patch_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            Path(created.id),
            WithRejection(
                Json(PatchTicketRequest {
                    priority: Some(" High ".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(patched.priority, Priority::High);
    }

    #[tokio::test]
    async fn patch_updates_stage_and_bumps_metadata() {
        let (state, _n, _d) = test_state().await;
        let created = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "Ticket A".to_string(),
                    body: String::new(),
                    repo: None,
                    priority: None,
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;

        let patched = patch_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            Path(created.id.clone()),
            WithRejection(
                Json(PatchTicketRequest {
                    stage: Some("blocked".to_string()),
                    urgent: Some(true),
                    priority: Some("low".to_string()),
                    blocked_reason: Some("needs_human".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(patched.stage, "blocked");
        assert!(patched.urgent);
        assert_eq!(patched.priority, Priority::Low);
        assert_eq!(patched.blocked_reason.as_deref(), Some("needs_human"));
        assert_eq!(patched.last_actor.as_deref(), Some("human"));
        assert!(patched.updated_at.is_some());

        // PATCH is free-form (not graph-validated): an "illegal" jump per
        // the transition graph (blocked -> done) must still succeed here.
        let patched2 = patch_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            Path(created.id.clone()),
            WithRejection(
                Json(PatchTicketRequest {
                    stage: Some("done".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(patched2.stage, "done");

        // Regression: the REST PATCH path must append `kanban_stage_history`
        // the same way `move_kanban_ticket` (MCP) does — not just bump
        // `kanban_updated_at`/`kanban_last_actor` — so a human drag-and-drop
        // move in the web UI leaves the same audit trail an AI-driven move
        // would. (Caught by manually walking the whole lifecycle through the
        // real REST API before this fix: `kanban_stage_history` was silently
        // never written by PATCH.)
        let rel_path = crate::notes::fs_store::note_id_to_path(&created.id);
        let content = state.notes_repo.read_file(&rel_path).unwrap().unwrap();
        let fm = rust_note_core::frontmatter::Frontmatter::parse(&content);
        let history = fm.get("kanban_stage_history").unwrap();
        assert!(
            history.contains("blocked@human@") && history.contains("done@human@"),
            "expected both stage moves in history, got: {history}"
        );
    }

    #[tokio::test]
    async fn patch_on_non_ticket_note_is_bad_request() {
        let (state, _n, _d) = test_state().await;
        crate::notes::routes::create_note(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(crate::notes::routes::CreateNoteRequest {
                    id_or_title: "plain-note".to_string(),
                    content: Some("# Plain\nnot a ticket".to_string()),
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap();

        let err = patch_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            Path("plain-note".to_string()),
            WithRejection(
                Json(PatchTicketRequest {
                    stage: Some("doing".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
    }

    #[tokio::test]
    async fn patch_requires_write_access() {
        let (state, _n, _d) = test_state().await;
        sqlx::query(
            "INSERT INTO users (id, email, display_name, created_at) \
             VALUES ('bob', 'bob@example.com', 'Bob', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.db)
        .await
        .unwrap();

        let created = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "Private ticket".to_string(),
                    body: String::new(),
                    repo: None,
                    priority: None,
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;

        let err = patch_ticket(
            State(state.clone()),
            RequireAuth("bob".to_string()),
            Path(created.id),
            WithRejection(
                Json(PatchTicketRequest {
                    stage: Some("doing".to_string()),
                    ..Default::default()
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::Forbidden));
    }

    #[tokio::test]
    async fn post_status_appends_line_and_returns_no_content() {
        let (state, _n, _d) = test_state().await;
        let created = create_ticket(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(CreateTicketRequest {
                    title: "Ticket B".to_string(),
                    body: String::new(),
                    repo: None,
                    priority: None,
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap()
        .0;

        let status = post_status(
            State(state.clone()),
            RequireAuth("alice".to_string()),
            WithRejection(
                Json(StatusRequest {
                    id: created.id.clone(),
                    text: "made progress".to_string(),
                }),
                std::marker::PhantomData,
            ),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);

        let board = get_board(State(state.clone()), RequireAuth("alice".to_string()))
            .await
            .unwrap()
            .0;
        let ticket = board.tickets.iter().find(|t| t.id == created.id).unwrap();
        // The status line landed in the body, not reflected on the wire
        // ticket struct itself (which has no body field) — assert via a
        // direct read instead.
        let content = state
            .notes_repo
            .read_file(&crate::notes::fs_store::note_id_to_path(&created.id))
            .unwrap()
            .unwrap();
        assert!(content.contains("made progress"));
        assert_eq!(ticket.last_actor.as_deref(), Some("human"));
    }
}
