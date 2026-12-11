# Kanban — data contract

An LLM-orchestration board: dump ideas/bugs into an inbox, an LLM (running
externally against `litellm.osmosis.page`, out of scope here) and a human
move tickets through swimlanes together. Same house style as the (removed)
pipeline tracker: **a ticket is a git-backed Markdown note**, not a DB row.
Unlike pipeline, a ticket is **not confined to a directory** — any note
becomes a ticket the moment it carries `kanban_stage` frontmatter, so "dump
it in the inbox" can mean promoting a note that already exists anywhere in
the vault.

The swimlane set and the legal stage-to-stage flow are **not** hardcoded in
Rust — they live in one static YAML config file (`config/kanban.yaml`),
loaded once at startup. This is a deliberate first-ever use of `serde_yaml`
in this codebase: it configures the *app*, not a note, so it does not go
through the flat-frontmatter parser (`crates/core/src/frontmatter.rs`),
which is intentionally incapable of nested YAML/lists.

## Ticket frontmatter (flat `key: value`, per the existing `Frontmatter` rules)

| Key | Type | Meaning |
| --- | --- | --- |
| `kanban_stage` | string, must match a swimlane `id` in `config/kanban.yaml` | **presence makes this note a ticket** |
| `kanban_title` | string | optional display title; falls back to the note's first `# heading` or its id |
| `kanban_repo` | string | optional — which repo this concerns |
| `kanban_blocked_reason` | string | free text, meaningful when `kanban_stage: blocked` (e.g. "needs_human", "needs_access") |
| `kanban_urgent` | `"true"`/`"false"` | force-trigger-asap flag |
| `kanban_priority` | `"low"` \| `"medium"` \| `"high"` | scheduling priority, parsed case-insensitively; missing/invalid defaults to `"medium"`. Orthogonal to `kanban_urgent` — a ticket can be any priority and urgent (or not) independently |
| `kanban_trigger_on_quota` | `"true"`/`"false"` | run this as soon as a fresh usage quota window opens (quota tracking itself is future work — this is just the flag the future scheduler will read) |
| `kanban_last_actor` | `"human"` \| `"ai"` | who last touched stage/status — drives nothing by itself, just traceability |
| `kanban_updated_at` | RFC3339 | last stage-or-status-touch timestamp |
| `kanban_stage_history` | comma-list of `"<stage>@<actor>@<rfc3339>"` | append-only audit trail, mirrors `leads.rs`'s `stage_history` convention (git history is the real log; this is for display without walking git) |

Body = freeform Markdown: the inbox dump, wikilinks (`[[other note]]`) to
requirements/context, and a running log of short status lines appended
while `doing`. There is no new wikilink-resolution code — the existing MCP
`read_note`/`search_notes`/`list_notes` tools are already enough for an LLM
to walk `[[links]]` by hand; building automatic resolution is out of scope
for this feature.

## `config/kanban.yaml` shape

```yaml
swimlanes:
  - id: inbox
    name: Inbox
    description: >
      Raw capture. {{title}} hasn't been scoped yet — read any linked notes
      before touching anything.
  - id: planning
    name: Planning
    description: >
      Figure out what repo(s) this touches ({{repo}}) and what extra info is
      needed before starting. Move to blocked if you need something from a
      human; move back here once unblocked.
  - id: doing
    name: Doing
    description: >
      Actively working. Append short status lines as you go — one or two
      sentences, no essays.
  - id: blocked
    name: Blocked
    description: >
      Stalled on {{blocked_reason}}. Only a human can move this out of blocked.
  - id: review
    name: Review
    description: Work is done; a human is checking it.
  - id: done
    name: Done
    description: Closed out.

transitions:
  - { from: inbox,    to: planning, editable_by: [human, ai] }
  - { from: planning, to: blocked,  editable_by: [human, ai] }
  - { from: blocked,  to: planning, editable_by: [human] }
  - { from: planning, to: doing,    editable_by: [human, ai] }
  - { from: doing,    to: blocked,  editable_by: [human, ai] }
  - { from: blocked,  to: doing,    editable_by: [human] }
  - { from: doing,    to: review,   editable_by: [human, ai] }
  - { from: review,   to: doing,    editable_by: [human] }
  - { from: review,   to: planning, editable_by: [human] }
  - { from: review,   to: done,     editable_by: [human] }
```

