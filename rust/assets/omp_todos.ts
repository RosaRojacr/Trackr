import { createHash, randomBytes as todoRandomBytes, randomUUID as todoRandomUUID } from "node:crypto";
import { closeSync, constants, fstatSync, openSync, writeSync } from "node:fs";
import type {
	ExtensionAPI as TodoExtensionAPI, ExtensionContext as TodoExtensionContext,
	NativeTodoSnapshot as TodoSnapshot, NativeTodoTransitionRequest as TodoRequest,
	NativeTodoTransitionReceipt as TodoReceipt,
} from "@oh-my-pi/pi-coding-agent";

type TodoBridgeOptions = {
	apiUrl: string;
	// The root decides whether this is an ordinary/manual session or an
	// owned operation that still requires exact Trackr acknowledgements.
	nativeOffline?: (transportFailed?: boolean) => boolean;
	questionIdentity: (ctx: TodoExtensionContext) => Readonly<{
		instance_id: string; session_id: string; session_file: string | null; cwd: string;
	}> | undefined;
};
type TodoBridge = { sync: (ctx: TodoExtensionContext, explicit?: boolean) => Promise<void>; readonly failure: string | undefined;
	connected(ctx: TodoExtensionContext): boolean };
type TodoSourceRegistration = {
	id: string; token: string; key: string; apiUrl: string; nativeInstance: string; session: string;
	ctx: TodoExtensionContext; sequence: number; life: AbortController;
	publication?: string; acknowledgement?: string; command?: TodoRequest;
	lastPayload?: string; heartbeatAt: number; polledAt: number;
};

// Native snapshot protocol v1 supplies text rather than an error code. Only
// this exact pending observation is transient; storage and transport errors aren't.
const confirmationRace = "Todo state changed during persistence confirmation.";
const pendingStatus = "Trackr todos: Waiting to confirm the saved list.";
const unsupportedStatus = "Trackr todo sync is unavailable in this OMP build. Use Trackr’s bundled OMP to sync native todos.";
const confirmationGraceMs = 10_000;
class TodoNetworkError extends Error {}

class TodoTransportError extends Error {
	constructor(readonly status: number, detail: string) { super(`HTTP ${status}: ${detail}`); }
}

/** Check transport limits, never cut a canonical list down to fit them. */
function todoSnapshotPayload(snapshot: TodoSnapshot): string {
	if (snapshot.protocolVersion !== 1 || !snapshot.sourceInstanceId || !snapshot.sessionId ||
		!Array.isArray(snapshot.phases)) throw new Error("Trackr doesn't support this OMP todo snapshot format.");
	if (snapshot.phases.length > 256) throw new Error("The OMP todo list exceeds Trackr's limit of 256 phases. Nothing was truncated.");
	let items = 0;
	for (const phase of snapshot.phases) {
		if (Buffer.byteLength(phase.name, "utf8") > 4096) throw new Error("A phase title exceeds Trackr's limit of 4,096 bytes. Nothing was truncated.");
		items += phase.tasks.length;
		for (const task of phase.tasks) {
			if (Buffer.byteLength(task.content, "utf8") > 32768) throw new Error("A todo item exceeds Trackr's limit of 32,768 bytes. Nothing was truncated.");
		}
	}
	if (items > 4096) throw new Error("The OMP todo list exceeds Trackr's limit of 4,096 items. Nothing was truncated.");
	const serialized = JSON.stringify(snapshot);
	if (Buffer.byteLength(serialized, "utf8") > 1048576) throw new Error("The todo snapshot exceeds Trackr's limit of 1,048,576 bytes. Nothing was truncated.");
	return serialized;
}

