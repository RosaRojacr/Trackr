import assert from "node:assert/strict";
import { installQuestions } from "./questions";

const handlers = new Map();
const tools = new Map();
const widgets = new Map();
const requests = new Map();
const timers = new Set();
const sessions = new Map();
const sessionEndpoints = new Map();
const presenceModes = new Map();
const closedSessions = [];
let dashboardOpen = true;
let mode = "active";
let offline = false;
let activeTools = ["ask", "task"];
const policies = new Map();
let publications = 0;
let aborts = 0;
let presentations = 0;
let afterPublish;
let beforeCancel;
let local;
let invocationStarted;
const schema = { toJsonSchema: () => ({ required: ["questions"] }) };
class Editor {}
const editor = new Editor();
class NativeAsk {
	label = "Ask";
	description = "Ask";
	parameters = schema;
	async execute(_id, params, _signal, _update, ctx) {
		const answer = await ctx.ui.askDialog(params.questions);
		return { content: [], details: answer };
	}
}
class Image {
	render() { return [""]; }
	invalidate() {}
}
const ui = {
	setStatus() {},
	setWidget(key, factory, options) {
		if (!factory) { widgets.delete(key); return; }
		const component = Array.isArray(factory) ? { render: () => factory } :
			factory({ hasOverlay: () => false, getFocused: () => editor }, { fg: (_color, text) => text });
		widgets.set(key, { component, placement: options?.placement ?? "aboveEditor" });
	},
	getEditorText: () => "preserve this draft",
	notify() {},
	async askDialog() { presentations++; throw new Error("authored dialog must not replace the editor draft"); },
};
const ctx = {
	hasUI: true, cwd: "/disposable", ui,
	sessionManager: { getSessionId: () => "owned", getSessionFile: () => "/disposable/owned.jsonl" },
	isIdle: () => true, hasPendingMessages: () => false,
	setInterval: callback => { timers.add(callback); return callback; },
	clearTimer: callback => timers.delete(callback),
	abort() { aborts++; },
	async invokeTool(_params, { signal }) {
		local = Promise.withResolvers();
		invocationStarted.resolve();
		const abort = () => local?.reject(signal.reason);
		signal.addEventListener("abort", abort, { once: true });
		try { return await local.promise; } finally { signal.removeEventListener("abort", abort); }
	},
};
const api = {
	pi: { AskTool: NativeAsk, CustomEditor: Editor, Image, settings: { get() {} }, truncateToWidth: (text, width) => text.slice(0, width), visibleWidth: text => text.length },
	getSessionName: () => "contract", getActiveTools: () => activeTools,
	async setActiveTools(value) { activeTools = value; },
	setHumanInteractionPolicy(value) {
		if (value) policies.set(this, value);
		else policies.delete(this);
	},
	on(name, handler) { handlers.set(name, [...(handlers.get(name) ?? []), handler]); },
	registerCommand() {}, registerTool(tool) { tools.set(tool.name, tool); }, events: { emit() {} },
};
const emit = async (name, event = {}) => {
	let result;
	for (const handler of handlers.get(name) ?? []) result = (await handler(event, ctx)) ?? result;
	return result;
};
globalThis.fetch = async (input, options) => {
	const url = new URL(String(input));
	const path = url.pathname;
	if (path === "/api/presence") {
		if (offline) throw new Error("disconnected");
		return Response.json({ mode: presenceModes.get(url.origin) ?? mode });
	}
	if (path === "/api/question-sessions") {
		const session = JSON.parse(String(options?.body));
		sessions.set(session.session_id, session);
		sessionEndpoints.set(session.instance_id, url.origin);
		return Response.json(session);
	}
	if (path.endsWith("/close")) {
		closedSessions.push(path.split("/")[3]);
		return Response.json({});
	}
	if (path === "/api/questions") {
		if (options?.method !== "POST") return Response.json({ questions: [] });
		const body = JSON.parse(String(options.body));
		const id = `question-${++publications}`;
		const question = { id, ...body, status: "pending", answer: null };
		requests.set(id, question);
		afterPublish?.();
		return Response.json(question);
	}
	const parts = path.split("/");
	const question = requests.get(parts[3]);
	assert.ok(question, `unexpected request ${path}`);
	if (parts[4] === "answer" && question.status === "pending") {
		question.status = "answered";
		question.answer = JSON.parse(String(options?.body));
	}
	if (parts[4] === "cancel") {
		beforeCancel?.(question);
		if (question.status === "pending") question.status = "cancelled";
	}
	return Response.json(question);
};
delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
const controller = installQuestions(api, { apiUrl: "http://127.0.0.1:1", isOpen: async () => dashboardOpen });
offline = true;
const initialFetch = globalThis.fetch;
const presenceProbe = Promise.withResolvers();
globalThis.fetch = async (...args) => { await presenceProbe.promise; return initialFetch(...args); };
let startedOffline = false;
const startup = emit("session_start").then(() => { startedOffline = true; });
await new Promise(resolve => setImmediate(resolve));
assert.equal(startedOffline, true, "a nonresponding Trackr must not stall ordinary OMP startup");
await startup;
assert.equal(controller.nativeOffline(), true);
assert.equal(policies.has(api), false);
assert.equal(widgets.has("trackr-questions"), false);
assert.equal(sessions.size, 0);
const params = { questions: [{ id: "choice", question: "Which?", options: [{ label: "A" }], multi: false }] };
const ask = id => tools.get("ask").execute(id, params, undefined, undefined, ctx);
const answer = { kind: "submit", results: [{ id: "choice", selected_options: ["A"] }] };
const nativeOfflineAsk = async () => {
	const signal = new AbortController().signal;
	const update = () => {};
	const nativeAnswer = { content: [], details: { native: true } };
	let calls = 0;
	const nativeCtx = { ...ctx, invokeTool: async (input, options) => {
		assert.equal(input, params);
		assert.equal(options.signal, signal);
		assert.equal(options.onUpdate, update);
		calls++;
		return nativeAnswer;
	} };
	assert.equal(await emit("before_agent_start"), undefined);
	assert.equal(await emit("tool_call", { toolName: "ask" }), undefined);
	assert.equal(await tools.get("ask").execute("offline", params, signal, update, nativeCtx), nativeAnswer);
	assert.equal(calls, 1);
};
await nativeOfflineAsk();
presenceProbe.resolve();
await new Promise(resolve => setImmediate(resolve));
globalThis.fetch = initialFetch;
offline = false;
await Promise.all([...timers].map(tick => tick()));
assert.ok(controller.currentIdentity(ctx), "the same native session enrolls when Trackr starts");

