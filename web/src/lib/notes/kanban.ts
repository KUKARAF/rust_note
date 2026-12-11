// Kanban board types plus fetch helpers. Mirrors the REST wire format in
// docs/kanban.md's "REST wire format" section exactly — this file is the
// frontend's single source of truth for those shapes.
import { apiGet, apiPatch, apiPost } from '$lib/api/client';
import { encodeNotePath } from '$lib/notes/path';

export interface KanbanSwimlane {
	id: string;
	name: string;
}

/** Scheduling priority (`kanban_priority`); orthogonal to the `urgent` flag. */
export type KanbanPriority = 'low' | 'medium' | 'high';

export interface KanbanTicket {
	id: string;
	title: string;
	stage: string;
	repo: string | null;
	blocked_reason: string | null;
	urgent: boolean;
	priority: KanbanPriority;
	trigger_on_quota: boolean;
	last_actor: string | null;
	/** RFC3339, or null for a ticket that's never had a status/stage touch. */
	updated_at: string | null;
	/** The current swimlane's `description`, with `{{vars}}` already substituted. */
	stage_description: string;
}

export interface KanbanBoard {
	swimlanes: KanbanSwimlane[];
	tickets: KanbanTicket[];
}

/** Partial update body for `PATCH /api/kanban/tickets/:id`. */
export interface KanbanTicketPatch {
	stage?: string;
	urgent?: boolean;
	priority?: KanbanPriority;
	trigger_on_quota?: boolean;
	blocked_reason?: string;
}

/** `GET /api/kanban/board`. */
export function fetchKanbanBoard(): Promise<KanbanBoard> {
	return apiGet<KanbanBoard>('/api/kanban/board');
}

/** `POST /api/kanban/tickets` — created ticket always has `stage: "inbox"`. */
export function createKanbanTicket(
	title: string,
	body: string,
	repo?: string,
	priority?: KanbanPriority
): Promise<KanbanTicket> {
	return apiPost<KanbanTicket>('/api/kanban/tickets', {
		title,
		body,
		...(repo ? { repo } : {}),
		...(priority ? { priority } : {})
	});
}

/** `PATCH /api/kanban/tickets/:id` — free-form, not graph-validated (human path). */
export function patchKanbanTicket(id: string, patch: KanbanTicketPatch): Promise<KanbanTicket> {
	return apiPatch<KanbanTicket>(`/api/kanban/tickets/${encodeNotePath(id)}`, patch);
}

/**
 * `POST /api/kanban/tickets/status` — appends a status line; `204 No Content`.
 * Takes `id` in the body, not the path: axum/matchit can't route a literal
 * subpath after the `{*id}` wildcard `PATCH .../tickets/{*id}` needs (ticket
 * ids contain `/`), same limitation `encodeNotePath`'s other callers work
 * around for `/api/notes/{*path}`.
 */
export async function postKanbanStatus(id: string, text: string): Promise<void> {
	await apiPost<undefined>('/api/kanban/tickets/status', { id, text });
}
