<script lang="ts">
	// Kanban board — one column per swimlane (config order), cards draggable
	// between columns. Tickets are git-backed notes; dragging a card calls
	// PATCH /api/kanban/tickets/:id optimistically (see docs/kanban.md).
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { ApiError } from '$lib/api/client';
	import { IS_APP } from '$lib/api/deviceToken';
	import { flagLoginRequired } from '$lib/stores/auth';
	import { encodeNotePath } from '$lib/notes/path';
	import {
		fetchKanbanBoard,
		createKanbanTicket,
		patchKanbanTicket,
		type KanbanBoard,
		type KanbanTicket,
		type KanbanPriority
	} from '$lib/notes/kanban';
	import Button from '$lib/design/Button.svelte';
	import Chip from '$lib/design/Chip.svelte';
	import Input from '$lib/design/Input.svelte';
	import SectionTitle from '$lib/design/SectionTitle.svelte';

	let board = $state<KanbanBoard | null>(null);
	let loading = $state(true);
	let loadError = $state<string | null>(null);

	let newOpen = $state(false);
	let titleEl = $state<HTMLInputElement | undefined>(undefined);
	let newTitle = $state('');
	let newRepo = $state('');
	let newBody = $state('');
	let newPriority = $state<KanbanPriority>('medium');
	let creating = $state(false);
	let createError = $state<string | null>(null);

	let query = $state('');
	let urgentOnly = $state(false);
	let draggingId = $state<string | null>(null);
	let dragOverStage = $state<string | null>(null);

	$effect(() => {
		if (newOpen) titleEl?.focus();
	});

	const visible = $derived(
		board
			? board.tickets.filter((t) => {
					if (urgentOnly && !t.urgent) return false;
					const q = query.trim().toLowerCase();
					return (
						!q || t.title.toLowerCase().includes(q) || (t.repo ?? '').toLowerCase().includes(q)
					);
				})
			: []
	);
	const columns = $derived(
		board
			? board.swimlanes.map((lane) => ({
					lane,
					tickets: visible.filter((t) => t.stage === lane.id)
				}))
			: []
	);

	const STAGE_COLOR: Record<string, string> = {
		inbox: 'var(--kv-dim)',
		planning: 'var(--kv-blue)',
		doing: 'var(--kv-accent)',
		blocked: 'var(--kv-danger)',
		review: 'var(--kv-orange)',
		done: 'var(--kv-faint)'
	};

	function ago(iso: string | null): string {
		if (!iso) return '';
		const s = Math.max(0, (Date.now() - new Date(iso).getTime()) / 1000);
		if (s < 3600) return `${Math.max(1, Math.round(s / 60))}m`;
		if (s < 86400) return `${Math.round(s / 3600)}h`;
		return `${Math.round(s / 86400)}d`;
	}

	function onFormKey(e: KeyboardEvent) {
		if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') void submitNewTicket();
		if (e.key === 'Escape') newOpen = false;
	}

	async function load() {
		loading = true;
		loadError = null;
		try {
			board = await fetchKanbanBoard();
		} catch (err) {
			if (err instanceof ApiError && err.status === 401) {
				flagLoginRequired();
				await goto(resolve('/login'));
				return;
			}
			if (err instanceof ApiError && err.status === 0) {
				loadError = "You're offline — the kanban board needs a connection to load.";
				return;
			}
			loadError = err instanceof Error ? err.message : 'Failed to load kanban board';
		} finally {
			loading = false;
		}
	}

	onMount(() => {
		void load();
	});

	function openNote(ticket: KanbanTicket) {
		void goto(resolve(`/notes/${encodeNotePath(ticket.id)}`));
	}

	function onDragStart(event: DragEvent, ticket: KanbanTicket) {
		draggingId = ticket.id;
		event.dataTransfer?.setData('text/plain', ticket.id);
		if (event.dataTransfer) event.dataTransfer.effectAllowed = 'move';
	}

	function onDragEnd() {
		draggingId = null;
		dragOverStage = null;
	}

	function onColumnDragOver(event: DragEvent, stageId: string) {
		event.preventDefault();
		dragOverStage = stageId;
	}

	function onColumnDragLeave(stageId: string) {
		if (dragOverStage === stageId) dragOverStage = null;
	}

	async function onColumnDrop(event: DragEvent, stageId: string) {
		event.preventDefault();
		dragOverStage = null;
		const id = draggingId ?? event.dataTransfer?.getData('text/plain');
		draggingId = null;
		if (!id || !board) return;

		const ticket = board.tickets.find((t) => t.id === id);
		if (!ticket || ticket.stage === stageId) return;

		const previousStage = ticket.stage;
		// Optimistic update: move the card locally right away, roll back if
		// the PATCH fails.
		board = {
			...board,
			tickets: board.tickets.map((t) => (t.id === id ? { ...t, stage: stageId } : t))
		};

		try {
			const updated = await patchKanbanTicket(id, { stage: stageId });
			board = {
				...board,
				tickets: board.tickets.map((t) => (t.id === id ? updated : t))
			};
		} catch (err) {
			if (err instanceof ApiError && err.status === 401) {
				flagLoginRequired();
				await goto(resolve('/login'));
				return;
			}
			// Roll back on any failure (offline, validation, etc).
			board = {
				...board,
				tickets: board.tickets.map((t) => (t.id === id ? { ...t, stage: previousStage } : t))
			};
			loadError =
				err instanceof Error ? `Failed to move ticket: ${err.message}` : 'Failed to move ticket';
		}
	}

	async function submitNewTicket() {
		if (!newTitle.trim()) {
			createError = 'Title is required';
			return;
		}
		creating = true;
		createError = null;
		try {
			await createKanbanTicket(newTitle.trim(), newBody, newRepo.trim() || undefined, newPriority);
			newTitle = '';
			newRepo = '';
			newBody = '';
			newPriority = 'medium';
			newOpen = false;
			// Simplicity over cleverness: re-fetch the whole board rather than
			// splicing the new ticket into local state by hand.
			await load();
		} catch (err) {
			if (err instanceof ApiError && err.status === 401) {
				flagLoginRequired();
				await goto(resolve('/login'));
				return;
			}
			createError = err instanceof Error ? err.message : 'Failed to create ticket';
		} finally {
			creating = false;
		}
	}