mode = "afk";
await controller.refreshPolicy();
assert.equal(policies.get(api)?.allowed, false);
await assert.rejects(ask("suppressed"), { code: "HUMAN_INTERACTION_DENIED" });
assert.equal(publications, 0, "AFK must deny before canonical publication");
assert.equal(aborts, 0, "suppression is not user cancellation");
const afkIndicator = widgets.get("trackr-questions");
assert.equal(afkIndicator.placement, "bottom");
assert.match(afkIndicator.component.render(100)[0], /User AFK/);
assert.equal(afkIndicator.component.render(100)[1], "");
offline = true;
await assert.rejects(controller.refreshPolicy());
assert.equal(policies.has(api), false, "an unreachable backend cannot impose a stale AFK policy on an ordinary session");
assert.equal(widgets.has("trackr-questions"), false);
await nativeOfflineAsk();
assert.equal(publications, 0, "offline native Ask must not publish or queue a Trackr question");
offline = false;
// Stock OMP 19 does not export the private Image constructor.
delete api.pi.Image;
mode = "active";
await controller.refreshPolicy();
assert.equal(policies.size, 0);
assert.match(widgets.get("trackr-questions").component.render(100)[0], /User Active/);
api.pi.Image = Image;
assert.equal(await emit("tool_call", { toolName: "ask" }), undefined);

// Presence authorization must not override an explicit native tool selection.
// The native SDK separates tool presentation from deny-wins interaction policy.
mode = "afk";
await controller.refreshPolicy();
await api.setActiveTools(["task"]);
mode = "active";
await controller.refreshPolicy();
assert.deepEqual(api.getActiveTools(), ["task"], "Active must not re-enable an explicitly deselected Ask");
await api.setActiveTools(["ask", "task"]);

