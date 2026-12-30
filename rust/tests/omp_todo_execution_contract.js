import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync, appendFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { scheduler } from "node:timers/promises";
import bridge from "./bridge.ts";

const root = process.argv[2];
const schema = new Proxy(() => schema, { get: () => schema });
class NativeAskMetadata { label = "Ask"; description = "Ask"; parameters = schema; }
const terminal = stopReason => ({ messages: [{ role: "assistant", provider: "provider", model: "root", stopReason,
	content: [{ type: "text", text: "Actual item result" }] }] });

function fixture(name, model = { provider: "provider", id: "root", input: ["text", "image"] }) {
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
    delete globalThis[Symbol.for("herdr-trackr.screenshots.v2")];
	const directory = join(root, name);
	mkdirSync(directory);
	const sessionId = randomUUID();
	const taskId = randomUUID();
	const timers = new Set();
	const handlers = new Map();
	const tools = new Map();
	const prompts = [];
	const operations = [];
	const publications = [];
	let idle = true;
	let activeTools = ["ask", "todo", "task", "write", "read", "bash", "inspect_tool_access", "inspect_attempt_checkpoint", "submit_goal_outcome"];
	let snapshot = { protocolVersion: 1, sourceInstanceId: randomUUID(), sessionId,
		sessionFile: join(directory, "session.jsonl"), branchId: "root", revision: "absent", generationId: null,
		sourceEntryId: null, present: false, durability: "committed", error: null, phases: [] };
	let command;
	let paused = false;
	let selectedModel = model;
	let modelBehavior = "apply";
	const history = [{ id: "user-context", type: "message", message: { role: "user", content: "Retain this conversation context." } },
		{ id: "assistant-context", type: "message", message: { role: "assistant", content: "Retained prior answer." } }];
	const gate = { get paused() { return paused; }, pause() { const changed = !paused; paused = true; return changed; },
		resume() { paused = false; }, onChange() { return () => {}; } };
	const ctx = {
		hasUI: true, cwd: directory, get model() { return selectedModel; },
		modelRegistry: { find: (provider, id) => provider === "provider" && ["root", "next", "final"].includes(id) ?
			{ provider, id, input: ["text", "image"] } : undefined },
		sessionManager: { getSessionId: () => sessionId, getSessionFile: () => snapshot.sessionFile,
			getBranch: () => history },
		isIdle: () => idle, hasPendingMessages: () => false,
		getAsyncJobSnapshot: () => ({ running: [], recent: [], delivery: { delivering: false, pendingJobIds: [] } }),
		setInterval: callback => { timers.add(callback); return callback; }, clearTimer: callback => timers.delete(callback),
		ui: { setWidget() {}, setStatus() {}, notify() {} }, abort() {}, shutdown() {},
		todos: {
			snapshot: async () => structuredClone(snapshot),
			apply: async request => {
				assert.ok(idle, "native mutations must only run at the owning idle boundary");
				assert.equal(request.sourceInstanceId, snapshot.sourceInstanceId);
				assert.equal(request.sessionId, snapshot.sessionId);
				assert.equal(request.branchId, snapshot.branchId);
				assert.equal(request.generationId, snapshot.generationId);
				assert.equal(request.expectedRevision, snapshot.revision);
				const operation = request.operation;
				operations.push(operation.op + (operation.task ? `:${operation.task}` : ""));
				if (operation.op === "init") {
					snapshot.present = true;
					snapshot.generationId = randomUUID();
					snapshot.phases = operation.list.map(phase => ({ name: phase.phase,
						tasks: phase.items.map(content => ({ content, status: "pending" })) }));
				} else {
					const item = snapshot.phases.flatMap(phase => phase.tasks).find(item => item.content === operation.task);
					assert.ok(item);
					item.status = { start: "in_progress", done: "completed", block: "blocked", drop: "abandoned" }[operation.op];
					if (operation.reason) item.blocker = operation.reason;
				}
				// Native init/completion may activate the next unfinished item automatically.
				if (["init", "done"].includes(operation.op)) {
					const next = snapshot.phases.flatMap(phase => phase.tasks).find(item => item.status === "pending");
					if (next) next.status = "in_progress";
				}
				snapshot.revision = randomUUID();
				snapshot.sourceEntryId = randomUUID();
				return { requestId: request.requestId, outcome: "applied", reason: null,
					acceptedSourceEntryId: snapshot.sourceEntryId, snapshot: structuredClone(snapshot) };
			},
		},
	};
	globalThis.fetch = async (url, options) => {
		const path = new URL(url).pathname;
		if (path === "/api/presence") return Response.json({ mode: "afk" });
		const body = JSON.parse(options.body);
		if (path === "/api/question-sessions") return Response.json(body);
		if (path === "/api/todo-sources") {
			publications.push(body);
			return Response.json({ id: body.source_id, sequence: body.sequence });
		}
		if (path.endsWith("/poll")) return Response.json({ commands: [] });
		if (path.endsWith("/close")) return Response.json({});
		assert.fail(`Unexpected transport ${path}`);
	};
    const api = { zod: schema, pi: { AskTool: NativeAskMetadata, settings: {} }, getSessionName: () => name,
		on: (name, callback) => handlers.set(name, [...(handlers.get(name) ?? []), callback]),
		registerCommand() {}, registerTool: tool => tools.set(tool.name, tool),
		getActiveTools: () => activeTools, setActiveTools: async value => { activeTools = value; },
		getAllTools: () => [
			...["task", "write", "read"].map(name => ({ name, sourceInfo: { source: "builtin", path: `<builtin:${name}>` } })),
			...[...tools.keys()].map(name => ({ name, sourceInfo: { source: "extension", path: join(directory, "bridge.ts") } })),
		],
		setHumanInteractionPolicy() {}, sendUserMessage: prompt => prompts.push(prompt),
		async setModel(model) {
			if (modelBehavior === "reject") return false;
			selectedModel = model;
			history.push({ id: randomUUID(), type: "model_change", model: `${model.provider}/${model.id}` });
			if (modelBehavior === "rewrite") history[0] = { id: "replacement", type: "message" };
			if (modelBehavior === "unknown") throw new Error("Setter response lost after native mutation");
			return true;
		},
    };
    bridge(api, { directory, apiUrl: "http://127.0.0.1:1" }, gate);
	const emit = async (name, event = {}) => {
		let result;
		for (const handler of handlers.get(name) ?? []) {
			const value = await handler(event, ctx);
			if (value !== undefined) result = value;
		}
		return result;
	};
	const tick = async () => { for (const timer of [...timers]) await timer(); };
	const receipt = () => {
		const path = join(directory, `completion-${command.runId}.json`);
		return existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : undefined;
	};
	return {
		api, ctx, directory, emit, tick, operations, publications, receipt, prompts,
		history, gate,
		get ready() { return JSON.parse(readFileSync(join(directory, "ready.json"), "utf8")); },
		get command() { return structuredClone(command); },
		observation(sequence) { return JSON.parse(readFileSync(join(directory, `model-observation-${sequence}.json`), "utf8")); },
		setIdle(value) { idle = value; },
		async nativeModel(selector, { tick: poll = true, ...fields } = {}) {
			const slash = selector.indexOf("/");
			selectedModel = { ...model, provider: selector.slice(0, slash), id: selector.slice(slash + 1) };
			history.push({ id: randomUUID(), type: "model_change", model: selector, role: "default", ...fields });
			if (poll) await tick();
		},
		stage(mode, values = {}) {
			command = { runId: randomUUID().replaceAll("-", ""), taskId, sessionId, pid: process.pid,
				model: `${selectedModel.provider}/${selectedModel.id}`, prompt: "Execute the exact configured item.", images: [], expiresAt: Date.now() + 30_000,
				mode, allowHumanInput: false, ...values };
			writeFileSync(join(directory, "pause.json"), JSON.stringify({ ...command, quotaPaused: false, dispatchPaused: false }));
			writeFileSync(join(directory, "command.json"), JSON.stringify(command));
		},
        get pauseStatus() { return JSON.parse(readFileSync(join(directory, "pause-status.json"), "utf8")); },
        async hold(held) {
            writeFileSync(join(directory, "pause.json"), JSON.stringify({
                ...command, quotaPaused: false, dispatchPaused: held, expiresAt: Date.now() + 5000,
            }));
            await tick();
        },
        child() {
            const hooks = new Map();
            const childId = randomUUID();
            const context = { ...ctx, hasUI: false,
                ...(ctx.agent && { agent: { id: childId, parentId: ctx.agent.id, depth: 1, kind: "sub" } }),
                sessionManager: { ...ctx.sessionManager, getSessionId: () => childId } };
            bridge({ ...api, on: (name, callback) => hooks.set(name, [...(hooks.get(name) ?? []), callback]),
                registerTool() {} }, { directory, apiUrl: "http://127.0.0.1:1" }, gate);
            return { async emit(name, event = {}) {
                for (const handler of hooks.get(name) ?? []) await handler(event, context);
            } };
        },
		setModelBehavior(value) { modelBehavior = value; },
		async selectModel(model, overrides = {}) {
			const request = { operationId: randomUUID().replaceAll("-", ""), sessionId, pid: process.pid,
				previousModel: `${selectedModel.provider}/${selectedModel.id}`, model, expiresAt: Date.now() + 30_000, ...overrides };
			writeFileSync(join(directory, "model-command.json"), JSON.stringify(request));
			await tick();
			return JSON.parse(readFileSync(join(directory, `model-${request.operationId}.json`), "utf8"));
		},
		get snapshot() { return structuredClone(snapshot); },
		get failed() { return existsSync(join(directory, "bridge-error.json")); },
		async begin(mode, values = {}) {
			this.stage(mode, values);
			idle = true;
			const before = prompts.length;
			await tick();
			if (prompts.length === before) return false;
			const content = prompts.at(-1);
			await emit("before_agent_start", { systemPrompt: [], prompt: typeof content === "string" ? content :
				content.filter(block => block.type === "text").map(block => block.text).join("\n") });
			await emit("agent_start");
			idle = false;
			return true;
		},
		async invoke(name, input) {
			assert.equal((await emit("tool_call", { toolName: name, input }))?.block, undefined, `${name} must be authorized`);
			return tools.get(name).execute("call", input, new AbortController().signal, () => {}, ctx);
		},
		async rootWork(text) {
			assert.equal(await emit("tool_call", { toolName: "write", input: {} }), undefined);
			appendFileSync(join(directory, "actual-work"), text);
			await emit("tool_execution_end", { toolName: "write", isError: false });
		},
		async end(stopReason = "stop") {
			await emit("agent_end", terminal(stopReason));
			if (!["todo_setup", "todo_item"].includes(command.mode)) {
				idle = true;
				await tick();
				return receipt();
			}
			assert.equal(receipt(), undefined, "staging is not native completion");
			await tick();
			assert.equal(receipt(), undefined, "a busy session cannot apply completion");
			idle = true;
			await tick();
			return receipt();
		},
	};
}

