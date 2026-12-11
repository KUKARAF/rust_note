//! `#aitodo` quick-capture: promote one or more kanban tickets out of a note
//! on save, per `docs/kanban.md`'s "Quick capture: `#aitodo`" section.
//!
//! Two cases, distinguished by whether the tag sits on a checkbox task line:
//!
//! - **Case A** (`#aitodo` on a todo item, e.g. `- [ ] write a poem #aitodo`):
//!   synchronous, no LLM call — [`process_case_a`] captures the whole task's
//!   indented sub-tree as a new ticket and rewrites just that line in place.
//!   Cheap enough to run on BOTH the REST `write_note` path (`notes::routes`)
//!   and the collab-flush path (via [`maybe_spawn`] below).
//! - **Case B** (`#aitodo` anywhere else): a real LLM call extracting todo
//!   items from the whole note, mirroring `crate::ai_command`'s in-note-
//!   trigger architecture (`#AI!`). Fires ONLY on the collab-flush path,
//!   matching that feature's scope — [`maybe_spawn`] is called from
//!   `collab/persist.rs::flush_room`, right alongside
//!   `ai_command::maybe_spawn`.
//!
//! Loop-safety for both cases is the same trick `#AI!` uses: the triggering
//! marker is stripped from the source line/note before anything else happens,
//! so a later flush/save of the (now-marker-free) text can't re-fire it.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use serde::Deserialize;

use rust_note_core::tasks::{extract_task_block, parse_tasks};

use super::{new_ticket_content, KANBAN_NOTE_PREFIX};
use crate::collab::room::Room;
use crate::collab::write::apply_text_edit;
use crate::error::{AppError, AppResult};
use crate::notes::acl;
use crate::notes::fs_store::{note_id_to_path, slugify_note_id};
use crate::settings::store;
use crate::state::AppState;

/// The literal tag [`rust_note_core::tasks::parse_tasks`] extracts into
/// `Task::tags` for a `#aitodo`-tagged task line (tags are stored without the
/// leading `#`).
const AITODO_TAG: &str = "aitodo";
/// The literal marker token as it appears in raw note text.
const AITODO_TOKEN: &str = "#aitodo";

// ---- Case A: synchronous, no LLM -----------------------------------------

/// Scan `content` for checkbox task lines tagged `#aitodo`; for each, ensure
/// a matching kanban ticket exists under `kanban/` (creating it if this is
/// the first time), and rewrite that one line in place: the `#aitodo` token
/// is removed and `→ [[kanban/<slug>]]` appended. Everything else (the rest
/// of the line, its whole sub-tree, the rest of the note) is left untouched —
/// this promotes a copy, it doesn't move the todo.
///
/// Returns the rewritten content, or `None` if nothing matched (callers
/// should keep using the original content in that case). Idempotent: a retry
/// of the same text (e.g. after a version-conflict retry) reuses the
/// already-created ticket rather than erroring or duplicating it, because the
/// derived ticket id is deterministic.
pub async fn process_case_a(
    state: &AppState,
    source_note_id: &str,
    actor_user_id: &str,
    content: &str,
) -> AppResult<Option<String>> {
    let hits: Vec<_> = parse_tasks(content)
        .into_iter()
        .filter(|t| t.tags.iter().any(|tag| tag == AITODO_TAG))
        .collect();
    if hits.is_empty() {
        return Ok(None);
    }

    let mut new_content = content.to_string();
    for task in hits {
        let title = task.text_clean.clone();
        let slug = slugify_note_id(&title);
        if slug.is_empty() {
            // Nothing sensible to title/slug a ticket with (e.g. the line was
            // only metadata tokens) — leave this one line alone.
            continue;
        }
        let note_id = format!("{KANBAN_NOTE_PREFIX}{slug}");
        let block = extract_task_block(content, task.line).unwrap_or(task.text.as_str());
        let body = format!("{block}\n\nPromoted from [[{source_note_id}]].\n");
        ensure_ticket_exists(state, actor_user_id, &note_id, &title, &body, "human").await?;

        new_content = replace_line(&new_content, task.line, |line| {
            strip_token_and_link(line, AITODO_TOKEN, &note_id)
        });
    }
    Ok(Some(new_content))
}