invocationStarted = Promise.withResolvers();
const first = ask("first");
await invocationStarted.promise;
const queued = ask("queued");
// Let the second call pass its initial Active check and wait behind the first.
for (let i = 0; i < 12; i++) await Promise.resolve();
mode = "afk";
await controller.refreshPolicy();
local.resolve({ content: [], details: { options: ["A"], selectedOptions: ["A"] } });
const firstResult = await first;
assert.match(firstResult.content[0].text, /Canonical shared answer/);
await assert.rejects(queued, { code: "HUMAN_INTERACTION_DENIED" });
assert.equal(publications, 1, "queued Ask must recheck AFK before publication");
assert.deepEqual(requests.get("question-1").answer, answer, "an actual answer must not be replaced with AFK cancellation");
assert.equal(requests.get("question-1").questions[0].allow_custom_input, true, "native Other is available even without an authored Other label");

mode = "active";
await controller.refreshPolicy();
afterPublish = () => { mode = "afk"; };
beforeCancel = question => { question.status = "answered"; question.answer = answer; };
const raced = await ask("publication-race");
assert.match(raced.content[0].text, /Canonical shared answer/);
assert.equal(requests.get("question-2").status, "answered", "canonical winner survives post-publication AFK");
afterPublish = undefined;
beforeCancel = undefined;
assert.equal(aborts, 0);
assert.equal(presentations, 0);
assert.equal(ui.getEditorText(), "preserve this draft");

const stop = {
	messages: [{ role: "assistant", stopReason: "stop" }], signal: new AbortController().signal,
	outstandingWork: { todos: [{ phase: "implementation", content: "Finish authorized work", status: "in_progress" }], pendingAsync: false, pendingMessages: 0, todoReminder: { awaitingProgress: false, exhausted: false } },
};
assert.equal((await emit("session_stop", stop))?.continue, true);
for (const outstandingWork of [
	{ ...stop.outstandingWork, todos: [] },
	{ ...stop.outstandingWork, todos: [{ ...stop.outstandingWork.todos[0], blocker: "essential authorization unavailable" }] },
	{ ...stop.outstandingWork, pendingAsync: true },
	{ ...stop.outstandingWork, todoReminder: { awaitingProgress: true, exhausted: false } },
	{ ...stop.outstandingWork, todoReminder: { awaitingProgress: false, exhausted: true } },
]) assert.equal(await emit("session_stop", { ...stop, outstandingWork }), undefined);
for (const stopReason of ["error", "aborted", "length"]) {
	assert.equal(await emit("session_stop", { ...stop, messages: [{ role: "assistant", stopReason }] }), undefined);
}
assert.equal(await emit("session_stop", { ...stop, signal: AbortSignal.abort() }), undefined);
mode = "active";
assert.equal(await emit("session_stop", stop), undefined, "Active must not install AFK keep-alive");

invocationStarted = Promise.withResolvers();
const multiParams = { questions: [{
	id: "multi", question: "Complete\nquestion", header: "Header", multi: true, recommended: 1,
	options: [{ label: "A\r\nB", description: "Full\ndescription", preview: "Full\npreview" }, { label: "Second" }],
}] };
const multiAnswer = tools.get("ask").execute("multi-custom", multiParams, undefined, undefined, ctx);
await invocationStarted.promise;
local.resolve({ content: [], details: {
	results: [{ id: "multi", options: ["A\nB", "Second"], selectedOptions: ["A\nB"], customInput: "Additional\nanswer" }],
} });
const multiResult = await multiAnswer;
const committed = requests.get("question-3");
assert.deepEqual(committed.questions, multiParams.questions.map(question => ({ ...question, allow_custom_input: true })));
assert.deepEqual(committed.answer.results, [{ id: "multi", selected_options: ["A\r\nB"], custom_input: "Additional\nanswer" }]);
assert.match(multiResult.content[0].text, /Additional\\nanswer/, "native formatting must not lose the committed custom answer");