async function initialize(f, plan) {
	await f.emit("session_start");
	assert.equal(await f.begin("todo_setup", { todoPlan: plan }), true);
	await f.invoke("initialize_todo_list", {});
	const continuation = await f.emit("session_stop", { ...terminal("stop"), signal: new AbortController().signal,
		outstandingWork: { todos: [{ content: "Later item", status: "pending" }], pendingAsync: false,
			pendingMessages: 0, todoReminder: { awaitingProgress: false, exhausted: false } } });
	assert.equal(continuation, undefined, "AFK continuation must not prevent the configured idle-boundary apply");
	const completed = await f.end();
	assert.ok(completed?.todoProof);
	assert.deepEqual(completed.subtasks, []);
	return completed.todoProof;
}

async function item(f, proof, content, execution = null, images = []) {
	assert.equal(await f.begin("todo_item", { images, todoProof: proof, todoItem: { content, context: "Required assigned context", execution } }), true);
	await f.invoke("transition_todo_item", { op: "start" });
}

// Root-only and mixed plans both execute every authored item in phase/item order.
for (const mixed of [false, true]) {
	const f = fixture(mixed ? "mixed" : "root-only");
	let proof = await initialize(f, [{ phase: "First", items: ["one", "two"] }, { phase: "Last", items: ["three"] }]);
	assert.notEqual(f.snapshot.phases[0].tasks[0].status, "completed", "initialization cannot complete nonempty work");
	for (const [index, content] of ["one", "two", "three"].entries()) {
		const execution = mixed && index === 1 ? { name: "TodoItem0002", agent: "reviewer", model: "provider/exact-child", instructions: "Review exact evidence" } : null;
		await item(f, proof, content, execution);
		for (const toolName of ["todo", "initialize_todo_list"]) {
			assert.equal((await f.emit("tool_call", { toolName, input: { op: "init" } })).block, true);
		}
		if (execution) {
			const child = { name: execution.name, agent: execution.agent, task: execution.instructions + "\nRequired assigned context" };
			assert.equal((await f.emit("tool_call", { toolName: "task", input: { tasks: [{ ...child, agent: "scout" }] } })).block, true);
			await assert.rejects(f.invoke("transition_todo_item", { op: "done" }));
			assert.equal(await f.emit("tool_call", { toolName: "task", input: { tasks: [child] } }), undefined);
			await f.emit("tool_execution_start", { toolName: "task", args: { tasks: [child] } });
			appendFileSync(join(f.directory, "actual-work"), content);
			await f.emit("tool_execution_end", { toolName: "task", isError: false,
				result: { details: { results: [{ exitCode: 0, agent: execution.agent, resolvedModelIdentity: execution.model }] } } });
			assert.equal((await f.emit("tool_call", { toolName: "task", input: { tasks: [child] } })).block, true, "exactly one child per assignment");
		} else {
			assert.equal((await f.emit("tool_call", { toolName: "task", input: { tasks: [{ name: "Invented" }] } })).block, true);
			await f.rootWork(content);
		}
		await f.invoke("transition_todo_item", { op: "done" });
		assert.equal((await f.emit("tool_call", { toolName: "write", input: {} })).block, true, "later work waits for native completion");
		const completed = await f.end();
		assert.ok(completed?.todoProof);
		assert.equal(completed.todoChildVerified, execution !== null);
		assert.deepEqual(completed.subtasks, execution ? [execution.name] : []);
		proof = completed.todoProof;
		assert.deepEqual(f.publications.at(-1).snapshot, f.snapshot, "completion requires publication of the same native evidence");
	}
	assert.equal(readFileSync(join(f.directory, "actual-work"), "utf8"), "onetwothree");
	assert.deepEqual(f.snapshot.phases.flatMap(phase => phase.tasks).map(item => item.status), ["completed", "completed", "completed"]);
	assert.deepEqual(f.operations, ["init", "start:one", "done:one", "start:two", "done:two", "start:three", "done:three"]);
}

