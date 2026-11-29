import { randomUUID } from "node:crypto";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { agentPauseGate as NativePauseGate } from "@oh-my-pi/pi-agent-core";
import type { ExtensionAPI, ExtensionContext, NativeTodoSnapshot, NativeTodoTransitionRequest } from "@oh-my-pi/pi-coding-agent";
import { installQuestions } from "./questions";
import { installSubagentObserver, installTodos } from "./todos";
import { installScreenshots } from "./screenshots";

type Config = { directory: string; apiUrl: string; dashboardUnit: string | null };
type TodoGuard = Pick<NativeTodoSnapshot, "sourceInstanceId" | "sessionId" | "branchId" | "generationId" | "revision" | "sourceEntryId">;
type TodoProof = TodoGuard & { generationId: string; sourceEntryId: string };
type NativePlan = { phase: string; items: string[] }[];
type ItemAssignment = { instructions: string; name: string; agent: string; model: string };
type Assignment = { name: string; agent: string; task: string };
type AdmittedChild = { assignment: Assignment; stepped: boolean };
type ChildConfirmation = { name: string; id: string; stepped: boolean };
type ChildDispatch = {
	claimed: Set<string>;
	spawning: Set<string>;
	calls: Map<string, AdmittedChild[]>;
	/** Exact native IDs from accepted detached task scheduling results. */
	detached: Map<string, ChildConfirmation>;
	waits: Set<string>;
	terminal?: Record<string, unknown>;
	confirmed: Map<string, ChildConfirmation>;
};
type TaskImage = { type: "image"; data: string; mimeType: "image/png" | "image/jpeg" | "image/gif" | "image/webp" };
type Command = {
	runId: string; taskId: string; sessionId: string; pid: number; model: string;
	prompt: string; images: TaskImage[]; expiresAt: number; allowHumanInput: boolean;
} & ({ mode: "task" | "list" | "loop" } |
	{ mode: "subagents"; agents: Assignment[] } |
	{ mode: "todo_setup"; todoPlan: NativePlan } |
	{ mode: "todo_item"; todoProof: TodoProof; todoItem: { content: string; context: string; execution: ItemAssignment | null } });
type PauseControl = {
	runId: string; taskId: string; sessionId: string; pid: number;
	quotaPaused: boolean; dispatchPaused: boolean; expiresAt: number;
};
type PauseStatus = Omit<PauseControl, "expiresAt"> & {
    paused: boolean; owned: boolean; observedAt: number;
    modelRequestsInFlight: number | null; toolsInFlight: number | null;
};
type ModelCommand = { operationId: string; sessionId: string; pid: number; previousModel: string; model: string; expiresAt: number };
type ListExecution = { instructions: string; agent: "scout" | "sonic" | "task" | "reviewer" | "security_reviewer"; model: string };
type ListItem = {
	title: string;
	description?: string;
	taskKind: "standard" | "agentic_loop" | "prompt_user_to_complete_task" | "ask_user";
	agents?: Assignment[];
	phases?: { title: string; items: { content: string; execution?: ListExecution | null }[] }[];
	loopPattern?: "autonomous" | "evaluator_optimizer" | "retry_recovery" | "monitor" | "plan_execute_replan" | "verify_repair" | "human_checkpoint" | "escalation_fallback";
	endCondition?: string;
	timeLimitMinutes?: number;
	maxIterations?: number;
	pollIntervalSeconds?: number;
	verificationCommand?: string;
	verificationTimeoutSeconds?: number;
	fallbackAgent?: "scout" | "sonic" | "task" | "reviewer" | "security_reviewer";
	fallbackModel?: string;
	escalateAfterIterations?: number;
};
type LoopStatus = { outcome: "continue" | "complete"; evidence: string };
type ActiveCommand = Command & {
	marker: string;
	promptObserved: boolean;
	started: boolean;
	subtasks: string[];
	childSequence?: number;
	childDispatch?: ChildDispatch;
	taskList?: { items: ListItem[] };
	loopStatus?: LoopStatus;
	todoGuard?: TodoGuard;
	todoPending?: NativeTodoTransitionRequest;
	todoCompletion?: Record<string, unknown>;
	todoStartConfirmed?: boolean;
	todoChildDispatched?: boolean;
	todoChildVerified?: boolean;
};
type ModelReceipt = ModelCommand & {
	outcome: "applied" | "rejected" | "unknown"; observedModel: string | null;
	runId: string | null; taskId: string | null; contextPreserved: boolean; error: string | null;
};

type SessionActivity = { runId: string; model: boolean; tools: Set<string> };
type ActivityScope = { runId: string; configuredChildren: boolean; sessions: Set<SessionActivity>; changed: () => void };
// Prepared native extension factories are rebound to each in-process child.
// The imported protocol module is shared, but each session keeps its own events.
// Only the root publishes their union in its existing pause receipt.
const activityScopes = new Map<string, ActivityScope>();

const record = (value: unknown): value is Record<string, unknown> =>
	typeof value === "object" && value !== null && !Array.isArray(value);
const onlyKeys = (value: Record<string, unknown>, allowed: string[]) =>
	Object.keys(value).every(key => allowed.includes(key));

/** OMP numbers names already used in this retained root (Name-2, Name-3, ...). */
const allocatedFrom = (id: unknown, name: string): id is string =>
	typeof id === "string" && (id === name || id.startsWith(`${name}-`) && /^(?:[2-9]|[1-9][0-9]+)$/.test(id.slice(name.length + 1)));

function admitConfiguredCall(command: ActiveCommand & { mode: "subagents" }, callId: string, input: unknown) {
	const dispatch = command.childDispatch;
	if (!dispatch || !callId || dispatch.calls.has(callId) || !record(input))
		throw new Error("Missing or duplicate native task call identity.");
	const batch = Array.isArray(input.tasks);
	if (batch && (!onlyKeys(input, ["tasks", "context"]) || input.context !== "Trackr configured assignments"))
		throw new Error("Use the configured batch context without additional instructions or overrides.");
	const items = batch ? input.tasks as unknown[] : [input];
	if (!items.length || items.length > command.agents.length)
		throw new Error("Unexpected configured child count.");
	const children: AdmittedChild[] = [];
	for (const item of items) {
		if (!record(item) || !onlyKeys(item, ["name", "agent", "task", "steps", "solutionSpace"]) ||
			item.solutionSpace !== "Follow the authored assignment")
			throw new Error("Use only the configured name, explicit role, exact assignment and solutionSpace.");
		const assignment = command.agents.find(row => row.name === item.name && row.agent === item.agent);
		const stepped = "steps" in item;
		if (!assignment || (stepped ? "task" in item || !Array.isArray(item.steps) ||
			item.steps.length !== 1 || item.steps[0] !== assignment.task : item.task !== assignment.task))
			throw new Error("Native task call does not match an exact configured name, role and assignment.");
		if (dispatch.claimed.has(assignment.name) || children.some(child => child.assignment === assignment))
			throw new Error(`Configured child ${assignment.name} already has a dispatch claim. Do not replay it.`);
		children.push({ assignment, stepped });
	}
	// Reserve before native approval/execution. Even an uncertain outcome never releases a claim.
	for (const child of children) dispatch.claimed.add(child.assignment.name);
	dispatch.calls.set(callId, children);
}