// The launch extension and managed bridge can coexist in one root session.
// Only one owns its lease; later child extensions cannot replace root policy.
const managedHandlers = new Map();
const managedApi = {
	...api,
	on(name, handler) { managedHandlers.set(name, [...(managedHandlers.get(name) ?? []), handler]); },
	registerTool() {},
};
const emitManaged = async (name, event = {}) => {
	let result;
	for (const handler of managedHandlers.get(name) ?? []) result = (await handler(event, ctx)) ?? result;
	return result;
};
let managedAllowAsk = true;
mode = "afk";
await controller.refreshPolicy();
const rootAfkIndicator = widgets.get("trackr-questions");
const rootInstance = sessions.get("owned").instance_id;
const managedController = installQuestions(managedApi, {
	apiUrl: "http://127.0.0.1:1", managed: true, allowAsk: () => managedAllowAsk,
	canContinue: () => false, isOpen: async () => dashboardOpen,
});
await emitManaged("session_start");
assert.equal(policies.get(api)?.allowed, false);
assert.equal(widgets.get("trackr-questions"), rootAfkIndicator, "secondary API must not replace the UI marker");
mode = "active";
await Promise.all([...timers].map(callback => callback()));
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Trackr Connected \| User Active/);
assert.equal(policies.size, 0, "AFK to Active must release every extension-owned deny-wins policy");
assert.equal(await emitManaged("tool_call", { toolName: "ask" }), undefined);
await managedController.enroll(ctx);
assert.equal(sessions.get("owned").instance_id, rootInstance, "duplicate root extension must not replace the live lease");

offline = true;
await emit("before_agent_start");
await emitManaged("before_agent_start");
assert.equal(policies.get(api)?.allowed, false);
await Promise.all([...timers].map(callback => callback()));
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Trackr Disconnected/);
offline = false;
await Promise.all([...timers].map(callback => callback()));
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Trackr Connected \| User Active/);
assert.equal(policies.size, 0, "reconnection must release denials installed by either API before the turn");

managedAllowAsk = false;
await managedController.refreshPolicy();
assert.equal(policies.get(api)?.allowed, false, "secondary managed policy remains authoritative through the session owner");
assert.equal((await emitManaged("tool_call", { toolName: "ask" }))?.block, true);

// Independent agent UIs must enroll and render independently, rather than only
// binding policy listeners to the first process-global extension controller.
const childHandlers = new Map();
const childWidgets = new Map();
const childTools = new Map();
let childActiveTools = ["ask", "task"];
const childApi = {
	...api,
	getActiveTools: () => childActiveTools,
	async setActiveTools(value) { childActiveTools = value; },
	on(name, handler) { childHandlers.set(name, [...(childHandlers.get(name) ?? []), handler]); },
	registerTool(tool) { childTools.set(tool.name, tool); },
};
const childContext = {
	...ctx,
	sessionManager: { getSessionId: () => "child", getSessionFile: () => "/disposable/child.jsonl" },
	ui: {
		...ui,
		setWidget(key, factory, options) {
			if (!factory) { childWidgets.delete(key); return; }
			childWidgets.set(key, {
				component: factory({ hasOverlay: () => false, getFocused: () => editor }, { fg: (_color, text) => text }),
				placement: options?.placement ?? "aboveEditor",
			});
		},
	},
};
const emitChild = async name => {
	for (const handler of childHandlers.get(name) ?? []) await handler({}, childContext);
};
installQuestions(childApi, {
	apiUrl: "http://127.0.0.1:1", managed: true, allowAsk: () => true,
	isOpen: async () => dashboardOpen,
});
await emitChild("session_start");
assert.notEqual(sessions.get("owned").instance_id, sessions.get("child").instance_id);
assert.match(childWidgets.get("trackr-questions").component.render(100)[0], /Trackr Connected \| User Active/);
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Trackr Connected \| User Active/);
await assert.rejects(childTools.get("ask").execute("child-policy", params, undefined, undefined, childContext),
	{ code: "HUMAN_INTERACTION_DENIED" }, "child bridge cannot override the managed root's Ask policy");
