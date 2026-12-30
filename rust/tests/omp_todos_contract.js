import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { installSubagentObserver, installTodos } from "./todos";

// Exercise the actual 18.22.1 event and async wait shapes; requested names,
// missing parent IDs, another branch and unrelated job batches are not children.
{
	const hooks = new Map(), bus = new Map(), rows = [];
	const pi = { on: (name, cb) => hooks.set(name, cb), events: { on: (name, cb) => {
		bus.set(name, cb); return () => bus.delete(name);
	} } };
	const ctx = { hasUI: true, sessionManager: { getSessionId: () => "root", getSessionFile: () => "/root.jsonl", getLeafId: () => "entry" } };
	installSubagentObserver(pi, () => (row, witness) => { assert.equal(witness, "entry"); rows.push(row); });
	hooks.get("session_start")({}, ctx);
	hooks.get("tool_execution_start")({ toolName:"task", toolCallId:"call", args:{tasks:[{name:"Unproven"}]} }, ctx);
	const started = { parentToolCallId:"call", id:"Real", agent:"sonic", status:"started" };
	const lifecycle = bus.get("task:subagent:lifecycle");
	lifecycle({...started,parentToolCallId:"other"}); lifecycle({...started,parentToolCallId:undefined});
	assert.deepEqual(rows, []);
	lifecycle(started);
	bus.get("task:subagent:progress")({parentToolCallId:"call",progress:{id:"Real",agent:"sonic",assignment:"Collect data",status:"running"}});
	lifecycle({...started,status:"completed"});
	const text = "A" + "€".repeat(10000);
	hooks.get("tool_execution_end")({toolName:"wait",toolCallId:"waiting",result:{details:{op:"wait",jobs:[
		{id:"Real",agentUrlId:"Real",type:"task",status:"completed",resultText:text}
	]}}}, ctx);
	assert.equal(rows.at(-1).status, "completed");
	assert.equal(rows.at(-1).task, "Collect data");
	assert.ok(Buffer.byteLength(rows.at(-1).result) <= 16384 && text.startsWith(rows.at(-1).result));
	hooks.get("session_branch")({}, ctx);
	const count = rows.length;
	lifecycle({...started,status:"failed"});
	assert.equal(rows.length, count);
	hooks.get("session_shutdown")({}, ctx);
	assert.equal(bus.size, 0);
}

const originalNow = Date.now;
let now = 100_000;
Date.now = () => now;
const originalFetch = globalThis.fetch;
const originalError = console.error;
const diagnostics = [];
console.error = message => diagnostics.push(message);

