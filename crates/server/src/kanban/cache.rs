//! `kanban_ticket_cache` — a derived index of which notes are kanban
//! tickets, so board reads don't have to walk and frontmatter-parse every
//! note in the vault just to find the handful that qualify.
//!
//! Three write paths keep it current, all converging on [`sync_note`] /
//! [`remove_note`] / [`rebuild_full`]:
//! - [`sync_note`] is called from the shared `write_note` chokepoint
//!   (`crate::notes::routes`) on every note write (PUT, POST create, kanban
//!   REST routes, `#aitodo` capture) — covers a plain note edit
//!   promoting/demoting itself to/from a ticket, not just the kanban-
//!   specific routes.
//! - [`remove_note`] is called from `delete_note`.
//! - [`rebuild_full`] walks the whole vault and replaces the table
//!   contents; run once at boot and once daily (`crate::kanban::scheduler`)
//!   as a drift safety net against out-of-band edits (git pull, Syncthing,
//!   a bug) the incremental hooks can't see.
//!
//! ACL is deliberately NOT cached — see this table's migration comment.

use rust_note_core::frontmatter::Frontmatter;
use rust_note_core::kanban::KanbanTicket;
use sqlx::SqlitePool;

use crate::notes::fs_store::{is_valid_note_id, path_to_note_id};
use crate::notes::metadata::extract_title;
use crate::state::AppState;

/// One cached ticket row, already display-resolved (no note body needed at
/// read time).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CachedTicket {
    pub note_id: String,
    pub stage: String,
    pub title: String,
    pub repo: Option<String>,
    pub blocked_reason: Option<String>,
    pub urgent: bool,
    pub priority: String,
    pub trigger_on_quota: bool,
    pub last_actor: Option<String>,
    pub updated_at: Option<String>,
}

fn resolved_title(ticket: &KanbanTicket, content: &str) -> String {
    ticket
        .title
        .clone()
        .unwrap_or_else(|| extract_title(&ticket.id, content))
}

/// Re-derive `note_id`'s cache row from its just-written `content`: upserts
/// if it's (still) a ticket, removes the row if it no longer is (frontmatter
/// edited to drop `kanban_stage`, or never was one — a no-op delete either
/// way).
pub async fn sync_note(db: &SqlitePool, note_id: &str, content: &str) -> anyhow::Result<()> {
    let fm = Frontmatter::parse(content);
    match KanbanTicket::from_frontmatter(note_id, &fm) {
        Some(ticket) => {
            let title = resolved_title(&ticket, content);
            sqlx::query(
                "INSERT INTO kanban_ticket_cache \
                 (note_id, stage, title, repo, blocked_reason, urgent, priority, trigger_on_quota, last_actor, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(note_id) DO UPDATE SET \
                 stage = excluded.stage, title = excluded.title, repo = excluded.repo, \
                 blocked_reason = excluded.blocked_reason, urgent = excluded.urgent, \
                 priority = excluded.priority, trigger_on_quota = excluded.trigger_on_quota, \
                 last_actor = excluded.last_actor, updated_at = excluded.updated_at",
            )
            .bind(&ticket.id)
            .bind(&ticket.stage)
            .bind(&title)
            .bind(&ticket.repo)
            .bind(&ticket.blocked_reason)
            .bind(ticket.urgent)
            .bind(ticket.priority.as_str())
            .bind(ticket.trigger_on_quota)
            .bind(&ticket.last_actor)
            .bind(ticket.updated_at.map(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default()
            }))
            .execute(db)
            .await?;
        }
        None => {
            remove_note(db, note_id).await?;
        }
    }
    Ok(())
}

/// Drop `note_id`'s cache row, if any (called on note delete, and by
/// [`sync_note`] when a note is no longer a ticket).
pub async fn remove_note(db: &SqlitePool, note_id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM kanban_ticket_cache WHERE note_id = ?")
        .bind(note_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Walk every note in the vault and replace the cache table's contents with
/// what's actually on disk right now. Run at boot and once daily — NOT on
/// every board read, which is the whole point of this table.
pub async fn rebuild_full(state: &AppState) -> anyhow::Result<()> {
    let paths = state.notes_repo.list_notes()?;
    let mut rows = Vec::new();
    for rel_path in paths {
        let note_id = path_to_note_id(&rel_path);
        if !is_valid_note_id(&note_id) {
            continue;
        }
        let Some(content) = state.notes_repo.read_file(&rel_path)? else {
            continue;
        };
        let fm = Frontmatter::parse(&content);
        if let Some(ticket) = KanbanTicket::from_frontmatter(&note_id, &fm) {
            let title = resolved_title(&ticket, &content);
            rows.push((ticket, title));
        }
    }

    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM kanban_ticket_cache")
        .execute(&mut *tx)
        .await?;
    for (ticket, title) in rows {
        sqlx::query(
            "INSERT INTO kanban_ticket_cache \
             (note_id, stage, title, repo, blocked_reason, urgent, priority, trigger_on_quota, last_actor, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&ticket.id)
        .bind(&ticket.stage)
        .bind(&title)
        .bind(&ticket.repo)
        .bind(&ticket.blocked_reason)
        .bind(ticket.urgent)
        .bind(ticket.priority.as_str())
        .bind(ticket.trigger_on_quota)
        .bind(&ticket.last_actor)
        .bind(ticket.updated_at.map(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default()
        }))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// All cached tickets, optionally restricted to one `stage`. Callers still
/// need to ACL-check each candidate themselves (see module doc) before
/// returning it to a caller.
pub async fn candidates(db: &SqlitePool, stage: Option<&str>) -> anyhow::Result<Vec<CachedTicket>> {
    let rows =
        match stage {
            Some(s) => sqlx::query_as::<_, CachedTicket>(
                "SELECT note_id, stage, title, repo, blocked_reason, urgent, priority, trigger_on_quota, \
                 last_actor, updated_at FROM kanban_ticket_cache WHERE stage = ? ORDER BY note_id",
            )
            .bind(s)
            .fetch_all(db)
            .await?,
            None => sqlx::query_as::<_, CachedTicket>(
                "SELECT note_id, stage, title, repo, blocked_reason, urgent, priority, trigger_on_quota, \
                 last_actor, updated_at FROM kanban_ticket_cache ORDER BY note_id",
            )
            .fetch_all(db)
            .await?,
        };
    Ok(rows)
}