/** One transport per loaded interactive root. No tools, prompts, task dispatch, or extra OMP session. */
export function installTodos(pi: TodoExtensionAPI, options: TodoBridgeOptions): TodoBridge {
	// Native source identities must not share controllers with the v1 SDK adapter.
	const key = Symbol.for("herdr-trackr.todos.v2");
	type Controller = TodoBridge & { apiUrl: string; readonly status: string; readonly failure: string | undefined };
	type Registry = { controllers: WeakMap<TodoExtensionAPI, Controller>; sources: Map<string, Controller> };
	const globals = globalThis as typeof globalThis & { [key: symbol]: Registry | undefined };
	const registry: Registry = globals[key] ??= { controllers: new WeakMap(), sources: new Map() };
	const apiUrl = () => options.apiUrl.replace(/\/$/, "");
	const existing = registry.controllers.get(pi);
	if (existing) {
		if (existing.apiUrl !== apiUrl()) throw new Error("This OMP session already syncs todos with another Trackr server.");
		return existing;
	}
	let source: TodoSourceRegistration | undefined;
	let latest: TodoExtensionContext | undefined;
	let timer: Timer | undefined;
	let timerContext: TodoExtensionContext | undefined;
	let running: Promise<void> | undefined;
	let requestedSync = 0;
	let completedSync = 0;
	let dirty = false;
	let stopped = false;
	let epoch = 0;
	let status = "Trackr todos: Not synced";
	let failure: string | undefined;
	let delegated = false;
	let pending: { source: TodoSourceRegistration; branch: string; since: number } | undefined;

	const show = (ctx: TodoExtensionContext, text: string, error = false) => {
		status = text;
		ctx.ui.setStatus("trackr-todos", text);
		if (error && failure !== text && text !== pendingStatus) {
			console.error(text);
			ctx.ui.notify(text, "error");
		}
		failure = error ? text : undefined;
	};
	const offline = (ctx: TodoExtensionContext) => {
		pending = undefined;
		status = "Trackr todos: Offline. You can still use todos in OMP.";
		failure = status;
		ctx.ui.setStatus("trackr-todos", undefined);
	};
	const failed = (ctx: TodoExtensionContext, error: unknown) => {
		pending = undefined;
		show(ctx, `Trackr todos: Sync failed — ${error instanceof Error ? error.message : String(error)}`, true);
	};
	const active = (registration: TodoSourceRegistration, version: number) =>
		!stopped && epoch === version && source === registration &&
		registration.apiUrl === apiUrl() &&
		registry.sources.get(registration.key) === controller &&
		latest?.sessionManager.getSessionId() === registration.session &&
		registration.ctx.sessionManager.getSessionId() === registration.session;
	const nextSequence = (registration: TodoSourceRegistration) => {
		if (registration.sequence >= Number.MAX_SAFE_INTEGER) throw new Error("This todo source reached its update limit. Restart the extension to register a new source.");
		return ++registration.sequence;
	};
	const post = async <T>(registration: TodoSourceRegistration, path: string, body: string, closing = false): Promise<T> => {
		let response: Response;
		try {
			response = await fetch(`${registration.apiUrl}/api/todo-sources${path}`, {
				method: "POST", headers: { "Content-Type": "application/json" }, body,
				signal: closing ? AbortSignal.timeout(3000) : AbortSignal.any([registration.life.signal, AbortSignal.timeout(3000)]),
			});
		} catch (error) { throw new TodoNetworkError(error instanceof Error ? error.message : String(error), { cause: error }); }
		if ([502, 503, 504].includes(response.status)) throw new TodoNetworkError(`Trackr unavailable (HTTP ${response.status})`);
		if (!response.ok) throw new TodoTransportError(response.status, await response.text());
		return await response.json() as T;
	};
	const acknowledge = async (registration: TodoSourceRegistration, closing = false) => {
		if (!registration.acknowledgement) return;
		await post(registration, `/${registration.id}/receipts`, registration.acknowledgement, closing);
		registration.acknowledgement = undefined;
		registration.command = undefined;
		// Receipts consume the same sequence space and replace the server's snapshot.
		// The next publication must have a new sequence, not reuse an old heartbeat.
		registration.lastPayload = undefined;
	};
	const clearTimer = () => {
		if (timer !== undefined) timerContext?.clearTimer(timer);
		timer = undefined;
		timerContext = undefined;
	};
	const schedule = (ctx: TodoExtensionContext) => {
		if (timer !== undefined) return;
		timerContext = ctx;
		timer = ctx.setInterval(() => { if (latest) return controller.sync(latest); }, 2000);
	};
	const retire = async () => {
		const registration = source;
		if (!registration) return;
		source = undefined;
		clearTimer();
		registration.life.abort();
		// A real receipt is still evidence after a session switch. Never fabricate a
		// replacement result if delivery fails; the backend retains uncertainty.
		try { await acknowledge(registration, true); } catch (error) { failed(registration.ctx, error); }
		try {
			await post(registration, `/${registration.id}/close`, JSON.stringify({ publication_token: registration.token }), true);
		} catch (error) {
			if (!(error instanceof TodoNetworkError && options.nativeOffline?.(true))) failed(registration.ctx, new Error(`Couldn't disconnect the previous todo source. Its registration expires within 45 seconds. ${error instanceof Error ? error.message : String(error)}`));
		}
		// Keep ownership while final evidence/close drains; duplicate connectors
		// must wait for this serialized retirement before claiming a new source.
		if (registry.sources.get(registration.key) === controller) registry.sources.delete(registration.key);
	};
	const publish = async (registration: TodoSourceRegistration, snapshot: TodoSnapshot) => {
		const send = async () => {
			try {
				const accepted = await post<{ id: string; sequence: number }>(registration, "", registration.publication!);
				if (accepted.id !== registration.id || accepted.sequence !== registration.sequence) throw new Error("Trackr confirmed a different todo source or update number.");
				registration.publication = undefined;
				registration.heartbeatAt = Date.now();
			} catch (error) {
				// A definite validation rejection can be corrected by a later native
				// snapshot. Ambiguous transport failures retry the identical body.
				if (error instanceof TodoTransportError && (error.status === 400 || error.status === 413 || error.status === 422)) {
					registration.publication = undefined;
					registration.lastPayload = undefined;
				}
				throw error;
			}
		};
		if (registration.publication) await send();
		const native = todoSnapshotPayload(snapshot);
		const identity = options.questionIdentity(registration.ctx);
		const questionInstance = identity?.session_id === snapshot.sessionId && identity.session_file === snapshot.sessionFile &&
			identity.cwd === registration.ctx.cwd ? identity.instance_id : null;
		const metadata = {
			cwd: registration.ctx.cwd, title: pi.getSessionName() || `OMP ${snapshot.sessionId}`,
			question_instance_id: questionInstance,
		};
		const payload = `${JSON.stringify(metadata)}\n${native}`;
		const changed = payload !== registration.lastPayload;
		if (!changed && Date.now() - registration.heartbeatAt < 10000) return;
		const sequence = changed ? nextSequence(registration) : registration.sequence;
		registration.publication = JSON.stringify({
			source_id: registration.id, publication_token: registration.token, sequence, ...metadata, snapshot,
		});
		registration.lastPayload = payload;
		await send();
	};
	const cycle = async () => {
		const ctx = latest;
		const version = epoch;
		if (!ctx || stopped || !ctx.hasUI) return;
		const capability = ctx.todos;
		if (!capability || typeof capability.snapshot !== "function" || typeof capability.apply !== "function") {
			// An optional runtime feature, not a transport fault. Don't poll or
			// alert, but never let a required publication pass its guard.
			clearTimer();
			if (source) await retire();
			delegated = false;
			pending = undefined;
			if (status !== unsupportedStatus) ctx.ui.setStatus("trackr-todos", undefined);
			status = unsupportedStatus;
			failure = status;
			return;
		}
		if (options.nativeOffline?.()) {
			// Let the question connector probe for reconnection. Native todo
			// tools and ordinary turn hooks need neither a snapshot nor HTTP.
			schedule(ctx);
			offline(ctx);
			return;
		}
		const session = ctx.sessionManager.getSessionId();
		let snapshot = await capability.snapshot();
		if (stopped || version !== epoch || ctx.sessionManager.getSessionId() !== session) return;
		if (snapshot.sessionId !== session) throw new Error("This todo snapshot belongs to a different OMP session.");
		const sourceKey = `${snapshot.sourceInstanceId}\u0000${snapshot.sessionId}`;
		const endpoint = apiUrl();
		if (source && (source.key !== sourceKey || source.apiUrl !== endpoint)) await retire();
		if (stopped || version !== epoch || ctx.sessionManager.getSessionId() !== session) return;
		if (endpoint !== apiUrl()) { dirty = true; return; }
		const owner = registry.sources.get(sourceKey);
		if (owner && owner !== controller) {
			if (owner.apiUrl !== endpoint) throw new Error("This todo source is already registered with another Trackr server.");
			clearTimer();
			await owner.sync(ctx);
			delegated = true;
			status = owner.status;
			failure = owner.failure;
			return;
		}
		if (!source) {
			delegated = false;
			source = {
				id: todoRandomUUID(), token: todoRandomBytes(32).toString("hex"), key: sourceKey, apiUrl: endpoint,
				nativeInstance: snapshot.sourceInstanceId, session: snapshot.sessionId,
				ctx, sequence: 0, life: new AbortController(), heartbeatAt: 0, polledAt: 0,
			};
			registry.sources.set(sourceKey, controller);
		}
		const registration = source;
		registration.ctx = ctx;
		schedule(ctx);
		if (registration.acknowledgement) {
			await acknowledge(registration);
			snapshot = await capability.snapshot();
			if (!active(registration, version)) return;
			if (snapshot.sourceInstanceId !== registration.nativeInstance || snapshot.sessionId !== registration.session) { dirty = true; return; }
		}
		await publish(registration, snapshot);
		if (!active(registration, version)) return;
		if (!registration.command && Date.now() - registration.polledAt >= 2000) {
			const result = await post<{ commands: TodoRequest[] }>(registration, `/${registration.id}/poll`, JSON.stringify({ publication_token: registration.token }));
			if (!Array.isArray(result.commands) || result.commands.length > 1) throw new Error("Trackr returned an invalid list of todo commands.");
			registration.polledAt = Date.now();
			registration.command = result.commands[0];
		}
		if (!active(registration, version)) return;
		const command = registration.command;
		if (command) {
			// Re-read immediately before apply: a poll response may cross a session
			// switch. Native apply also guards branch, generation and revision.
			const current = await capability.snapshot();
			if (!active(registration, version)) return;
			if (current.sourceInstanceId !== registration.nativeInstance || current.sessionId !== registration.session) { dirty = true; return; }
			if (command.sourceInstanceId !== current.sourceInstanceId || command.sessionId !== current.sessionId) throw new Error("This todo command belongs to a different OMP instance or session. It wasn't applied.");
			const receipt: TodoReceipt = await capability.apply(command);
			if (receipt.requestId !== command.requestId || receipt.snapshot.sourceInstanceId !== registration.nativeInstance ||
				receipt.snapshot.sessionId !== registration.session || !["applied", "replayed", "rejected", "uncertain"].includes(receipt.outcome)) {
				throw new Error("The OMP response doesn't match this todo request or source. Trackr didn't receive the returned snapshot.");
			}
			todoSnapshotPayload(receipt.snapshot);
			registration.acknowledgement = JSON.stringify({
				publication_token: registration.token, sequence: nextSequence(registration), receipt,
			});
			await acknowledge(registration);
			if (!active(registration, version)) return;
			snapshot = receipt.snapshot;
		}
		if (snapshot.durability === "pending" && snapshot.error === confirmationRace) {
			const now = Date.now();
			if (pending?.source !== registration || pending.branch !== snapshot.branchId) {
				pending = { source: registration, branch: snapshot.branchId, since: now };
			}
			// Still a failure for callers that require a committed snapshot.
			show(ctx, now - pending.since < confirmationGraceMs ? pendingStatus :
				"Trackr todos: Still can't confirm whether the list was saved.", true);
		} else {
			pending = undefined;
			show(ctx, snapshot.error ? `Trackr todos: OMP reports ${snapshot.durability} — ${snapshot.error}` : `Trackr todos: Live (${snapshot.durability})`, snapshot.error !== null);
		}
	};
	const controller: Controller = {
		get apiUrl() { return apiUrl(); },
		get status() { return status; },
		get failure() { return failure; },
		connected(ctx) {
			return !!source && !stopped && !delegated && !failure && !options.nativeOffline?.()
				&& source.heartbeatAt > 0 && Date.now() - Math.max(source.heartbeatAt, source.polledAt) < 10_000
				&& active(source, epoch) && ctx.sessionManager.getSessionId() === source.session
				&& ctx.sessionManager.getSessionFile() === source.ctx.sessionManager.getSessionFile();
		},
		async sync(ctx, explicit = false) {
			// Headless child agents must not claim or retire an interactive root's source.
			if (!ctx.hasUI || stopped) return;
			latest = ctx;
			const requested = ++requestedSync;
			while (!stopped && completedSync < requested) {
				if (!running) {
					const through = requestedSync;
					running = (async () => {
						try {
							dirty = false;
							await cycle();
							if (dirty && !stopped) { dirty = false; await cycle(); }
						} catch (error) {
							if (!stopped) {
								if (error instanceof TodoNetworkError && options.nativeOffline?.(true) && !source?.acknowledgement) offline(ctx);
								else failed(ctx, error);
							}
						}
						finally { completedSync = through; }
					})();
				}
				// A caller arriving after a cycle captured its snapshot must await a
				// later cycle, not inherit a stale success from an in-flight publish.
				const pending = running;
				try { await pending; } finally { if (running === pending) running = undefined; }
			}
			if (explicit) ctx.ui.notify(status, failure && status !== pendingStatus && status !== unsupportedStatus ? "error" : "info");
		},
	};
	registry.controllers.set(pi, controller);
	const activate = async (_event: unknown, ctx: TodoExtensionContext) => {
		if (!ctx.hasUI) return;
		epoch++;
		await controller.sync(ctx);
	};
	pi.on("session_start", activate);
	pi.on("session_switch", activate);
	pi.on("session_branch", activate);
	pi.on("session_tree", activate);
	pi.on("session_compact", activate);
	pi.on("tool_execution_end", (_event, ctx) => controller.sync(ctx));
	pi.on("agent_end", (_event, ctx) => controller.sync(ctx));
	pi.on("session_shutdown", async (_event, ctx) => {
		if (!ctx.hasUI) return;
		stopped = true;
		epoch++;
		clearTimer();
		source?.life.abort();
		await running;
		await retire();
		if (!delegated) ctx.ui.setStatus("trackr-todos", undefined);
	});
	pi.registerCommand("trackr-todos", {
		description: "Sync this root session's OMP todos with Trackr without starting any tasks",
		handler: async (args, ctx) => {
			if (args.trim()) { ctx.ui.notify("Usage: /trackr-todos (no arguments)", "error"); return; }
			await controller.sync(ctx, true);
		},
	});
	return controller;
}