function fixture() {
	delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
	const timers = new Set();
	const sources = new Map();
	const envelopes = [];
	const applied = [];
	const closed = [];
	const statuses = new Map();
	const notifications = [];
	let snapshot = {
		protocolVersion: 1, sourceInstanceId: randomUUID(), sessionId: randomUUID(), sessionFile: "/tmp/todo-contract/session.jsonl",
		branchId: "branch-a", revision: "initial", generationId: "generation-a", sourceEntryId: "entry-a",
		present: true, durability: "committed", error: null,
		phases: [{ name: "Full native state", tasks: [
			{ content: "same text\nline two", status: "completed" },
			{ content: "cancelled deliberately", status: "abandoned" },
			{ content: "waiting", status: "blocked", blocker: "exact reason\nline two" },
		] }, { name: "Empty phase", tasks: [] }],
	};
	let command;
	let commandSource;
	let dropPublication = false;
	let receiptBarrier;
	let pollBarrier;
	let publicationBarrier;
	const ctx = {
		hasUI: true, cwd: "/tmp/todo-contract",
		sessionManager: { getSessionId: () => snapshot.sessionId, getSessionFile: () => snapshot.sessionFile },
		ui: { setStatus: (key, value) => statuses.set(key, value), notify: message => notifications.push(message) },
		setInterval: callback => { timers.add(callback); return callback; },
		clearTimer: callback => timers.delete(callback),
		todos: {
			snapshot: async () => structuredClone(snapshot),
			apply: async request => {
				applied.push(request);
				assert.equal(request.sourceInstanceId, snapshot.sourceInstanceId);
				assert.equal(request.sessionId, snapshot.sessionId);
				snapshot = { ...snapshot, revision: `applied-${request.requestId}`, sourceEntryId: "applied-entry" };
				return { requestId: request.requestId, outcome: "applied", reason: null, acceptedSourceEntryId: "applied-entry", snapshot: structuredClone(snapshot) };
			},
		},
	};
	globalThis.fetch = async (url, options) => {
		const { pathname: path, origin: endpoint } = new URL(url);
		const body = JSON.parse(options.body);
		envelopes.push({ path, endpoint, body, text: options.body });
		if (path === "/api/todo-sources") {
			let source = sources.get(body.source_id);
			if (!source) {
				source = { id: body.source_id, endpoint, sequence: 0, snapshot: undefined, token: body.publication_token, seen: new Map() };
				sources.set(source.id, source);
			}
			assert.equal(source.endpoint, endpoint, "publication authority must not move under a retained source ID");
			assert.equal(source.token, body.publication_token);
			if (source.seen.has(body.sequence)) assert.equal(source.seen.get(body.sequence), options.body, "ambiguous publication retries must retain their exact envelope");
			else {
				assert.ok(body.sequence > source.sequence, "publication must not roll back a receipt/newer observation");
				source.seen.set(body.sequence, options.body);
				source.sequence = body.sequence;
				source.snapshot = body.snapshot;
			}
			if (dropPublication) { dropPublication = false; throw new Error("Publication response lost after acceptance"); }
			if (publicationBarrier) {
				const barrier = publicationBarrier; publicationBarrier = undefined;
				barrier.entered.resolve(); await barrier.release.promise;
			}
			return Response.json({ id: source.id, sequence: source.sequence });
		}
		const [, , , id, operation] = path.split("/");
		const source = sources.get(id);
		assert.ok(source, "transport must address an enrolled source");
		assert.equal(source.endpoint, endpoint, "receipts, polls and close must return to their source's original backend");
		assert.equal(body.publication_token, source.token);
		if (operation === "poll") {
			const delivered = commandSource === id ? command : undefined;
			if (pollBarrier) { const barrier = pollBarrier; pollBarrier = undefined; barrier.entered.resolve(); await barrier.release.promise; }
			return Response.json({ commands: delivered ? [delivered] : [] });
		}
		if (operation === "receipts") {
			if (source.seen.has(body.sequence)) assert.equal(source.seen.get(body.sequence), options.body, "receipt retries must preserve their exact envelope");
			else {
				assert.ok(body.sequence > source.sequence, "receipt must not overwrite a newer publication");
				source.seen.set(body.sequence, options.body);
				source.sequence = body.sequence;
				source.snapshot = body.receipt.snapshot;
			}
			command = undefined;
			if (receiptBarrier) {
				const barrier = receiptBarrier; receiptBarrier = undefined;
				barrier.entered.resolve(); await barrier.release.promise;
				throw new Error("Receipt response lost after acceptance");
			}
			return Response.json({ outcome: body.receipt.outcome });
		}
		assert.equal(operation, "close");
		closed.push(id);
		return Response.json({ id });
	};
	const extension = (context = ctx, endpoint = () => "http://127.0.0.1:1", nativeOffline) => {
		const handlers = new Map();
		const commands = new Map();
		const api = {
			getSessionName: () => "Disposable todo transport root",
			on: (name, callback) => handlers.set(name, [...(handlers.get(name) ?? []), callback]),
			registerCommand: (name, spec) => commands.set(name, spec),
			sendUserMessage: () => assert.fail("todo observation/edit must not send prompts"),
			registerTool: () => assert.fail("todo bridge must not replace native tools"),
		};
		const bridge = installTodos(api, { get apiUrl() { return endpoint(); }, questionIdentity: () => undefined, nativeOffline });
		return {
			bridge, commands, context,
			emit: async (name, event = {}) => { for (const callback of handlers.get(name) ?? []) await callback(event, context); },
		};
	};
	return {
		ctx, extension, sources, envelopes, applied, closed, statuses, notifications, timers,
		get snapshot() { return snapshot; }, set snapshot(value) { snapshot = value; },
		losePublication() { dropPublication = true; },
		blockReceipt() { receiptBarrier = { entered: Promise.withResolvers(), release: Promise.withResolvers() }; return receiptBarrier; },
		blockPoll() { pollBarrier = { entered: Promise.withResolvers(), release: Promise.withResolvers() }; return pollBarrier; },
		blockPublication() { publicationBarrier = { entered: Promise.withResolvers(), release: Promise.withResolvers() }; return publicationBarrier; },
		queueCommand() {
			commandSource = [...sources.keys()].at(-1);
			command = { requestId: randomUUID(), sourceInstanceId: snapshot.sourceInstanceId, sessionId: snapshot.sessionId,
				branchId: snapshot.branchId, generationId: snapshot.generationId, expectedRevision: snapshot.revision,
				operation: { op: "append", phase: "Empty phase", items: ["Native item"] } };
			return command;
		},
	};
}