</script>

{#snippet cardSnippet(ticket: KanbanTicket)}
	<li class="kanban-card-item">
		<button
			type="button"
			class="kanban-card"
			class:dragging={draggingId === ticket.id}
			class:is-urgent={ticket.urgent}
			class:is-done={ticket.stage === 'done'}
			draggable="true"
			ondragstart={(e) => onDragStart(e, ticket)}
			ondragend={onDragEnd}
			onclick={() => openNote(ticket)}
		>
			<span class="card-title">{ticket.title}</span>
			{#if ticket.stage === 'blocked' && ticket.blocked_reason}
				<span class="card-blocked">{ticket.blocked_reason}</span>
			{/if}
			<span class="card-meta">
				{#if ticket.urgent}<Chip color="danger">urgent</Chip>{/if}
				{#if ticket.priority === 'high'}
					<Chip color="orange">high</Chip>
				{:else if ticket.priority === 'low'}
					<Chip color="dim" variant="outline">low</Chip>
				{:else}
					<Chip color="accent" variant="outline">medium</Chip>
				{/if}
				{#if ticket.repo}<span class="card-repo">{ticket.repo}</span>{/if}
				{#if ticket.updated_at}<span class="card-age">{ago(ticket.updated_at)}</span>{/if}
			</span>
		</button>
	</li>
{/snippet}

<div class="kanban-page" class:app-mode={IS_APP}>
	<div class="kanban-header">
		<div class="title-wrap">
			<SectionTitle>Kanban</SectionTitle>
			{#if board}<span class="total">{board.tickets.length} tickets</span>{/if}
		</div>
		<div class="header-actions">
			<input class="search" type="search" placeholder="Filter…" bind:value={query} />
			<button
				type="button"
				class="toggle"
				class:on={urgentOnly}
				aria-pressed={urgentOnly}
				onclick={() => (urgentOnly = !urgentOnly)}>Urgent</button
			>
			<Button variant="outline" size="sm" onclick={load}>Refresh</Button>
			<Button variant="primary" size="sm" onclick={() => (newOpen = !newOpen)}>
				{newOpen ? 'Cancel' : '+ New'}
			</Button>
		</div>
	</div>

	{#if newOpen}
		<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
		<form
			class="new-ticket"
			onkeydown={onFormKey}
			onsubmit={(e) => {
				e.preventDefault();
				void submitNewTicket();
			}}
		>
			<Input bind:el={titleEl} bind:value={newTitle} label="Title" placeholder="Ticket title" />
			<div class="kv-input-wrap">
				<label class="kv-textarea-label" for="new-ticket-body">Body</label>
				<textarea
					id="new-ticket-body"
					class="kv-textarea"
					placeholder="Describe the ticket…"
					bind:value={newBody}></textarea>
			</div>
			<div class="new-ticket-actions">
				<div class="repo">
					<Input bind:value={newRepo} label="Repo" placeholder="optional, e.g. rust_note" />
				</div>
				<div class="kv-input-wrap priority">
					<label class="kv-textarea-label" for="new-ticket-priority">Priority</label>
					<select id="new-ticket-priority" class="kv-select" bind:value={newPriority}>
						<option value="low">Low</option>
						<option value="medium">Medium</option>
						<option value="high">High</option>
					</select>
				</div>
				{#if createError}<span class="status-line error">{createError}</span>{/if}
				<span class="hint">Ctrl/⌘+Enter</span>
				<Button variant="primary" size="sm" disabled={creating} onclick={submitNewTicket}>
					{creating ? 'Creating…' : 'Create'}
				</Button>
			</div>
		</form>
	{/if}

	{#if loading}
		<p class="status-line">Loading…</p>
	{:else if loadError}
		<p class="status-line error">{loadError}</p>
	{:else}
		<div class="board">
			{#each columns as col (col.lane.id)}
				<div
					class="column"
					class:drag-over={dragOverStage === col.lane.id}
					style="--stage: {STAGE_COLOR[col.lane.id] ?? 'var(--kv-dim)'};"
					ondragover={(e) => onColumnDragOver(e, col.lane.id)}
					ondragleave={() => onColumnDragLeave(col.lane.id)}
					ondrop={(e) => onColumnDrop(e, col.lane.id)}
					role="list"
				>
					<div class="column-head">
						<span class="dot"></span>
						<span class="column-name">{col.lane.name}</span>
						<span class="column-count">{col.tickets.length}</span>
					</div>
					<ul class="column-cards">
						{#each col.tickets as ticket (ticket.id)}{@render cardSnippet(ticket)}{/each}
						{#if col.tickets.length === 0}
							<li class="column-empty">drop here</li>
						{/if}
					</ul>
				</div>
			{/each}
		</div>
	{/if}
</div>

<style>
	/* Fill the viewport below the app chrome: top nav (~51px) + content
	   gutters (2 × 14px) ≈ 5rem, plus safe-area insets. The app build has no
	   top nav, only the gutters (2rem). */
	.kanban-page {
		display: flex;
		flex-direction: column;
		height: calc(100dvh - 5rem - var(--safe-top) - var(--safe-bottom));
		min-height: 24rem;
	}
	.kanban-page.app-mode {
		height: calc(100dvh - 2rem - var(--safe-top) - var(--safe-bottom));
	}
	.kanban-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: var(--space-3);
		margin-bottom: var(--space-4);
	}
	.title-wrap {
		display: flex;
		align-items: baseline;
		gap: var(--space-4);
	}
	.total {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
	}
	.header-actions {
		display: flex;
		align-items: center;
		gap: var(--space-2);
	}
	.search {
		background: var(--surface-input);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: 4px 10px;
		width: 10rem;
		font-family: var(--font-term);
		font-size: var(--type-body);
		color: var(--kv-ink);
	}
	.search:focus {
		border-color: var(--kv-accent);
		outline: none;
	}
	.toggle {
		font-family: var(--font-pixel);
		font-size: var(--type-label);
		letter-spacing: var(--tracking-pixel);
		text-transform: uppercase;
		padding: 8px 10px;
		background: transparent;
		color: var(--kv-dim);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		cursor: pointer;
	}
	.toggle:hover {
		color: var(--kv-ink);
		border-color: var(--kv-dim);
	}
	.toggle:focus-visible {
		outline: 1px solid var(--kv-accent);
		outline-offset: 2px;
	}
	.toggle.on {
		color: var(--kv-danger);
		border-color: var(--kv-danger);
		background: color-mix(in srgb, var(--kv-danger) 10%, transparent);
	}
	.toggle.on:hover {
		color: var(--kv-danger);
		border-color: var(--kv-danger);
	}

	.new-ticket {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		padding: var(--space-5);
		margin-bottom: var(--space-4);
		background: var(--surface-card);
		border: 1px solid var(--border-accent);
		border-radius: var(--radius-card);
	}
	.kv-input-wrap {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.kv-textarea-label {
		font-family: var(--font-pixel);
		font-size: var(--type-label);
		text-transform: uppercase;
		letter-spacing: var(--tracking-pixel);
		color: var(--kv-dim);
	}
	.kv-textarea {
		width: 100%;
		box-sizing: border-box;
		background: var(--surface-input);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: var(--space-2) 10px;
		font-family: var(--font-term);
		font-size: var(--type-body);
		color: var(--kv-ink);
		min-height: 200px;
		resize: vertical;
		line-height: 1.3;
	}
	.kv-textarea:focus {
		border-color: var(--kv-accent);
		outline: none;
	}
	.kv-select {
		background: var(--surface-input);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: 9px 10px;
		font-family: var(--font-term);
		font-size: var(--type-body);
		color: var(--kv-ink);
		cursor: pointer;
	}
	.kv-select:focus {
		border-color: var(--kv-accent);
		outline: none;
	}
	.new-ticket-actions {
		display: flex;
		align-items: flex-end;
		flex-wrap: wrap;
		gap: var(--space-4);
	}
	.new-ticket-actions .repo {
		flex: 0 1 16rem;
		min-width: 10rem;
	}
	.new-ticket-actions .priority {
		gap: var(--space-2);
		margin-right: auto;
	}
	.new-ticket-actions .status-line,
	.new-ticket-actions .hint {
		padding-bottom: 8px;
	}
	.hint {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
	}

	.board {
		flex: 1;
		min-height: 0;
		display: grid;
		grid-auto-flow: column;
		grid-auto-columns: minmax(15rem, 1fr);
		gap: var(--space-4);
		overflow-x: auto;
		padding-bottom: var(--space-3);
	}
	.column {
		display: flex;
		flex-direction: column;
		min-height: 0;
		background: var(--surface-card);
		border: 1px solid var(--border-default);
		border-top: 2px solid var(--stage);
		border-radius: var(--radius-card);
		padding: var(--space-3);
		transition:
			border-color 120ms linear,
			background 120ms linear;
	}
	.column.drag-over {
		border-color: var(--stage);
		background: color-mix(in srgb, var(--stage) 6%, var(--surface-card));
	}
	.column-head {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		padding: var(--space-1) var(--space-1) var(--space-3);
	}
	.dot {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--stage);
	}
	.column-name {
		font-family: var(--font-pixel);
		font-size: var(--type-label);
		letter-spacing: var(--tracking-pixel);
		text-transform: uppercase;
		color: var(--kv-ink);
	}
	.column-count {
		margin-left: auto;
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
		background: var(--surface-raised);
		border-radius: var(--radius-control);
		padding: 0 7px;
	}

	.column-cards {
		list-style: none;
		margin: 0;
		padding: 0 2px 0 0;
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		flex: 1;
		overflow-y: auto;
		scrollbar-width: thin;
		scrollbar-color: var(--kv-faint) transparent;
	}
	.column-cards::-webkit-scrollbar {
		width: 6px;
	}
	.column-cards::-webkit-scrollbar-thumb {
		background: var(--kv-faint);
		border-radius: 3px;
	}
	.column-cards::-webkit-scrollbar-thumb:hover {
		background: var(--kv-dim);
	}
	.column-empty {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
		text-align: center;
		padding: var(--space-5) 0;
		border: 1px dashed var(--border-default);
		border-radius: var(--radius-control);
	}

	.kanban-card-item {
		list-style: none;
	}
	.kanban-card {
		width: 100%;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		text-align: left;
		background: var(--surface-raised);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: 10px 12px;
		cursor: grab;
		transition:
			border-color 120ms linear,
			transform 120ms ease;
	}
	.kanban-card:hover {
		border-color: var(--stage);
		transform: translateY(-1px);
	}
	.kanban-card:focus-visible {
		outline: 1px solid var(--kv-accent);
		outline-offset: 2px;
	}
	.kanban-card.dragging {
		opacity: 0.4;
	}
	.kanban-card.is-urgent {
		border-left: 2px solid var(--kv-danger);
	}
	.kanban-card.is-done {
		opacity: 0.6;
	}
	.card-title {
		font-family: var(--font-term);
		font-size: var(--type-data);
		line-height: 1.15;
		color: var(--kv-ink);
		overflow-wrap: anywhere;
		display: -webkit-box;
		-webkit-line-clamp: 4;
		line-clamp: 4;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}
	.card-meta {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: var(--space-2);
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
	}
	.card-meta:empty {
		display: none;
	}
	.card-repo {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 100%;
	}
	.card-age {
		margin-left: auto;
		color: var(--kv-dim);
	}
	.card-blocked {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-danger);
		background: color-mix(in srgb, var(--kv-danger) 10%, transparent);
		border-radius: var(--radius-control);
		padding: 2px 6px;
	}

	.status-line {
		font-family: var(--font-term);
		font-size: var(--type-body);
		color: var(--kv-dim);
	}
	.status-line.error {
		color: var(--kv-danger);
	}
</style>