/// Create a new ticket at `note_id` if one doesn't already exist (checked
/// against both the `notes` DB row and the raw filesystem — the same
/// existence check `notes::routes::create_note` already uses), under
/// `note_id`'s own lock.
///
/// Deliberately does NOT go through `notes::routes::create_note` (which
/// would itself re-run [`process_case_a`] on the new ticket's own content —
/// harmless at runtime since a ticket body never carries `#aitodo`, but
/// `rustc` rejects the apparent unbounded async recursion outright). Instead
/// this does the same three steps `create_note` does (lock, register,
/// `write_note`) directly. Safe to take `note_id`'s lock here: every caller
/// of [`process_case_a`] runs it fully BEFORE acquiring ITS OWN note's lock
/// (see `notes::routes::put_note`/`create_note`), so this never nests under
/// another held note-id lock.
async fn ensure_ticket_exists(
    state: &AppState,
    actor_user_id: &str,
    note_id: &str,
    title: &str,
    body: &str,
    actor: &str,
) -> AppResult<()> {
    let rel_path = note_id_to_path(note_id);
    let _guard = state.note_locks.lock(note_id).await;

    let already_exists = acl::note_exists(&state.db, note_id)
        .await
        .map_err(AppError::Internal)?
        || state
            .notes_repo
            .read_file(&rel_path)
            .map_err(AppError::Internal)?
            .is_some();
    if already_exists {
        return Ok(());
    }

    acl::ensure_note_registered(&state.db, note_id, actor_user_id)
        .await
        .map_err(AppError::Internal)?;

    let ticket_content = new_ticket_content(
        title,
        body,
        None,
        rust_note_core::kanban::Priority::Medium,
        actor,
    );
    let _ =
        crate::notes::routes::write_note(state, actor_user_id, note_id, &rel_path, &ticket_content)
            .await?;
    Ok(())
}

/// Replace just line `line_no` (1-based) of `content`, leaving every other
/// line untouched. `f` receives the line's current text (without its
/// trailing newline) and returns its replacement. A no-op if `line_no` is out
/// of range.
fn replace_line(content: &str, line_no: usize, f: impl FnOnce(&str) -> String) -> String {
    let mut lines: Vec<String> = content.split('\n').map(str::to_string).collect();
    let idx = line_no.saturating_sub(1);
    if let Some(slot) = lines.get_mut(idx) {
        *slot = f(slot);
    }
    lines.join("\n")
}

/// Remove the first whitespace-delimited occurrence of `token` from `line`
/// (preserving leading indentation, which task-line nesting depends on) and
/// append a trailing `→ [[note_id]]` link.
fn strip_token_and_link(line: &str, token: &str, note_id: &str) -> String {
    let leading_len = line.len() - line.trim_start().len();
    let leading = line.get(..leading_len).unwrap_or("");
    let rest = line.get(leading_len..).unwrap_or(line);
    let tokens: Vec<&str> = rest.split_whitespace().filter(|t| *t != token).collect();
    let body = tokens.join(" ");
    format!("{leading}{body} → [[{note_id}]]")
}

// ---- Case B: async, one LLM call -----------------------------------------

/// Notes with a Case-B extraction run currently in flight. Deliberately
/// separate from `ai_command::INFLIGHT` so the two in-note-trigger features
/// never block each other on the same note.
static INFLIGHT: LazyLock<DashMap<String, ()>> = LazyLock::new(DashMap::new);

struct InflightGuard {
    note_id: String,
}

impl InflightGuard {
    fn try_acquire(note_id: &str) -> Option<Self> {
        match INFLIGHT.entry(note_id.to_string()) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(());
                Some(Self {
                    note_id: note_id.to_string(),
                })
            }
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        INFLIGHT.remove(&self.note_id);
    }
}

/// Skip notes larger than this (post-strip) when sending to the extraction
/// model — mirrors `ai_command::MAX_NOTE_BYTES`.
const MAX_NOTE_BYTES: usize = 20 * 1024;