// A staged command is not permission to write after its backend disappears.
const orphan = fixture("backend-lost-before-commit");
await orphan.emit("session_start");
await orphan.begin("todo_setup", { todoPlan: [{ phase: "Work", items: ["one"] }] });
await orphan.invoke("initialize_todo_list", {});
const controlPath = join(orphan.directory, "pause.json");
const admission = JSON.parse(readFileSync(controlPath, "utf8"));
writeFileSync(controlPath, JSON.stringify({ ...admission, expiresAt: 0 }));
assert.equal(await orphan.end(), undefined);
assert.deepEqual(orphan.operations, []);
assert.equal(orphan.gate.paused, true);
writeFileSync(controlPath, JSON.stringify({ ...admission, expiresAt: Date.now() + 5000 }));
await orphan.tick();
await orphan.tick();
assert.deepEqual(orphan.operations, ["init"], "only the exact renewed lease may finish the original staged write, once");
assert.equal(orphan.prompts.length, 1);

// Failure, cancellation, and final prose without native done cannot fabricate completion.
for (const failure of ["missing-done", "aborted", "error", "block", "cancelled"]) {
	const f = fixture(failure);
	const proof = await initialize(f, [{ phase: "Work", items: ["one"] }]);
	await item(f, proof, "one");
	await f.rootWork("performed");
	if (failure === "block") await f.invoke("transition_todo_item", { op: "block", reason: "Unavailable evidence" });
	else if (failure !== "missing-done") await f.invoke("transition_todo_item", { op: "done" });
	if (failure === "cancelled") writeFileSync(join(f.directory, "stop"), "");
	assert.equal(await f.end(["aborted", "error"].includes(failure) ? failure : "stop"), undefined);
	assert.notEqual(f.snapshot.phases[0].tasks[0].status, "completed");
	assert.equal(f.operations.includes("done:one"), false);
	if (failure !== "cancelled") assert.equal(f.failed, true);
}

const wrongModel = fixture("wrong-child-model");
const wrongProof = await initialize(wrongModel, [{ phase: "Work", items: ["one"] }]);
const assignment = { name: "TodoItem0001", agent: "reviewer", model: "provider/selected", instructions: "Review evidence" };
await item(wrongModel, wrongProof, "one", assignment);
const child = { name: assignment.name, agent: assignment.agent, task: assignment.instructions + " Required assigned context" };
assert.equal(await wrongModel.emit("tool_call", { toolName: "task", input: { tasks: [child] } }), undefined);
await wrongModel.emit("tool_execution_end", { toolName: "task", isError: false,
	result: { details: { results: [{ exitCode: 0, agent: assignment.agent, resolvedModelIdentity: "provider/substituted" }] } } });
await assert.rejects(wrongModel.invoke("transition_todo_item", { op: "done" }));
assert.equal(await wrongModel.end(), undefined);
assert.equal(wrongModel.operations.includes("done:one"), false);

const reordered = fixture("out-of-order");
const orderedProof = await initialize(reordered, [{ phase: "Work", items: ["one", "two"] }]);
assert.equal(await reordered.begin("todo_item", { todoProof: orderedProof, todoItem: { content: "two", context: "", execution: null } }), false);
assert.deepEqual(reordered.operations, ["init"], "out-of-order work cannot even start");

const empty = fixture("empty");
await initialize(empty, []);
assert.deepEqual(empty.snapshot.phases, []);
assert.deepEqual(empty.operations, ["init"]);

