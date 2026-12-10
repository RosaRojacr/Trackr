import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync, appendFileSync } from "node:fs";
import { join } from "node:path";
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
	let activeTools = ["ask", "todo", "task", "write", "read", "bash"];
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
		modelRegistry: { find: (provider, id) => provider === "provider" && ["root", "next"].includes(id) ?
			{ provider, id, input: ["text", "image"] } : undefined },
		sessionManager: { getSessionId: () => sessionId, getSessionFile: () => snapshot.sessionFile,
			getBranch: () => history },
		isIdle: () => idle, hasPendingMessages: () => false,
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
		ctx, directory, emit, tick, operations, publications, receipt, prompts,
		history, gate,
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
			command = { runId: randomUUID().replaceAll("-", ""), taskId, sessionId, pid: process.pid,
				model: `${selectedModel.provider}/${selectedModel.id}`, prompt: "Execute the exact configured item.", images: [], expiresAt: Date.now() + 30_000,
				mode, allowHumanInput: false, ...values };
			idle = true;
			writeFileSync(join(directory, "pause.json"), JSON.stringify({ ...command, quotaPaused: false, dispatchPaused: false }));
			writeFileSync(join(directory, "command.json"), JSON.stringify(command));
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