dashboardOpen = false;
offline = true;
await Promise.all([...timers].map(callback => callback()));
assert.equal(widgets.has("trackr-questions"), false, "closed dashboard hides even a disconnected marker");
assert.equal(childWidgets.has("trackr-questions"), false);
dashboardOpen = true;
await Promise.all([...timers].map(callback => callback()));
assert.match(childWidgets.get("trackr-questions").component.render(100)[0], /Trackr Disconnected/);
offline = false;
await Promise.all([...timers].map(callback => callback()));
assert.match(childWidgets.get("trackr-questions").component.render(100)[0], /Trackr Connected/);
await emitChild("session_shutdown");
assert.deepEqual(closedSessions, [sessions.get("child").instance_id], "child shutdown must never close the root lease");
assert.equal(childWidgets.has("trackr-questions"), false);
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Trackr Connected/);
for (const handler of managedHandlers.get("session_shutdown") ?? []) await handler({}, ctx);
assert.deepEqual(closedSessions, [sessions.get("child").instance_id], "secondary root extension must not close the primary lease");

// Reload retains the process registry, but must replace the unloaded managed
// root's authorization callbacks and endpoint rather than inheriting its denial.
const reloadHandlers = new Map();
const reloadApi = {
	...api,
	on(name, handler) { reloadHandlers.set(name, [...(reloadHandlers.get(name) ?? []), handler]); },
	registerTool() {},
};
const reloadController = installQuestions(reloadApi, {
	apiUrl: "http://127.0.0.1:3", managed: true, allowAsk: () => true,
	isOpen: async () => dashboardOpen,
});
for (const handler of reloadHandlers.get("session_start") ?? []) await handler({}, ctx);
await reloadController.enroll(ctx);
await reloadController.refreshPolicy();
for (const handler of reloadHandlers.get("tool_call") ?? []) {
	assert.equal(await handler({ toolName: "ask" }, ctx), undefined,
		"replacement managed root must use its own Ask authorization");
}
assert.equal(sessionEndpoints.get(reloadController.currentIdentity(ctx).instance_id), "http://127.0.0.1:3");
for (const handler of reloadHandlers.get("session_shutdown") ?? []) await handler({}, ctx);
await emit("session_shutdown");

// A managed root must enroll and read presence from its own backend even when
// the standalone launch extension targets another running Trackr installation.
for (const order of [["standalone", "managed"], ["managed", "standalone"]]) {
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	const endpoints = { standalone: "http://127.0.0.1:1", managed: "http://127.0.0.1:2" };
	presenceModes.set(endpoints.standalone, "afk");
	presenceModes.set(endpoints.managed, "active");
	const owners = new Map();
	for (const name of order) {
		const callbacks = new Map();
		const extension = {
			...api,
			on(event, callback) { callbacks.set(event, [...(callbacks.get(event) ?? []), callback]); },
			registerTool() {},
		};
		const bridge = installQuestions(extension, {
			apiUrl: endpoints[name], managed: name === "managed",
			allowAsk: () => true, isOpen: async () => true,
		});
		owners.set(name, { bridge, extension, callbacks });
	}
	const event = async (name, kind) => {
		for (const callback of owners.get(name).callbacks.get(kind) ?? []) await callback({}, ctx);
	};
	for (const name of order) await event(name, "session_start");
	const managed = owners.get("managed").bridge;
	await managed.enroll(ctx);
	const identity = managed.currentIdentity(ctx);
	assert.ok(identity);
	assert.equal(sessionEndpoints.get(identity.instance_id), endpoints.managed,
		"the executor's root-ready identity must exist on the managed backend, not the standalone backend");
	assert.deepEqual(owners.get("standalone").bridge.currentIdentity(ctx), identity);
	await managed.refreshPolicy();
	for (const { extension } of owners.values()) {
		assert.notEqual(policies.get(extension)?.allowed, false,
			"standalone AFK must not override the managed backend's acknowledged Active presence");
	}
	await managed.enroll(ctx);
	assert.equal(managed.currentIdentity(ctx).instance_id, identity.instance_id,
		"repeated enrollment must retain the managed root lease");
	for (const name of [...order].reverse()) await event(name, "session_shutdown");
}