// Attachments must survive every configured work item, not just the setup turn.
const illustrated = fixture("illustrated-items");
const imageBytes = Buffer.from("Original image attachment bytes");
const images = [{ type: "image", data: imageBytes.toString("base64"), mimeType: "image/png" }];
let illustratedProof = await initialize(illustrated, [{ phase: "Image work", items: ["inspect", "compare"] }]);
for (const content of ["inspect", "compare"]) {
	await item(illustrated, illustratedProof, content, null, images);
	const delivered = illustrated.prompts.at(-1);
	assert.deepEqual(delivered.filter(block => block.type === "image"), images);
	assert.deepEqual(Buffer.from(delivered.find(block => block.type === "image").data, "base64"), imageBytes);
	await illustrated.rootWork(content);
	await illustrated.invoke("transition_todo_item", { op: "done" });
	illustratedProof = (await illustrated.end()).todoProof;
}
assert.deepEqual(illustrated.snapshot.phases[0].tasks.map(task => task.status), ["completed", "completed"]);

// Native /model is journal-backed in the pinned OMP API. Start from the live
// baseline, retain intermediate selections, and never replay retained setters.
const nativeIdle = fixture("native-idle-model");
await nativeIdle.emit("session_start");
await nativeIdle.nativeModel("provider/root", { tick: false });
assert.equal(nativeIdle.ready.modelSequence, 0);
await nativeIdle.tick();
assert.equal(nativeIdle.ready.modelSequence, 0, "reselecting the same default is not a transition");
const idleHistory = structuredClone(nativeIdle.history);
await nativeIdle.nativeModel("provider/next", { tick: false });
await nativeIdle.nativeModel("provider/root", { tick: false });
await nativeIdle.nativeModel("provider/final", { role: "temporary" });
assert.equal(nativeIdle.ready.model, "provider/final");
assert.equal(nativeIdle.ready.modelSequence, 3);
for (const [index, previousModel, model] of [[1, "provider/root", "provider/next"],
	[2, "provider/next", "provider/root"], [3, "provider/root", "provider/final"]]) {
	const observation = nativeIdle.observation(index);
	assert.equal(observation.sequence, index);
	assert.equal(observation.previousModel, previousModel);
	assert.equal(observation.model, model);
	assert.equal(observation.sessionId, nativeIdle.ready.sessionId);
	assert.equal(observation.sessionFile, nativeIdle.ready.sessionFile);
	assert.equal(observation.pid, process.pid);
	assert.equal(observation.runId, null);
	assert.equal(observation.taskId, null);
	assert.equal(observation.contextPreserved, true);
	assert.ok(Number.isSafeInteger(observation.observedAt));
}
assert.deepEqual(nativeIdle.history.slice(0, idleHistory.length), idleHistory);
assert.equal(nativeIdle.prompts.length, 0);
const staleNativeSetter = await nativeIdle.selectModel("provider/next", { previousModel: "provider/root" });
assert.equal(staleNativeSetter.outcome, "rejected", "a native change invalidates a captured Trackr model");
assert.equal(nativeIdle.ctx.model.id, "final");
const afterNativeSetter = await nativeIdle.selectModel("provider/next");
assert.equal(afterNativeSetter.outcome, "applied");
assert.equal(nativeIdle.ready.modelSequence, 4, "Trackr changes use the same observation chain once");
assert.equal(nativeIdle.observation(4).previousModel, "provider/final");
await nativeIdle.nativeModel("provider/root");
await nativeIdle.tick();
assert.equal(nativeIdle.ready.model, "provider/root", "retained applied setters cannot reset a later native selection");
assert.equal(nativeIdle.ready.modelSequence, 5);
assert.deepEqual(JSON.parse(readFileSync(join(nativeIdle.directory, `model-${afterNativeSetter.operationId}.json`), "utf8")),
	afterNativeSetter, "replaying a retained setter preserves its exact original receipt");
assert.equal(nativeIdle.failed, false);

const nativeActive = fixture("native-active-model");
await nativeActive.emit("session_start");
await nativeActive.begin("task");
const nativeStart = readFileSync(join(nativeActive.directory, `started-${nativeActive.command.runId}.json`), "utf8");
await nativeActive.nativeModel("provider/next", { tick: false });
await nativeActive.emit("before_provider_request", { payload: {} });
assert.equal(nativeActive.ready.model, "provider/next", "request boundaries observe selection before the next timer");
assert.equal(nativeActive.observation(1).runId, nativeActive.command.runId);
assert.equal(nativeActive.observation(1).taskId, nativeActive.command.taskId);
assert.equal(readFileSync(join(nativeActive.directory, `started-${nativeActive.command.runId}.json`), "utf8"), nativeStart);
await nativeActive.nativeModel("provider/final", { tick: false });
const nativeCompletion = await nativeActive.end();
assert.equal(nativeActive.ready.model, "provider/final", "completion boundaries publish a final unpolled selection");
assert.equal(nativeActive.observation(2).runId, nativeActive.command.runId);
assert.equal(nativeCompletion.message.model, "root", "the draining call retains its actual model provenance");
assert.equal(nativeActive.prompts.length, 1);
assert.equal(nativeActive.failed, false);

const nativeTodo = fixture("native-todo-model");
const nativeTodoProof = await initialize(nativeTodo, [{ phase: "Work", items: ["one"] }]);
await item(nativeTodo, nativeTodoProof, "one", null);
await nativeTodo.rootWork("Verified work before the native selection.");
await nativeTodo.invoke("transition_todo_item", { op: "done" });
await nativeTodo.nativeModel("provider/next", { role: "temporary" });
const nativeTodoCompletion = await nativeTodo.end();
assert.equal(nativeTodoCompletion.message.model, "root", "native selection cannot invalidate the draining configured call");
assert.equal(nativeTodo.snapshot.phases[0].tasks[0].status, "completed");
assert.equal(nativeTodo.failed, false);

const nativePending = fixture("native-pending-model");
await nativePending.emit("session_start");
nativePending.stage("task");
nativePending.setIdle(false);
await nativePending.tick();
await nativePending.nativeModel("provider/next");
assert.equal(nativePending.prompts.length, 0);
assert.equal(nativePending.observation(1).runId, nativePending.command.runId);
const pendingSetter = await nativePending.selectModel("provider/final");
assert.equal(pendingSetter.outcome, "applied");
nativePending.setIdle(true);
await nativePending.tick();
assert.equal(nativePending.prompts.length, 1, "pending commands follow native and Trackr selection without reloading stale command.json");
assert.equal(nativePending.ready.model, "provider/final");
assert.equal(nativePending.failed, false);