- `description` supports `{{var}}` substitution against the ticket's own
  fields (`title`, `repo`, `blocked_reason`, `stage`, `id`, `urgent`,
  `priority`, `trigger_on_quota`). Unknown/absent vars substitute to `""`. This is plain
  string replace — no templating engine needed.
- "No doomlooping" (blocked always needs a human) is **not** a hardcoded
  rule — it falls out of the generic `editable_by` mechanism: every
  transition leaving `blocked` is `[human]` only in the shipped config.
  Changing that is a config edit, not a code change.

## Enforcement split — this is the important asymmetry

- **Human-facing REST API**: free-form. A human can move a ticket to any
  stage via the UI regardless of the transition graph (per explicit
  decision — don't pre-emptively lock down the human path before we know
  if illegal jumps are even a real problem).
- **MCP `move_kanban_ticket` tool**: validated against `config/kanban.yaml`
  — the caller's actor (`human` vs `ai`, see below) must have `ai` in the
  matching transition's `editable_by`, else the tool call is rejected with
  a clear error naming the allowed next stages. This is the only place the
  flow graph is actually enforced, and it's enforced generically (reading
  the config), not by special-casing "blocked" in Rust.

## AI-worker identity (stub, not real auth)

No service-account concept exists anywhere in this codebase today (MCP
only accepts OAuth tokens tied to a real human + consent flow; REST device
tokens are per-human too). Building real scoped credentials is explicitly
deferred. The stub:

- A reserved user id, e.g. `"kanban-ai-worker"` (constant, alongside
  `DEV_MODE_USER_ID` in `crates/server/src/config.rs`).
- A new env var `RUSTNOTE_KANBAN_AI_WORKER_TOKEN` (optional; unset = AI
  worker auth disabled). In `McpAuth::require`
  (`crates/server/src/mcp/auth.rs`), check the bearer against this token
  **before** falling through to the normal OAuth-token DB lookup; on match,
  inject `AuthUser("kanban-ai-worker")` directly, exactly like the existing
  dev-mode bypass.
- **Scoped write access**: the AI-worker identity must NOT get the same
  write access a real owning user has. It may call the kanban MCP tools
  (`move_kanban_ticket`, `append_kanban_status`, `read_kanban_ticket`,
  `list_kanban_tickets`) against any note that **already** carries
  `kanban_stage` frontmatter (read access to arbitrary notes for
  link-walking is fine — same as any `read_note` call), but it must not go
  through generic `create_note`/`append_to_note`/`toggle_todo` etc. This is
  a deliberate, narrow carve-out, not a general second class of user.

## MCP tools (new)

- `list_kanban_tickets(stage: Option<String>) -> Vec<TicketSummary>` — id,
  title, stage, repo, urgent, priority, blocked_reason, updated_at.
- `read_kanban_ticket(note_id) -> TicketDetail` — full ticket fields + body
  + the current swimlane's `description` with `{{vars}}` already
  substituted + the list of stages this ticket could legally move to for
  the calling actor (per `editable_by`).
- `move_kanban_ticket(note_id, to_stage, note: Option<String>)` — validates
  the transition for the caller's actor, updates `kanban_stage` +
  `kanban_updated_at` + `kanban_last_actor` + appends a
  `kanban_stage_history` entry, and appends a short dated line to the body.
- `append_kanban_status(note_id, text)` — appends one short status line to
  the body (for "doing" updates) and bumps `kanban_updated_at` /
  `kanban_last_actor`; does not change stage.
- `create_kanban_ticket(title, body, repo: Option<String>, priority: Option<String>) -> note_id` —
  creates a new note with `kanban_stage: inbox`. `priority` is
  `"low"`/`"medium"`/`"high"` (case-insensitive; missing/invalid → medium).