// Endpoint handoff must revoke cached authorization synchronously. A response
// from the old backend must neither grant access nor invalidate a newer mode.
for (const stale of ["active", "failure"]) {
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	const callbacks = new Map();
	const extension = {
		...api,
		on(name, callback) { callbacks.set(name, [...(callbacks.get(name) ?? []), callback]); },
		registerTool() {},
	};
	const oldEndpoint = "http://127.0.0.1:4";
	const newEndpoint = "http://127.0.0.1:5";
	presenceModes.set(oldEndpoint, "active");
	presenceModes.set(newEndpoint, stale === "active" ? "afk" : "active");
	const bridge = installQuestions(extension, { apiUrl: oldEndpoint, isOpen: async () => true });
	for (const callback of callbacks.get("session_start") ?? []) await callback({}, ctx);
	await bridge.enroll(ctx);
	await bridge.refreshPolicy();
	const fetchPresence = globalThis.fetch;
	const oldEntered = Promise.withResolvers();
	const oldRelease = Promise.withResolvers();
	const newEntered = Promise.withResolvers();
	const newRelease = Promise.withResolvers();
	let holdOld = true;
	let holdNew = true;
	let oldRefresh;
	globalThis.fetch = async (input, options) => {
		const url = new URL(String(input));
		if (url.pathname === "/api/presence" && url.origin === oldEndpoint && holdOld) {
			holdOld = false;
			oldEntered.resolve();
			await oldRelease.promise;
			if (stale === "failure") throw new Error("old endpoint disconnected after handoff");
			return Response.json({ mode: "active" });
		}
		if (url.pathname === "/api/presence" && url.origin === newEndpoint && holdNew) {
			holdNew = false;
			newEntered.resolve();
			await newRelease.promise;
		}
		return fetchPresence(input, options);
	};
	try {
		let settled = false;
		oldRefresh = bridge.refreshPolicy().then(() => { settled = true; });
		await oldEntered.promise;
		installQuestions(extension, { apiUrl: newEndpoint, managed: true, allowAsk: () => true });
		assert.equal(bridge.currentIdentity(ctx), undefined,
			"an old-backend lease cannot identify the newly configured authority before reenrollment");
		assert.equal(policies.get(extension)?.allowed, false,
			"changing the presence authority must immediately deny native interaction");
		const newRefresh = bridge.refreshPolicy();
		await newEntered.promise;
		if (stale === "active") {
			oldRelease.resolve();
			for (let i = 0; i < 16; i++) await Promise.resolve();
			assert.equal(policies.get(extension)?.allowed, false,
				"late Active from the old authority cannot authorize native dialogs");
			assert.equal(settled, false, "old refresh callers must await the new authority");
			newRelease.resolve();
			await Promise.all([oldRefresh, newRefresh]);
			assert.equal(policies.get(extension)?.allowed, false);
			for (const callback of callbacks.get("tool_call") ?? [])
				assert.equal((await callback({ toolName: "ask" }, ctx))?.block, true);
		} else {
			newRelease.resolve();
			await newRefresh;
			assert.equal(policies.has(extension), false);
			oldRelease.resolve();
			await oldRefresh;
			for (const callback of callbacks.get("tool_call") ?? [])
				assert.equal(await callback({ toolName: "ask" }, ctx), undefined,
					"an old endpoint failure cannot revoke a newer authoritative Active mode");
		}
	} finally {
		oldRelease.resolve();
		newRelease.resolve();
		await oldRefresh?.catch(() => {});
		globalThis.fetch = fetchPresence;
		for (const callback of callbacks.get("session_shutdown") ?? []) await callback({}, ctx);
	}
}

// Trackr must not consume, rewrite, or dispatch ordinary native composer input.
// This includes steering in busy sessions, image-only prompts, and disconnected Trackr.
const questionFetch = globalThis.fetch;
for (const managed of [false, true]) {
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	const callbacks = new Map();
	const promptApi = {
		...api,
		on(name, callback) { callbacks.set(name, [...(callbacks.get(name) ?? []), callback]); },
		appendEntry() { assert.fail("native input must not create a separate Trackr prompt journal"); },
		sendUserMessage() { assert.fail("native input must not be dispatched a second time"); },
	};
	installQuestions(promptApi, { apiUrl: "http://127.0.0.1:1", managed, isOpen: async () => true });
	for (const callback of callbacks.get("session_start") ?? []) await callback({}, ctx);
	await new Promise(resolve => setImmediate(resolve)); // settle initial background enrollment
	globalThis.fetch = async () => { assert.fail("submitting native input must not depend on the Trackr API"); };
	for (const input of [
		{ source: "interactive", text: "Native prompt\n  Preserve spacing." },
		{ source: "interactive", text: "", images: [{ type: "image", data: "AQ==", mimeType: "image/png" }] },
		{ source: "interactive", text: "Inspect this", images: [{ type: "image", data: "Ag==", mimeType: "image/webp" }] },
		{ source: "interactive", text: "/help" },
		{ source: "interactive", text: "!pwd" },
		{ source: "extension", text: "Explicit managed dispatch" },
	]) {
		const original = structuredClone(input);
		for (const idle of [true, false]) {
			const nativeContext = { ...ctx, isIdle: () => idle, hasPendingMessages: () => !idle };
			for (const callback of callbacks.get("input") ?? [])
				assert.equal(await callback(input, nativeContext), undefined, "native runtime owns input handling");
			assert.deepEqual(input, original, "native text and attachments must remain unchanged");
		}
	}
	await new Promise(resolve => setImmediate(resolve));
	globalThis.fetch = questionFetch;
	for (const callback of callbacks.get("session_shutdown") ?? []) await callback({}, ctx);
}