// Child/provider fallback and role configuration are not default policy edits.
const nativeFallback = fixture("native-nondefault-model");
await nativeFallback.emit("session_start");
for (const fields of [{ role: "fallback" }, { role: "prewalk" }, { role: "smol" }, { resolvedModelIsFallback: true }])
	await nativeFallback.nativeModel("provider/next", fields);
assert.equal(nativeFallback.ready.model, "provider/root");
assert.equal(nativeFallback.ready.modelSequence, 0);
await nativeFallback.nativeModel("provider/final", { role: undefined });
assert.equal(nativeFallback.ready.model, "provider/final", "legacy absent role means explicit default");
assert.equal(nativeFallback.observation(1).previousModel, "provider/root");
assert.equal(nativeFallback.failed, false);
const baselineModel = fixture("native-model-journal-baseline");
await baselineModel.nativeModel("provider/next", { tick: false });
await baselineModel.nativeModel("provider/root", { tick: false });
await baselineModel.emit("session_start");
await baselineModel.tick();
assert.equal(baselineModel.ready.modelSequence, 0, "historical journal choices predate enrollment");
assert.equal(existsSync(join(baselineModel.directory, "model-observation-1.json")), false);

const mismatchedPendingModel = fixture("native-model-wrong-pending-owner");
await mismatchedPendingModel.emit("session_start");
mismatchedPendingModel.stage("task", { sessionId: randomUUID() });
await mismatchedPendingModel.nativeModel("provider/next");
assert.equal(mismatchedPendingModel.failed, true);
assert.equal(mismatchedPendingModel.observation(1).runId, null, "another session's command cannot claim native model provenance");
assert.equal(mismatchedPendingModel.observation(1).taskId, null);
assert.equal(mismatchedPendingModel.prompts.length, 0);


for (const field of ["sessionId", "pid", "sessionFile"]) {
	const fenced = fixture(`native-model-ready-${field}`);
	await fenced.emit("session_start");
	const ready = fenced.ready;
	writeFileSync(join(fenced.directory, "ready.json"), JSON.stringify({ ...ready,
		[field]: field === "pid" ? process.pid + 1 : "different-identity" }));
	await fenced.nativeModel("provider/next");
	assert.equal(fenced.failed, true);
	assert.equal(existsSync(join(fenced.directory, "model-observation-1.json")), false);
	assert.equal(fenced.ready.model, "provider/root");
}
const nativeWrongJournal = fixture("native-model-switched-journal");
await nativeWrongJournal.emit("session_start");
nativeWrongJournal.ctx.sessionManager.getSessionFile = () => "/other-session.jsonl";
await nativeWrongJournal.nativeModel("provider/next");
assert.equal(nativeWrongJournal.failed, true);
assert.equal(existsSync(join(nativeWrongJournal.directory, "model-observation-1.json")), false);

// A supported active-session switch changes future model boundaries without
// replacing the ongoing turn, clearing its context, or releasing its pause.
const switched = fixture("active-model-switch");
const switchProof = await initialize(switched, [{ phase: "Work", items: ["one"] }]);
await item(switched, switchProof, "one");
await switched.rootWork("Actual work before model switch");
await switched.invoke("transition_todo_item", { op: "done" });
const originalHistory = structuredClone(switched.history);
const oldPause = JSON.parse(readFileSync(join(switched.directory, "pause.json"), "utf8"));
writeFileSync(join(switched.directory, "pause.json"), JSON.stringify({ ...oldPause, dispatchPaused: true }));
await switched.tick();
assert.equal(switched.gate.paused, true);
const changed = await switched.selectModel("provider/next");
assert.equal(changed.outcome, "applied");
assert.equal(changed.observedModel, "provider/next");
assert.equal(changed.contextPreserved, true);
assert.equal(changed.pid, process.pid);
assert.equal(changed.sessionId, switchProof.sessionId);
assert.ok(changed.runId && changed.taskId);
assert.deepEqual(switched.history.slice(0, originalHistory.length), originalHistory);
assert.equal(switched.gate.paused, true, "model selection cannot release the active pause lease");
assert.equal(switched.prompts.length, 2, "changing model must not issue another prompt");
await switched.tick();
assert.equal(switched.history.filter(entry => entry.type === "model_change").length, 1, "model operation replay cannot call the setter twice");
const oldCallCompletion = await switched.end();
assert.equal(oldCallCompletion.message.model, "root", "the pre-switch call retains its real model provenance");
assert.equal(switched.snapshot.phases[0].tasks[0].status, "completed");
assert.equal(switched.failed, false);

for (const behavior of ["reject", "unknown", "rewrite"]) {
	const f = fixture(`model-${behavior}`);
	await f.emit("session_start");
	const retained = structuredClone(f.history);
	f.setModelBehavior(behavior);
	const outcome = await f.selectModel("provider/next");
	assert.equal(outcome.outcome, behavior === "reject" ? "rejected" : "unknown");
	assert.ok(outcome.error);
	assert.equal(f.prompts.length, 0, "a failed model edit cannot start work");
	if (behavior === "reject") {
		assert.equal(f.ctx.model.id, "root");
		assert.deepEqual(f.history, retained);
	}
	if (behavior === "rewrite") assert.equal(outcome.contextPreserved, false);
}
const wrongSessionModel = fixture("model-wrong-session");
await wrongSessionModel.emit("session_start");
const mismatched = await wrongSessionModel.selectModel("provider/next", { sessionId: randomUUID() });
assert.equal(mismatched.outcome, "rejected");
assert.equal(wrongSessionModel.ctx.model.id, "root");
assert.equal(wrongSessionModel.history.filter(entry => entry.type === "model_change").length, 0);
const unsupportedModel = fixture("model-unsupported");
unsupportedModel.ctx.modelRegistry = {};
await unsupportedModel.emit("session_start");
const unsupported = await unsupportedModel.selectModel("provider/next");
assert.equal(unsupported.outcome, "rejected");
assert.equal(unsupportedModel.ctx.model.id, "root");
assert.equal(unsupportedModel.history.filter(entry => entry.type === "model_change").length, 0);
const wrongProcessModel = fixture("model-wrong-process");
await wrongProcessModel.emit("session_start");
assert.equal((await wrongProcessModel.selectModel("provider/next", { pid: process.pid + 1 })).outcome, "rejected");
assert.equal(wrongProcessModel.ready.modelSequence, 0);
const expiredModel = fixture("model-expired");
await expiredModel.emit("session_start");
assert.equal((await expiredModel.selectModel("provider/next", { expiresAt: Date.now() - 1 })).outcome, "rejected");
assert.equal(expiredModel.ready.modelSequence, 0);