## REST API (for the web UI)

- `GET /api/kanban/board` — `{ swimlanes: [...from config, in order], tickets: [...] }`,
  each ticket carrying its rendered-for-itself swimlane description.
- `POST /api/kanban/tickets` — create (title, body, repo, priority).
- `PATCH /api/kanban/tickets/:id` — free-form update (`stage`, `urgent`,
  `priority`, `trigger_on_quota`, `blocked_reason`); **not** graph-validated (see
  enforcement split above).
- `POST /api/kanban/tickets/status` — append a short status line (lets a
  human leave the same kind of note the LLM leaves). Takes `id` in the
  body, not the path — see the wire-format note below for why.

## `kanban_ticket_cache` — why board reads don't walk the vault

A ticket can be any note anywhere, so naively finding "which notes are
tickets" means walking and frontmatter-parsing every note in the vault —
fine on a handful of notes, slow (and, on a large real vault, enough to
look like the ticket "vanished" if a request gets lost on a bad request/
reverse-proxy interaction) once there are hundreds.

`kanban_ticket_cache` (sqlite, migration `0006_kanban_cache.sql`) is a
derived index: one row per note that currently has `kanban_stage`
frontmatter, with its display-resolved title and other fields already
baked in (no note-body read needed at request time). `GET /api/kanban/
board` and the MCP `list_kanban_tickets` tool both query this table for
candidates, then still run the existing ACL check (`adopt_if_orphaned` +
`can_read`) per *candidate* — ACL is deliberately not cached, since
ownership/grants can change independent of file content — but that's now
over the handful of actual tickets, not every note in the vault.

Kept current three ways:
- **Incrementally, on every write**: `crate::notes::routes::write_note` —
  the single chokepoint every note write already funnels through (PUT,
  POST create, kanban REST routes, `#aitodo` capture) — calls
  `kanban::cache::sync_note` after a successful write. This is what makes
  a *plain* note edit that adds/removes `kanban_stage` frontmatter
  promote/demote the ticket correctly, not just the kanban-specific
  routes. `delete_note` calls `kanban::cache::remove_note` symmetrically.
- **Once at boot**: `kanban::cache::rebuild_full` runs before the server
  starts accepting requests, so a fresh deploy/migration isn't stuck with
  an empty board until the first daily run.
- **Once a day (03:00 UTC)**: `kanban::scheduler::spawn_daily_rebuild` —
  a full rebuild as a drift safety net for anything the incremental hooks
  can't see (a git pull, Syncthing, a bug). This is the first scheduled/
  cron-style background job in this codebase; deliberately a plain
  sleep-until-next-run loop rather than pulling in a cron crate for one
  job.

## Quick capture: `#aitodo`