try {
	// Lost responses + simultaneous tool/timer callbacks must preserve one ordered
	// stream, and retry an accepted receipt without performing another native apply.
	const f = fixture();
	const root = f.extension();
	const originalSnapshot = structuredClone(f.snapshot);
	f.losePublication();
	await root.emit("session_start");
	assert.deepEqual([...f.sources.values()][0].snapshot, originalSnapshot, "all native states, text, blockers and empty phases survive publication");
	f.snapshot = { ...f.snapshot, revision: "explicit-empty", phases: [{ name: "Still present", tasks: [] }] };
	await root.bridge.sync(f.ctx);
	const source = [...f.sources.values()][0];
	assert.equal(source.snapshot.present, true);
	assert.deepEqual(source.snapshot.phases, [{ name: "Still present", tasks: [] }]);
	assert.equal(f.envelopes[0].text, f.envelopes[1].text, "lost publication is retried unchanged before newer empty state");
	const request = f.queueCommand();
	now += 2000;
	const barrier = f.blockReceipt();
	const first = root.bridge.sync(f.ctx);
	await barrier.entered.promise;
	f.snapshot = { ...f.snapshot, revision: "manual-after-apply", present: true, phases: [] };
	const concurrent = root.emit("tool_execution_end", { toolName: "todo" });
	barrier.release.resolve();
	await Promise.all([first, concurrent]);
	await root.bridge.sync(f.ctx);
	assert.deepEqual(f.applied.map(item => item.requestId), [request.requestId], "lost ack must not reapply the native operation");
	const receipts = f.envelopes.filter(envelope => envelope.path.endsWith("/receipts"));
	assert.equal(receipts.length, 2);
	assert.equal(receipts[0].text, receipts[1].text);
	assert.equal(source.snapshot.revision, "manual-after-apply", "late acknowledgement cannot roll canonical current state back");
	assert.deepEqual(source.snapshot.phases, [], "explicit empty native root is published, not omitted");
	const duplicate = f.extension();
	await duplicate.emit("session_start");
	assert.equal(f.sources.size, 1, "launcher and managed extension share native ownership");
	await duplicate.emit("session_shutdown");
	assert.deepEqual(f.closed, [], "duplicate shutdown cannot retire the root source");
	assert.match(f.statuses.get("trackr-todos"), /Live/);
	const child = f.extension({ ...f.ctx, hasUI: false });
	await child.emit("session_start");
	await child.emit("session_shutdown");
	assert.equal(f.sources.size, 1);
	assert.deepEqual(f.closed, []);
	await root.emit("session_shutdown");
	assert.deepEqual(f.closed, [source.id]);
	assert.equal(f.timers.size, 0);

	// A delayed command must not be sent to the new session/native instance, even
	// when its response and the session_switch handler overlap.
	const switched = fixture();
	const switchingRoot = switched.extension();
	await switchingRoot.emit("session_start");
	const previous = [...switched.sources.values()][0];
	switched.queueCommand();
	now += 2000;
	const poll = switched.blockPoll();
	const polling = switchingRoot.bridge.sync(switched.ctx);
	await poll.entered.promise;
	switched.snapshot = { ...switched.snapshot, sourceInstanceId: randomUUID(), sessionId: randomUUID(), revision: "new-session" };
	const switching = switchingRoot.emit("session_switch");
	poll.release.resolve();
	await Promise.all([polling, switching]);
	assert.deepEqual(switched.applied, [], "old delivered command never reaches the new native owner");
	assert.deepEqual(switched.closed, [previous.id]);
	const replacement = [...switched.sources.values()].find(value => value.id !== previous.id);
	assert.ok(replacement);
	assert.notEqual(previous.token, replacement.token, "session switches mint fresh publication authority");
	assert.equal(replacement.snapshot.sessionId, switched.snapshot.sessionId);
	await switchingRoot.emit("session_shutdown");

	// A native apply racing the second coalesced publication still needs its own
	// acknowledged snapshot before sync resolves to the configured executor.
	const racing = fixture();
	const racingRoot = racing.extension();
	await racingRoot.emit("session_start");
	racing.snapshot = { ...racing.snapshot, revision: "first-in-flight" };
	const firstPublish = racing.blockPublication();
	const firstSync = racingRoot.bridge.sync(racing.ctx);
	await firstPublish.entered.promise;
	racing.snapshot = { ...racing.snapshot, revision: "second-in-flight" };
	const secondPublish = racing.blockPublication();
	const secondSync = racingRoot.bridge.sync(racing.ctx);
	firstPublish.release.resolve();
	await secondPublish.entered.promise;
	racing.snapshot = { ...racing.snapshot, revision: "native-completion-after-second-capture" };
	const completionSync = racingRoot.bridge.sync(racing.ctx);
	secondPublish.release.resolve();
	await Promise.all([firstSync, secondSync, completionSync]);
	assert.equal([...racing.sources.values()][0].snapshot.revision, "native-completion-after-second-capture",
		"every sync caller must await a publication cycle that captured its native state");
	await racingRoot.emit("session_shutdown");

	// Both connectors follow the shared question owner's configured endpoint.
	// Changing authority retires the old source rather than stranding managed sync.
	const handoff = fixture();
	let endpoint = "http://127.0.0.1:1";
	const standalone = handoff.extension(handoff.ctx, () => endpoint);
	await standalone.emit("session_start");
	const oldSource = [...handoff.sources.values()][0];
	endpoint = "http://127.0.0.1:2";
	const managed = handoff.extension(handoff.ctx, () => endpoint);
	await managed.emit("session_start");
	assert.equal(managed.bridge.failure, undefined, "managed todos must synchronize with the question owner's new backend");
	assert.deepEqual(handoff.closed, [oldSource.id]);
	const newSource = [...handoff.sources.values()].find(source => source.id !== oldSource.id);
	assert.ok(newSource);
	assert.equal(newSource.endpoint, endpoint);
	assert.notEqual(newSource.token, oldSource.token, "handoff must mint independent publication authority");
	assert.deepEqual(newSource.snapshot, handoff.snapshot);
	await managed.emit("session_shutdown");
	assert.deepEqual(handoff.closed, [oldSource.id], "duplicate shutdown cannot retire the remaining owner");
	await standalone.emit("session_shutdown");
	assert.deepEqual(handoff.closed, [oldSource.id, newSource.id]);

	// Handoff fences a delayed old command before apply, but must deliver an
	// already-applied command's lost receipt to the old backend without reapply.
	for (const boundary of ["poll", "receipt"]) {
		const moving = fixture();
		let authority = "http://127.0.0.1:1";
		const original = moving.extension(moving.ctx, () => authority);
		await original.emit("session_start");
		const previous = [...moving.sources.values()][0];
		const request = moving.queueCommand();
		now += 2000;
		const held = boundary === "poll" ? moving.blockPoll() : moving.blockReceipt();
		const inFlight = original.bridge.sync(moving.ctx);
		await held.entered.promise;
		authority = "http://127.0.0.1:2";
		const replacement = moving.extension(moving.ctx, () => authority);
		const takingOver = replacement.emit("session_start");
		held.release.resolve();
		await Promise.all([inFlight, takingOver]);
		assert.equal(replacement.bridge.failure, undefined);
		const current = [...moving.sources.values()].find(source => source.id !== previous.id);
		assert.ok(current);
		assert.equal(current.endpoint, authority);
		assert.deepEqual(moving.closed, [previous.id]);
		if (boundary === "poll") {
			assert.deepEqual(moving.applied, [], "a command delivered by the old authority after handoff must never reach native apply");
			assert.equal(current.snapshot.revision, "initial");
		} else {
			assert.deepEqual(moving.applied.map(command => command.requestId), [request.requestId],
				"a lost old-backend receipt must not replay its already-applied native operation");
			const receipts = moving.envelopes.filter(envelope => envelope.path.endsWith("/receipts"));
			assert.equal(receipts.length, 2);
			assert.equal(receipts[0].text, receipts[1].text);
			assert.equal(receipts[1].endpoint, previous.endpoint);
			assert.equal(current.snapshot.revision, `applied-${request.requestId}`);
		}
		await replacement.emit("session_shutdown");
		await original.emit("session_shutdown");
	}

	// A busy journal can invalidate a background read without invalidating
	// any writes. Don't flash an error or pass a durability guard for that read.
	const busy = fixture();
	const observerBusy = busy.extension();
	const stable = busy.snapshot;
	const race = { ...stable, durability: "pending", error: "Todo state changed during persistence confirmation." };
	busy.snapshot = race;
	const diagnosticStart = diagnostics.length;
	await observerBusy.emit("session_start");
	assert.equal([...busy.sources.values()][0].snapshot.error, race.error);
	assert.ok(observerBusy.bridge.failure);
	assert.equal(observerBusy.bridge.connected(busy.ctx), false);
	assert.ok(busy.statuses.get("trackr-todos"));
	now += 9999;
	await observerBusy.emit("tool_execution_end");
	assert.deepEqual(busy.notifications, []);
	assert.equal(diagnostics.length, diagnosticStart);
	now++;
	await observerBusy.emit("agent_end");
	await observerBusy.bridge.sync(busy.ctx);
	assert.equal(busy.notifications.length, 1, "one alert for a sustained confirmation race");
	assert.equal(diagnostics.length, diagnosticStart + 1);
	busy.snapshot = stable;
	await observerBusy.bridge.sync(busy.ctx);
	assert.equal(observerBusy.bridge.failure, undefined);
	assert.equal(observerBusy.bridge.connected(busy.ctx), true);
	busy.snapshot = race;
	await observerBusy.bridge.sync(busy.ctx);
	now += 10000;
	busy.snapshot = { ...race, branchId: "different-branch" };
	await observerBusy.bridge.sync(busy.ctx);
	assert.equal(busy.notifications.length, 1, "new branch does not inherit the old race");
	busy.snapshot = { ...busy.snapshot, error: "Todo session persistence could not be confirmed." };
	await observerBusy.bridge.sync(busy.ctx);
	assert.equal(busy.notifications.length, 2, "storage failure alerts on its first observation");
	assert.ok(busy.notifications[1].includes(busy.snapshot.error));
	await observerBusy.emit("session_shutdown");

	const optional = fixture();
	let offline = true;
	const observer = optional.extension(optional.ctx, undefined, transportFailed => offline || transportFailed);
	await observer.emit("session_start");
	await observer.emit("tool_execution_end");
	await observer.emit("agent_end");
	assert.equal(optional.envelopes.length, 0, "offline native todo operations need no Trackr transport");
	assert.equal(optional.statuses.get("trackr-todos"), undefined);
	assert.deepEqual(optional.notifications, []);
	offline = false;
	await Promise.all([...optional.timers].map(tick => tick()));
	assert.equal(optional.sources.size, 1, "a session launched offline publishes its actual current snapshot on reconnection");
	assert.deepEqual([...optional.sources.values()][0].snapshot, optional.snapshot);
	const liveFetch = globalThis.fetch;
	globalThis.fetch = async () => { throw new TypeError("backend stopped"); };
	now += 2000;
	await observer.emit("agent_end");
	assert.deepEqual(optional.notifications, [], "todo transport loss must not raise a native error even before the next presence probe");
	assert.equal(optional.statuses.get("trackr-todos"), undefined);
	await observer.commands.get("trackr-todos").handler("", optional.ctx);
	assert.match(optional.notifications.at(-1), /Offline/);
	await observer.emit("session_shutdown");
	assert.equal(optional.timers.size, 0);
	globalThis.fetch = liveFetch;

	for (const missing of [undefined, { snapshot: async () => assert.fail("partial API") }, { apply: () => {} }]) {
		const f = fixture();
		const before = diagnostics.length;
		const notices = [];
		const ctx = { ...f.ctx, todos: missing, ui: { ...f.ctx.ui, notify: (...args) => notices.push(args) } };
		let disconnected = true;
		const legacy = f.extension(ctx, undefined, () => disconnected);
		await legacy.emit("session_start");
		assert.equal(f.timers.size, 0, "network reconnection cannot provide a missing native API");
		disconnected = false;
		await legacy.emit("tool_execution_end");
		await legacy.emit("agent_end");
		assert.equal(f.envelopes.length, 0);
		assert.equal(f.statuses.get("trackr-todos"), undefined);
		assert.deepEqual(notices, []);
		assert.equal(diagnostics.length, before);
		assert.ok(legacy.bridge.failure, "required sync must not report success");
		assert.equal(legacy.bridge.connected(ctx), false);
		await legacy.commands.get("trackr-todos").handler("", ctx);
		assert.equal(notices.length, 1);
		assert.match(notices[0][0], /unavailable/);
		assert.equal(notices[0][1], "info");
		ctx.todos = f.ctx.todos;
		await legacy.emit("session_switch");
		assert.equal(legacy.bridge.connected(ctx), true);
		assert.deepEqual([...f.sources.values()][0].snapshot, f.snapshot);
		ctx.todos = missing;
		await legacy.emit("session_switch");
		assert.equal(f.closed.length, 1);
		assert.equal(f.timers.size, 0);
		assert.equal(f.statuses.get("trackr-todos"), undefined);
		assert.equal(notices.length, 1);
		await legacy.emit("session_shutdown");
	}
} finally {
	Date.now = originalNow;
	globalThis.fetch = originalFetch;
	console.error = originalError;
}