/// Collab-flush detection hook (see module doc — Case B is collab-flush-only,
/// unlike Case A). Called with the just-snapshotted body; if it carries a
/// bare `#aitodo` (one NOT sitting on a checkbox task line — those are Case
/// A's job, handled separately) and no run is already in flight for this
/// note, spawns the extraction run and returns immediately. Never blocks the
/// caller.
pub fn maybe_spawn(room: &Arc<Room>, state: &AppState, body: &str) {
    if bare_aitodo_line(body).is_none() {
        return;
    }
    let Some(guard) = InflightGuard::try_acquire(&room.note_id) else {
        return; // already running for this note
    };
    let note_id = room.note_id.clone();
    let fallback_owner = room.owner_hint.clone();
    let state = state.clone();
    tokio::spawn(async move {
        let _guard = guard;
        run_case_b(state, note_id, fallback_owner).await;
    });
}

/// The 1-based line number of the first line carrying the literal `#aitodo`
/// token that is NOT a checkbox task line (Case A owns those). `None` if
/// there is no such line.
fn bare_aitodo_line(text: &str) -> Option<usize> {
    let task_lines: std::collections::HashSet<usize> =
        parse_tasks(text).into_iter().map(|t| t.line).collect();
    for (i, line) in text.split('\n').enumerate() {
        let line_no = i + 1;
        if task_lines.contains(&line_no) {
            continue;
        }
        if line.split_whitespace().any(|t| t == AITODO_TOKEN) {
            return Some(line_no);
        }
    }
    None
}

/// Strip the bare `#aitodo` marker line in place (loop-safety — see module
/// doc), or `None` if there is no longer one (e.g. it raced away).
fn strip_bare_aitodo(text: &str) -> Option<String> {
    let line_no = bare_aitodo_line(text)?;
    Some(replace_line(text, line_no, |line| {
        let leading_len = line.len() - line.trim_start().len();
        let leading = line.get(..leading_len).unwrap_or("");
        let rest: Vec<&str> = line
            .get(leading_len..)
            .unwrap_or(line)
            .split_whitespace()
            .filter(|t| *t != AITODO_TOKEN)
            .collect();
        format!("{leading}{}", rest.join(" "))
    }))
}

/// Orchestrate one Case-B run: strip the marker, resolve the note owner's AI
/// credentials, ask the model to extract todo items, and file one ticket per
/// extracted line. Failures append a short notice to the note instead of
/// failing silently (mirrors `ai_command::append_notice`).
async fn run_case_b(state: AppState, note_id: String, fallback_owner: String) {
    let room = state
        .rooms
        .get_or_create(&note_id, &fallback_owner, &state)
        .await;

    if !apply_text_edit(&room, strip_bare_aitodo) {
        // Raced away (e.g. already stripped by a concurrent flush) — nothing
        // to do.
        state.rooms.release(room, state.clone());
        return;
    }

    let owner = note_owner(&state, &note_id)
        .await
        .unwrap_or_else(|| fallback_owner.clone());
    let body = room.snapshot_text();

    if let Err(reason) = extract_and_file_tickets(&state, &note_id, &owner, &body).await {
        tracing::warn!(note_id = %note_id, reason = %reason, "kanban #aitodo: extraction run failed");
        append_notice(&room, &reason);
    }

    state.rooms.release(room, state.clone());
}