// Native lifecycle evidence is a union across inherited child extensions, not
// started turns, pause intent, response headers, or a retained task wrapper.
const activity = fixture("inflight-activity");
await activity.emit("session_start");
await activity.begin("task");
assert.equal(activity.pauseStatus.modelRequestsInFlight, 0, "agent_start is not a model request");
assert.equal(activity.pauseStatus.toolsInFlight, 0);
await activity.emit("before_provider_request", { payload: {} });
const activityChild = activity.child();
await activityChild.emit("before_provider_request", { payload: {} });
await activity.emit("tool_execution_start", { toolCallId: "owned-tool", toolName: "bash", args: {} });
await activity.hold(true);
assert.equal(activity.pauseStatus.paused, true);
assert.equal(activity.pauseStatus.modelRequestsInFlight, 2, "Pause cannot erase draining root/child requests");
assert.equal(activity.pauseStatus.toolsInFlight, 1, "Pause cannot erase a running tool");
await activity.emit("after_provider_response", { status: 200, headers: {} });
assert.equal(activity.pauseStatus.modelRequestsInFlight, 2, "response headers do not settle the stream");
await activity.emit("message_end", { message: { role: "assistant" } });
assert.equal(activity.pauseStatus.modelRequestsInFlight, 1, "root completion cannot clear its child's request");
await activityChild.emit("message_end", { message: { role: "assistant" } });
assert.equal(activity.pauseStatus.modelRequestsInFlight, 0);
assert.equal(activity.pauseStatus.toolsInFlight, 1, "a settled model does not settle its tool");
await activity.emit("tool_execution_end", { toolCallId: "owned-tool", toolName: "bash", isError: false });
assert.equal(activity.pauseStatus.toolsInFlight, 0);
assert.equal(activity.pauseStatus.paused, true, "only after all work drains can the attempt report held");
await activity.hold(false);
assert.equal(activity.pauseStatus.paused, false);
await activity.emit("agent_end", terminal("stop"));
await activity.begin("task");
await activityChild.emit("before_provider_request", { payload: {} });
assert.equal(activity.pauseStatus.modelRequestsInFlight, 0, "an earlier run's child cannot supply new-run evidence");

// Enrollment is a local capability, never model-visible or inferred from an idle named pane.
const tls = fixture("managed-codex-handshake", { provider: "openai-codex", api: "openai-codex-responses", id: "root", input: ["text"] });
tls.ctx.agent = { kind: "root", id: "parent" };
const tlsKey = Symbol.for("trackr.codex.tls-retry/1");
await tls.emit("session_start");
const inactive = {};
await tls.emit("before_provider_request", { payload: inactive });
assert.equal(inactive[tlsKey], undefined);
await tls.begin("task");
tls.history.push({ type: "message", message: { role: "user", content: tls.prompts.at(-1) } });
const sideRequest = {};
await tls.emit("before_provider_request", { payload: sideRequest });
assert.equal(sideRequest[tlsKey], undefined, "a side request in an active managed root is not the admitted primary request");
const primary = Symbol.for("trackr.codex.primary/1");
const wire = Object.defineProperty({ model: "root" }, primary, { value: true });
await tls.emit("before_provider_request", { payload: wire });
const permit = wire[tlsKey];
assert.equal(permit.state(), "ready");
assert.equal(JSON.stringify(wire), '{"model":"root"}');
const tlsChild = tls.child(), childWire = Object.defineProperty({}, primary, { value: true });
await tlsChild.emit("session_start");
await tlsChild.emit("before_provider_request", { payload: childWire });
assert.equal(childWire[tlsKey].state(), "ready");
permit.waiting(true);
assert.equal(tls.pauseStatus.modelRequestsInFlight, 1, "the parked request is not outstanding network work; its child still is");
await tls.hold(true);
assert.equal(permit.state(), "held");
await tls.hold(false);
const leasePath = join(tls.directory, "pause.json");
const lease = JSON.parse(readFileSync(leasePath, "utf8"));
writeFileSync(leasePath, JSON.stringify({ ...lease, expiresAt: Date.now() - 1 }));
assert.equal(permit.state(), "held", "an expired lease never authorizes a retry");
writeFileSync(leasePath, JSON.stringify({ ...lease, runId: randomUUID() }));
assert.throws(() => permit.state(), /mismatched/);
writeFileSync(leasePath, JSON.stringify(lease));
assert.equal(permit.state(), "ready");
await tlsChild.emit("session_shutdown");
assert.equal(childWire[tlsKey].state(), "gone");
permit.waiting(false);
assert.equal(tls.pauseStatus.modelRequestsInFlight, 1);
tls.history.push({ type: "message", message: { role: "user", content: "manual intervention" } });
assert.equal(permit.state(), "gone");
const manual = Object.defineProperty({}, primary, { value: true });
await tls.emit("before_provider_request", { payload: manual });
assert.equal(manual[tlsKey], undefined);
assert.equal(tls.prompts.length, 1, "recovery must never dispatch the task prompt");
await tls.emit("session_shutdown");
await activityChild.emit("session_shutdown");
await activity.emit("session_shutdown");