type Status = "running" | "completed" | "failed" | "aborted" | "unknown";
export type ChildRow = { id: string; agent: string; task: string; status: Status; result: string | null };
type RecordValue = Record<string, unknown>;
const record = (v: unknown): RecordValue => v && typeof v === "object" ? v as RecordValue : {};
const string = (v: unknown) => typeof v === "string" ? v : "";
const bounded = (s: string, max: number) => {
	if (s.length * 3 <= max) return s;
	const bytes = Buffer.from(s.slice(0, max), "utf8");
	if (bytes.length <= max && s.length <= max) return s;
	let end = Math.min(bytes.length, max);
	while (end > 0 && (bytes[end] & 0xc0) === 0x80) end--;
	return bytes.subarray(0, end).toString("utf8");
};
const progressStatus = (s: unknown): Status => s === "started" || s === "running" ? "running" :
	s === "completed" || s === "failed" || s === "aborted" ? s : "unknown";
type Publish = (row: ChildRow, witness: string) => void;

/** Observe only the root's actual tool calls, never a name printed by an agent.
 * Bus frames without a matching parent call (notably 18.22.1 eval agent())
 * cannot establish a child's origin. The session bus is not a turn identity. */
export function installSubagentObserver(pi: TodoExtensionAPI, capture: (ctx: TodoExtensionContext, call: string) => Publish | undefined) {
	type Call = { ctx: TodoExtensionContext; session: string; file: string | undefined; publish: Publish; rows: Map<string, ChildRow> };
	const calls = new Map<string, Call>();
	const targets = new Map<string, Call>();
	const update = (call: Call, v: RecordValue, status: Status, result: string | null) => {
		const manager = call.ctx.sessionManager;
		if (manager.getSessionId() !== call.session || manager.getSessionFile() !== call.file) return;
		const id = string(v.id), agent = string(v.agent);
		if (!id || !agent || id.length > 256 || agent.length > 256) return;
		const prev = call.rows.get(id);
		if ((prev && prev.agent !== agent) || (targets.has(id) && targets.get(id) !== call)) return;
		const task = bounded(string(v.assignment) || string(v.task) || prev?.task || "", 32 * 1024);
		// A later 'pending' toolResult is older than a bus start; a progress
		// frame is never a substitute for an already captured terminal output.
		if (prev && (status === "unknown" || (status === "running" && ["completed","failed","aborted"].includes(prev.status)))) status = prev.status;
		result = result === null ? prev?.result ?? null : bounded(result, 16 * 1024);
		if (prev && prev.task === task && prev.status === status && prev.result === result) return;
		const witness = manager.getLeafId();
		if (!witness) return;
		const row = { id, agent, task, status, result };
		call.publish(row, witness);
		call.rows.set(id, row);
		targets.set(id, call);
	};
	pi.on("tool_execution_start", (e, ctx) => {
		if (!ctx.hasUI || ctx.agent?.kind === "sub" || (e.toolName !== "task" && e.toolName !== "eval") || !e.toolCallId) return;
		const publish = capture(ctx, e.toolCallId);
		if (publish) calls.set(e.toolCallId, { ctx, session: ctx.sessionManager.getSessionId(), file: ctx.sessionManager.getSessionFile(), publish, rows: new Map() });
	});
	const details = (name: string, id: string, payload: unknown) => {
		const d = record(record(payload).details);
		if (name === "wait" && d.op === "wait" && Array.isArray(d.jobs)) {
			for (const job of d.jobs) {
				if (job?.type !== "task" || job.id !== job.agentUrlId) continue;
				const target = targets.get(job.id), prev = target?.rows.get(job.id);
				if (target && prev) update(target, prev, job.status === "cancelled" ? "aborted" : progressStatus(job.status),
					typeof job.resultText === "string" ? job.resultText : null);
			}
			return;
		}
		const call = calls.get(id);
		if (!call) return;
		if (name === "task") {
			if (Array.isArray(d.progress)) for (const p of d.progress) update(call, record(p), progressStatus(record(p).status), null);
			if (Array.isArray(d.results)) for (const r of d.results) {
				const v = record(r);
				const status = v.aborted === true ? "aborted" : typeof v.exitCode !== "number" ? "unknown" : v.exitCode !== 0 || typeof v.error === "string" ? "failed" : "completed";
				const text = string(v.output) || string(v.error) || string(v.abortReason) || string(v.stderr);
				update(call, v, status, text || null);
			}
		} else if (name === "eval") {
			// wait(handles) can refer to a prior turn: update known IDs only.
			for (const cell of Array.isArray(d.cells) ? d.cells : []) for (const event of Array.isArray(cell?.statusEvents) ? cell.statusEvents : []) {
				const target = targets.get(event?.id);
				if (target && event.op === "agent") update(target, record(event), progressStatus(event.status), null);
			}
		}
	};
	pi.on("tool_execution_update", (e, ctx) => { if (ctx.hasUI) details(e.toolName, e.toolCallId, e.partialResult); });
	pi.on("tool_execution_end", (e, ctx) => { if (ctx.hasUI) details(e.toolName, e.toolCallId, e.result); });
	pi.on("message_end", (e, ctx) => {
		if (!ctx.hasUI) return;
		const m = record(e.message), jobs = record(m.details).jobs;
		if (m.customType !== "async-result" || m.attribution !== "agent" || !Array.isArray(jobs)) return;
		for (const job of jobs) {
			if (job?.type !== "task" || job.jobId !== job.agentId) continue;
			const call = targets.get(job.agentId), prev = call?.rows.get(job.agentId);
			if (!call || !prev) continue;
			const single = jobs.length === 1 && (typeof m.content === "string" ? m.content :
				Array.isArray(m.content) ? m.content.find(p => p?.type === "text")?.text : undefined);
			update(call, prev, job.status === "cancelled" ? "aborted" : progressStatus(job.status), prev.result ?? (typeof single === "string" ? single : null));
		}
	});
	let unsubscribe: (() => void)[] = [];
	pi.on("session_start", (_e, ctx) => {
		if (!ctx.hasUI || !pi.events || unsubscribe.length) return;
		unsubscribe = ["lifecycle", "progress"].map(channel => pi.events.on(`task:subagent:${channel}`, data => {
			const frame = record(data), call = calls.get(string(frame.parentToolCallId));
			if (!call) return;
			const v = channel === "progress" ? record(frame.progress) : frame;
			update(call, v, progressStatus(v.status), null);
		}));
	});
	const reset = () => { calls.clear(); targets.clear(); };
	pi.on("session_switch", reset);
	pi.on("session_branch", reset);
	pi.on("session_tree", reset);
	pi.on("session_shutdown", () => { reset(); for (const off of unsubscribe) off(); unsubscribe = []; });
	return reset;
}