// Losing the reply after publication is not the same as starting offline:
// there may already be a durable shared question; do not open another dialog.
delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
const lostCallbacks = new Map();
let lostTool;
const lostApi = {
	...api,
	on(name, fn) { lostCallbacks.set(name, [...(lostCallbacks.get(name) ?? []), fn]); },
	registerTool(tool) { if (tool.name === "ask") lostTool = tool; },
};
presenceModes.delete("http://127.0.0.1:1");
mode = "active";
installQuestions(lostApi, { apiUrl: "http://127.0.0.1:1" });
for (const fn of lostCallbacks.get("session_start")) await fn({}, ctx);
await new Promise(resolve => setImmediate(resolve));
let lostPublications = 0;
globalThis.fetch = async (url, options) => {
	const response = await questionFetch(url, options);
	if (new URL(url).pathname === "/api/questions" && options.method === "POST") {
		lostPublications++;
		throw new TypeError("response lost after publication");
	}
	return response;
};
let localReplays = 0;
try {
	await assert.rejects(lostTool.execute("uncertain", params, undefined, undefined, {
		...ctx, invokeTool() { localReplays++; throw new Error("unexpected detached replay"); },
	}), /response lost after publication/);
	assert.equal(lostPublications, 1);
	assert.equal(localReplays, 0);
} finally {
	globalThis.fetch = questionFetch;
	for (const fn of lostCallbacks.get("session_shutdown")) await fn({}, ctx);
}

// Neither the advertised HTML input nor an old caller's input can acquire a
// canonical UUID when the native tool cannot format the broker's answer.
delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
lostCallbacks.clear();
class HtmlAsk extends NativeAsk {
	parameters = { toJsonSchema: () => ({ required: ["html"] }) };
}
const stockApi = { ...lostApi, pi: { ...api.pi, AskTool: HtmlAsk } };
delete stockApi.setHumanInteractionPolicy;
const stockOptions = { apiUrl: "http://127.0.0.1:1", isOpen: async () => true };
assert.throws(() => installQuestions(stockApi, { ...stockOptions, managed: true }), /require the bundled OMP/);
mode = "afk";
const stock = installQuestions(stockApi, stockOptions);
for (const fn of lostCallbacks.get("session_start")) await fn({}, ctx);
await new Promise(resolve => setImmediate(resolve));
assert.equal(stock.currentIdentity(ctx)?.session_id, "owned");
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Connected.*AFK/);
const priorPublications = publications;
for (const fn of lostCallbacks.get("tool_call")) {
	assert.equal((await fn({ toolName: "ask" }, ctx))?.block, true);
}
await assert.rejects(lostTool.execute("afk-stock", params, undefined, undefined, ctx),
	{ code: "HUMAN_INTERACTION_DENIED" });
mode = "active";
await stock.refreshPolicy();
assert.match(widgets.get("trackr-questions").component.render(100)[0], /Connected.*Active/);
for (const input of [{ html: "<form></form>" }, params]) {
	await assert.rejects(lostTool.execute("wrong-abi", input, undefined, undefined, {
		...ctx, invokeTool() { throw new Error("unexpected native dialog"); },
	}), /Synchronized Ask requires a structured native questions schema/);
}
assert.equal(publications, priorPublications);
for (const fn of lostCallbacks.get("session_shutdown")) await fn({}, ctx);