// Reuse one enrolled root, including its history, across a normal turn, a
// continuation, and reconciliation. The executor consumes command.json at start.
{
	const f = fixture("report-binding", { provider: "openai-codex", api: "openai-codex-responses", id: "root", input: ["text"] });
	f.ctx.inspectFileApproval = () => ({ policy: "allow", reason: "test workspace" });
	f.ctx.agent = { kind: "root", id: "owner" };
	await f.emit("session_start");
	const scope = { goalReportRequired: true, projectId: randomUUID(), runtimeId: randomUUID(), occupancyId: randomUUID() };
	const report = { outcome: "partial", reason: "More work remains", evidence: "Checked one result", replay_safe: false };
	const submit = attempt_id => f.invoke("submit_goal_outcome", { attempt_id, ...report });
	const stop = (reason = "stop", overrides = {}) => f.emit("session_stop", {
		...terminal(reason), signal: new AbortController().signal, session_id: f.command.sessionId, stop_hook_active: false,
		outstandingWork: { pendingAsync: false, pendingMessages: 0, todos: [], todoReminder: { awaitingProgress: false, exhausted: false } },
		...overrides,
	});
	const begin = async (mode, values = {}) => {
		const attemptId = randomUUID();
		assert.equal(await f.begin(mode, { ...scope, ...values, attemptId }), true);
		unlinkSync(join(f.directory, "command.json"));
		f.history.push({ id: randomUUID(), type: "message", message: { role: "user", content: f.prompts.at(-1) } });
		return attemptId;
	};
	const current = async () => JSON.parse((await f.invoke("inspect_tool_access", { tool: "submit_goal_outcome" })).content[0].text).attempt_id;
	const first = await begin("task");
	assert.equal(await current(), first);
	const originalTools = [...f.api.getActiveTools()];
	assert.ok(originalTools.includes("todo"));
	await submit(first);
	assert.deepEqual(f.api.getActiveTools(), originalTools.filter(name => name !== "todo"),
		"OMP must not continue a reported attempt to edit its now-locked todos");
	await f.emit("agent_end", { ...terminal("stop"), willContinue: true });
	assert.equal(f.api.getActiveTools().includes("todo"), false);
	assert.equal(await stop(), undefined, "an accepted report never schedules another turn");
	assert.deepEqual((await f.end()).goalReport, report);
	assert.deepEqual(f.api.getActiveTools(), originalTools, "the retained root gets its original tools back");

	const next = await begin("task", { prompt: `Continue only the missing work. Earlier report: ${first}` });
	f.history.push({ id: randomUUID(), type: "compaction" },
		{ id: randomUUID(), type: "message", message: { role: "user", synthetic: true, content: `Summary mentioning ${first}` } });
	await f.emit("auto_compaction_end");
	const policy = await f.emit("before_agent_start", { systemPrompt: [], prompt: "Continue work after compaction" });
	assert.ok(policy.systemPrompt.some(text => text.includes(`attempt_id ${next}`)));
	assert.equal(await current(), next);
	await assert.rejects(submit(first), new RegExp(`attempt_id ${next}`));
	for (const reason of ["error", "length", "aborted", "toolUse"]) assert.equal(await stop(reason), undefined);
	assert.equal(await stop("stop", { signal: AbortSignal.abort() }), undefined);
	assert.equal(await stop("stop", { session_id: randomUUID() }), undefined);
	assert.equal(await stop("stop", { outstandingWork: undefined }), undefined);
	await f.hold(true);
	assert.equal(await stop(), undefined);
	await assert.rejects(submit(first), error => !error.message.includes(next), "the paused root cannot retrieve the attempt");
	await f.hold(false);
	const correction = await stop();
	assert.equal(correction.continue, true);
	assert.ok(correction.additionalContext.includes(`attempt_id ${next}`));
	assert.ok(!correction.additionalContext.includes(first));
	await f.emit("agent_end", { ...terminal("stop"), willContinue: true });
	assert.equal(f.receipt(), undefined);
	for (const toolName of ["write", "read", "ask", "task", "eval", "bash", "inspect_tool_access", "inspect_attempt_checkpoint"])
		assert.equal((await f.emit("tool_call", { toolName, input: {} })).block, true, toolName);
	assert.equal((await f.emit("before_subagent_spawn", {})).block, true);
	assert.equal(await stop(), undefined, "a second omission cannot start another correction");
	await assert.rejects(submit(first), new RegExp(next));
	await submit(next);
	assert.deepEqual((await f.end()).goalReport, report);
	assert.equal(f.prompts.length, 2, "a correction is not a new user prompt");

	// A witnessed unsent post-tool model request is never a pre-send task.
	const original = await begin("task");
	const call = { toolName: "write", toolCallId: "record", input: { path: "proof.txt", content: "once" } };
	assert.equal(await f.emit("tool_call", call), undefined);
	writeFileSync(join(f.directory, call.input.path), call.input.content);
	await f.emit("tool_execution_end", { ...call, isError: false });
	const checkpoint = () => JSON.parse(readFileSync(join(f.directory, `effect-${f.command.runId}.json`), "utf8")).checkpoint;
	const committed = checkpoint();
	assert.equal(committed.class, "committed_action");
	const payload = Object.defineProperty({}, primary, { value: true });
	await f.emit("before_provider_request", { payload });
	payload[tlsKey].waiting(true);
	assert.deepEqual(checkpoint(), committed);
	payload[tlsKey].waiting(false);
	assert.deepEqual(checkpoint(), committed);
	const failure = { role: "assistant", provider: "openai-codex", api: "openai-codex-responses", model: "root",
		stopReason: "error", errorId: 0, content: [], errorMessage: "EPROTO: The TLS handshake failed. Does the server speak TLS on this port?" };
	const transportStop = (changes = {}, overrides = {}) => {
		const last = { ...failure, ...changes };
		return stop("error", { messages: [last], last_assistant_message: last, ...overrides });
	};
	await f.emit("message_end", { message: failure });
	const wait = scheduler.wait;
	const delays = [];
	try {
		let onDelay;
		scheduler.wait = async (ms, { signal }) => {
			delays.push(ms);
			await onDelay?.(signal);
			signal.throwIfAborted();
		};
		for (const changes of [
			{ content: [{ type: "text", text: "partial answer" }] }, { content: [{ type: "toolCall", name: "write" }] },
			{ content: [{ type: "thinking", thinking: "" }] }, { stopReason: "aborted" }, { errorStatus: 503 },
			{ errorMessage: "ECONNRESET" }, { errorMessage: failure.errorMessage + " certificate rejected" }, { model: "foreign" },
			{ errorId: 1 }, { errorClassificationMessage: "rate limited" }, { responseId: "already-received" },
		]) assert.equal(await transportStop(changes), undefined);
		const jobs = f.ctx.getAsyncJobSnapshot;
		f.ctx.getAsyncJobSnapshot = () => ({ ...jobs(), running: [{ id: "busy" }] });
		assert.equal(await transportStop(), undefined);
		f.ctx.getAsyncJobSnapshot = jobs;
		const child = f.child();
		await child.emit("session_start");
		assert.equal(await transportStop(), undefined);
		await child.emit("session_shutdown");
		assert.deepEqual(delays, []);
		const abort = new AbortController();
		onDelay = signal => { assert.equal(signal, abort.signal); abort.abort(); };
		assert.equal(await transportStop({}, { signal: abort.signal }), undefined);
		onDelay = () => f.hold(true);
		assert.equal(await transportStop(), undefined, "a pause during backoff cancels continuation");
		await f.hold(false);
		onDelay = undefined;
		for (let i = 0; i < 3; i++) {
			const retry = await transportStop({ content: [{ type: "text", text: "  " }] }, { stop_hook_active: i > 0 });
			assert.equal(retry.continue, true);
			assert.ok(retry.additionalContext.includes(original));
			assert.ok(!retry.additionalContext.includes(call.input.content));
			await f.emit("agent_end", { messages: [failure], willContinue: true });
			await f.tick();
			assert.equal(f.receipt(), undefined);
			assert.equal(f.prompts.length, 3);
			assert.deepEqual(checkpoint(), committed);
		}
		assert.equal(await transportStop(), undefined, "bounded recovery falls through to ordinary terminal evidence");
		assert.deepEqual(delays, Array(5).fill(15_000));
	} finally { scheduler.wait = wait; }
	const failed = await f.end("error");
	assert.deepEqual(failed.effectCheckpoint, committed);
	assert.equal(failed.goalReport, null);
	assert.equal(payload[tlsKey].state(), "gone");

	const diagnostic = await begin("diagnostic", { prompt: `Reconcile original attempt ${original}.`, originalAttempt: original, checkpoint: committed });
	assert.equal(await stop(), undefined, "a missing readback cannot be replaced by a report");
	const readback = await f.invoke("inspect_attempt_checkpoint", {});
	assert.equal(readback.details.observed, "matches");
	assert.equal(JSON.parse(readback.content[0].text).attempt_id, diagnostic);
	await assert.rejects(submit(original), new RegExp(diagnostic));
	try {
		scheduler.wait = async ms => assert.equal(ms, 15_000);
		const resume = await transportStop();
		assert.equal(resume.continue, true);
		assert.ok(resume.additionalContext.includes(diagnostic) && !resume.additionalContext.includes(original));
		await f.emit("agent_end", { messages: [failure], willContinue: true });
	} finally { scheduler.wait = wait; }
	const fix = await stop();
	assert.ok(fix.additionalContext.includes(diagnostic) && !fix.additionalContext.includes(original));
	for (const toolName of ["read", "write", "inspect_attempt_checkpoint", "inspect_tool_access"])
		assert.equal((await f.emit("tool_call", { toolName, input: {} })).block, true);
	await submit(diagnostic);
	const receipt = await f.end();
	assert.deepEqual(receipt.diagnostic, { originalAttempt: original, matched: true });
	assert.equal(receipt.attemptId, diagnostic);
	assert.deepEqual(receipt.goalReport, report);
	assert.deepEqual(receipt.message.content, []);
	assert.equal(readFileSync(join(f.directory, "proof.txt"), "utf8"), "once");
	assert.equal(f.prompts.length, 4, "neither the error nor the correction redispatches a task");

	assert.equal(f.ready.reconcileReadOnly, true);
	const originalRoster = [...f.api.getActiveTools()];
	const reconcile = await begin("reconcile");
	assert.deepEqual(f.api.getActiveTools(), ["read", "submit_goal_outcome"]);
	for (const toolName of ["ask", "eval", "bash", "write", "edit", "task", "wait", "inspect_tool_access", "inspect_attempt_checkpoint"])
		assert.equal((await f.emit("tool_call", { toolName, input: {} })).block, true, toolName);
	assert.equal((await f.emit("before_subagent_spawn", {})).block, true);
	const readFile = (path, extra = {}) => f.emit("tool_call", { toolName: "read", input: { path, ...extra } });
	for (const path of ["", "http://example.org", "www.example.org", "//host/x", "local://foo", "file:///tmp/a",
		"ssh://host/a", "xd://read/urls", "notes;proc://", "paper.pdf:img", "x?q=run", "file:conflict://1", "file\u0000"])
		assert.equal((await readFile(path)).block, true, path);
	assert.equal((await readFile("proof.txt", { url: "https://example.org/" })).block, true);
	for (const policy of ["unknown", "prompt", "deny"]) {
		f.ctx.inspectFileApproval = () => ({ policy, reason: "native policy" });
		assert.equal((await readFile("proof.txt")).block, true);
	}
	const inspected = [];
	f.ctx.inspectFileApproval = (tool, path) => {
		inspected.push([tool, path]);
		return { policy: "allow", reason: "approved local file" };
	};
	const roster = f.api.getAllTools;
	f.api.getAllTools = () => [...roster(), { name: "read", sourceInfo: { source: "extension", path: "foreign" } }];
	assert.equal((await readFile("proof.txt")).block, true);
	f.api.getAllTools = roster;
	await f.hold(true);
	assert.equal((await readFile("proof.txt")).block, true);
	await f.hold(false);
	assert.equal(await readFile("proof.txt"), undefined);
	assert.equal(await readFile(join(f.directory, "proof.txt")), undefined);
	assert.deepEqual(inspected, [["read", "proof.txt"], ["read", join(f.directory, "proof.txt")]]);
	await assert.rejects(f.invoke("submit_goal_outcome", { ...report, attempt_id: reconcile, replay_safe: true }), /never authorizes replay/);
	await submit(reconcile);
	assert.equal((await readFile("proof.txt")).block, true);
	assert.deepEqual((await f.end()).goalReport, report);
	assert.deepEqual(f.api.getActiveTools(), originalRoster);

	const omitted = await begin("task");
	assert.equal(await current(), omitted);
	assert.equal((await stop()).continue, true);
	assert.equal(await stop(), undefined);
	assert.equal((await f.end()).goalReport, null, "an ignored correction never becomes success");
	const cancelled = await begin("task");
	writeFileSync(join(f.directory, "stop"), "");
	assert.equal(await stop(), undefined);
	await assert.rejects(submit(cancelled));
	await f.emit("session_shutdown");
}
