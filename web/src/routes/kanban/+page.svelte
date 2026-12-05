<script lang="ts">
	// Kanban board — one column per swimlane (config order), cards draggable
	// between columns. Tickets are git-backed notes; dragging a card calls
	// PATCH /api/kanban/tickets/:id optimistically (see docs/kanban.md).
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { ApiError } from '$lib/api/client';
	import { flagLoginRequired } from '$lib/stores/auth';
	import { encodeNotePath } from '$lib/notes/path';
	import {
		fetchKanbanBoard,
		createKanbanTicket,
		patchKanbanTicket,
		type KanbanBoard,
		type KanbanTicket
	} from '$lib/notes/kanban';
	import Card from '$lib/design/Card.svelte';
	import Button from '$lib/design/Button.svelte';
	import Chip from '$lib/design/Chip.svelte';
	import Input from '$lib/design/Input.svelte';
	import SectionTitle from '$lib/design/SectionTitle.svelte';

	let board = $state<KanbanBoard | null>(null);
	let loading = $state(true);
	let loadError = $state<string | null>(null);

	let newOpen = $state(false);
	let newTitle = $state('');
	let newRepo = $state('');
	let newBody = $state('');
	let creating = $state(false);
	let createError = $state<string | null>(null);

	let draggingId = $state<string | null>(null);
	let dragOverStage = $state<string | null>(null);

	const columns = $derived(
		board
			? board.swimlanes.map((lane) => ({
					lane,
					tickets: board!.tickets.filter((t) => t.stage === lane.id)
				}))
			: []
	);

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
			await createKanbanTicket(newTitle.trim(), newBody, newRepo.trim() || undefined);
			newTitle = '';
			newRepo = '';
			newBody = '';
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
			draggable="true"
			ondragstart={(e) => onDragStart(e, ticket)}
			ondragend={onDragEnd}
			onclick={() => openNote(ticket)}
		>
			<span class="card-head">
				<span class="card-title">{ticket.title}</span>
				{#if ticket.urgent}<Chip color="danger">urgent</Chip>{/if}
			</span>
			{#if ticket.repo}<span class="card-repo">{ticket.repo}</span>{/if}
			{#if ticket.stage === 'blocked' && ticket.blocked_reason}
				<span class="card-blocked">blocked: {ticket.blocked_reason}</span>
			{/if}
			{#if ticket.stage_description}
				<span class="card-stage-desc">{ticket.stage_description}</span>
			{/if}
		</button>
	</li>
{/snippet}

<div class="kanban-page">
	<div class="kanban-header">
		<SectionTitle>Kanban</SectionTitle>
		<div class="header-actions">
			<Button variant="outline" size="sm" onclick={load}>Refresh</Button>
			<Button variant="primary" size="sm" onclick={() => (newOpen = !newOpen)}>
				{newOpen ? 'Cancel' : '+ New ticket'}
			</Button>
		</div>
	</div>

	{#if newOpen}
		<Card class="new-ticket-card">
			<div class="new-ticket-form">
				<Input bind:value={newTitle} label="Title" placeholder="Ticket title" />
				<Input bind:value={newRepo} label="Repo (optional)" placeholder="e.g. rust_note" />
				<div class="kv-input-wrap">
					<label class="kv-textarea-label" for="new-ticket-body">Body</label>
					<textarea
						id="new-ticket-body"
						class="kv-textarea"
						placeholder="Describe the ticket…"
						bind:value={newBody}></textarea>
				</div>
				{#if createError}<p class="status-line error">{createError}</p>{/if}
				<div class="new-ticket-actions">
					<Button variant="primary" size="sm" disabled={creating} onclick={submitNewTicket}>
						{creating ? 'Creating…' : 'Create'}
					</Button>
				</div>
			</div>
		</Card>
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
					ondragover={(e) => onColumnDragOver(e, col.lane.id)}
					ondragleave={() => onColumnDragLeave(col.lane.id)}
					ondrop={(e) => onColumnDrop(e, col.lane.id)}
					role="list"
				>
					<div class="column-head">
						<span class="column-name">{col.lane.name}</span>
						<span class="column-count">{col.tickets.length}</span>
					</div>
					<ul class="column-cards">
						{#each col.tickets as ticket (ticket.id)}{@render cardSnippet(ticket)}{/each}
						{#if col.tickets.length === 0}
							<li class="column-empty">—</li>
						{/if}
					</ul>
				</div>
			{/each}
		</div>
	{/if}
</div>

<style>
	.kanban-page {
		max-width: 100%;
		margin: 0 auto;
	}
	.kanban-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		margin-bottom: var(--space-4);
		gap: var(--space-3);
	}
	.header-actions {
		display: flex;
		align-items: center;
		gap: var(--space-2);
	}

	.new-ticket-form {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		margin-bottom: var(--space-4);
	}
	.kv-textarea-label {
		font-family: var(--font-pixel);
		font-size: var(--type-label);
		text-transform: uppercase;
		letter-spacing: var(--tracking-pixel);
		color: var(--kv-dim);
	}
	.kv-textarea {
		background: var(--surface-input);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: var(--space-2) 10px;
		font-family: var(--font-term);
		font-size: var(--type-body);
		color: var(--kv-ink);
		min-height: 5rem;
		resize: vertical;
	}
	.kv-textarea:focus {
		border-color: var(--kv-accent);
		outline: none;
	}
	.new-ticket-actions {
		display: flex;
		justify-content: flex-end;
	}

	.board {
		display: flex;
		align-items: flex-start;
		gap: var(--space-3);
		overflow-x: auto;
		padding-bottom: var(--space-3);
	}
	.column {
		flex: 0 0 16rem;
		background: var(--surface-card);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-card);
		padding: var(--space-3);
		min-height: 6rem;
		transition: border-color 120ms linear;
	}
	.column.drag-over {
		border-color: var(--kv-accent);
	}
	.column-head {
		display: flex;
		align-items: center;
		gap: var(--space-2);
		padding-bottom: var(--space-2);
		margin-bottom: var(--space-2);
		border-bottom: 1px solid var(--border-default);
	}
	.column-name {
		font-family: var(--font-pixel);
		font-size: var(--type-label);
		letter-spacing: var(--tracking-pixel);
		text-transform: uppercase;
		color: var(--kv-dim);
	}
	.column-count {
		margin-left: auto;
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
	}

	.column-cards {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-height: 2rem;
	}
	.column-empty {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-faint);
		text-align: center;
		padding: var(--space-3) 0;
	}

	.kanban-card-item {
		list-style: none;
	}
	.kanban-card {
		width: 100%;
		display: flex;
		flex-direction: column;
		gap: 4px;
		text-align: left;
		background: var(--surface-raised);
		border: 1px solid var(--border-default);
		border-radius: var(--radius-control);
		padding: var(--space-2) 10px;
		cursor: grab;
	}
	.kanban-card.dragging {
		opacity: 0.5;
	}
	.card-head {
		display: flex;
		align-items: center;
		gap: var(--space-2);
	}
	.card-title {
		font-family: var(--font-term);
		font-size: var(--type-data);
		color: var(--kv-ink);
		flex: 1;
	}
	.card-repo {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-dim);
	}
	.card-blocked {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-danger);
	}
	.card-stage-desc {
		font-family: var(--font-term);
		font-size: var(--type-meta);
		color: var(--kv-faint);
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