Supersedes the earlier `#kanban <text>` marker design (dropped — not
implemented, don't look for it). Two cases, distinguished by whether the
`#aitodo` tag sits on a checkbox task line or not:

### Case A — `#aitodo` on a todo item: synchronous, no LLM call

`- [ ] write a poem about kanban #aitodo` (optionally with indented
sub-items underneath it) becomes a new ticket note under a dedicated
`kanban/` id prefix (→ `data/notes/kanban/*.md`, same convention the old
`pipeline/` prefix used), carrying **the entire todo item including its
indented sub-tree**, not just that one line.

- Detection reuses `rust_note_core::tasks::parse_tasks` — a `Task` whose
  `tags` contains `"aitodo"` is a hit. `Task.text_clean` already has `#tag`s
  stripped (per that module's existing doc comment), so it's directly usable
  as the ticket title with zero extra stripping.
- **New core helper needed**: `tasks.rs` has no existing function that
  returns a task's sub-tree as raw text — add one, e.g.
  `extract_task_block(doc: &str, task_line: usize) -> Option<&str>`: starting
  at `task_line`, include it and every immediately-following line whose raw
  indent width is *strictly greater* than the task line's own indent width
  (reuse the same indent-width measuring already in `parse_task_line` —
  works for indented sub-items even if they aren't checkbox lines
  themselves, e.g. a plain indented note under the todo), stopping at the
  first line at or below that indent width, or EOF.
- Ticket: `kanban_stage: inbox`, title = `text_clean`, body = the captured
  block verbatim + a backlink line to the source note.
- Deterministic id `kanban/{slugify_note_id(text_clean)}` with an
  exists-check before creating (same idempotency reasoning as before: a
  retry after a failed save must not create a duplicate).
- Loop-safety: on the source line only, strip just the `#aitodo` token and
  append a link to the new ticket (`→ [[kanban/{slug}]]`) — leave the rest
  of the line and its whole sub-tree untouched in the source note. This
  removes the literal `#aitodo` substring so a re-save can't re-match it,
  without otherwise touching the todo (it keeps living in its original list
  too; the ticket is a promoted copy, not a move).

### Case B — `#aitodo` anywhere else: async, one LLM call to extract todos

A bare `#aitodo` on a non-checkbox line means "read this whole note and pull
todo items out of it" — this is a real LLM call, not text munging, so it
follows the **existing** in-note-LLM-trigger architecture already built for
`#AI!` (`crates/server/src/ai_command/`, see its module doc comment) rather
than inventing a new one:

- **Hook point**: `crate::ai_command::maybe_spawn` is called from
  `collab/persist.rs::flush_room` (the live-collaborative-editing save path —
  **not** the plain REST `PUT /api/notes/*`, which bypasses rooms entirely
  and calls `write_note` directly). `#AI!` only fires on that live-editing
  path today; `#aitodo`'s Case B deliberately matches that same scope rather
  than widening it — add a sibling call,
  `crate::kanban::aitodo::maybe_spawn(room, state, &text)`, right next to the
  existing `ai_command::maybe_spawn(room, state, &text)` call at
  `persist.rs:122`. (Case A above is cheap/synchronous and should run on
  **both** the collab-flush path and the plain REST `write_note` path, unlike
  Case B.)
- **Loop-safety**: strip the literal `#aitodo` occurrence from that line
  immediately (before spawning anything), exactly like `#AI!` strips its
  marker before calling the model — a later flush can't re-trigger it. Use
  a separate in-flight guard keyed by note id (own `DashMap`, don't reuse
  `ai_command`'s `INFLIGHT` — the two features shouldn't block each other on
  the same note).
- **The LLM call**: this codebase already has three independent call sites
  hitting `{ai_endpoint}/chat/completions` (OpenAI-compatible) — `todos/
  query.rs::call_ai`, `ai_command/llm.rs::call_model`/`call_model_streaming`
  — each with its own system prompt, each resolving the key the same way
  (`settings::store::resolve_ai_key` against the note owner's settings,
  falling back to `state.config.openrouter_api_key` only when the endpoint
  is the default). Mirror that shape with a focused, non-streaming (no live
  typing UX needed here — this runs in the background) call: one system
  prompt along the lines of "Extract concrete, actionable todo items from
  this note. Respond with ONE todo item per line, plain text, no numbering,
  no bullets, no prose. If there are none, respond with nothing." Parse the
  response tolerantly (split lines, trim, drop empties) — don't require
  strict JSON; mirror `ops.rs`'s "tolerate stray prose" philosophy.
- For each extracted line: create a ticket exactly like Case A's ticket
  shape (`kanban_stage: inbox`, title = the line, body = the line + a
  backlink to the source note).
- On failure (no key configured, network error, model returned nothing
  usable): append a short notice to the note, mirroring `ai_command`'s
  `append_notice` pattern, so the user sees *why* nothing happened instead
  of silence.

## Manual triggering (stub)

No scheduler, no automatic job dispatch — that's future work (usage-quota
tracking + triggering is explicitly out of scope here). What this feature
must deliver instead: a human can point an OpenWebUI chat/agent at this
server's `/mcp` endpoint (authenticated as the `kanban-ai-worker` identity
above) and just say "check the kanban board and work on it," and the loop
closes using nothing but the MCP tools already specified:

