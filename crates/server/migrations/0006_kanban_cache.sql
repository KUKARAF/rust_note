-- Kanban board index: avoids the board/MCP list endpoints having to walk
-- every note in the vault (frontmatter-parsing each one) just to find the
-- handful that are actually kanban tickets. A note becomes/stops being a
-- ticket purely by whether it carries `kanban_stage` frontmatter, so this
-- table is a derived cache of that, not a second source of truth: it's kept
-- current incrementally (upserted/removed from the shared `write_note`/
-- delete-note paths on every write) and fully rebuilt once a day (plus once
-- at boot) as a drift safety net against out-of-band edits (git pull,
-- Syncthing, a bug). ACL is deliberately NOT cached here — ownership/grants
-- can change independent of file content, so board reads still ACL-check
-- each candidate note id from this table, just not the rest of the vault.
--
-- `title` is already display-resolved (ticket's own `kanban_title`, or the
-- note's first heading/id fallback) at cache-write time, so a board read
-- never needs to read the note body off disk at all.
CREATE TABLE kanban_ticket_cache (
    note_id          TEXT PRIMARY KEY,
    stage            TEXT NOT NULL,
    title            TEXT NOT NULL,
    repo             TEXT,
    blocked_reason   TEXT,
    urgent           INTEGER NOT NULL,
    trigger_on_quota INTEGER NOT NULL,
    last_actor       TEXT,
    updated_at       TEXT
);