function confirmConfiguredCall(dispatch: ChildDispatch, callId: string, result: unknown, isError: boolean) {
	const children = dispatch.calls.get(callId);
	const details = record(result) && record(result.details) ? result.details : undefined;
	if (!children || isError || !record(result) || result.isError === true || !details || !Array.isArray(details.results))
		throw new Error("Native task dispatch failed or did not return an identifiable result; not replaying.");
	const detached = details.async !== undefined;
	const submitted = detached ? details.progress : details.results;
	if (!Array.isArray(submitted) || submitted.length !== children.length ||
		detached && (!record(details.async) || details.async.type !== "task" || !["running", "completed"].includes(String(details.async.state))))
		throw new Error("Native task dispatch is incomplete or unsupported; not replaying.");
	if (detached && (details.results.length > children.length || details.results.some((row, i, rows) =>
		!record(row) || typeof row.index !== "number" || !Number.isSafeInteger(row.index) || !children[row.index] ||
		rows.some((other, j) => j < i && other?.index === row.index))))
		throw new Error("Unexpected or duplicate blocking child in the native mixed batch.");
	const matched = new Set<number>();
	for (const row of submitted) {
		const index = record(row) && typeof row.index === "number" ? row.index : -1;
		const child = Number.isSafeInteger(index) ? children[index] : undefined;
		if (!record(row) || !child || matched.has(index) || dispatch.confirmed.has(child.assignment.name) ||
			!allocatedFrom(row.id, child.assignment.name) || row.agent !== child.assignment.agent ||
			row.assignment !== (child.stepped ? `## Step 1\n${child.assignment.task}` : child.assignment.task))
			throw new Error("Native child identity, role or assignment differs from the admitted task call.");
		matched.add(index);
		const proof = { name: child.assignment.name, id: row.id, stepped: child.stepped };
		// A mixed batch can contain blocking SingleResults as well as detached
		// jobs. A scheduling receipt never proves that a detached job succeeded.
		const settled = detached ? details.results.find(r => r?.index === index) : row;
		if (settled) {
			if (settled.id !== row.id || settled.agent !== row.agent || settled.assignment !== row.assignment ||
				settled.exitCode !== 0 || settled.error !== undefined || (settled.aborted !== undefined && settled.aborted !== false))
				throw new Error(`Native child ${row.id} did not complete its assignment; not replaying.`);
			dispatch.confirmed.set(proof.name, proof);
		} else {
			if (["failed", "aborted"].includes(String(row.status))) throw new Error(`Native child ${row.id} ${row.status}.`);
			dispatch.detached.set(proof.id, proof);
		}
	}
}

function observeJob(dispatch: ChildDispatch, id: unknown, agentId: unknown, type: unknown, status: unknown) {
	if (type !== "task" || typeof agentId !== "string") return;
	const proof = dispatch.detached.get(agentId);
	if (!proof) return; // Old or unrelated job belonging to this retained owner.
	if (id !== agentId) throw new Error(`Ambiguous native job identity for ${agentId}; not replaying.`);
	if (status === "failed" || status === "cancelled" || status === "aborted")
		throw new Error(`Native child ${agentId} ${status}; not replaying.`);
	if (status === "completed") dispatch.confirmed.set(proof.name, proof);
}