1. `list_kanban_tickets(stage: "planning")` / `stage: "doing"` — surface
   what's actionable. No separate "next job" endpoint is needed; the tool
   list is the whole interface.
2. `read_kanban_ticket(note_id)` — the LLM gets the ticket body, linked
   notes it can `read_note`/`search_notes` its way through, the current
   swimlane's rendered instructions, and the legal next stages for the
   `ai` actor (from `editable_by`).
3. `move_kanban_ticket` into `doing`, `append_kanban_status` as it works,
   then `move_kanban_ticket` into `blocked` (if stuck) or `review` (when
   done) — **not** `done` directly: per the shipped transition graph only
   `[human]` can move `review -> done`, matching "review = needs checking."
   The AI-worker is scoped to advance a ticket as far as `review`; closing
   it out is always a human action.
4. The human picks the model/session in OpenWebUI and decides when to
   trigger this — the `kanban_urgent` / `kanban_trigger_on_quota` flags
   exist on the ticket today purely as data for a *future* scheduler to
   read; nothing in this feature acts on them yet.

Tool descriptions should therefore be written assuming zero prior context
(an OpenWebUI model has no memory of this doc) — each MCP tool's
`description` string needs to carry enough of the workflow (what a stage
means, what to do next) that a cold LLM session can drive the whole
inbox-to-review loop from tool descriptions + `read_kanban_ticket` output
alone.

## REST wire format (exact shapes — both backend and frontend implementations must match this verbatim)

`GET /api/kanban/board` →
```json
{
  "swimlanes": [
    { "id": "inbox", "name": "Inbox" },
    { "id": "planning", "name": "Planning" }
  ],
  "tickets": [
    {
      "id": "diary/2026-12-05",
      "title": "Fix login bug",
      "stage": "doing",
      "repo": "rust_note",
      "blocked_reason": null,
      "urgent": false,
      "priority": "medium",
      "trigger_on_quota": false,
      "last_actor": "ai",
      "updated_at": "2026-12-05T10:00:00Z",
      "stage_description": "Actively working. Append short status lines..."
    }
  ]
}
```
`swimlanes` order is the board's column order (as declared in `config/kanban.yaml`). `id` is the note id (same id you'd pass to `GET /api/notes/{*path}`, URL-path-encode slashes the same way the existing notes routes already do).

`POST /api/kanban/tickets` — request `{ "title": "...", "body": "...", "repo": "...", "priority": "medium" }` (`repo` and `priority` optional; `priority` is `"low"`/`"medium"`/`"high"`, case-insensitive, missing/invalid → `"medium"`) → same ticket-object shape as one entry of `tickets` above (`stage` will be `"inbox"`).

`PATCH /api/kanban/tickets/:id` — request is a **partial** object, any subset of `{ "stage", "urgent", "priority", "trigger_on_quota", "blocked_reason" }` → returns the updated ticket object. Not graph-validated (human path).

`POST /api/kanban/tickets/status` — request `{ "id": "...", "text": "..." }` → `204 No Content` on success (frontend should just re-fetch the board, or optimistically patch its local `tickets` list). **Not** `POST /api/kanban/tickets/:id/status` as originally specified — axum/matchit can't route a literal subpath after the `{*id}` wildcard the `PATCH` route needs (ticket ids contain `/`), the same limitation `crates/server/src/share/mod.rs`'s doc comment already documents for `/api/notes/{*path}`. Same workaround: the id moves into the body instead of the path.

Errors follow whatever this codebase's existing `AppError`/`AppResult` JSON error shape already is for `/api/notes/*` (don't invent a new error envelope).

## Web UI

New route `web/src/routes/kanban/+page.svelte`: real columns (one per
swimlane, in config order), cards draggable between columns, each card
showing title / repo / urgent badge / priority chip (low = dim, medium =
neutral green, high = amber; the red urgent chip keeps visual precedence) /
blocked_reason (if blocked) / latest status line. The create form has a
priority select defaulting to Medium. One new nav link in
`web/src/routes/+layout.svelte` alongside the existing `Todos`/`Stats`/
`Body fat` links.
