import assert from "node:assert/strict";
import { readFileSync, writeFileSync, unlinkSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import trackr from "./extension.ts";

export default async function runContract(nativePi, nativeCtx, config, questionsModule) {
const { installQuestions } = await import(questionsModule);
const statePath = `${config}.extension.json`;
const errors = [];
const realError = console.error;
console.error = message => errors.push(String(message));
let networkCalls = 0;
globalThis.fetch = async () => { networkCalls++; throw new Error("disabled extension accessed network"); };
const untouched = new Proxy({}, { get(_target, property) { throw new Error(`disabled extension accessed API ${String(property)}`); } });
try {
	writeFileSync(statePath, '{"enabled":false}');
	await trackr(untouched);
	assert.equal(networkCalls, 0);
	assert.deepEqual(errors, []);
	for (const invalid of ["{", '{"enabled":"false"}', '{"enabled":true,"extra":false}', "null", "[]"]) {
		writeFileSync(statePath, invalid);
		await trackr(untouched);
		assert.equal(networkCalls, 0);
		assert.equal(readFileSync(statePath, "utf8"), invalid, "invalid state must not be silently repaired");
		assert.ok(errors.at(-1).includes(statePath));
		assert.match(errors.at(-1), /extension disable/);
		assert.match(errors.at(-1), /omp --no-extensions/);
	}
	unlinkSync(statePath);
	const target = `${config}.unrelated`;
	writeFileSync(target, '{"enabled":true}');
	symlinkSync(target, statePath);
	await trackr(untouched);
	assert.equal(networkCalls, 0);
	assert.match(errors.at(-1), /symlink/);
	unlinkSync(statePath);

	const hooks = new Map();
	const commands = new Map();
	const notices = [];
	const executions = [];
	let execResult = { code: 0, killed: false, stdout: "Trackr status", stderr: "" };
	let activeTools = ["ask", "task"];
	const api = {
		pi: nativePi.pi,
		on(name, handler) { hooks.set(name, [...(hooks.get(name) ?? []), handler]); },
		registerCommand(name, command) { commands.set(name, command); },
		registerTool() {},
		getSessionName: () => "launch-contract",
		getActiveTools: () => activeTools,
		async setActiveTools(value) { activeTools = value; },
		setHumanInteractionPolicy() {},
		appendEntry() { assert.fail("native input must not create a Trackr prompt journal"); },
		sendUserMessage() { assert.fail("native input must not be dispatched a second time"); },
		async exec(command, args, options) {
			if (command === "systemctl") return { code: 1, killed: false, stdout: "", stderr: "" };
			executions.push({ command, args, options });
			if (execResult instanceof Error) throw execResult;
			return execResult;
		},
	};
	const ctx = {
		...nativeCtx,
		hasUI: true, cwd: "/disposable", model: { provider: "provider", id: "model" },
		sessionManager: nativeCtx.sessionManager,
		ui: {
			setWidget() {}, setStatus() {}, getEditorText: () => "",
			async askDialog() { throw new Error("unexpected question"); },
			notify(message, level) { notices.push({ message, level }); },
		},
		isIdle: () => true, hasPendingMessages: () => false,
		setInterval: callback => callback, clearTimer() {},
	};
	const emit = async (name, event = {}, context = ctx) => {
		let result;
		for (const handler of hooks.get(name) ?? []) result = await handler(event, context) ?? result;
		if (name === "session_start") await new Promise(resolve => setImmediate(resolve));
		return result;
	};
	globalThis.fetch = async (input, options = {}) => {
		networkCalls++;
		const url = new URL(input);
		const body = options.body === undefined ? undefined : JSON.parse(options.body);
		if (url.pathname === "/api/presence") return Response.json({ mode: "active" });
		if (url.pathname === "/api/question-sessions") return Response.json(body);
		if (url.pathname.endsWith("/close")) return Response.json({});
		if (url.pathname.startsWith("/api/todo-sources")) {
			if (url.pathname.endsWith("/poll")) return Response.json({ request: null });
			return Response.json({ id: body.source_id, sequence: body.sequence });
		}
		assert.fail(`native input must not create/order/play a Trackr task: ${url}`);
	};
	const nativeInput = async () => {
		const before = networkCalls;
		for (const input of [
			{ source: "interactive", text: "Preserve exact text\n  including whitespace\n" },
			{ source: "interactive", text: "", images: [{ type: "image", data: "AQ==", mimeType: "image/png" }] },
			{ source: "interactive", text: "Inspect this", images: [{ type: "image", data: "Ag==", mimeType: "image/webp" }] },
			{ source: "interactive", text: "/help" },
			{ source: "interactive", text: "!pwd" },
			{ source: "sdk", text: "managed command" },
		]) {
			const original = structuredClone(input);
			for (const idle of [true, false]) {
				assert.equal(await emit("input", input, { ...ctx, isIdle: () => idle, hasPendingMessages: () => !idle }), undefined);
				assert.deepEqual(input, original);
			}
		}
		await new Promise(resolve => setImmediate(resolve));
		assert.equal(networkCalls, before, "composer input must not depend on the Trackr API");
	};

	// Missing preference enables Trackr integration, never composer interception.
	await trackr(api);
	await trackr(api);
	await emit("session_start");
	await nativeInput();
	for (const action of ["", "status", "disable"]) {
		await commands.get("trackr").handler(action, ctx);
		assert.deepEqual(executions.at(-1).args.slice(0, 2), ["--config", config]);
		assert.deepEqual(executions.at(-1).args.slice(2), action ? ["extension", action] : []);
		assert.equal(notices.at(-1).level, "info");
	}
	for (const failure of [
		{ code: 1, killed: false, stdout: "", stderr: "launcher unavailable" },
		{ code: 0, killed: true, stdout: "", stderr: "" },
		new Error("launcher transport failed"),
	]) {
		execResult = failure;
		const before = executions.length;
		await commands.get("trackr").handler("status", ctx);
		assert.equal(executions.length, before + 1, "explicit launcher failures must not replay actions");
		assert.equal(notices.at(-1).level, "error");
		assert.match(notices.at(-1).message, /extension disable/);
		assert.match(notices.at(-1).message, /omp --no-extensions/);
	}

	// Changing next-launch preference cannot unload the current integration.
	writeFileSync(statePath, '{"enabled":false}');
	execResult = { code: 0, killed: false, stdout: "disabled for next launch", stderr: "" };
	await commands.get("trackr").handler("status", ctx);
	assert.equal(notices.at(-1).level, "info");
	await nativeInput();
	await trackr(untouched);
	await emit("session_shutdown");

	// Explicit managed bridges still enroll when ordinary integration is disabled,
	// but their ordinary composer input also remains native.
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	hooks.clear();
	const managed = installQuestions(api, { apiUrl: "http://127.0.0.1:1", managed: true, allowAsk: () => true });
	await emit("session_start");
	await managed.enroll(ctx);
	assert.equal(managed.currentIdentity(ctx)?.session_id, ctx.sessionManager.getSessionId());
	await nativeInput();
	await emit("session_shutdown");

	writeFileSync(statePath, '{"enabled":true}');
	delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
	delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
	hooks.clear();
	await trackr(api);
	await emit("session_start");
	await nativeInput();
	await emit("session_shutdown");

	// An older live backend supplies its own complete managed bundle. The
	// discovered extension must not enroll another lease or poison its tool gate,
	// regardless of which factory OMP loads first.
	const argv = [...process.argv];
	const fetch = globalThis.fetch;
	try {
		process.argv.push("--extension", join(tmpdir(), `herdr-trackr-${"a".repeat(32)}`, "bridge.ts"));
		for (const order of [["standalone", "managed"], ["managed", "standalone"]]) {
			hooks.clear();
			delete globalThis[Symbol.for("herdr-trackr.questions.v1")];
			delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
			delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
			let uiError;
			let competingRequests = 0;
			globalThis.fetch = async () => { competingRequests++; throw new Error("standalone backend must remain untouched"); };
			for (const kind of order) {
				if (kind === "standalone") {
					await trackr(api);
				} else {
					// Retired public-UI ABI: its persistent tool gate remembers a
					// startup failure, just as the interrupted deployed bundle did.
					const registry = globalThis[Symbol.for("herdr-trackr.questions.v1")] ??= {
						controllers: new WeakMap(), sessions: new Map(), uis: new WeakMap(),
					};
					api.on("session_start", () => {
						try { registry.uis.get(ctx.ui); } catch (error) { uiError = String(error); }
					});
					api.on("tool_call", event => uiError ? { block: true, reason: uiError }
						: event.toolName === "ask" ? { block: true, reason: "managed unattended policy" } : undefined);
				}
			}
			await emit("session_start");
			assert.equal(await emit("tool_call", { toolName: "read" }), undefined, "ordinary tools must remain executable");
			assert.equal(competingRequests, 0, "managed startup must not enroll or authorize against the standalone backend");
			assert.equal(await emit("tool_call", { toolName: "submit_loop_status" }), undefined, "loop outcomes must reach the managed bridge");
			assert.equal((await emit("tool_call", { toolName: "ask" })).reason, "managed unattended policy",
				"exclusion must retain the owning bridge's human-interaction denial");
			await emit("session_shutdown");
		}
	} finally {
		process.argv.splice(0, process.argv.length, ...argv);
		globalThis.fetch = fetch;
		delete globalThis[Symbol.for("herdr-trackr.questions.v1")];
	}
} finally {
	console.error = realError;
}
}