/** Only a terminal interactive root turn can publish a completion receipt. */
export default function bridge(pi: ExtensionAPI, config: Config, agentPauseGate: typeof NativePauseGate) {
    installScreenshots(pi);
	let sessionId: string | undefined;
	let questionInstanceId: string | undefined;
	let active: ActiveCommand | undefined;
	let pending: Command | undefined;
	const dispatchedRuns = new Set<string>();
	let failed = false;
	let polling = false;
	let stopping = false;
	let disposed = false;
	let timer: Timer | undefined;
	let unsubscribePause: (() => void) | undefined;
	let holdDesired = false;
	let ownsPause = false;
	let changingPause = false;
	let quotaPaused = false;
	let dispatchPaused = false;
	let lastPauseStatus: PauseStatus | undefined;
    const inheritedActivityRun = activityScopes.get(config.directory)?.runId;
    let sessionActivity: SessionActivity | undefined;
    const activityScope = (ctx: ExtensionContext) => {
        const scope = activityScopes.get(config.directory);
        if (!scope || disposed || (ctx.hasUI ? active?.started !== true || ctx.sessionManager.getSessionId() !== sessionId :
            inheritedActivityRun !== scope.runId)) return undefined;
        if (!sessionActivity || sessionActivity.runId !== scope.runId) {
            sessionActivity = { runId: scope.runId, model: false, tools: new Set() };
            scope.sessions.add(sessionActivity);
        }
        return scope;
    };
	const modelReceipts = new Map<string, ModelReceipt>();
	const questions = installQuestions(pi, {
		apiUrl: config.apiUrl,
		managed: true,
		managedWork: () => active !== undefined || pending !== undefined || stopping,
		isOpen: async () => {
			if (!config.dashboardUnit) return false;
			try {
				const result = await pi.exec("systemctl", ["--user", "is-active", "--quiet", config.dashboardUnit], { timeout: 2000 });
				return result.code === 0 && !result.killed;
			} catch { return false; }
		},
		allowAsk: () => !failed && !stopping && active?.allowHumanInput === true,
		canContinue: () => active?.started === true && !failed && !stopping && !holdDesired &&
			!quotaPaused && !dispatchPaused && !agentPauseGate.paused &&
			active.mode !== "todo_setup" && active.mode !== "todo_item" && active.mode !== "subagents" &&
			active.taskList === undefined && active.loopStatus === undefined,
	});
	const todos = installTodos(pi, {
		get apiUrl() { return questions.apiUrl; }, nativeOffline: questions.nativeOffline,
		questionIdentity: ctx => questions.currentIdentity(ctx),
	});
	const publish = (name: string, value: object) => {
		const path = join(config.directory, name);
		writeFileSync(`${path}.tmp`, JSON.stringify(value), { mode: 0o600 });
		renameSync(`${path}.tmp`, path);
	};
	const setHold = (desired: boolean) => {
		if (disposed && desired) return;
		holdDesired = desired;
		changingPause = true;
		try {
			if (desired) {
				if (!agentPauseGate.paused) ownsPause = agentPauseGate.pause();
			} else if (ownsPause) {
				ownsPause = false;
				agentPauseGate.resume();
			}
		} finally {
			changingPause = false;
		}
	};
	const publishPauseStatus = (command: Command, force = false) => {
		const observedAt = Date.now();
		const paused = agentPauseGate.paused;
        const scope = activityScopes.get(config.directory);
        let modelRequestsInFlight: number | null = null;
        let toolsInFlight: number | null = null;
        if (!failed && !stopping && scope?.runId === command.runId) {
            modelRequestsInFlight = 0;
            toolsInFlight = 0;
            for (const session of scope.sessions) {
                modelRequestsInFlight += Number(session.model);
                toolsInFlight += session.tools.size;
            }
        }
		if (!force && lastPauseStatus?.runId === command.runId &&
			lastPauseStatus.quotaPaused === quotaPaused && lastPauseStatus.dispatchPaused === dispatchPaused &&
            lastPauseStatus.paused === paused && lastPauseStatus.owned === ownsPause &&
            lastPauseStatus.modelRequestsInFlight === modelRequestsInFlight &&
            lastPauseStatus.toolsInFlight === toolsInFlight &&
			observedAt - lastPauseStatus.observedAt < 1000) return;
		const status: PauseStatus = {
			runId: command.runId, taskId: command.taskId, sessionId: command.sessionId, pid: process.pid,
			quotaPaused, dispatchPaused, paused, owned: ownsPause, observedAt,
            modelRequestsInFlight, toolsInFlight,
		};
		publish("pause-status.json", status);
		lastPauseStatus = status;
	};
	const releaseHold = (command?: Command) => {
		quotaPaused = false;
		dispatchPaused = false;
		setHold(false);
		if (command) publishPauseStatus(command, true);
	};
	const fail = (error: unknown) => {
		if (disposed) return;
		failed = true;
		quotaPaused = false;
		dispatchPaused = false;
		// Disable managed dispatch after failure. Never seize the native pause
		// gate for an idle shell just because its ready handshake was offline.
		setHold(active !== undefined || pending !== undefined || stopping);
		const message = error instanceof Error ? error.message : String(error);
		try {
			publish("bridge-error.json", {
				sessionId, pid: process.pid, runId: (active ?? pending)?.runId ?? null,
				taskId: (active ?? pending)?.taskId ?? null, error: message,
			});
			const command = active ?? pending;
			if (command) publishPauseStatus(command, true);
		} catch {
			// Disable dispatch even when the receipt directory itself is unavailable.
			// The executor's start deadline handles a missing acknowledgement.
			console.error(`Trackr bridge failed: ${message}`);
		}
	};
	const resetChildEvidence = installSubagentObserver(pi, (ctx, call) => {
		const command = active;
		if (!command?.started || failed || stopping || ctx.sessionManager.getSessionId() !== sessionId) return;
		// A persistent named root can receive manual prompts between commands.
		// The same pane, PID and session alone never establish the task owner.
		const history = ctx.sessionManager.getBranch();
		let owner: string | undefined;
		for (let i = history.length - 1; i >= 0; --i) {
			const entry = history[i];
			if (entry.type === "reset_boundary") break;
			if (entry.type === "custom_message" && entry.attribution === "user" && entry.display) break;
			if (entry.type !== "message") continue;
			const message = entry.message;
			if (message.role === "developer" && message.userInitiated) break;
			if (message.role !== "user" || message.steering || message.synthetic || message.attribution === "agent") continue;
			const text = typeof message.content === "string" ? message.content : message.content.find(p => p.type === "text")?.text;
			if (text?.startsWith(command.marker)) owner = entry.id;
			break;
		}
		if (!owner) return;
		return (row, witness) => {
			if (active !== command || failed || stopping) return;
			const sequence = (command.childSequence ?? 0) + 1;
			try {
				publish(`child-${command.runId}-${sequence}.json`, {
					runId: command.runId, taskId: command.taskId, sessionId, pid: process.pid,
					sequence, call, witness, row,
				});
				command.childSequence = sequence;
			} catch (error) { fail(error); }
		};
	});
	const branchChanged = (_event: unknown, ctx: ExtensionContext) => {
		if (ctx.hasUI && active?.started) fail("Managed turn left its admitted native branch; no further child evidence or completion is accepted.");
	};
	pi.on("session_branch", branchChanged);
	pi.on("session_switch", branchChanged);
	pi.on("session_tree", branchChanged);
	const readCommand = (): Command | undefined => {
		let text: string;
		try {
			text = readFileSync(join(config.directory, "command.json"), "utf8");
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
			throw error;
		}
		const value = JSON.parse(text);
		if (!/^[a-f0-9]{32}$/.test(value?.runId) || typeof value?.taskId !== "string" ||
			typeof value?.sessionId !== "string" || !Number.isSafeInteger(value?.pid) ||
			typeof value?.model !== "string" || typeof value?.prompt !== "string" || !value.prompt.trim() ||
			!Array.isArray(value?.images) || !value.images.every((image: TaskImage) => image?.type === "image" &&
				typeof image.data === "string" && image.data.length > 0 &&
				["image/png", "image/jpeg", "image/gif", "image/webp"].includes(image.mimeType)) ||
			!Number.isSafeInteger(value?.expiresAt) || typeof value?.allowHumanInput !== "boolean" ||
			!["task", "list", "loop", "todo_setup", "todo_item", "subagents"].includes(value?.mode)) {
			throw new Error("Invalid managed task command; restart the task with a fresh Trackr agent.");
		}
		if (value.mode === "subagents" && (!Array.isArray(value.agents) || !value.agents.length || value.agents.length > 16 ||
			!value.agents.every((row: unknown) => record(row) && onlyKeys(row, ["name", "agent", "task"]) &&
				typeof row.name === "string" && /^[A-Za-z][A-Za-z0-9]{0,31}$/.test(row.name) &&
				typeof row.agent === "string" && /^[A-Za-z0-9_-]{1,64}$/.test(row.agent) &&
				typeof row.task === "string" && row.task.length > 0 && Array.from(row.task).length <= 5000) ||
			new Set(value.agents.map((row: Assignment) => row.name)).size !== value.agents.length))
			throw new Error("Invalid configured subagent plan.");
		if (value.mode === "todo_setup" && (!Array.isArray(value.todoPlan) ||
			value.todoPlan.length > 256 || !value.todoPlan.every((phase: unknown) => {
				const entry = phase as { phase?: unknown; items?: unknown };
				return typeof entry?.phase === "string" && Array.isArray(entry.items) &&
					entry.items.every((item: unknown) => typeof item === "string");
			}))) throw new Error("Invalid configured native plan.");
		if (value.mode === "todo_item" && (!value.todoProof ||
			!["sourceInstanceId", "sessionId", "branchId", "generationId", "revision", "sourceEntryId"]
				.every(key => typeof value.todoProof[key] === "string" && value.todoProof[key].length > 0) ||
			!value.todoItem || typeof value.todoItem.context !== "string" ||
			typeof value.todoItem.content !== "string" || !value.todoItem.content.length ||
			(value.todoItem.execution !== null && (!value.todoItem.execution ||
				!["instructions", "name", "agent", "model"].every(key =>
					typeof value.todoItem.execution[key] === "string" && value.todoItem.execution[key].length > 0)))))
			throw new Error("Invalid configured native item or acknowledgement.");
		return value;
	};
    const beginActivity = (command: Command) => {
        if (activityScopes.get(config.directory)?.runId === command.runId) return;
        activityScopes.set(config.directory, { runId: command.runId, configuredChildren: command.mode === "subagents", sessions: new Set(),
            changed: () => {
                try { publishPauseStatus(command, true); } catch (error) { fail(error); }
            } });
        publishPauseStatus(command, true);
    };
	const refreshPause = (command: Command) => {
		let text: string | undefined;
		try {
			text = readFileSync(join(config.directory, "pause.json"), "utf8");
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
		}
		const control: PauseControl | undefined = text === undefined ? undefined : JSON.parse(text);
		if (text !== undefined && (!control ||
			control.runId !== command.runId || control.taskId !== command.taskId ||
			control.sessionId !== command.sessionId || control.pid !== process.pid ||
			typeof control.quotaPaused !== "boolean" || typeof control.dispatchPaused !== "boolean" ||
			!Number.isSafeInteger(control.expiresAt))) {
			throw new Error("Invalid managed pause control or mismatched OMP run, session, or process.");
		}
		const fresh = control !== undefined && control.expiresAt > Date.now();
		quotaPaused = fresh && control.quotaPaused;
		dispatchPaused = fresh && control.dispatchPaused;
		// An absent/expired lease is not permission to spend. Only fresh, validated
		// quota intent contributes to the executor's quota-suspension accounting.
		setHold(!fresh || quotaPaused || dispatchPaused);
		publishPauseStatus(command);
		return fresh;
	};
	const publishSubtasks = (command: ActiveCommand) => {
		publish(`subtasks-${command.taskId}.json`, {
			taskId: command.taskId,
			subtasks: command.subtasks,
		});
	};
	const modelSelector = (ctx: ExtensionContext) => ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null;
	const modelSwitchSupported = (ctx: ExtensionContext) => typeof pi.setModel === "function" &&
		typeof ctx.modelRegistry?.find === "function" && typeof ctx.sessionManager.getBranch === "function" &&
		typeof ctx.sessionManager.getSessionFile === "function";
	const refreshModel = async (ctx: ExtensionContext) => {
		const path = join(config.directory, "model-command.json");
		if (!existsSync(path)) return;
		const command: ModelCommand = JSON.parse(readFileSync(path, "utf8"));
		if (!/^[a-f0-9]{32}$/.test(command.operationId) || typeof command.sessionId !== "string" ||
			!Number.isSafeInteger(command.pid) || typeof command.previousModel !== "string" ||
			typeof command.model !== "string" || !Number.isSafeInteger(command.expiresAt))
			throw new Error("Invalid managed model operation.");
		const prior = modelReceipts.get(command.operationId);
		if (prior) { publish(`model-${command.operationId}.json`, prior); return; }
		const receipt: ModelReceipt = { ...command, outcome: "rejected", observedModel: modelSelector(ctx),
			runId: (active ?? pending)?.runId ?? null, taskId: (active ?? pending)?.taskId ?? null, contextPreserved: false, error: null };
		let attempted = false;
		try {
			if (command.sessionId !== sessionId || command.pid !== process.pid ||
				ctx.sessionManager.getSessionId() !== sessionId) throw new Error("Model operation belongs to another session or process.");
			if (Date.now() >= command.expiresAt) throw new Error("Model operation expired before native acceptance.");
			if (!modelSwitchSupported(ctx)) throw new Error("This native session does not support verified context-preserving model selection.");
			if (modelSelector(ctx) !== command.previousModel) throw new Error("Native model differs from the captured model; refresh before changing it.");
			const slash = command.model.indexOf("/");
			const model = ctx.modelRegistry.find(command.model.slice(0, slash), command.model.slice(slash + 1));
			if (slash < 1 || !model || `${model.provider}/${model.id}` !== command.model)
				throw new Error("The exact selected model is not available in this native session.");
			const file = ctx.sessionManager.getSessionFile();
			const history = ctx.sessionManager.getBranch().map(entry => JSON.stringify(entry));
			attempted = true;
			const accepted = await pi.setModel(model);
			receipt.observedModel = modelSelector(ctx);
			const after = ctx.sessionManager.getBranch();
			receipt.contextPreserved = ctx.sessionManager.getSessionId() === command.sessionId &&
				ctx.sessionManager.getSessionFile() === file && history.every((entry, index) => JSON.stringify(after[index]) === entry);
			if (!accepted && receipt.observedModel === command.previousModel) {
				attempted = false;
				throw new Error("Native model selection rejected the selected credentials.");
			}
			if (!accepted || receipt.observedModel !== command.model || !receipt.contextPreserved)
				throw new Error("Native model selection did not confirm the exact model and retained conversation.");
			receipt.outcome = "applied";
			// A call already in progress may finish on its original model. Native
			// selection changes later boundaries, not that call's provenance.
			if (active) active.model = command.model;
			if (pending) pending.model = command.model;
			const readyPath = join(config.directory, "ready.json");
			const ready = JSON.parse(readFileSync(readyPath, "utf8"));
			publish("ready.json", { ...ready, model: receipt.observedModel });
		} catch (error) {
			receipt.outcome = attempted ? "unknown" : "rejected";
			receipt.observedModel = modelSelector(ctx);
			receipt.error = error instanceof Error ? error.message : String(error);
		}
		modelReceipts.set(command.operationId, receipt);
		publish(`model-${command.operationId}.json`, receipt);
	};
	pi.on("before_agent_start", async (event, ctx) => {
		if (!ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId || failed) return;
		const command = active;
		if (!command) return;
		if (!command.started) {
			if (!event.prompt.startsWith(command.marker)) return;
			command.promptObserved = true;
		}
		if (command.mode === "subagents") {
			if (command.childDispatch) command.childDispatch.terminal = undefined;
			return { systemPrompt: [...event.systemPrompt,
				"This is execution of a human-authored Trackr plan, not autonomous selection of delegation. The exact configured children (even one child) are required external assignments. General advice against discretionary or one-off delegation does not apply to these explicit assignments. Preserve all approval, safety, role and tool policies. Use native task calls for these exact assignments, native wait if needed, then report actual results. Never substitute inline work or label a scheduling acknowledgement complete."] };
		}
	});
	const z = pi.zod;
	const todoGuard = (snapshot: NativeTodoSnapshot): TodoGuard => ({
		sourceInstanceId: snapshot.sourceInstanceId, sessionId: snapshot.sessionId, branchId: snapshot.branchId,
		generationId: snapshot.generationId, revision: snapshot.revision, sourceEntryId: snapshot.sourceEntryId,
	});
	const sameTodoGuard = (snapshot: NativeTodoSnapshot, guard: TodoGuard) =>
		snapshot.sourceInstanceId === guard.sourceInstanceId && snapshot.sessionId === guard.sessionId &&
		snapshot.branchId === guard.branchId && snapshot.generationId === guard.generationId &&
		snapshot.revision === guard.revision && snapshot.sourceEntryId === guard.sourceEntryId;
	const todoProof = (snapshot: NativeTodoSnapshot): TodoProof => {
		if (snapshot.durability !== "committed" || snapshot.error || !snapshot.present ||
			!snapshot.generationId || !snapshot.sourceEntryId)
			throw new Error("Configured native TODO state is not durably acknowledged.");
		return { ...todoGuard(snapshot), generationId: snapshot.generationId, sourceEntryId: snapshot.sourceEntryId };
	};
	const checkedTodo = async (ctx: ExtensionContext, command: ActiveCommand) => {
		if (!ctx.todos) throw new Error("Configured execution requires the supported native TODO capability.");
		const snapshot = await ctx.todos.snapshot();
		if (!command.todoGuard || !sameTodoGuard(snapshot, command.todoGuard))
			throw new Error("The configured native plan changed outside this execution; no automatic rebase is allowed.");
		todoProof(snapshot);
		return snapshot;
	};
	const activeTodoItem = (snapshot: NativeTodoSnapshot, content: string) => {
		for (const phase of snapshot.phases) for (const item of phase.tasks) {
			if (item.status === "completed") continue;
			if (item.content !== content || item.status !== "in_progress")
				throw new Error("Only the first unfinished configured native item may do work.");
			return item;
		}
		throw new Error("The configured native item is no longer active.");
	};
	const stageTodo = (command: ActiveCommand, operation: NativeTodoTransitionRequest["operation"]) => {
		if (!command.todoGuard) throw new Error("Configured native plan guard is unavailable.");
		if (command.todoPending && JSON.stringify(command.todoPending.operation) !== JSON.stringify(operation))
			throw new Error("An earlier native operation is uncertain; retry that exact operation before doing anything else.");
		const guard = command.todoGuard;
		const request = command.todoPending ??= {
			requestId: randomUUID(), sourceInstanceId: guard.sourceInstanceId, sessionId: guard.sessionId,
			branchId: guard.branchId, generationId: guard.generationId, expectedRevision: guard.revision, operation,
		};
		return request;
	};
	const applyTodo = async (ctx: ExtensionContext, command: ActiveCommand) => {
		if (!ctx.todos || !ctx.isIdle()) throw new Error("Configured native writes require the supported idle-session capability.");
		const request = command.todoPending;
		const guard = command.todoGuard;
		if (!request || !guard) throw new Error("No exact configured native operation is staged.");
		// Snapshot selection can await native I/O across a lease expiry.
		if (!refreshPause(command)) throw new Error("Managed lease expired before native todo mutation; nothing was applied.");
		const receipt = await ctx.todos.apply(request);
		if (receipt.requestId !== request.requestId || !["applied", "replayed", "rejected", "uncertain"].includes(receipt.outcome))
			throw new Error("Native acknowledgement does not identify the exact requested operation.");
		if (receipt.outcome === "uncertain") throw new Error(`Native operation ${request.requestId} is uncertain; execution stopped without a replacement request.`);
		if (receipt.outcome === "rejected") {
			const error = new Error(`Configured native operation rejected: ${receipt.reason ?? "unknown reason"}.`);
			fail(error);
			throw error;
		}
		const proof = todoProof(receipt.snapshot);
		if (proof.sourceInstanceId !== guard.sourceInstanceId || proof.sessionId !== guard.sessionId ||
			proof.branchId !== guard.branchId || receipt.acceptedSourceEntryId !== proof.sourceEntryId)
			throw new Error("Native replay no longer identifies the unchanged accepted operation.");
		command.todoGuard = proof;
		await todos.sync(ctx);
		if (todos.failure) throw new Error(todos.failure);
		command.todoPending = undefined;
		return proof;
	};
	const finishTodo = async (ctx: ExtensionContext, command: ActiveCommand) => {
		if (!command.todoCompletion || !command.todoPending)
			throw new Error("Configured native setup/completion was not explicitly requested.");
		await applyTodo(ctx, command);
		const snapshot = await checkedTodo(ctx, command);
		if (command.mode === "todo_item" && ((command.todoItem.execution !== null && !command.todoChildVerified) ||
			snapshot.phases.flatMap(phase => phase.tasks).find(item => item.content === command.todoItem.content)?.status !== "completed"))
			throw new Error("Configured native item did not complete with its exact root or specialist assignment.");
		publish(`completion-${command.runId}.json`, { ...command.todoCompletion, todoProof: todoProof(snapshot),
			todoChildVerified: command.todoChildVerified ?? false });
		releaseHold(command);
		active = undefined;
	};
	pi.registerTool({
		name: "initialize_todo_list", label: "Initialize Configured Todo List",
		description: "Root-only: request initialization of the exact configured native plan. No plan arguments. Finish this setup turn afterward; the bridge applies the guarded native write only once the owning session is idle and acknowledges it durably to Trackr.",
		loadMode: "essential",
		parameters: z.object({}),
		async execute(_toolCallId, _params, _signal, _onUpdate, ctx) {
			const command = active;
			if (!ctx.hasUI || !command?.started || command.mode !== "todo_setup" || failed || stopping)
				throw new Error("No configured Todo list setup is active.");
			stageTodo(command, { op: "init", list: command.todoPlan });
			return { content: [{ type: "text" as const, text: "Exact native initialization staged. Finish this setup turn now; this is not yet an applied acknowledgement." }], details: { staged: true } };
		},
	});
	pi.registerTool({
		name: "transition_todo_item", label: "Transition Configured Todo Item",
		description: "Root-only: confirm this item's acknowledged native start before doing its work. After root work or its sole configured child succeeds, request done and finish the turn; guarded native completion applies at the idle boundary. Block/drop instead on failure. A staged transition is not yet applied.",
		loadMode: "essential",
		parameters: z.object({ op: z.enum(["start", "done", "block", "drop"]), reason: z.string().optional() }),
		async execute(_toolCallId, params: { op: "start" | "done" | "block" | "drop"; reason?: string }, _signal, _onUpdate, ctx) {
			const command = active;
			if (!ctx.hasUI || !command?.started || command.mode !== "todo_item" || failed || stopping)
				throw new Error("No configured Todo item execution is active.");
			const snapshot = await checkedTodo(ctx, command);
			activeTodoItem(snapshot, command.todoItem.content);
			if (params.op === "start") {
				if (command.todoPending)
					throw new Error("This exact native item already has a staged terminal transition.");
				command.todoStartConfirmed = true;
				const work = command.todoItem.execution === null ? "Perform this item's work yourself with your root tools." : "Dispatch its sole configured child.";
				return { content: [{ type: "text" as const, text: `Exact native item start is durably acknowledged. ${work}` }], details: todoProof(snapshot) };
			}
			if (params.op === "done" && (!command.todoStartConfirmed ||
				(command.todoItem.execution !== null && !command.todoChildVerified)))
				throw new Error("The configured item has not confirmed its start or completed its exact child.");
			stageTodo(command, {
				op: params.op, task: command.todoItem.content,
				...(params.reason === undefined ? {} : { reason: params.reason }),
			});
			return { content: [{ type: "text" as const, text: `Native ${params.op} staged. Finish this turn; Trackr awaits the real idle-boundary acknowledgement.` }], details: { staged: true } };
		},
	});
	// The native pre-spawn hook covers both task and eval spawns and sees the
	// actual role selected by OMP. Refusals tighten policy; we never set a model.
	pi.on("before_subagent_spawn", (event, ctx) => {
		if (!ctx.hasUI) {
			const scope = activityScopes.get(config.directory);
			if (scope?.configuredChildren && inheritedActivityRun === scope.runId)
				return { block: true, reason: "A configured child may not spawn additional children." };
			return;
		}
		const command = active;
		if (command?.mode !== "subagents") return;
		const dispatch = command.childDispatch;
		const child = command.agents.find(child => allocatedFrom(event.spawnKey, child.name) && event.agent === child.agent);
		if (!command.started || failed || stopping || holdDesired || agentPauseGate.paused || ctx.sessionManager.getSessionId() !== sessionId ||
			event.invocationKind !== "task" || !child || !dispatch?.claimed.has(child.name) || dispatch.spawning.has(child.name))
			return { block: true, reason: "This native spawn is not an unstarted exact assignment in the active Trackr run." };
		dispatch.spawning.add(child.name);
	});
	const requireNativeTool = (name: "task" | "wait") => {
		if (!pi.getActiveTools().includes(name) || !pi.getAllTools().some(tool => tool.name === name &&
			tool.sourceInfo?.source === "builtin" && tool.sourceInfo.path === `<builtin:${name}>`))
			throw new Error(`The owning session does not expose the genuine, enabled OMP ${name} tool.`);
	};
	pi.on("tool_call", async (event, ctx) => {
		const command = active;
		if (ctx.hasUI && command?.mode === "subagents") {
			try {
				if (!command.started || ctx.sessionManager.getSessionId() !== sessionId || failed || stopping || holdDesired || agentPauseGate.paused)
					throw new Error("Configured child dispatch is not active or is paused.");
				if (event.toolName === "wait" && command.childDispatch?.detached.size && record(event.input) && !Object.keys(event.input).length) {
					requireNativeTool("wait");
					command.childDispatch.waits.add(event.toolCallId);
					return;
				}
				if (event.toolName !== "task") throw new Error("Use the native task tool or wait for admitted children.");
				requireNativeTool("task");
				admitConfiguredCall(command, event.toolCallId, event.input);
				return;
			} catch (error) {
				return { block: true, reason: error instanceof Error ? error.message : String(error) };
			}
		}
		if (!ctx.hasUI || !command?.started || !["todo_setup", "todo_item"].includes(command.mode)) return;
		if (failed || stopping || holdDesired || agentPauseGate.paused)
			return { block: true, reason: "Configured execution is paused or stopped." };
		if (command.mode === "todo_setup")
			return event.toolName === "initialize_todo_list" ? undefined :
				{ block: true, reason: "Setup permits only initialize_todo_list; no work or delegation." };
		if (command.mode !== "todo_item") return;
		if (event.toolName === "transition_todo_item") return;
		try {
			if (command.todoPending) throw new Error("A terminal native operation is staged; finish this turn without further work.");
			if (!command.todoStartConfirmed) throw new Error("Confirm this exact native item's start before doing work.");
			const snapshot = await checkedTodo(ctx, command);
			activeTodoItem(snapshot, command.todoItem.content);
			const assignment = command.todoItem.execution;
			if (assignment === null) {
				if (["task", "todo", "initialize_todo_list", "submit_task_list", "submit_loop_status"].includes(event.toolName))
					throw new Error("Perform only this item's root work; delegation and native plan mutation are forbidden.");
				return;
			}
			if (event.toolName !== "task") throw new Error("Delegate the configured work to its sole child; only task and transition_todo_item are allowed.");
			if (command.todoChildDispatched) throw new Error("This configured child was already dispatched.");
			const tasks = event.input.tasks;
			const child = Array.isArray(tasks) && tasks.length === 1 ? tasks[0] as Record<string, unknown> : undefined;
			if (!child || child.name !== assignment.name ||
				(child.agent ?? "task") !== assignment.agent || typeof child.task !== "string" || !child.task.trim())
				throw new Error("Exactly one child with the configured name and specialist role is required.");
			if (!child.task.includes(assignment.instructions) ||
				(command.todoItem.context && !child.task.includes(command.todoItem.context)))
				throw new Error("The sole child must receive the complete exact configured instructions and assigned context.");
			command.todoChildDispatched = true;
		} catch (error) {
			return { block: true, reason: error instanceof Error ? error.message : String(error) };
		}
	});
	pi.on("tool_execution_end", (event, ctx) => {
		const command = active;
		if (ctx.hasUI && command?.mode === "subagents" && !failed && !stopping && ctx.sessionManager.getSessionId() === sessionId &&
			event.toolName === "wait" && command.childDispatch?.waits.delete(event.toolCallId) && !event.isError) {
			const result = event.result;
			if (record(result) && record(result.details) && result.details.op === "wait" && Array.isArray(result.details.jobs)) {
				try { for (const job of result.details.jobs) if (record(job)) observeJob(command.childDispatch, job.id, job.agentUrlId, job.type, job.status); }
				catch (error) { fail(error); }
			}
			return;
		}
		if (ctx.hasUI && command?.started && command.mode === "subagents" && !failed && !stopping &&
			ctx.sessionManager.getSessionId() === sessionId && event.toolName === "task" &&
			command.childDispatch?.calls.has(event.toolCallId)) {
			try { confirmConfiguredCall(command.childDispatch, event.toolCallId, event.result, event.isError); }
			catch (error) { fail(error); }
			return;
		}
		if (!ctx.hasUI || !command?.started || command.mode !== "todo_item" || command.todoItem.execution === null || event.toolName !== "task") return;
		const results = (event.result as { details?: { results?: unknown[] } } | undefined)?.details?.results;
		const child = Array.isArray(results) && results.length === 1 ? results[0] as Record<string, unknown> : undefined;
		command.todoChildVerified = command.todoChildDispatched === true && !event.isError && child?.exitCode === 0 && !child.error && !child.aborted &&
			child.agent === command.todoItem.execution.agent && child.resolvedModelIdentity === command.todoItem.execution.model;
	});
	pi.registerTool({
		name: "submit_task_list",
		label: "Submit Orchestration",
		description: "Root-only final submission of 1-64 ordered Trackr task-list items. Standard items may supply either configured agents (exact name, native role and task) or checklist phases, never both; omit both for ordinary work. Configured checklist items run sequentially: execution:null uses the owning root; an explicit assignment uses its specialist and model. Do not generate phase/item UUIDs.",
		parameters: z.object({
			items: z.array(z.object({
				title: z.string().min(1).max(200),
				description: z.string().max(5000).optional(),
				taskKind: z.enum(["standard", "agentic_loop", "prompt_user_to_complete_task", "ask_user"]),
				agents: z.array(z.object({
					name: z.string().regex(/^[A-Za-z][A-Za-z0-9]{0,31}$/),
					agent: z.string().regex(/^[A-Za-z0-9_-]{1,64}$/),
					task: z.string().min(1),
				})).min(1).max(16).optional(),
				phases: z.array(z.object({
					title: z.string().min(1),
					items: z.array(z.object({
						content: z.string().min(1),
						execution: z.object({
							instructions: z.string().min(1),
							agent: z.enum(["scout", "sonic", "task", "reviewer", "security_reviewer"]),
							model: z.string().regex(/^[^/\s]+\/\S+$/),
						}).nullable().optional(),
					})).min(1).max(4096),
				})).max(256).optional(),
				loopPattern: z.enum(["autonomous", "evaluator_optimizer", "retry_recovery", "monitor", "plan_execute_replan", "verify_repair", "human_checkpoint", "escalation_fallback"]).optional(),
				endCondition: z.string().min(1).max(5000).optional(),
				timeLimitMinutes: z.number().int().min(5).max(1440).optional(),
				maxIterations: z.number().int().min(1).max(100).optional(),
				pollIntervalSeconds: z.number().int().min(5).max(3600).optional(),
				verificationCommand: z.string().min(1).max(2000).optional(),
				verificationTimeoutSeconds: z.number().int().min(5).max(300).optional(),
				fallbackAgent: z.enum(["scout", "sonic", "task", "reviewer", "security_reviewer"]).optional(),
				fallbackModel: z.string().regex(/^[^/\s]+\/\S+$/).optional(),
				escalateAfterIterations: z.number().int().min(1).max(99).optional(),
			})).min(1).max(64),
		}),
		async execute(_toolCallId, params: { items: ListItem[] }, _signal, _onUpdate, _ctx) {
			if (!active?.started || active.mode !== "list") throw new Error("No Orchestrate request is active.");
			active.taskList = { items: params.items };
			return {
				content: [{ type: "text", text: `Accepted ${params.items.length} ordered task-list items.` }],
				details: { count: params.items.length },
			};
		},
	});
	pi.registerTool({
		name: "submit_loop_status",
		label: "Submit Loop Status",
		description: "Report whether the Agentic Loop end condition is met, with concrete evidence.",
		parameters: z.object({
			outcome: z.enum(["continue", "complete"]),
			evidence: z.string().min(1).max(5000),
		}),
		async execute(_toolCallId, params: LoopStatus, signal, _onUpdate, ctx) {
			if (!active?.started || active.mode !== "loop" || failed || stopping || disposed ||
				signal?.aborted || !ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId)
				throw new Error("No Agentic Loop iteration is active in this session.");
			if (active.loopStatus !== undefined) {
				const error = new Error("The Agentic Loop iteration already submitted a status.");
				fail(error);
				throw error;
			}
			active.loopStatus = params;
			return {
				content: [{ type: "text", text: `Accepted loop outcome: ${params.outcome}.` }],
				details: params,
			};
		},
	});
    // before_provider_request is the SDK's provider-send boundary, unlike
    // agent_start/turn_start (which can park before spending) or message_start
    // (which also replays history and is absent until the first stream event).
    // Requests stay in flight through response headers and the entire stream.
    pi.on("before_provider_request", (_event, ctx) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity) return;
        sessionActivity.model = true;
        scope.changed();
    });
    const modelSettled = (ctx: ExtensionContext) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity?.model) return;
        sessionActivity.model = false;
        scope.changed();
    };
    pi.on("message_end", (event, ctx) => {
		const command = active;
		const message: unknown = event.message;
		if (ctx.hasUI && !failed && !stopping && command?.mode === "subagents" && command.childDispatch &&
			ctx.sessionManager.getSessionId() === sessionId && record(message) && message.role === "custom" &&
			message.customType === "async-result" && message.attribution === "agent" && record(message.details) && Array.isArray(message.details.jobs)) {
			try { for (const job of message.details.jobs) if (record(job)) observeJob(command.childDispatch, job.jobId, job.agentId, job.type, job.status); }
			catch (error) { fail(error); }
		}
        if (event.message.role === "assistant") modelSettled(ctx);
    });
    pi.on("auto_compaction_end", (_event, ctx) => modelSettled(ctx));
    pi.on("turn_end", (_event, ctx) => modelSettled(ctx));
    pi.on("tool_execution_start", (event, ctx) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity) return;
        sessionActivity.tools.add(event.toolCallId);
        scope.changed();
    });
    pi.on("tool_execution_end", (event, ctx) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity?.tools.delete(event.toolCallId)) return;
        scope.changed();
    });
	pi.on("session_start", async (_event, ctx) => {
		if (!ctx.hasUI || sessionId !== undefined || disposed) return;
		sessionId = ctx.sessionManager.getSessionId();
		// Child extension instances never own the process-wide native gate. Its
		// existing model/tool boundaries already cover every in-process child.
		unsubscribePause = agentPauseGate.onChange(paused => {
			if (changingPause) return;
			if (!paused) {
				ownsPause = false;
				// Native UI resume cannot override Trackr's current quota/manual hold.
				// Reacquire synchronously, before native waiters may continue.
				if (holdDesired) setHold(true);
			}
			const command = active ?? pending;
			if (command) {
				try { publishPauseStatus(command, true); } catch (error) { fail(error); }
			}
		});
		try {
			await questions.enroll(ctx);
			if (disposed) return;
			const identity = questions.currentIdentity(ctx);
			if (!identity) throw new Error("Managed root has no exact live Trackr question enrollment.");
			publish("ready.json", {
				sessionId, questionInstanceId: identity.instance_id, sessionFile: identity.session_file,
				pid: process.pid, model: ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null, pauseSupported: true,
				modelSwitchSupported: modelSwitchSupported(ctx),
			});
			questionInstanceId = identity.instance_id;
		} catch (error) { fail(error); }
		timer = ctx.setInterval(async () => {
			if (stopping || polling) return;
			polling = true;
			try {
				if (existsSync(join(config.directory, "stop"))) {
					stopping = true;
					// Keep new native model/tool starts closed while cancellation
					// releases blocked waiters through their AbortSignals.
					setHold(true);
					await ctx.abort();
					ctx.shutdown();
					return;
				}
				if (failed) {
					const command = active ?? pending;
					if (command) publishPauseStatus(command);
					return;
				}
				const identity = questions.currentIdentity(ctx);
				if (identity && identity.session_id === sessionId && identity.instance_id !== questionInstanceId) {
					const ready = JSON.parse(readFileSync(join(config.directory, "ready.json"), "utf8"));
					if (ready.sessionId !== sessionId || ready.pid !== process.pid || ready.sessionFile !== identity.session_file)
						throw new Error("Managed root renewal does not match the original session, process and journal.");
					publish("ready.json", { ...ready, questionInstanceId: identity.instance_id });
					questionInstanceId = identity.instance_id;
				}
				if (!active && !pending) {
					const candidate = readCommand();
					if (candidate && !dispatchedRuns.has(candidate.runId)) pending = candidate;
				}
				await refreshModel(ctx);
				const command = active ?? pending ?? readCommand();
				if (!command || (!active && dispatchedRuns.has(command.runId))) {
					pending = undefined;
					releaseHold();
					return;
				}
				if (!active) pending = command;
				if (command.sessionId !== sessionId || command.pid !== process.pid ||
					ctx.sessionManager.getSessionId() !== sessionId) {
					throw new Error("Managed task command belongs to a different OMP session or process.");
				}
				if (!active && command.model !== (ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null)) {
					throw new Error("OMP model changed before managed task dispatch; restore the selected model and retry.");
				}
				// Use OMP's native capability metadata before its provider boundary can omit images.
				if (!active && command.images.length && !ctx.model?.input.includes("image")) {
					throw new Error("The selected OMP model does not support image input; task attachments were not sent or discarded. Select an image-capable model before manually retrying.");
				}
				if (!active && Date.now() >= command.expiresAt) {
					throw new Error("Managed task command expired before OMP accepted it; retry the task.");
				}
				const liveLease = refreshPause(command);
				if (active?.mode === "subagents" && active.childDispatch?.detached.size) {
					const dispatch = active.childDispatch;
					const jobs = ctx.getAsyncJobSnapshot();
					if (!jobs) throw new Error("Native async job evidence is unavailable; not replaying.");
					for (const job of jobs.recent) observeJob(dispatch, job.id, job.agentId, job.type, job.status);
					if (dispatch.terminal && ctx.isIdle() && !ctx.hasPendingMessages() && !jobs.delivery.delivering &&
						!jobs.delivery.pendingJobIds.some(id => dispatch.detached.has(id)) &&
						!jobs.running.some(job => job.agentId && dispatch.detached.has(job.agentId))) {
						if (dispatch.confirmed.size !== active.agents.length)
							throw new Error("Configured child ended without native evidence for every assignment; not replaying.");
						publish(`completion-${active.runId}.json`, { ...dispatch.terminal, configuredChildren: [...dispatch.confirmed.values()] });
						releaseHold(active);
						active = undefined;
						return;
					}
				}
				// The native model/tool gate does not cover a direct ctx.todos.apply.
				// Do not mutate a configured plan without this run's live permission.
				if ((!liveLease && active?.todoCompletion) || (holdDesired && !active && command.mode === "todo_item")) return;
				if (active?.todoCompletion && ctx.isIdle() && !ctx.hasPendingMessages()) {
					await finishTodo(ctx,active);
					return;
				}
				if (active || !ctx.isIdle() || ctx.hasPendingMessages()) return;
				dispatchedRuns.add(command.runId);
				resetChildEvidence();
				// OMP expands mentions before before_agent_start; this marker
				// survives expansion and excludes unrelated manual prompts.
				active = {
					...command, subtasks: [], promptObserved: false, started: false,
					marker: `[Trackr managed run ${command.runId} task ${command.taskId}]\n\n`,
				};
                beginActivity(command);
				if (active.mode === "subagents") {
					requireNativeTool("task");
					// Reloading this extension discards its in-memory run set. An already
					// issued prompt may have reached OMP even without a start receipt.
					// Exclusive creation precedes delivery: never re-send that command.
					const claim = join(config.directory, `dispatch-${active.runId}.json`);
					try {
						writeFileSync(claim, JSON.stringify({ taskId: active.taskId, sessionId, pid: process.pid }), { flag: "wx", mode: 0o600 });
					} catch (error) {
						if ((error as NodeJS.ErrnoException).code === "EEXIST")
							throw new Error("Configured native dispatch was already claimed; its acceptance is uncertain and will not be replayed.");
						throw error;
					}
					active.childDispatch = { claimed: new Set(), spawning: new Set(), calls: new Map(), confirmed: new Map(), detached: new Map(), waits: new Set() };
				}
				if (active.mode === "todo_setup") {
					if (!ctx.todos) throw new Error("Configured execution requires the supported native TODO capability.");
					active.todoGuard = todoGuard(await ctx.todos.snapshot());
				}
				if (active.mode === "todo_item") {
					active.todoGuard = active.todoProof;
					const snapshot = await checkedTodo(ctx, active);
					const next = snapshot.phases.flatMap(phase => phase.tasks).find(item => item.status !== "completed");
					if (next?.content !== active.todoItem.content || !["pending", "in_progress"].includes(next.status))
						throw new Error("Configured items must start sequentially, without skipping blocked or unfinished work.");
					stageTodo(active,{op:"start",task:active.todoItem.content});
					await applyTodo(ctx,active);
				}
				if (disposed) return;
				pending = undefined;
				// SDK delivery bypasses the composer and any Usage overlay without
				// dismissing UI, clearing a draft, or interrupting an active turn.
				// This API returns void; only agent_start can acknowledge acceptance.
				pi.sendUserMessage(command.images.length ?
					[{ type: "text", text: active.marker + command.prompt }, ...command.images] :
					active.marker + command.prompt);
			} catch (error) {
				fail(error);
			} finally {
				polling = false;
			}
		}, 100);
	});
	pi.on("session_shutdown", (_event, ctx) => {
        const scope = activityScopes.get(config.directory);
        if (sessionActivity && scope?.runId === sessionActivity.runId) {
            scope.sessions.delete(sessionActivity);
            scope.changed();
        }
		if (!ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		if (active?.mode === "subagents" && !stopping && !failed)
			fail("The owning OMP bridge shut down before configured child completion. No assignments will be replayed.");
		disposed = true;
		stopping = true;
		if (timer !== undefined) ctx.clearTimer(timer);
		timer = undefined;
		unsubscribePause?.();
		unsubscribePause = undefined;
        activityScopes.delete(config.directory);
		setHold(false);
	});
	pi.on("agent_start", (_event, ctx) => {
		if (!active || active.started || !active.promptObserved || failed || stopping ||
			!ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		try {
			const model = ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null;
			if (Date.now() >= active.expiresAt) throw new Error("OMP started the managed task after its acknowledgement deadline.");
			if (model !== active.model) throw new Error("OMP used a different model when starting the managed task.");
			publishSubtasks(active);
			publish(`started-${active.runId}.json`, {
				runId: active.runId, taskId: active.taskId, sessionId, pid: process.pid, model, started: true,
			});
			active.started = true;
		} catch (error) { fail(error); }
	});
	pi.on("tool_execution_start", (event, ctx) => {
		if (!active?.started || failed || !ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		if (event.toolName !== "task") return;
		const tasks = (event.args as { tasks?: unknown } | undefined)?.tasks;
		if (!Array.isArray(tasks)) return;
		for (const task of tasks) {
			const name = (task as { name?: unknown } | undefined)?.name;
			if (typeof name !== "string" || name.length === 0 || name.length > 128 || active.subtasks.length >= 256) continue;
			if (!active.subtasks.includes(name)) active.subtasks.push(name);
		}
		try { publishSubtasks(active); } catch (error) { fail(error); }
	});
	pi.on("agent_end", async (event, ctx) => {
        modelSettled(ctx);
		if (!active?.started || failed || stopping || !ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		// SDK continuation and async-work waits are not terminal completions.
		if (event.willContinue === true || ctx.hasPendingMessages()) return;
		const command = active;
		const message = event.messages.findLast((entry) => entry.role === "assistant");
		const content: { type: "text"; text: string }[] = [];
		let remaining = 64 * 1024;
		if (message) for (const block of message.content) {
			if (block.type !== "text" || remaining === 0) continue;
			// Bound actual UTF-8 bytes, never split a code point.
			const bytes = Buffer.from(block.text, "utf8");
			let end = Math.min(bytes.length, remaining);
			while (end < bytes.length && end > 0 && (bytes[end] & 0xc0) === 0x80) end--;
			const text = bytes.subarray(0, end).toString("utf8");
			content.push({ type: "text", text });
			remaining -= end;
			if (end < bytes.length) break;
		}
		try {
			const completion = {
			runId: command.runId, taskId: command.taskId, sessionId,
			pid: process.pid, terminal: true, subtasks: command.subtasks,
			taskList: command.taskList ?? null,
			loopStatus: command.loopStatus ?? null,
			todoProof: null, todoChildVerified: false,
			message: message ? { role: "assistant", provider: message.provider, model: message.model, stopReason: message.stopReason, content } : null,
			};
			if (command.mode === "subagents") {
				const dispatch = command.childDispatch;
				if (!dispatch || dispatch.claimed.size !== command.agents.length ||
					dispatch.confirmed.size + [...dispatch.detached.values()].filter(p => !dispatch.confirmed.has(p.name)).length !== command.agents.length)
					throw new Error("Root finished without native dispatch evidence for every configured child; not replaying.");
				if (dispatch.detached.size) {
					dispatch.terminal = completion;
					return; // Native jobs can finish after the parent's scheduling turn.
				}
				publish(`completion-${command.runId}.json`, { ...completion, configuredChildren: [...dispatch.confirmed.values()] });
				releaseHold(command);
				active = undefined;
				return;
			}
			if (command.mode === "todo_setup" || command.mode === "todo_item") {
				if (!message || message.stopReason !== "stop" || ![command.model,
					...Array.from(modelReceipts.values()).filter(receipt => receipt.outcome === "applied" &&
						receipt.runId === command.runId && receipt.taskId === command.taskId)
						.flatMap(receipt => [receipt.previousModel, receipt.model])].includes(`${message.provider}/${message.model}`))
					throw new Error("Configured native completion requires a successful terminal turn from the selected root model; no staged completion was applied.");
				command.todoCompletion = completion;
				return;
			}
			publish(`completion-${command.runId}.json`,completion);
			releaseHold(command);
			active = undefined;
		} catch (error) { fail(error); }
	});
}