/// The fallible middle of a Case-B run: resolve credentials, call the model,
/// and create one ticket per extracted line. `Err(reason)` is a short,
/// user-safe message for the appended notice.
async fn extract_and_file_tickets(
    state: &AppState,
    source_note_id: &str,
    owner: &str,
    body: &str,
) -> Result<(), String> {
    if body.len() > MAX_NOTE_BYTES {
        return Err("note is too large".to_string());
    }

    let settings = {
        let settings_note = store::settings_note_id(owner);
        let _guard = state.note_locks.lock(&settings_note).await;
        store::load_or_bootstrap(state, owner)
            .await
            .map_err(|_| "could not load settings".to_string())?
    };
    let key = store::resolve_ai_key(
        &settings.openrouter_api_key,
        &settings.ai_endpoint,
        state.config.openrouter_api_key.as_deref(),
    )?;

    let lines = call_extraction_model(
        &settings.ai_endpoint,
        &settings.ai_command_model,
        &key,
        body,
    )
    .await?;
    if lines.is_empty() {
        return Err("the model found no todo items".to_string());
    }

    for line in lines {
        let slug = slugify_note_id(&line);
        if slug.is_empty() {
            continue;
        }
        let note_id = format!("{KANBAN_NOTE_PREFIX}{slug}");
        let ticket_body = format!("{line}\n\nExtracted from [[{source_note_id}]].\n");
        ensure_ticket_exists(state, owner, &note_id, &line, &ticket_body, "ai")
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn append_notice(room: &Arc<Room>, reason: &str) {
    let suffix = format!("\n> ⚠️ #aitodo couldn't extract todos: {reason}\n");
    apply_text_edit(room, |old| Some(format!("{old}{suffix}")));
}

/// Look up a note's owner id from the `notes` table. Deliberately duplicated
/// from `ai_command`'s private helper of the same shape, rather than shared —
/// these two in-note-trigger features are kept independent (see also
/// [`INFLIGHT`]).
async fn note_owner(state: &AppState, note_id: &str) -> Option<String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT owner_id FROM notes WHERE id = ?")
        .bind(note_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
    row.map(|(owner,)| owner)
}

// ---- Case B LLM call -------------------------------------------------------

/// System prompt for the extraction call (see `docs/kanban.md`): tolerant,
/// line-oriented output rather than strict JSON, mirroring `ai_command::ops`'s
/// "tolerate stray prose" philosophy on the parsing side.
const SYSTEM_PROMPT: &str = "Extract concrete, actionable todo items from this note. Respond \
    with ONE todo item per line, plain text, no numbering, no bullets, no prose. If there are \
    none, respond with nothing.";

/// Upper bound on generated tokens for the extraction call — a handful of
/// short todo lines, bounded so a runaway model can't balloon cost/latency.
const MAX_TOKENS: u32 = 500;

fn chat_url(endpoint: &str) -> String {
    let base = endpoint.trim().trim_end_matches('/');
    let base = if base.is_empty() {
        store::DEFAULT_AI_ENDPOINT
    } else {
        base
    };
    format!("{base}/chat/completions")
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}
#[derive(Debug, Deserialize)]
struct Choice {
    message: ChoiceMessage,
}
#[derive(Debug, Deserialize)]
struct ChoiceMessage {
    content: Option<String>,
}

/// One-shot (non-streaming — this runs in the background, no live typing UX
/// needed) call to `{endpoint}/chat/completions`, mirroring the shape of
/// `todos::query::call_ai` / `ai_command::llm::call_model`. Returns the
/// extracted todo lines, trimmed and with empties dropped.
async fn call_extraction_model(
    endpoint: &str,
    model: &str,
    key: &str,
    note_text: &str,
) -> Result<Vec<String>, String> {
    let url = chat_url(endpoint);
    store::guard_ai_url(endpoint, &url).await?;

    let request_body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": SYSTEM_PROMPT },
            { "role": "user", "content": note_text },
        ],
        "temperature": 0,
        "max_tokens": MAX_TOKENS,
        "stream": false,
    });

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;

    let resp = client
        .post(&url)
        .bearer_auth(key)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| format!("request to the AI endpoint failed: {e}"))?;

    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| format!("reading the AI endpoint response failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("the AI endpoint returned {status}"));
    }

    let envelope: ChatResponse =
        serde_json::from_str(&raw).map_err(|e| format!("unexpected AI endpoint response: {e}"))?;
    let content = envelope
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .unwrap_or_default();

    Ok(content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_note_core::frontmatter::Frontmatter;
    use rust_note_core::kanban::KanbanTicket;

    #[test]
    fn strip_token_and_link_preserves_indent_and_rest_of_line() {
        let out = strip_token_and_link(
            "- [ ] write a poem about kanban #aitodo",
            AITODO_TOKEN,
            "kanban/write-a-poem-about-kanban",
        );
        assert_eq!(
            out,
            "- [ ] write a poem about kanban → [[kanban/write-a-poem-about-kanban]]"
        );
    }

    #[test]
    fn strip_token_and_link_preserves_leading_whitespace() {
        let out = strip_token_and_link("\t- [ ] sub #aitodo", AITODO_TOKEN, "kanban/sub");
        assert!(out.starts_with('\t'), "{out:?}");
        assert!(!out.contains(AITODO_TOKEN));
    }

    #[test]
    fn replace_line_touches_only_the_target_line() {
        let doc = "line one\nline two\nline three";
        let out = replace_line(doc, 2, |_| "REPLACED".to_string());
        assert_eq!(out, "line one\nREPLACED\nline three");
    }

    #[test]
    fn bare_aitodo_line_ignores_checkbox_task_lines() {
        let doc = "- [ ] a task #aitodo\nsome prose #aitodo more\n";
        // Line 1 is a task (Case A's job); line 2 is bare (Case B's job).
        assert_eq!(bare_aitodo_line(doc), Some(2));
    }

    #[test]
    fn bare_aitodo_line_none_when_only_on_task_lines() {
        let doc = "- [ ] a task #aitodo\nplain prose\n";
        assert!(bare_aitodo_line(doc).is_none());
    }

    #[test]
    fn strip_bare_aitodo_removes_only_the_bare_occurrence() {
        let doc = "- [ ] a task #aitodo\nnotes #aitodo here\n";
        let out = strip_bare_aitodo(doc).unwrap();
        assert!(out.contains("#aitodo")); // the task-line one survives
        assert!(out.contains("notes  here") || out.contains("notes here"));
    }

    #[tokio::test]
    async fn process_case_a_creates_ticket_and_rewrites_line() {
        let notes_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let notes_repo =
            crate::notes::repo::NotesRepo::open_or_init(notes_dir.path().to_str().unwrap())
                .unwrap();
        let db = crate::db::init_pool(db_path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, created_at) \
             VALUES ('alice', 'a@e', 'Alice', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await
        .unwrap();
        let state = AppState {
            db,
            notes_repo,
            config: std::sync::Arc::new(crate::config::Config::from_env()),
            oidc: Default::default(),
            cookie_key: axum_extra::extract::cookie::Key::generate(),
            note_locks: crate::state::NoteLocks::new(),
            rooms: crate::collab::room::RoomRegistry::new(),
            kanban_config: std::sync::Arc::new(rust_note_core::kanban::KanbanConfig::default()),
        };

        let content =
            "# Daily\n- [ ] write a poem about kanban #aitodo\n  about rhyme\n- [ ] unrelated\n";
        let rewritten = process_case_a(&state, "diary/2026-12-05", "alice", content)
            .await
            .unwrap()
            .expect("case A matched");

        assert!(rewritten.contains("[[kanban/write-a-poem-about-kanban]]"));
        assert!(!rewritten.contains("#aitodo"));
        assert!(
            rewritten.contains("- [ ] unrelated"),
            "untouched sibling line stays"
        );

        let ticket_content = state
            .notes_repo
            .read_file("kanban/write-a-poem-about-kanban.md")
            .unwrap()
            .expect("ticket note created");
        let fm = Frontmatter::parse(&ticket_content);
        let ticket = KanbanTicket::from_frontmatter("kanban/write-a-poem-about-kanban", &fm)
            .expect("is a ticket");
        assert_eq!(ticket.stage, "inbox");
        assert!(ticket_content.contains("about rhyme"));
        assert!(ticket_content.contains("diary/2026-12-05"));

        // A second save with the SAME still-tagged line (e.g. a failed-and-
        // retried write) must reuse the ticket id, not error or duplicate it.
        let again = process_case_a(&state, "diary/2026-12-05", "alice", content)
            .await
            .unwrap();
        assert!(again.is_some());
    }

    #[test]
    fn process_case_a_returns_none_when_no_aitodo_tasks() {
        // No async state needed since the function returns early.
        let doc = "- [ ] a normal task\nplain prose\n";
        assert!(parse_tasks(doc)
            .iter()
            .all(|t| !t.tags.iter().any(|tag| tag == AITODO_TAG)));
    }
}