/** A private Trackr event log next to extension state, never in the OMP journal.
 * It contains changed projected rows only, not raw frames, tokens, tool args or prompts. */
export function installExternalSubagents(pi: TodoExtensionAPI, statePath: string, todos: TodoBridge) {
	let full: string | undefined;
	installSubagentObserver(pi, (ctx, call) => {
		if (!todos.connected(ctx)) return;
		const file = ctx.sessionManager.getSessionFile(), session = ctx.sessionManager.getSessionId(), pane = process.env.HERDR_PANE_ID;
		if (!file || !session || !pane) return;
		const digest = createHash("sha256").update(file).update("\0").update(session).update("\0").update(pane).digest("hex");
		if (full === digest) return;
		return (row, witness) => {
			if (full === digest || !todos.connected(ctx)) return;
			const fd = openSync(`${statePath}.children-${digest}`, constants.O_CREAT | constants.O_APPEND | constants.O_WRONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK, 0o600);
			try {
				const stat = fstatSync(fd);
				if (!stat.isFile() || stat.nlink !== 1 || stat.uid !== process.getuid?.() || (stat.mode & 0o077) !== 0) throw new Error("Trackr child evidence file is not private");
				const data = Buffer.from(JSON.stringify({ call, witness, row }) + "\n");
				if (stat.size + data.byteLength > 8 * 1024 * 1024) { full = digest; return; }
				writeSync(fd, data);
			} finally { closeSync(fd); }
		};
	});
}
