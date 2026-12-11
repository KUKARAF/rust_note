-- `kanban_priority` (low/medium/high, default medium) joins the cached
-- per-field columns. Existing rows get the default here; the boot-time
-- `rebuild_full` then re-derives every row from frontmatter anyway, so no
-- separate backfill is needed.
ALTER TABLE kanban_ticket_cache ADD COLUMN priority TEXT NOT NULL DEFAULT 'medium';