import { createHash, randomBytes, randomUUID } from "node:crypto";
import { dlopen, FFIType, ptr } from "bun:ffi";
import { installContext, type AlmaProfile, type ContextHost, type ContextConnection } from "./context.ts";
import { chmodSync, closeSync, existsSync, fstatSync, lstatSync, openSync, readFileSync, readSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { scheduler } from "node:timers/promises";
import type { agentPauseGate as NativePauseGate } from "@oh-my-pi/pi-agent-core";
import type { ExtensionAPI, ExtensionContext, NativeTodoSnapshot, NativeTodoTransitionRequest } from "@oh-my-pi/pi-coding-agent";
import { installQuestions } from "./questions.ts";
import { installSubagentObserver, installTodos } from "./todos.ts";
import { installScreenshots } from "./screenshots.ts";

type Config = { directory: string; apiUrl: string; dashboardUnit: string | null; backendPid?: number; backendStartTicks?: string; contextVerifyKey?: string; recovery?: boolean; alma?: AlmaProfile };
type TodoGuard = Pick<NativeTodoSnapshot, "sourceInstanceId" | "sessionId" | "branchId" | "generationId" | "revision" | "sourceEntryId">;
type TodoProof = TodoGuard & { generationId: string; sourceEntryId: string };
type NativePlan = { phase: string; items: string[] }[];
type ItemAssignment = { instructions: string; name: string; agent: string; model: string };
type Assignment = { name: string; agent: string; task: string };
type AdmittedChild = { assignment: Assignment; stepped: boolean };
type ChildConfirmation = { name: string; id: string; stepped: boolean };
type ChildDispatch = {
	claimed: Set<string>;
	spawning: Map<string, string>; // configured assignment name -> admitted native spawn key
	calls: Map<string, AdmittedChild[]>;
	/** Exact native IDs from accepted detached task scheduling results. */
	detached: Map<string, ChildConfirmation>;
	waits: Set<string>;
	terminal?: Record<string, unknown>;
	confirmed: Map<string, ChildConfirmation>;
};
type TaskImage = { type: "image"; data: string; mimeType: "image/png" | "image/jpeg" | "image/gif" | "image/webp" };
type EffectClass = "pre_send" | "confirmed_failure" | "committed_action" | "unknown_dispatch";
type Checkpoint = { class: EffectClass; target?: string | null; sha256?: string | null; changed?: boolean };
type Readback = { attempt_id: string; classification: EffectClass; observed: "matches" | "not_applicable" | "unverified"; target?: string };
const diagnosticTools = ["inspect_attempt_checkpoint", "submit_goal_outcome"] as const;
const reconcileTools = ["read", "submit_goal_outcome"] as const;
const tlsHandshakeFailure = "EPROTO: The TLS handshake failed. Does the server speak TLS on this port?";
const safeTarget = (path: unknown): path is string => typeof path === "string" && path.length <= 512 &&
	path.split("/").every(part => /^[A-Za-z0-9_-][A-Za-z0-9._ -]{0,127}$/.test(part));
// Pin each directory descriptor; never follow symlinks, block on special files,
// or hash a linked, growing or changing file. Never store or return its bytes.
function compareFile(ctx: ExtensionContext, point: Checkpoint): "matches" | "differs" | "unverified" {
	const file = point.target, hash = point.sha256;
	if (!safeTarget(file) || typeof hash !== "string" || !/^[a-f0-9]{64}$/.test(hash)) return "unverified";
	const fds: number[] = [];
	try {
		const permitted = () => ctx.inspectFileApproval?.("read", file)?.policy === "allow";
		if (!permitted()) return "unverified";
		const parts = file.split("/");
		const pin = 0o10000000 | 0o400000; // Linux O_PATH | O_NOFOLLOW, including the leaf.
		const directory = pin | 0o200000;   // O_DIRECTORY
		fds.push(openSync(ctx.cwd, directory));
		const namesIntact = (count: number) => {
			const root = lstatSync(ctx.cwd,{bigint:true}), enrolled = fstatSync(fds[0],{bigint:true});
			if (root.dev !== enrolled.dev || root.ino !== enrolled.ino) return false;
			for (let i = 0; i < count; ++i) {
				const linked = lstatSync(`/proc/self/fd/${fds[i]}/${parts[i]}`, {bigint:true});
				const pinned = fstatSync(fds[i+1], {bigint:true});
				if (linked.dev !== pinned.dev || linked.ino !== pinned.ino) return false;
			}
			return true;
		};
		for (let i = 0; i < parts.length; i++) {
			const leaf = i === parts.length-1;
			try { fds.push(openSync(`/proc/self/fd/${fds.at(-1)}/${parts[i]}`, leaf ? pin : directory)); }
			catch (e) {
				// ENOENT for a validated leaf of the exact existing parent proves absence.
				return leaf && (e as NodeJS.ErrnoException).code === "ENOENT" && namesIntact(i) && permitted() ? "differs" : "unverified";
			}
		}
		const leaf = fds.at(-1)!;
		const before = fstatSync(leaf, {bigint:true});
		if (!before.isFile() || before.nlink !== 1n || before.size > 1048576n || !permitted()) return "unverified";
		const fd = openSync(`/proc/self/fd/${leaf}`, 0o4000);
		fds.push(fd);
		const bytes = Buffer.alloc(16384), digest = createHash("sha256");
		let offset = 0;
		while (offset < Number(before.size)) {
			const n = readSync(fd, bytes, 0, Math.min(bytes.length, Number(before.size)-offset), offset);
			if (!n) return "unverified";
			digest.update(bytes.subarray(0,n)); offset += n;
		}
		const after = fstatSync(fd, {bigint:true});
		if (!namesIntact(parts.length) || before.ctimeNs !== after.ctimeNs || before.size !== after.size || !permitted())
			return "unverified";
		return digest.digest("hex") === hash ? "matches" : "differs";
	} catch { return "unverified"; }
	finally { for (const fd of fds.reverse()) closeSync(fd); }
}
const fileMatches = (ctx: ExtensionContext, point: Checkpoint) => compareFile(ctx,point) === "matches";
type Command = {
	runId: string; taskId: string; sessionId: string; pid: number; model: string;
	projectId?: string; agentId?: string; attemptId?: string; disclosedPrompt?: string; ownerPublicPrompt?:boolean;
	requestBodyStart?: number | null;
	runtimeId?: string; occupancyId?: string;
	goalReportRequired?: boolean;
	prompt: string; images: TaskImage[]; expiresAt: number; allowHumanInput: boolean;
} & ({ mode: "task" | "list" | "loop" | "recovery" | "reconcile" } |
	{ mode: "diagnostic"; originalAttempt: string; checkpoint: Checkpoint } |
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
type GoalReport = { outcome: "succeeded" | "partial" | "failed" | "needs_input"; reason: string; evidence: string; replay_safe: boolean };
type ActiveCommand = Command & {
	marker: string;
	promptObserved: boolean;
	started: boolean;
	subtasks: string[];
	modelHistory?: Set<string>;
	childSequence?: number;
	childDispatch?: ChildDispatch;
	taskList?: { items: ListItem[] };
	loopStatus?: LoopStatus;
	goalReport?: GoalReport;
	reportCorrection?: string;
	tlsContinuations?: number;
	effect?: Checkpoint;
	writeWitness?: { call: string; point: Checkpoint };
	diagnosis?: Readback;
	restoreTools?: string[];
	providerCalls?: number;
	todoGuard?: TodoGuard;
	todoPending?: NativeTodoTransitionRequest;
	todoCompletion?: Record<string, unknown>;
	discloseCompletion?: (message: unknown) => void;
	todoStartConfirmed?: boolean;
	todoChildDispatched?: boolean;
	todoChildVerified?: boolean;
};
type WatchAction = "started" | "model_started" | "model_finished" | "tool_started" | "tool_finished";
type WatchPhase = "progress" | "model" | "tool" | "paused" | "wait" | "stranded";
const watchVersion = "trackr.watch/1";
const ticks = (pid: number) => {
	const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
	return stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19];
};

// Root-owned control socket. A guessed pathname, copied ready receipt or
// another same-UID process cannot impersonate either endpoint of a mutation.
// Poll bounded nonblocking descriptors with the existing bridge timer.
interface WatchListener { poll(): void; close(): void }
function watchListener(directory: string, handle: (request: Record<string, unknown>, pid: number) => object | Promise<object>,
	filename = "watch.sock", version = watchVersion): WatchListener | undefined {
	if (process.platform !== "linux") return;
	const path = join(directory, filename), bytes = Buffer.from(path);
	if (bytes.length >= 108) return;
	const libc = dlopen("libc.so.6", {
		socket: { args: [FFIType.i32, FFIType.i32, FFIType.i32], returns: FFIType.i32 },
		bind: { args: [FFIType.i32, FFIType.ptr, FFIType.u32], returns: FFIType.i32 },
		listen: { args: [FFIType.i32, FFIType.i32], returns: FFIType.i32 },
		accept4: { args: [FFIType.i32, FFIType.ptr, FFIType.ptr, FFIType.i32], returns: FFIType.i32 },
		send: { args: [FFIType.i32, FFIType.ptr, FFIType.u64, FFIType.i32], returns: FFIType.i64 },
		getsockopt: { args: [FFIType.i32, FFIType.i32, FFIType.i32, FFIType.ptr, FFIType.ptr], returns: FFIType.i32 },
	});
	const flags = 0o4000 | 0o2000000;
	const listener = libc.symbols.socket(1, 1 | flags, 0);
	try {
		const address = Buffer.alloc(2 + bytes.length + 1);
		address.writeUInt16LE(1); bytes.copy(address, 2);
		if (listener < 0 || libc.symbols.bind(listener, ptr(address), address.length) !== 0) throw Error();
		// Pin the socket inode, not an attacker-replaced pathname, for chmod.
		const node = openSync(path, 0o10000000 | 0o400000); // Linux O_PATH | O_NOFOLLOW
		const inode = fstatSync(node, { bigint: true });
		try {
			if (!inode.isSocket() || inode.nlink !== 1n || inode.uid !== BigInt(process.geteuid!())) throw Error();
			chmodSync(`/proc/self/fd/${node}`, 0o600);
		} finally { closeSync(node); }
		if (libc.symbols.listen(listener, 4) !== 0) throw Error();
		const clients = new Map<number, { pid: number; data: Buffer; end: number; until: number; busy?: boolean }>();
		return {
			poll() {
				for (let count = 0; count < 4 && clients.size < 4; ++count) {
					const fd = libc.symbols.accept4(listener, null, null, flags);
					if (fd < 0) break;
					const cred = new Int32Array(3), len = new Uint32Array([12]);
					if (libc.symbols.getsockopt(fd, 1, 17, ptr(cred), ptr(len)) !== 0 ||
						len[0] !== 12 || cred[0] <= 0 || (cred[1] >>> 0) !== process.geteuid?.()) { closeSync(fd); continue; }
					clients.set(fd, { pid: cred[0], data: Buffer.allocUnsafe(2048), end: 0, until: performance.now() + 2500 });
				}
				for (const [fd, c] of clients) {
					try {
						if (performance.now() >= c.until) throw Error();
						if (c.busy) continue;
						const n = readSync(fd, c.data, c.end, c.data.length - c.end, null);
						if (!n) throw Error();
						c.end += n;
						const eol = c.data.subarray(0, c.end).indexOf(10);
						if (eol < 0 && c.end < c.data.length) continue;
						if (eol !== c.end - 1) throw Error();
						const req = JSON.parse(c.data.toString("utf8", 0, eol));
						if (!record(req) || req.v !== version) throw Error();
						const send = (response: object) => {
							const reply = Buffer.from(JSON.stringify({ v: version, nonce: req.nonce, ...response }) + (filename === "watch.sock" ? "" : "\n"));
							libc.symbols.send(fd, ptr(reply), BigInt(reply.length), 0x4000); // MSG_NOSIGNAL
						};
						const response = handle(req, c.pid);
						if (response instanceof Promise) {
							c.busy = true; c.until = performance.now() + 30000;
							void response.then(value => { if (clients.get(fd) === c) send(value); })
								.catch(() => {}).finally(() => { if (clients.get(fd) === c) { clients.delete(fd); closeSync(fd); } });
							continue;
						}
						send(response);
					} catch (error) {
						if ((error as NodeJS.ErrnoException).code === "EAGAIN" && c.end < c.data.length && c.data.subarray(0,c.end).indexOf(10) < 0) continue;
						// A missing or partial response is not an acknowledgement.
					}
					clients.delete(fd); closeSync(fd);
				}
			},
			close() {
				for (const fd of clients.keys()) closeSync(fd);
				clients.clear();
				closeSync(listener); libc.close();
				try {
					const now = lstatSync(path, { bigint: true });
					if (inode.ino === now.ino && inode.dev === now.dev) unlinkSync(path);
				} catch { /* The socket may have been retired already. */ }
			},
		};
	} catch {
		if (listener >= 0) closeSync(listener);
		libc.close();
		return;
	}
}
type ModelReceipt = ModelCommand & {
	outcome: "applied" | "rejected" | "unknown"; observedModel: string | null;
	runId: string | null; taskId: string | null; contextPreserved: boolean; error: string | null;
};

type SessionActivity = { runId: string; model: boolean; retryOwner?: object; retryWaiting?: boolean; tools: Set<string>; child?: { session: string; id: string; parent: string } };
type ActivityScope = {
	runId: string; configuredChildren: boolean; restrictedMode(): "diagnostic" | "reconcile" | "report" | undefined; sessions: Set<SessionActivity>;
	sequence: number; actions: WatchAction[]; toolSeen: boolean; continuation: boolean;
	retryState(): "ready" | "held" | "gone";
	// Validates only the live parent's run, role and lease; policy is always queried in the caller's session.
	childInspectionOwner: (agent: ExtensionContext["agent"], signal?: AbortSignal) => Promise<ActiveCommand>;
	rootAgentId?: string;
	changed: (action?: WatchAction) => void;
};
// Prepared native extension factories are rebound to each in-process child.
// The imported protocol module is shared, but each session keeps its own events.
// Only the root publishes their union in its existing pause receipt.
const activityScopes = new Map<string, ActivityScope>();

const record = (value: unknown): value is Record<string, unknown> =>
	typeof value === "object" && value !== null && !Array.isArray(value);
const onlyKeys = (value: Record<string, unknown>, allowed: string[]) =>
	Object.keys(value).every(key => allowed.includes(key));
const accessProbe = "inspect_tool_access";
const toolIdentifier = /^[A-Za-z0-9_][A-Za-z0-9_.:-]{0,127}$/;
const fileTool = (name: unknown): name is "read" | "write" | "edit" => name === "read" || name === "write" || name === "edit";
const fileInspectionGuidance = "OMP already knows the file permissions for this session. Use the real read, write, or edit for authorized work; do not ask the user or run a permission query for each file. For uncertainty, inspect_tool_access({tool,path}) reads the same OMP policy without touching the file. Treat a reported directory grant as covering its stated operation and scope; continue covered work directly. A single successful file is not proof of a tree grant. Allow means no OMP approval is needed; prompt means approval would be required, not that policy denies the file; deny is an explicit refusal; unknown is not evidence of denial. If that blocks essential work, report the exact operation, path and reason. Never change permissions, retry a denial, use another tool to evade the gate, or test access with a throwaway write. OMP approval does not override OS access, the Trackr role or the user's task scope.";
type RoleGate = { trackr_gate: "blocked" | "conditional" | "no_role_restriction"; reason: string };
type NativeRoster = { active: boolean | null; registered: boolean | null; builtin: boolean; privateTool: boolean };
const blocked = (reason: string): RoleGate => ({ trackr_gate: "blocked", reason });
const conditional = (reason: string): RoleGate => ({ trackr_gate: "conditional", reason });

// Read only the dispatch ledger. Admission/reservation happens exclusively in tool_call.
function configuredGate(command: ActiveCommand & { mode: "subagents" }, name: string): RoleGate {
	const dispatch = command.childDispatch;
	if (name === "task") return dispatch && dispatch.claimed.size < command.agents.length
		? conditional("Only a genuine native task call with exact unclaimed configured assignments may dispatch.")
		: blocked("No unclaimed configured assignments remain.");
	if (name === "wait") return dispatch?.detached.size
		? conditional("Only the genuine native wait tool with no arguments may wait for admitted children.")
		: blocked("There are no admitted detached children to wait for.");
	if (name === "submit_goal_outcome") return command.goalReportRequired && !dispatch?.terminal &&
		dispatch?.confirmed.size === command.agents.length
		? conditional("The report must match this attempt and pass outcome validation.")
		: blocked("Goal reporting requires native completion evidence for every configured assignment.");
	return blocked("The configured root may only dispatch its exact assignments, wait for them, inspect access or submit their outcome.");
}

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
		throw new Error("OMP couldn't start the subagents or confirm which ones started. Trackr won't retry.");
	const detached = details.async !== undefined;
	const submitted = detached ? details.progress : details.results;
	if (!Array.isArray(submitted) || submitted.length !== children.length ||
		detached && (!record(details.async) || details.async.type !== "task" || !["running", "completed"].includes(String(details.async.state))))
		throw new Error("OMP returned an incomplete or unsupported result when starting the subagents. Trackr won't retry.");
	if (detached && (details.results.length > children.length || details.results.some((row, i, rows) =>
		!record(row) || typeof row.index !== "number" || !Number.isSafeInteger(row.index) || !children[row.index] ||
		rows.some((other, j) => j < i && other?.index === row.index))))
		throw new Error("OMP returned an unexpected or duplicate result for a blocking subagent in this batch.");
	const matched = new Set<number>();
	for (const row of submitted) {
		const index = record(row) && typeof row.index === "number" ? row.index : -1;
		const child = Number.isSafeInteger(index) ? children[index] : undefined;
		if (!record(row) || !child || matched.has(index) || dispatch.confirmed.has(child.assignment.name) ||
			!allocatedFrom(row.id, child.assignment.name) || row.agent !== child.assignment.agent ||
			row.assignment !== (child.stepped ? `## Step 1\n${child.assignment.task}` : child.assignment.task))
			throw new Error("The subagent's ID, role, or assignment doesn't match the approved task.");
		matched.add(index);
		const proof = { name: child.assignment.name, id: row.id, stepped: child.stepped };
		// A mixed batch can contain blocking SingleResults as well as detached
		// jobs. A scheduling receipt never proves that a detached job succeeded.
		const settled = detached ? details.results.find(r => r?.index === index) : row;
		if (settled) {
			if (settled.id !== row.id || settled.agent !== row.agent || settled.assignment !== row.assignment ||
				settled.exitCode !== 0 || settled.error !== undefined || (settled.aborted !== undefined && settled.aborted !== false))
				throw new Error(`Subagent ${row.id} didn't finish its assignment. Trackr won't retry it.`);
			dispatch.confirmed.set(proof.name, proof);
		} else {
			if (["failed", "aborted"].includes(String(row.status))) throw new Error(`Subagent ${row.id}: ${row.status}.`);
			dispatch.detached.set(proof.id, proof);
		}
	}
}

function observeJob(dispatch: ChildDispatch, id: unknown, agentId: unknown, type: unknown, status: unknown) {
	if (type !== "task" || typeof agentId !== "string") return;
	const proof = dispatch.detached.get(agentId);
	if (!proof) return; // Old or unrelated job belonging to this retained owner.
	if (id !== agentId) throw new Error(`Trackr couldn't identify the OMP job for ${agentId}. It won't retry the job.`);
	if (status === "failed" || status === "cancelled" || status === "aborted")
		throw new Error(`Subagent ${agentId}: ${status}. Trackr won't retry the assignment.`);
	if (status === "completed") dispatch.confirmed.set(proof.name, proof);
}

/** Only a terminal interactive root turn can publish a completion receipt. */
export default function bridge(pi: ExtensionAPI, config: Config, agentPauseGate: typeof NativePauseGate, host?: ContextHost) {
    installScreenshots(pi);
	let sessionId: string | undefined;
	let questionInstanceId: string | undefined;
	let contextHeartbeatMissing = false;
	let active: ActiveCommand | undefined;
	let pending: Command | undefined;
	const dispatchedRuns = new Set<string>();
	let recoverySequence = 0;
	let recoveryBusy = false;
	let failed = false;
	let polling = false;
	let stopping = false;
	let disposed = false;
	let listener: WatchListener | undefined;
	let connector: WatchListener | undefined;
	let retired: { command: ActiveCommand; sequence: number; toolSeen: boolean } | undefined;
	let timer: Timer | undefined;
	let unsubscribePause: (() => void) | undefined;
	let closeContext: ContextConnection | undefined;
	let holdDesired = false;
	let ownsPause = false;
	let changingPause = false;
	let quotaPaused = false;
	let dispatchPaused = false;
	let lastPauseStatus: PauseStatus | undefined;
    const inheritedScope = activityScopes.get(config.directory);
    const inheritedActivityRun = inheritedScope?.runId;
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
	let modelSequence = 0;
	let selectedModel: string | null = null;
	let modelJournal: { file: string; length: number; head?: string; tail?: string } | undefined;
	const questions = installQuestions(pi, {
		apiUrl: config.apiUrl,
		managed: true,
		enrollmentOnly: config.recovery === true,
		managedWork: () => active !== undefined || pending !== undefined || stopping,
		isOpen: async () => {
			if (!config.dashboardUnit) return false;
			try {
				const result = await pi.exec("systemctl", ["--user", "is-active", "--quiet", config.dashboardUnit], { timeout: 2000 });
				return result.code === 0 && !result.killed;
			} catch { return false; }
		},
		allowAsk: () => !failed && !stopping && !active?.reportCorrection && active?.allowHumanInput === true,
		canContinue: () => active?.started === true && !failed && !stopping && !holdDesired &&
			!quotaPaused && !dispatchPaused && !agentPauseGate.paused &&
			active.mode !== "diagnostic" && active.mode !== "reconcile" && active.mode !== "todo_setup" && active.mode !== "todo_item" && active.mode !== "subagents" &&
			active.taskList === undefined && active.loopStatus === undefined && !active.reportCorrection && active.goalReport === undefined,
	}, (session, message) => {
		if (active && !failed && !stopping && !disposed && session === sessionId)
			host?.notePolicyNotice?.(session, active.runId, message);
	}, host?.noteAskDeclaration);
	const todos = installTodos(pi, {
		get apiUrl() { return questions.apiUrl; }, nativeOffline: questions.nativeOffline,
		questionIdentity: ctx => questions.currentIdentity(ctx),
	});
	const publish = (name: string, value: object) => {
		// Each receipt is local to the enrolled command directory.
		const path = join(config.directory, name);
		writeFileSync(`${path}.tmp`, JSON.stringify(value), { mode: 0o600 });
		renameSync(`${path}.tmp`, path);
	};
	const publishCompletion = (command:ActiveCommand, value:Record<string,unknown>) => {
		publish(`completion-${command.runId}.json`,value);
		// Publish rights only after the real receipt was committed, for that receipt's exact message.
		try { command.discloseCompletion?.(value.message); } catch { /* Unavailable disclosure cannot invalidate a committed task receipt. */ }
		command.discloseCompletion=undefined;
	};
	const writeEffect = (cmd: ActiveCommand, point: Checkpoint) => {
		publish(`effect-${cmd.runId}.json`, { runId:cmd.runId, taskId:cmd.taskId, attemptId:cmd.attemptId,
			projectId:cmd.projectId, runtimeId:cmd.runtimeId, occupancyId:cmd.occupancyId,
			sessionId:cmd.sessionId, pid:cmd.pid, checkpoint:point });
	};
	const publishEffect = (cmd: ActiveCommand, point: Checkpoint) => {
		cmd.effect = point;
		writeEffect(cmd, point);
	};
	const refuseBeforePrompt = (cmd: Command) => {
		// Exclusive claim rules out prior sends, including a reloaded bridge.
		writeFileSync(join(config.directory,`dispatch-${cmd.runId}.json`),
			JSON.stringify({taskId:cmd.taskId,sessionId,pid:process.pid}), {flag:"wx",mode:0o600});
		publish(`effect-${cmd.runId}.json`,{runId:cmd.runId,taskId:cmd.taskId,attemptId:cmd.attemptId,
			projectId:cmd.projectId,runtimeId:cmd.runtimeId,occupancyId:cmd.occupancyId,
			sessionId:cmd.sessionId,pid:cmd.pid,refusedBeforePrompt:true,checkpoint:{class:"pre_send"}});
		dispatchedRuns.add(cmd.runId);
		pending = undefined;
		releaseHold(cmd);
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
                modelRequestsInFlight += Number(session.model && !session.retryWaiting);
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
	const ownsCurrentPrompt = (ctx: ExtensionContext, command: ActiveCommand) => {
		// A persistent named root can receive manual prompts between commands.
		// The same pane, PID and session alone never establish the task owner.
		const history = ctx.sessionManager.getBranch();
		for (let i = history.length - 1; i >= 0; --i) {
			const entry = history[i];
			if (entry.type === "reset_boundary") break;
			if (entry.type === "custom_message" && entry.attribution === "user" && entry.display) break;
			if (entry.type !== "message") continue;
			const message = entry.message;
			if (message.role === "developer" && message.userInitiated) break;
			if (message.role !== "user" || message.steering || message.synthetic || message.attribution === "agent") continue;
			const text = typeof message.content === "string" ? message.content : message.content.find(p => p.type === "text")?.text;
			return text?.startsWith(command.marker) === true;
		}
		return false;
	};
	const resetChildEvidence = installSubagentObserver(pi, (ctx, call) => {
		const command = active;
		if (!command?.started || failed || stopping || ctx.sessionManager.getSessionId() !== sessionId ||
			!ownsCurrentPrompt(ctx, command)) return;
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
		if (ctx.hasUI && closeContext?.owner) host?.ownerBranchChanged?.();
		if (ctx.hasUI && active?.started) fail("The OMP session switched branches during this turn. Trackr can no longer accept subagent results or mark the task complete.");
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
			!["task", "list", "loop", "todo_setup", "todo_item", "subagents", "recovery", "diagnostic", "reconcile"].includes(value?.mode) ||
			(value.mode === "recovery") !== (config.recovery === true)) {
			throw new Error("Invalid managed task command. Restart the task with a new Trackr agent.");
		}
		if (value.goalReportRequired !== undefined && typeof value.goalReportRequired !== "boolean")
			throw new Error("The task command doesn't specify a valid goal reporting setting.");
		if (value.goalReportRequired === true && (!["task", "subagents", "diagnostic", "reconcile"].includes(value.mode) ||
			typeof value.attemptId !== "string" || !value.attemptId.trim()))
			throw new Error("A goal report must identify the task attempt it belongs to.");
		if (value.mode === "reconcile" && (!value.goalReportRequired || value.allowHumanInput || value.images.length ||
			typeof value.runtimeId !== "string" || !value.runtimeId.trim() || typeof value.occupancyId !== "string" || !value.occupancyId.trim()))
			throw new Error("Read-only reconciliation requires an unattended attempt with a registered owner and no attachments.");
		if (value.mode === "diagnostic" && (!value.goalReportRequired || typeof value.originalAttempt !== "string" ||
			!value.originalAttempt.trim() || value.originalAttempt === value.attemptId ||
			!value.runtimeId || !value.occupancyId || value.allowHumanInput || value.images.length ||
			!["pre_send","confirmed_failure","committed_action","unknown_dispatch"].includes(value.checkpoint?.class)))
			throw new Error("Read-only reconciliation requires the checkpoint from the original attempt.");
		if (value.mode === "subagents" && (!Array.isArray(value.agents) || !value.agents.length || value.agents.length > 16 ||
			!value.agents.every((row: unknown) => record(row) && onlyKeys(row, ["name", "agent", "task"]) &&
				typeof row.name === "string" && /^[A-Za-z][A-Za-z0-9]{0,31}$/.test(row.name) &&
				typeof row.agent === "string" && /^[A-Za-z0-9_-]{1,64}$/.test(row.agent) &&
				typeof row.task === "string" && row.task.length > 0 && Array.from(row.task).length <= 5000) ||
			new Set(value.agents.map((row: Assignment) => row.name)).size !== value.agents.length))
			throw new Error("The configured subagent plan is invalid.");
		if (value.mode === "todo_setup" && (!Array.isArray(value.todoPlan) ||
			value.todoPlan.length > 256 || !value.todoPlan.every((phase: unknown) => {
				const entry = phase as { phase?: unknown; items?: unknown };
				return typeof entry?.phase === "string" && Array.isArray(entry.items) &&
					entry.items.every((item: unknown) => typeof item === "string");
			}))) throw new Error("The configured OMP todo plan is invalid.");
		if (value.mode === "todo_item" && (!value.todoProof ||
			!["sourceInstanceId", "sessionId", "branchId", "generationId", "revision", "sourceEntryId"]
				.every(key => typeof value.todoProof[key] === "string" && value.todoProof[key].length > 0) ||
			!value.todoItem || typeof value.todoItem.context !== "string" ||
			typeof value.todoItem.content !== "string" || !value.todoItem.content.length ||
			(value.todoItem.execution !== null && (!value.todoItem.execution ||
				!["instructions", "name", "agent", "model"].every(key =>
					typeof value.todoItem.execution[key] === "string" && value.todoItem.execution[key].length > 0)))))
			throw new Error("The configured todo item or its OMP confirmation is invalid.");
		return value;
	};
    const beginActivity = (command: ActiveCommand, root: ExtensionContext) => {
        if (activityScopes.get(config.directory)?.runId === command.runId) return;
        activityScopes.set(config.directory, { runId: command.runId, configuredChildren: command.mode === "subagents",
            restrictedMode: () => active !== command ? undefined : command.reportCorrection ? "report" :
                command.mode === "diagnostic" || command.mode === "reconcile" ? command.mode : undefined, sessions: new Set(),
            retryState: () => {
                if (active !== command || !command.started || failed || disposed || stopping ||
                    command.pid !== process.pid || root.sessionManager.getSessionId() !== command.sessionId ||
                    existsSync(join(config.directory, "stop")) || !ownsCurrentPrompt(root, command)) return "gone";
                const lease = readLease(command);
                return !lease || lease.dispatchPaused || lease.quotaPaused || holdDesired || agentPauseGate.paused ? "held" : "ready";
            },
            rootAgentId: root.agent?.id, childInspectionOwner: async (agent, signal) => {
                if (active !== command) throw new Error("The child's owning run is no longer active.");
                if (command.mode === "subagents" && !(agent.parentId === root.agent?.id && command.agents.some(child =>
                    child.agent === agent.name && command.childDispatch?.spawning.get(child.name) === agent.id)))
                    throw new Error("The child is not an admitted configured assignment.");
                if (command.mode === "todo_item" && !(agent.parentId === root.agent?.id && command.todoItem.execution &&
                    command.todoItem.execution.agent === agent.name && allocatedFrom(agent.id, command.todoItem.execution.name)))
                    throw new Error("The child is not the configured TODO assignment.");
                return await rootInspectionOwner(root, true, true, signal);
            },
            sequence: 0, actions: [], toolSeen: false, continuation: false,
            changed: action => {
                const scope = activityScopes.get(config.directory);
                if (action && scope?.runId === command.runId) {
                    ++scope.sequence;
                    if (scope.actions.length === 8) scope.actions.shift();
                    scope.actions.push(action);
                    if (action === "tool_started") scope.toolSeen = true;
                }
                try { publishPauseStatus(command, true); } catch (error) { fail(error); }
            } });
        publishPauseStatus(command, true);
    };
	const readLease = (command: Command) => {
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
		return control && control.expiresAt > Date.now() ? control : undefined;
	};
	const refreshPause = (command: Command) => {
		const control = readLease(command);
		const fresh = control !== undefined;
		quotaPaused = control?.quotaPaused ?? false;
		dispatchPaused = control?.dispatchPaused ?? false;
		// An absent/expired lease is not permission to spend. Only fresh, validated
		// quota intent contributes to the executor's quota-suspension accounting.
		setHold(!fresh || quotaPaused || dispatchPaused);
		publishPauseStatus(command);
		return fresh;
	};
	const managedOwner = (ctx: ExtensionContext, signal?: AbortSignal) => {
		const command = active;
		if (!command?.started || failed || stopping || disposed || signal?.aborted ||
			!ctx.hasUI || ctx.agent?.kind === "sub" || ctx.sessionManager.getSessionId() !== sessionId || command.sessionId !== sessionId ||
			command.pid !== process.pid || existsSync(join(config.directory, "stop")) || !ownsCurrentPrompt(ctx, command))
			throw new Error("No matching managed attempt is active in this root session.");
		return command;
	};
	const goalOwner = (ctx: ExtensionContext, signal?: AbortSignal) => {
		const command = managedOwner(ctx, signal);
		if (!command.goalReportRequired || !command.attemptId || !["task","subagents","diagnostic","reconcile"].includes(command.mode))
			throw new Error("No matching goal-report attempt is active in this root session.");
		// command.json is consumed on acknowledgement; only the admitted command
		// and its matching live lease can identify the current report.
		if (!refreshPause(command) || holdDesired || agentPauseGate.paused)
			throw new Error("Goal reporting requires the matching live, unpaused command lease.");
		return command;
	};
	const liveInspectionRoot = (ctx: ExtensionContext, signal?: AbortSignal) => {
		const command = managedOwner(ctx, signal);
		if (command.goalReport || command.reportCorrection || command.childDispatch?.terminal || command.loopStatus || command.taskList ||
			command.todoPending || command.todoCompletion) throw new Error("This turn has already staged or submitted its final result.");
		const lease = readLease(command);
		if (!lease || lease.quotaPaused || lease.dispatchPaused || holdDesired || agentPauseGate.paused)
			throw new Error("Access inspection requires the matching live, unpaused command lease.");
		return command;
	};
	const rootInspectionOwner = async (ctx: ExtensionContext, pathQuery: boolean, child: boolean, signal?: AbortSignal): Promise<ActiveCommand> => {
		const command = liveInspectionRoot(ctx, signal);
		if (!pathQuery && !command.goalReportRequired) throw new Error("Name-only inspection requires the owning goal-report root.");
		if (command.mode === "recovery" || command.mode === "diagnostic" || command.mode === "reconcile" || command.mode === "todo_setup") throw new Error("This mode does not permit file work.");
		if (command.mode === "todo_item") {
			if (!command.todoStartConfirmed || (child ? !command.todoChildDispatched || command.todoItem.execution === null : command.todoItem.execution !== null))
				throw new Error("Only the active file-work owner of this confirmed TODO item may inspect file approval.");
			activeTodoItem(await checkedTodo(ctx, command), command.todoItem.content);
			if (liveInspectionRoot(ctx, signal) !== command) throw new Error("The active TODO item changed during inspection.");
		}
		return command;
	};
	const inspectionOwner = async (ctx: ExtensionContext, input: unknown, signal?: AbortSignal) => {
		const pathQuery = record(input) && fileTool(input.tool) && typeof input.path === "string" && !!input.path.trim() && !input.path.includes("\0");
		// Never admit a same-named substitute as a private read-only role exception.
		if ((!ctx.hasUI || active?.mode === "subagents" || active?.mode === "todo_item") && !nativeRoster(accessProbe).privateTool)
			throw new Error("Cannot verify the private Trackr inspection tool for this role.");
		if (ctx.hasUI) return await rootInspectionOwner(ctx, pathQuery, false, signal);
		const scope = activityScopes.get(config.directory);
		const child = sessionActivity?.child;
		if (!pathQuery || !scope || scope !== inheritedScope || !sessionActivity || !scope.sessions.has(sessionActivity) ||
			!child || child.session !== ctx.sessionManager.getSessionId() || ctx.agent?.kind !== "sub" ||
			child.id !== ctx.agent.id || child.parent !== ctx.agent.parentId || signal?.aborted)
			throw new Error("No matching enrolled child file-work session is active.");
		return await scope.childInspectionOwner(ctx.agent, signal);
	};
	const watchRequest = (ctx: ExtensionContext, req: Record<string, unknown>, peer: number) => {
		const command = active ?? retired?.command;
		// The file only wakes the backend. Only this live root can confirm
		// which scoped tool call is actually outstanding on its current turn.
		if (req.op === "owner_action") {
			const valid = config.recovery && ctx.hasUI && active?.mode === "recovery" && active.started &&
				recoveryBusy && !disposed && !failed && !stopping && !holdDesired && !agentPauseGate.paused &&
				peer === config.backendPid && ticks(peer) === config.backendStartTicks &&
				req.run === active.runId && req.task === active.taskId && req.runtime === active.runtimeId &&
				req.occupancy === active.occupancyId && req.sequence === recoverySequence &&
				req.action === recoveryAction && req.session === sessionId && ownsCurrentPrompt(ctx,active);
			return {status:valid ? "authorized" : "refused"};
		}
		const identity = questions.currentIdentity(ctx);
		if (disposed || failed || stopping || !ctx.hasUI || !identity || !command?.started ||
			!["sample","stop","readback"].includes(String(req.op)) || !command.attemptId || !command.occupancyId ||
			!command.runtimeId || !command.projectId || req.run !== command.runId || req.task !== command.taskId ||
			req.project !== command.projectId || req.attempt !== command.attemptId || req.runtime !== command.runtimeId ||
			req.occupancy !== command.occupancyId || req.session !== sessionId || req.session !== command.sessionId ||
			req.instance !== identity.instance_id || identity.session_id !== sessionId || req.pid !== process.pid ||
			req.start_ticks !== ticks(process.pid) || ctx.sessionManager.getSessionId() !== sessionId)
			return { status: "changed" };
		if (existsSync(join(config.directory, `completion-${command.runId}.json`))) return { status: "terminal" };
		if (existsSync(join(config.directory, "stop"))) return { status: "refused" };
		// The pinned native host checks more than isIdle(): active submissions,
		// pending calls/deliveries, compaction, retry, post-prompt handlers, and
		// the actual admitted prompt object on this branch. Never read its data.
		const quiescent = () => {
			if (!command.agentId || !host || host.version !== "trackr.context/1" || !host.available()) return false;
			const jobs = ctx.getAsyncJobSnapshot?.();
			if (ctx.isIdle() !== true || ctx.hasPendingMessages() !== false ||
				!Array.isArray(jobs?.running) || jobs.running.length !== 0 || jobs.delivery?.delivering !== false ||
				!Array.isArray(jobs.delivery.pendingJobIds) || jobs.delivery.pendingJobIds.length) return false;
			const proof = host.open({ run_id: command.runId, project_id: command.projectId!,
				task_id: command.taskId, owner: { kind: "managed", agent_id: command.agentId },
				attempt: command.attemptId!, session_id: command.sessionId, instance_id: identity.instance_id,
				pid: process.pid, start_ticks: req.start_ticks as string }, false);
			return proof.valid();
		};
		const activity = activityScopes.get(config.directory);
		if (!active && retired?.command === command) {
			if (req.op !== "readback" || req.sequence !== retired.sequence || activity?.runId !== command.runId ||
				activity.sequence !== retired.sequence || activity.toolSeen !== retired.toolSeen ||
				[...activity.sessions].some(s => s !== sessionActivity || s.model || s.tools.size) || !quiescent()) return { status: "changed" };
			return { status: "retired", sequence: retired.sequence, tool_seen: retired.toolSeen };
		}
		const scope = activity;
		if (!scope || scope.runId !== command.runId || !scope.sequence) return { status: "changed" };
		const phase = (): WatchPhase => {
			if (holdDesired || quotaPaused || dispatchPaused || agentPauseGate.paused) return "paused";
			for (const session of scope.sessions) if (session.tools.size) return "tool";
			for (const session of scope.sessions) if (session.model && !session.retryWaiting) return "model";
			for (const session of scope.sessions) if (session.retryWaiting) return "wait";
			if (ctx.hasPendingMessages() || scope.continuation || command.childDispatch?.terminal ||
				command.todoPending || command.todoCompletion || command.goalReport || command.loopStatus || command.taskList ||
				[...scope.sessions].some(session => session !== sessionActivity)) return "wait";
			const jobs = ctx.getAsyncJobSnapshot?.();
			if (!jobs || !Array.isArray(jobs.running) || !Array.isArray(jobs.delivery?.pendingJobIds) ||
				typeof jobs.delivery.delivering !== "boolean") throw Error("unsupported");
			if (jobs.running.length || jobs.delivery.delivering || jobs.delivery.pendingJobIds.length) return "wait";
			if (!ctx.isIdle()) return "progress";
			if (!host?.available() || !command.agentId || typeof host.open !== "function") throw Error("unsupported");
			try { return quiescent() ? "stranded" : "wait"; }
			catch (e) { if (e instanceof Error && e.message === "busy") return "wait"; throw e; }
		};
		if (req.op === "readback") return { status: "active" };
		let observed: WatchPhase;
		try { observed = phase(); } catch { return { status: "unsupported" }; }
		if (req.op === "sample") return { status: "active", sequence: scope.sequence, actions: scope.actions, phase: observed, tool_seen: scope.toolSeen };
		// Do not call abort, shutdown or a shell cleanup. Retire only this idle
		// command. Native identity, lease and no-more-work proof must all hold
		// synchronously at the commit boundary. No JS await in this section.
		if (observed !== "stranded" || req.sequence !== scope.sequence || req.tool_seen !== scope.toolSeen ||
			req.deadline_ms === undefined || typeof req.deadline_ms !== "number" || req.deadline_ms <= Date.now() ||
			req.deadline_ms > Date.now() + 5000 || peer !== config.backendPid || ticks(peer) !== config.backendStartTicks ||
			!refreshPause(command) || phase() !== "stranded" || active !== command ||
			existsSync(join(config.directory, `completion-${command.runId}.json`))) return { status: "refused" };
		retired = { command, sequence: scope.sequence, toolSeen: scope.toolSeen };
		active = undefined;
		// Wakeup hint only. Rust accepts a stopped result only after a fresh
		// authenticated readback, not on the strength of this file.
		publish(`watch-retired-${command.runId}.json`, { sequence: scope.sequence });
		return { status: "accepted" };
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
	const observeModel = (ctx: ExtensionContext) => {
		if (!modelJournal || !ctx.hasUI || disposed || stopping || failed) return;
		const ready = JSON.parse(readFileSync(join(config.directory, "ready.json"), "utf8"));
		if (ctx.sessionManager.getSessionId() !== sessionId || ctx.sessionManager.getSessionFile() !== modelJournal.file ||
			ready.sessionId !== sessionId || ready.pid !== process.pid || ready.sessionFile !== modelJournal.file ||
			ready.modelSequence !== modelSequence || ready.model !== selectedModel)
			throw new Error("Trackr can't verify the model against the original OMP session, process, and journal.");
		const history = ctx.sessionManager.getBranch();
		if (history.length < modelJournal.length || (modelJournal.length &&
			(history[0]?.id !== modelJournal.head || history[modelJournal.length - 1]?.id !== modelJournal.tail)))
			throw new Error("The OMP journal no longer matches the branch Trackr was monitoring for model changes.");
		// The pinned extension API has no model-selection event. Its native
		// journal retains default and explicit session-only changes, including A -> B -> A
		// between polls. Provider fallbacks and assistant messages are not policy.
		for (let index = modelJournal.length; index < history.length; ++index) {
			const entry = history[index];
			if (entry.type !== "model_change" || (entry.role !== undefined && entry.role !== "default" && entry.role !== "temporary") ||
				entry.resolvedModelIsFallback || entry.model === selectedModel) continue;
			if (typeof entry.model !== "string" || entry.model.indexOf("/") < 1)
				throw new Error("The OMP journal contains an invalid model ID. Expected provider/model.");
			const command = active ?? pending;
			const owner = command?.sessionId === sessionId && command.pid === process.pid ? command : undefined;
			const sequence = modelSequence + 1;
			publish(`model-observation-${sequence}.json`, {
				sequence, sessionId, sessionFile: modelJournal.file, pid: process.pid,
				previousModel: selectedModel, model: entry.model, runId: owner?.runId ?? null,
				taskId: owner?.taskId ?? null, observedAt: Date.now(), contextPreserved: true,
			});
			// Change future dispatch boundaries, never a native message/start receipt.
			if (owner && owner.model === selectedModel) {
				(owner.modelHistory ??= new Set([owner.model])).add(entry.model);
				owner.model = entry.model;
			}
			if (pending && pending !== owner && pending.sessionId === sessionId && pending.pid === process.pid &&
				pending.model === selectedModel) {
				(pending.modelHistory ??= new Set([pending.model])).add(entry.model);
				pending.model = entry.model;
			}
			selectedModel = entry.model;
			modelSequence = sequence;
			publish("ready.json", { ...ready, model: selectedModel, modelSequence });
		}
		modelJournal.length = history.length;
		modelJournal.head = history[0]?.id;
		modelJournal.tail = history.at(-1)?.id;
	};
	const refreshModel = async (ctx: ExtensionContext) => {
		const path = join(config.directory, "model-command.json");
		if (!existsSync(path)) return;
		const command: ModelCommand = JSON.parse(readFileSync(path, "utf8"));
		if (!/^[a-f0-9]{32}$/.test(command.operationId) || typeof command.sessionId !== "string" ||
			!Number.isSafeInteger(command.pid) || typeof command.previousModel !== "string" ||
			typeof command.model !== "string" || !Number.isSafeInteger(command.expiresAt))
			throw new Error("Invalid request to change the managed agent's model.");
		const prior = modelReceipts.get(command.operationId);
		if (prior) { publish(`model-${command.operationId}.json`, prior); return; }
		const receipt: ModelReceipt = { ...command, outcome: "rejected", observedModel: modelSelector(ctx),
			runId: (active ?? pending)?.runId ?? null, taskId: (active ?? pending)?.taskId ?? null, contextPreserved: false, error: null };
		let attempted = false;
		try {
			if (command.sessionId !== sessionId || command.pid !== process.pid ||
				ctx.sessionManager.getSessionId() !== sessionId) throw new Error("This model change is for another OMP session or process.");
			if (Date.now() >= command.expiresAt) throw new Error("The model change request expired before OMP accepted it.");
			if (!modelSwitchSupported(ctx)) throw new Error("This OMP session can't verify that switching models will preserve the conversation.");
			if (modelSelector(ctx) !== command.previousModel) throw new Error("The model changed in OMP. Refresh before selecting a different model.");
			const slash = command.model.indexOf("/");
			const model = ctx.modelRegistry.find(command.model.slice(0, slash), command.model.slice(slash + 1));
			if (slash < 1 || !model || `${model.provider}/${model.id}` !== command.model)
				throw new Error("The selected model isn't available in this OMP session.");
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
				throw new Error("OMP rejected the credentials for the selected model.");
			}
			if (!accepted || receipt.observedModel !== command.model || !receipt.contextPreserved)
				throw new Error("OMP couldn't confirm that it switched to the requested model and kept the conversation intact.");
			receipt.outcome = "applied";
			observeModel(ctx);
		} catch (error) {
			receipt.outcome = attempted ? "unknown" : "rejected";
			receipt.observedModel = modelSelector(ctx);
			receipt.error = error instanceof Error ? error.message : String(error);
		}
		modelReceipts.set(command.operationId, receipt);
		publish(`model-${command.operationId}.json`, receipt);
	};
	pi.on("before_agent_start", async (event, ctx) => {
		if (!ctx.hasUI) {
			if (sessionActivity?.child && inheritedScope && activityScopes.get(config.directory) === inheritedScope && nativeRoster(accessProbe).privateTool)
				return { systemPrompt: [...event.systemPrompt, fileInspectionGuidance] };
			return;
		}
		if (ctx.sessionManager.getSessionId() !== sessionId || failed) return;
		try { observeModel(ctx); } catch (error) { fail(error); return; }
		const command = active;
		if (!command) return;
		if (!command.started) {
			if (!event.prompt.startsWith(command.marker)) return;
			command.promptObserved = true;
		} else if (command.goalReportRequired && !ownsCurrentPrompt(ctx, command)) return;
		const scope = activityScopes.get(config.directory);
		if (scope?.runId === command.runId) scope.continuation = false;
		if (command.reportCorrection) return { systemPrompt: host?.appendRequestDirectives?.(event.systemPrompt, [command.reportCorrection]) ??
			[...event.systemPrompt, command.reportCorrection] };
		const instructions: string[] = [];
		if (command.goalReportRequired) instructions.push(
			`Before finishing, the owning root must call submit_goal_outcome with attempt_id ${command.attemptId}. Verify observed results: task completion requires evidence, not plans, exit status, or a last line. Use succeeded only for a demonstrated completed goal, partial for demonstrable partial work, failed for an unsuccessful goal, and needs_input for missing authority or required input. Include a concise reason and concrete evidence. Set replay_safe false for any unknown side effects; true means the work can safely be repeated. For configured children wait for every native completion before reporting.`,
			"Use only this command's attempt_id, never a run, task, original checkpoint or previous report ID. If the current ID is unclear, retrieve it rather than guessing.",
			"An accepted report locks all further work, including todo edits. If using working todos, update them before reporting.",
			command.mode === "reconcile" ? "Read-only verification: use only read with one exact local file path (no URLs, selectors or redirects), then submit_goal_outcome with replay_safe false. Never perform or repeat the original operation." :
			command.mode === "diagnostic" ? "Use only inspect_attempt_checkpoint (its attempt_id is for this new report) and submit_goal_outcome. Never repeat the original operation." :
			'If unsure, retrieve attempt_id with inspect_tool_access({tool:"submit_goal_outcome"}). Before claiming a tool is unavailable or authority is missing, use inspect_tool_access({tool}) for its exact name. Use needs_input only for genuinely missing required input or authority and state the evidence or precise uncertainty.');
		if (command.mode !== "recovery" && command.mode !== "diagnostic" && command.mode !== "reconcile" && command.mode !== "todo_setup" && (command.mode !== "todo_item" || command.todoItem.execution === null))
			instructions.push(fileInspectionGuidance);
		if (command.mode === "subagents") {
			if (command.childDispatch) command.childDispatch.terminal = undefined;
			instructions.push("This is execution of a human-authored Trackr plan, not autonomous selection of delegation. The exact configured children (even one child) are required external assignments. General advice against discretionary or one-off delegation does not apply to these explicit assignments. Preserve all approval, safety, role and tool policies. Use native task calls for these exact assignments, native wait if needed, then report actual results. Never substitute inline work or label a scheduling acknowledgement complete.");
		}
		if (instructions.length) return { systemPrompt: host?.appendRequestDirectives?.(event.systemPrompt, instructions) ?? [...event.systemPrompt, ...instructions] };
	});
	const z = pi.zod;
	if (!config.recovery) pi.registerTool({
		name: "inspect_attempt_checkpoint", label: "Inspect original checkpoint", loadMode: "essential", approval: "read",
		description: "Read back only the effect bound to this read-only diagnostic and its current report attempt_id. No target selection, mutation, file contents or delegation.",
		parameters: z.object({}).strict(),
		async execute(_id, _params, signal, _update, ctx) {
			const cmd = goalOwner(ctx, signal);
			if (cmd.mode !== "diagnostic" || cmd.goalReport || cmd.reportCorrection)
				throw new Error("No active read-only checkpoint lease.");
			const classification = cmd.checkpoint.class;
			const observed = classification === "committed_action" && fileMatches(ctx,cmd.checkpoint) ? "matches" :
				classification === "pre_send" || classification === "confirmed_failure" ? "not_applicable" : "unverified";
			const result: Readback = { attempt_id: cmd.attemptId!, classification, observed };
			if (observed === "matches") result.target = cmd.checkpoint.target!;
			cmd.diagnosis = result;
			return {content:[{type:"text",text:JSON.stringify(result)}],details:result};
		},
	});
	let recoveryAction: string | undefined;
	if (config.recovery) pi.registerTool({
		name: "recover_attempt", label: "Recover assigned Trackr attempt", loadMode: "essential",
		description: "Inspect the assigned incident, request one guarded queue reconciliation, or verify its durable result. Never selects a different target. A request is not evidence of settlement.",
		parameters: z.object({action:z.enum(["inspect","reconcile","verify"])}).strict(),
		async execute(_call, {action}, signal, _update, ctx) {
			const cmd = active;
			if (!ctx.hasUI || !cmd?.started || cmd.mode !== "recovery" || !ownsCurrentPrompt(ctx,cmd) ||
				ctx.sessionManager.getSessionId() !== cmd.sessionId || !refreshPause(cmd) || holdDesired ||
				agentPauseGate.paused || !cmd.occupancyId || failed || stopping || disposed ||
				recoveryBusy || recoverySequence >= 6) throw new Error("Recovery command not available or budget spent.");
			recoveryBusy = true;
			recoveryAction = action;
			const sequence = ++recoverySequence;
			try {
				publish(`recovery-${cmd.runId}.json`, {runId:cmd.runId, caseId:cmd.taskId, pid:process.pid, sessionId, sequence, action});
				const file = join(config.directory,`recovery-${cmd.runId}-${sequence}.reply`);
				const end = Date.now()+10000;
				while (!existsSync(file) && !signal?.aborted && active === cmd && !stopping && !disposed && Date.now()<end)
					await Bun.sleep(75);
				if (!existsSync(file)) throw new Error("No command-bound recovery readback; do not replay a mutation.");
				const result = JSON.parse(readFileSync(file,"utf8"));
				if (result.caseId !== cmd.taskId || result.sequence !== sequence) throw new Error("Recovery readback changed identity.");
				return {content:[{type:"text",text:JSON.stringify(result)}],details:result};
			} finally { recoveryBusy=false; recoveryAction=undefined; }
		},
	});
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
			throw new Error("OMP couldn't confirm that the configured todo list was saved.");
		return { ...todoGuard(snapshot), generationId: snapshot.generationId, sourceEntryId: snapshot.sourceEntryId };
	};
	const checkedTodo = async (ctx: ExtensionContext, command: ActiveCommand) => {
		if (!ctx.todos) throw new Error("Running this plan requires an OMP session with native todo support.");
		const snapshot = await ctx.todos.snapshot();
		if (!command.todoGuard || !sameTodoGuard(snapshot, command.todoGuard))
			throw new Error("The OMP todo plan changed outside this run. Trackr can't merge those changes automatically.");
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
		if (!ctx.todos || !ctx.isIdle()) throw new Error("Updating the plan requires an idle OMP session with native todo support.");
		const request = command.todoPending;
		const guard = command.todoGuard;
		if (!request || !guard) throw new Error("No verified todo change is ready to apply.");
		// Snapshot selection can await native I/O across a lease expiry.
		if (!refreshPause(command)) throw new Error("The run's authorization expired before OMP could update the todo list. No changes were applied.");
		const receipt = await ctx.todos.apply(request);
		if (receipt.requestId !== request.requestId || !["applied", "replayed", "rejected", "uncertain"].includes(receipt.outcome))
			throw new Error("The OMP response doesn't confirm the requested todo change.");
		if (receipt.outcome === "uncertain") throw new Error(`OMP couldn't confirm whether todo change ${request.requestId} took effect. Trackr stopped without sending a replacement request.`);
		if (receipt.outcome === "rejected") {
			const error = new Error(`OMP rejected the todo change: ${receipt.reason ?? "unknown reason"}`);
			fail(error);
			throw error;
		}
		const proof = todoProof(receipt.snapshot);
		if (proof.sourceInstanceId !== guard.sourceInstanceId || proof.sessionId !== guard.sessionId ||
			proof.branchId !== guard.branchId || receipt.acceptedSourceEntryId !== proof.sourceEntryId)
			throw new Error("The OMP response no longer matches the original accepted todo change.");
		command.todoGuard = proof;
		await todos.sync(ctx);
		if (todos.failure) throw new Error(todos.failure);
		command.todoPending = undefined;
		return proof;
	};
	const finishTodo = async (ctx: ExtensionContext, command: ActiveCommand) => {
		if (!command.todoCompletion || !command.todoPending)
			throw new Error("The agent didn't explicitly request todo setup or completion.");
		await applyTodo(ctx, command);
		const snapshot = await checkedTodo(ctx, command);
		if (command.mode === "todo_item" && ((command.todoItem.execution !== null && !command.todoChildVerified) ||
			snapshot.phases.flatMap(phase => phase.tasks).find(item => item.content === command.todoItem.content)?.status !== "completed"))
			throw new Error("Trackr couldn't verify that the assigned root agent or specialist completed this todo item.");
		publishCompletion(command, { ...command.todoCompletion, todoProof: todoProof(snapshot),
			todoChildVerified: command.todoChildVerified ?? false });
		releaseHold(command);
		active = undefined;
	};
	if (!config.recovery) pi.registerTool({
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
	if (!config.recovery) pi.registerTool({
		name: "transition_todo_item", label: "Update Configured Todo Status",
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
		if (pending?.mode === "diagnostic" || pending?.mode === "reconcile" || activityScopes.get(config.directory)?.restrictedMode())
			return {block:true, reason:"Checkpoint reconciliation and report-only correction cannot spawn a child."};
		if (active?.started && active.mode === "task" && active.goalReportRequired) {
			active.writeWitness = undefined;
			publishEffect(active, {class:"unknown_dispatch"});
		}
		if (config.recovery) return {block:true, reason:"The recovery seat has no delegation authority."};
		const observed = activityScope(ctx);
		if (observed) observed.toolSeen = true; // A native spawn admission can escape the turn.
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
			event.invocationKind !== "task" || !event.spawnKey || !child || !dispatch?.claimed.has(child.name) || dispatch.spawning.has(child.name))
			return { block: true, reason: "This native spawn is not an unstarted exact assignment in the active Trackr run." };
		dispatch.spawning.set(child.name, event.spawnKey);
	});
	const privateBridgePath = join(config.directory, "bridge.ts");
	const nativeRoster = (name: string): NativeRoster => {
		let active: boolean | null = null;
		// Unavailable metadata is unknown, not a negative permission decision.
		try { active = pi.getActiveTools().includes(name); } catch { /* unavailable */ }
		try {
			const matches = pi.getAllTools().filter(tool => tool.name === name);
			const source = matches.length === 1 ? matches[0].sourceInfo : undefined;
			return { active, registered: matches.length > 0,
				builtin: active === true && source?.source === "builtin" && source.path === `<builtin:${name}>`,
				privateTool: active === true && source?.path === privateBridgePath };
		} catch { return { active, registered: null, builtin: false, privateTool: false }; }
	};
	// Only OMP can continue the current conversation before it settles. Never
	// dispatch a second prompt or infer the outcome from terminal prose.
	pi.on("session_stop", async (event, ctx) => {
		const command = active;
		const work = event.outstandingWork;
		const last = event.last_assistant_message ?? event.messages.findLast(message => message.role === "assistant");
		if (!command?.started || !command.goalReportRequired || event.session_id !== sessionId || last?.role !== "assistant" ||
			!work || work.pendingAsync || work.pendingMessages) return;
		const scope = activityScopes.get(config.directory);
		if (!scope || scope.runId !== command.runId) return;
		const sequence = scope.sequence;
		const ready = () => {
			if (active !== command || command.goalReport || command.reportCorrection || event.signal.aborted || ctx.hasPendingMessages() ||
				scope !== activityScopes.get(config.directory) || scope.sequence !== sequence) return false;
			const model = ctx.model;
			if (last.stopReason === "error" && (!model || model.provider !== last.provider || model.api !== last.api || model.id !== last.model)) return false;
			for (const session of scope.sessions) {
				if (session.model || session.tools.size || (last.stopReason === "error" && session !== sessionActivity)) return false;
			}
			const jobs = ctx.getAsyncJobSnapshot();
			if (!jobs || jobs.running.length || jobs.delivery.delivering || jobs.delivery.pendingJobIds.length ||
				!nativeRoster("submit_goal_outcome").privateTool) return false;
			try { return goalOwner(ctx, event.signal) === command; } catch { return false; }
		};
		if (last.stopReason === "error") {
			// Native transport recovery has already declined this call. An empty
			// handshake error permits no inference about previous tool effects.
			// Keep only the first three 15s waits: the next native backoff (30s)
			// would exceed the handler deadline. Leave room under OMP's 8-turn cap.
			if ((command.mode !== "task" && command.mode !== "diagnostic") || (command.tlsContinuations ?? 0) >= 3 ||
				last.provider !== "openai-codex" || last.api !== "openai-codex-responses" || last.errorMessage !== tlsHandshakeFailure ||
				(last.errorId !== undefined && last.errorId !== 0) ||
				(last.errorClassificationMessage !== undefined && last.errorClassificationMessage !== tlsHandshakeFailure) ||
				last.errorStatus !== undefined || last.responseId || last.content.some(block => block.type !== "text" || block.text.trim())) return;
			if (!ready()) return;
			try { await scheduler.wait(15_000, { signal: event.signal }); }
			catch (error) { if (event.signal.aborted) return; throw error; }
			if (!ready()) return;
			command.tlsContinuations = (command.tlsContinuations ?? 0) + 1;
			return { continue: true, additionalContext:
				"An empty provider response ended in a TLS handshake error. Continue this conversation, not the task from scratch. " +
				"Review existing evidence and tool results first. Never repeat a tool call or side effect. If uncertain, report that uncertainty and set replay_safe false. " +
				(command.mode === "diagnostic" ? (command.diagnosis ? "Use the existing checkpoint readback; do not inspect again. " :
					"Only inspect_attempt_checkpoint and reporting are permitted. ") : "") +
				`Before finishing call submit_goal_outcome for this same attempt_id ${command.attemptId}.` };
		}
		if (last.stopReason !== "stop" || work.todos.some(todo => !todo.blocker) ||
			work.todoReminder.awaitingProgress || work.todoReminder.exhausted ||
			(command.mode === "diagnostic" && !command.diagnosis) ||
			(command.mode === "subagents" && configuredGate(command, "submit_goal_outcome").trackr_gate === "blocked") ||
			!ready()) return;
		command.reportCorrection = `Report only: no outcome was accepted for the current attempt_id ${command.attemptId}. ` +
			"Call only submit_goal_outcome with that exact attempt_id, the actual outcome, reason, concrete evidence and replay_safe. " +
			"Use only evidence already obtained. Do not repeat any work, inspect, delegate or ask. Never claim unverified success or replay safety. " +
			(command.mode === "diagnostic" ? "Omit private paths and digests. " : "") +
			"Then finish with the actual result.";
		return { continue: true, additionalContext: command.reportCorrection };
	});
	const roleGate = (command: ActiveCommand, name: string, roster: NativeRoster): RoleGate => {
		if (name === accessProbe) {
			if (command.mode === "subagents" && !roster.privateTool)
				return blocked("Cannot verify the private Trackr inspection tool in this configured root.");
			return conditional("Only a read-only query by the current goal-report owner on its live lease.");
		}
		if (command.mode === "subagents") {
			const gate = configuredGate(command, name);
			if (gate.trackr_gate !== "blocked" && (name === "task" || name === "wait") && !roster.builtin)
				return blocked(`The owning session cannot verify the genuine, enabled OMP ${name} tool.`);
			return gate;
		}
		if (name === "ask") return command.allowHumanInput
			? conditional("Human input also depends on the current presence and native interaction policies.")
			: blocked("This unattended attempt does not allow human input.");
		if (name === "submit_goal_outcome") return conditional("The report must match this attempt and pass outcome validation.");
		if (["initialize_todo_list", "transition_todo_item", "submit_task_list", "submit_loop_status", "recover_attempt", "inspect_attempt_checkpoint"].includes(name))
			return blocked("This tool belongs to another Trackr execution mode.");
		return { trackr_gate: "no_role_restriction", reason: "No Trackr root role restriction; native tool, approval and target checks still apply." };
	};
	const inspectTarget = async (ctx: ExtensionContext, tool: string, path: string, roster: NativeRoster) => {
		const unknown = (target_reason: string) => ({ target_permission: "unknown" as const, target_reason });
		if (!fileTool(tool))
			return unknown("Native path approval inspection supports only builtin read, write and edit.");
		if (!roster.builtin) return unknown("Cannot verify a unique active native builtin for this tool.");
		try {
			if (typeof ctx.inspectFileApproval !== "function") return unknown("This OMP host does not expose file approval inspection.");
			const decision = await ctx.inspectFileApproval(tool, path);
			if (decision && ["allow", "prompt", "deny", "unknown"].includes(decision.policy) &&
				typeof decision.reason === "string" && decision.reason.trim())
				return { target_permission: decision.policy, target_reason: decision.reason };
		} catch { /* The native authority is unavailable. Never infer policy from the role or filesystem. */ }
		return unknown("No valid approval decision is available from the native OMP host.");
	};
	if (!config.recovery) pi.registerTool({
		name: accessProbe, label: "Inspect Tool Access", loadMode: "essential", approval: "read",
		description: "Read this managed session's native OMP policy for builtin read/write/edit and one exact local path. No file access, permission change or user question. target_permission: allow, prompt (approval required), deny, or unknown; target_reason explains the decision. Check trackr_gate separately. Only goal-report roots may omit path to inspect the tool roster and role.",
		parameters: z.object({ tool: z.string().regex(toolIdentifier), path: z.string().optional() }).strict(),
		async execute(_call, params: { tool: string; path?: string }, signal, _update, ctx) {
			const command = await inspectionOwner(ctx, params, signal);
			if (!record(params) || !onlyKeys(params, ["tool", "path"]) || typeof params.tool !== "string" || !toolIdentifier.test(params.tool))
				throw new Error("Supply one exact tool identifier and optionally its exact local path.");
			const { tool, path } = params;
			let roster = nativeRoster(tool);
			let target: { target_permission: string; path?: string; target_reason?: string } = { target_permission: "unknown" };
			if (path !== undefined) {
				if (typeof path !== "string" || !path.trim() || path.includes("\0")) throw new Error("Supply a nonempty local path without NUL.");
				const policy = await inspectTarget(ctx, tool, path, roster);
				// A native lookup can cross a lease/turn or roster change; it confers no continuing authority.
				if (await inspectionOwner(ctx, params, signal) !== command) throw new Error("The owning attempt changed during inspection.");
				const current = nativeRoster(tool);
				target = roster.builtin && !current.builtin
					? { path, target_permission: "unknown", target_reason: "The active native builtin changed during inspection." }
					: { path, ...policy };
				roster = current;
			}
			const gate = ctx.hasUI ? roleGate(command, tool, roster) : { trackr_gate: "no_role_restriction",
				reason: "No Trackr file-tool restriction within the child's assignment; the child's native roster and approval apply." };
			const details = { tool, registered: roster.registered, active: roster.active, ...gate, ...target,
				...(ctx.hasUI && tool === "submit_goal_outcome" && path === undefined ? { attempt_id: command.attemptId } : {}) };
			return { content: [{ type: "text", text: JSON.stringify(details) }], details };
		},
	});
	pi.on("tool_call", async (event, ctx) => {
		const restricted = pending?.mode === "diagnostic" || pending?.mode === "reconcile" ? pending.mode :
			activityScopes.get(config.directory)?.restrictedMode();
		if (restricted) {
			try {
				const command = goalOwner(ctx);
				if (event.toolName === "submit_goal_outcome" && nativeRoster(event.toolName).privateTool) return;
				if (restricted === "report" || command.goalReport)
					return { block: true, reason: "Only submit_goal_outcome is permitted during final reporting." };
				if (restricted === "diagnostic") {
					if (event.toolName === "inspect_attempt_checkpoint" && nativeRoster(event.toolName).privateTool) return;
					return { block: true, reason: "This read-only diagnostic permits only the original checkpoint inspection and a goal report." };
				}
				// The native inspector authenticates the exact local-file parser and active
				// wrapper, excluding missing/fuzzy paths, aliases, devices and exec-tier
				// members. It does not grant approval or replace the tool's own checks.
				const input: unknown = event.input;
				if (event.toolName === "read" && nativeRoster("read").builtin && record(input) && onlyKeys(input, ["path", "i"]) &&
					(input.i === undefined || typeof input.i === "string") &&
					typeof input.path === "string" && input.path && input.path.trim() === input.path &&
					!/(?:^www\.|^\/\/|[:;,?\\\p{Cc}])/iu.test(input.path) &&
					ctx.inspectFileApproval?.("read", input.path)?.policy === "allow") return;
				return { block: true, reason: "Read-only reconciliation permits only one exact natively allowed local file per read, and submit_goal_outcome." };
			} catch (error) { return { block: true, reason: error instanceof Error ? error.message : String(error) }; }
		}
		if (config.recovery && (!ctx.hasUI || active?.mode !== "recovery" || event.toolName !== "recover_attempt"))
			return {block:true, reason:"Only the incident-scoped recovery tool is available in this seat."};
		const observed = activityScope(ctx);
		if (observed) observed.toolSeen = true; // Other extension hooks may have effects even for a read-only tool.
		const command = active;
		if (ctx.hasUI && command?.goalReport && event.toolName !== "submit_goal_outcome")
			return { block: true, reason: "The goal report is final for this attempt. Finish the turn without further work." };
		if (ctx.hasUI && command?.started && command.mode === "task" && command.goalReportRequired &&
			event.toolName !== "submit_goal_outcome" && event.toolName !== accessProbe) {
			const prior = command.effect;
			command.writeWitness = undefined;
			// Commit uncertainty before admission; a crash, failed tool or unobserved
			// response cannot leave an earlier positive checkpoint replayable.
			publishEffect(command, {class:"unknown_dispatch"});
			const input: unknown = event.input;
			if (!prior && event.toolName === "write" && nativeRoster("write").builtin &&
				record(input) && safeTarget(input.path) && typeof input.content === "string" &&
				Buffer.byteLength(input.content) <= 1048576 && ownsCurrentPrompt(ctx,command)) {
				if (ctx.inspectFileApproval?.("write", input.path)?.policy === "deny") {
					publishEffect(command,{class:"confirmed_failure"});
					return {block:true,reason:"Native policy explicitly denies the requested file write."};
				}
				const point: Checkpoint = {class:"committed_action", target:input.path,
					sha256:createHash("sha256").update(input.content).digest("hex")};
				point.changed = compareFile(ctx,point) === "differs";
				command.writeWitness = {call:event.toolCallId, point};
			}
		}
		if (event.toolName === accessProbe) {
			try {
				await inspectionOwner(ctx, event.input);
				return;
			} catch (error) { return { block: true, reason: error instanceof Error ? error.message : String(error) }; }
		}
		if (ctx.hasUI && command?.mode === "subagents") {
			try {
				if (!command.started || ctx.sessionManager.getSessionId() !== sessionId || failed || stopping || holdDesired || agentPauseGate.paused)
					throw new Error("Configured child dispatch is not active or is paused.");
				const gate = roleGate(command, event.toolName, nativeRoster(event.toolName));
				if (gate.trackr_gate === "blocked") throw new Error(gate.reason);
				if (event.toolName === "submit_goal_outcome") return;
				if (event.toolName === "wait" && command.childDispatch && record(event.input) && !Object.keys(event.input).length) {
					command.childDispatch.waits.add(event.toolCallId);
					return;
				}
				if (event.toolName !== "task") throw new Error("Use the native task tool or wait for admitted children.");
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
		const witness = command?.writeWitness;
		if (command && witness && event.toolCallId === witness.call) {
			command.writeWitness = undefined;
			if (ctx.hasUI && !failed && !stopping && command.started && event.toolName === "write" &&
				event.isError === false && ownsCurrentPrompt(ctx,command) && fileMatches(ctx,witness.point))
				publishEffect(command,witness.point);
		}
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
	if (!config.recovery) pi.registerTool({
		name: "submit_goal_outcome",
		loadMode: "essential",
		label: "Submit Goal Outcome",
		description: 'Submit the verified outcome for the active Trackr attempt as its owning root. If unsure, retrieve attempt_id from inspect_tool_access({tool:"submit_goal_outcome"}) or, for read-only diagnostics, inspect_attempt_checkpoint. Never use a previous ID.',
		parameters: z.object({ attempt_id: z.string().min(1), outcome: z.enum(["succeeded", "partial", "failed", "needs_input"]),
			reason: z.string(), evidence: z.string(), replay_safe: z.boolean() }).strict(),
		async execute(_toolCallId, params: GoalReport & { attempt_id: string }, signal, _onUpdate, ctx) {
			const command = goalOwner(ctx, signal);
			if (!params || params.attempt_id !== command.attemptId)
				throw new Error(`Wrong attempt_id. Submit only for the current attempt_id ${command.attemptId}; do not repeat any work.`);
			if (command.mode === "subagents") {
				const gate = configuredGate(command, "submit_goal_outcome");
				if (gate.trackr_gate === "blocked") throw new Error(gate.reason);
			}
			if (!onlyKeys(params, ["attempt_id", "outcome", "reason", "evidence", "replay_safe"]) ||
				!["succeeded", "partial", "failed", "needs_input"].includes(params.outcome) ||
				typeof params.replay_safe !== "boolean" || typeof params.reason !== "string" || typeof params.evidence !== "string")
				throw new Error("Invalid goal report fields.");
			const report: GoalReport = { outcome: params.outcome, reason: params.reason.trim(),
				evidence: params.evidence.trim(), replay_safe: params.replay_safe };
			if (!report.reason || Buffer.byteLength(report.reason) > 500 || !report.evidence || Buffer.byteLength(report.evidence) > 5000)
				throw new Error("Reason and evidence must be nonblank and within 500 and 5000 UTF-8 bytes respectively.");
			if (command.mode === "reconcile" && report.replay_safe)
				throw new Error("Read-only reconciliation never authorizes replay. Set replay_safe false.");
			if (command.mode === "diagnostic") {
				const seen = command.diagnosis;
				if ([command.checkpoint.target,command.checkpoint.sha256].some(secret => secret &&
					(report.reason.includes(secret) || report.evidence.includes(secret))))
					throw new Error("Omit private checkpoint locators and digests from public goal evidence.");
				if (!seen || (report.outcome === "succeeded" && seen.observed !== "matches") ||
					(seen.classification === "confirmed_failure" && report.outcome !== "needs_input") ||
					(report.replay_safe && seen.classification !== "pre_send") ||
					(seen.observed === "matches" && !fileMatches(ctx,command.checkpoint)))
					throw new Error("This report is not supported by the original effect readback. A committed operation is never replay-safe.");
			}
			const previous = command.goalReport;
			if (previous && (previous.outcome !== report.outcome || previous.reason !== report.reason ||
				previous.evidence !== report.evidence || previous.replay_safe !== report.replay_safe))
				throw new Error("A different goal report was already accepted for this attempt.");
			command.goalReport ??= report;
			// OMP schedules incomplete-todo continuations while `todo` is active.
			// After acceptance no tool can resolve them. Leave the list untouched.
			if (!previous && (command.mode === "task" || command.mode === "subagents")) {
				const tools = pi.getActiveTools();
				if (tools.includes("todo")) {
					command.restoreTools = tools;
					await pi.setActiveTools(tools.filter(name => name !== "todo"));
				}
			}
			return { content: [{ type: "text", text: "Goal report accepted. Finish the turn." }], details: { accepted: true } };
		},
	});
	if (!config.recovery) pi.registerTool({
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
	if (!config.recovery) pi.registerTool({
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
    pi.on("before_provider_request", (event, ctx) => {
		try { observeModel(ctx); } catch (error) { fail(error); return; }
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity) return;
		const worker = ctx.hasUI && active?.mode === "task" && active.goalReportRequired ? active : undefined;
		if (worker) {
			worker.providerCalls = (worker.providerCalls ?? 0) + 1;
			if (worker.providerCalls > 1 && !worker.effect) writeEffect(worker,{class:"unknown_dispatch"});
		}
        if (!sessionActivity.model) {
            sessionActivity.model = true;
            scope.changed("model_started");
        }
        const activity = sessionActivity;
        if (ctx.model?.provider !== "openai-codex" || ctx.model.api !== "openai-codex-responses" || !record(event.payload) ||
            Object.getOwnPropertyDescriptor(event.payload, Symbol.for("trackr.codex.primary/1"))?.value !== true) return;
        const validSession = () => scope === activityScopes.get(config.directory) && scope.sessions.has(activity) &&
            activity.model && !disposed && (ctx.hasUI ? active?.runId === scope.runId && ctx.sessionManager.getSessionId() === sessionId :
                inheritedScope === scope && !!activity.child && activity.child.session === ctx.sessionManager.getSessionId() &&
                ctx.agent?.kind === "sub" && activity.child.id === ctx.agent.id && activity.child.parent === ctx.agent.parentId);
        if (!validSession() || scope.retryState() === "gone") return;
        const owner = {
            state: () => validSession() && activity.retryOwner === owner ? scope.retryState() : "gone",
            waiting(value: boolean) {
                if (activity.retryOwner !== owner || !scope.sessions.has(activity)) return;
				// The pinned fresh-TLS transport invokes waiting(true) only for its
				// proven unsent payload or parked *unsent* retry. Never extrapolate
				// that proof to a previous model call, tool, child, or another run.
				// Clear before the transport is allowed to send again.
				if (worker && active === worker && worker.providerCalls === 1 && !worker.effect && !scope.toolSeen &&
					(!value || validSession())) writeEffect(worker,{class:value ? "pre_send" : "unknown_dispatch"});
                activity.retryWaiting = value;
                scope.changed(); // Counts only: a timer is not evidence of model or tool progress.
            },
        };
        activity.retryOwner = owner;
        activity.retryWaiting = false;
        Object.defineProperty(event.payload, Symbol.for("trackr.codex.tls-retry/1"), { value: owner, configurable: true });
    });
    const modelSettled = (ctx: ExtensionContext) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity?.model) return;
        sessionActivity.retryOwner = undefined;
        sessionActivity.retryWaiting = false;
        sessionActivity.model = false;
        scope.changed("model_finished");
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
        if (!sessionActivity.tools.has(event.toolCallId)) {
            sessionActivity.tools.add(event.toolCallId);
            scope.changed("tool_started");
        }
    });
    pi.on("tool_execution_end", (event, ctx) => {
        const scope = activityScope(ctx);
        if (!scope || !sessionActivity?.tools.delete(event.toolCallId)) return;
        scope.changed("tool_finished");
    });
	pi.on("session_start", async (_event, ctx) => {
		if (!ctx.hasUI) {
			const scope = activityScope(ctx);
			const agent = ctx.agent;
			// Only the native session_start of a fresh, same-run child factory can bind it, never a tool caller.
			if (scope && scope === inheritedScope && sessionActivity && agent?.kind === "sub" && agent.depth > 0 && agent.parentId &&
				(agent.parentId === scope.rootAgentId || [...scope.sessions].some(s => s.child?.id === agent.parentId)))
				sessionActivity.child = { session: ctx.sessionManager.getSessionId(), id: agent.id, parent: agent.parentId };
		}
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
			// Every pinned provider boundary, including the private recovery
			// occupancy, must authenticate its own owner's current policy.
			// A private display request must not bypass the tool_call admission policy.
			// Configured TODO ownership needs an async native-plan proof; a synchronous
			// sample cannot establish it. Keep loaded spans, omit separate disk reads.
			const allowSourceRead = () => {
				if (config.recovery || failed || stopping || disposed || pending || holdDesired ||
					quotaPaused || dispatchPaused || agentPauseGate.paused || !ctx.hasUI ||
					ctx.agent?.kind === "sub" || ctx.sessionManager.getSessionId() !== sessionId ||
					!nativeRoster("read").builtin) return false;
				if (!active) return true;
				try {
					const command = liveInspectionRoot(ctx);
					return command.mode === "task" || command.mode === "list" || command.mode === "loop";
				} catch { return false; }
			};
			// A verified tip edit creates one sibling, not an append. Advance only the
			// journal witness for that exact replacement; unrelated forks still fail.
			const beginTipEdit = () => {
				if (!modelJournal || active || pending || stopping || failed || disposed) throw new Error("unavailable");
				observeModel(ctx);
				const journal = modelJournal;
				const tip = ctx.sessionManager.getBranch().at(-1);
				if (!tip || tip.type !== "message" || tip.id !== journal.tail) throw new Error("conflict");
				return (removed: boolean) => {
					const branch = ctx.sessionManager.getBranch();
					const next = branch.at(-1);
					if (journal !== modelJournal || journal.tail !== tip.id || branch.length !== journal.length ||
						ctx.sessionManager.getSessionId() !== sessionId || ctx.sessionManager.getSessionFile() !== journal.file ||
						!next || next.id === tip.id || next.parentId !== tip.parentId ||
						(removed ? next.type !== "custom" || next.customType !== "trackr_context_tip_removed" :
							next.type !== "message" || next.message.role !== "user")) throw new Error("unknown");
					journal.tail = next.id;
					if (branch.length === 1) journal.head = next.id;
				};
			};
			try { closeContext = installContext(config, host, () => !failed && !stopping && !disposed ? questions.currentIdentity(ctx) : undefined, allowSourceRead, beginTipEdit); } catch { /* unavailable */ }
			if (!identity) throw new Error("This managed root session has no active registration for Trackr questions.");
			if (config.backendPid && config.backendStartTicks) {
				try { listener = watchListener(config.directory, (req, peer) => watchRequest(ctx, req, peer)); }
				catch { /* Omit the optional capability; ordinary dispatch remains unaffected. */ }
			}
			if (!config.recovery && host?.installMcpConnect && host.connectAlma && host.available()) {
				const version = "trackr.mcp-connect/1", socket = join(config.directory, "mcp-connect.sock");
				let grant: {cap:string; until:number; command:ActiveCommand|undefined; instance:string} | undefined;
				let busy = false;
				const permitted = () => {
					if (disposed || stopping || failed || pending || holdDesired || agentPauseGate.paused || !ctx.hasUI ||
						ctx.agent?.kind === "sub" || ctx.sessionManager.getSessionId() !== sessionId || !questions.currentIdentity(ctx)) return false;
					try { if (!config.backendPid || ticks(config.backendPid)!==config.backendStartTicks) return false; } catch { return false; }
					if (!active) return true;
					try { const c = liveInspectionRoot(ctx); return c.mode === "task" || c.mode === "list" || c.mode === "loop" ||
						(c.mode === "todo_item" && c.todoStartConfirmed === true && c.todoItem.execution === null); } catch { return false; }
				};
				const descendant = (pid:number) => {
					for (let i=0; i<128 && pid>1; ++i) {
						if (pid===process.pid) return true;
						const stat=readFileSync(`/proc/${pid}/stat`,"utf8"), fields=stat.slice(stat.lastIndexOf(")")+2).split(" ");
						if (fields[0]==="Z" || fields[0]==="X") return false;
						pid=Number(fields[1]);
					}
					return false;
				};
				connector = watchListener(config.directory, async (req,peer) => {
					const reject = (error:string) => ({provider:"alma",ok:false,error});
					if (!onlyKeys(req,["v","nonce","provider","cap"]) || typeof req.nonce !== "string" || !/^[0-9a-f]{32}$/.test(req.nonce) ||
						req.provider !== "alma" || !grant || grant.cap !== req.cap || busy) return reject("No matching native shell grant.");
					const proof=grant; grant=undefined;
					const current=()=>{ try { return performance.now()<proof.until && active===proof.command && permitted() &&
						questions.currentIdentity(ctx)?.instance_id===proof.instance && descendant(peer); } catch { return false; } };
					if (!current()) return reject("The calling role or root is no longer eligible.");
					if (!config.alma) return reject("ALMA is not approved for this workspace.");
					busy=true;
					try {
						await host.connectAlma!(config.alma,current);
						return current() ? {provider:"alma",ok:true,tool:"translate_latex"} : reject("Calling authority changed.");
					} catch { return reject("The approved ALMA installation did not complete a verified call through this session."); }
					finally { busy=false; }
				},"mcp-connect.sock",version);
				if (connector) host.installMcpConnect(() => {
					if (!permitted() || busy) return;
					const instance=questions.currentIdentity(ctx)?.instance_id;
					if (!instance) return;
					grant={cap:randomBytes(32).toString("hex"),until:performance.now()+30000,command:active,instance};
					return {TRACKR_MCP_SOCKET:socket,TRACKR_MCP_ROOT_PID:String(process.pid),
						TRACKR_MCP_ROOT_START_TICKS:ticks(process.pid),TRACKR_MCP_CAP:grant.cap};
				},permitted);
			}
			selectedModel = modelSelector(ctx);
			if (typeof ctx.sessionManager.getBranch === "function" && typeof ctx.sessionManager.getSessionFile === "function") {
				const history = ctx.sessionManager.getBranch();
				modelJournal = { file: identity.session_file, length: history.length, head: history[0]?.id, tail: history.at(-1)?.id };
			}
			publish("ready.json", {
				sessionId, questionInstanceId: identity.instance_id, sessionFile: identity.session_file,
				pid: process.pid, model: selectedModel, modelSequence, pauseSupported: true, reconcileReadOnly: true,
				...(listener ? { watchCapability: watchVersion } : {}),
				...(closeContext ? {contextCapability:"trackr.context/1"} : {}),
				...(closeContext?.owner ? {ownerContextCapability:"trackr.owner/1"} : {}),
				...(closeContext?.owner ? {tipEditCapability:"trackr.journal-tip/1"} : {}),
				...(closeContext?.reconnect ? {contextReconnectCapability:"trackr.context-reconnect/1",contextEnrollmentId:identity.instance_id} : {}),
				...(closeContext?.requestInputs ? {requestInputsCapability:"trackr.request-input/1"} : {}),
				modelSwitchSupported: modelSwitchSupported(ctx),
			});
			questionInstanceId = identity.instance_id;
			void closeContext?.enroll();
		} catch (error) { fail(error); }
		timer = ctx.setInterval(async () => {
			if (stopping || polling) return;
			polling = true;
			try {
				listener?.poll();
				connector?.poll();
				let backendGone = false;
				if (config.recovery && config.backendPid && config.backendStartTicks) {
					try { backendGone = ticks(config.backendPid) !== config.backendStartTicks; }
					catch (e) { backendGone = (e as NodeJS.ErrnoException).code === "ENOENT"; }
				}
				if (backendGone || existsSync(join(config.directory, "stop"))) {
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
						throw new Error("Trackr couldn't renew the root registration because the OMP session, process, or journal changed.");
					publish("ready.json", { ...ready, questionInstanceId: identity.instance_id });
					questionInstanceId = identity.instance_id;
					void closeContext?.enroll();
				} else if (identity?.session_id === sessionId && contextHeartbeatMissing) {
					// The replacement socket may have appeared while currentIdentity()
					// was unavailable. Retry the proof on recovery of the same lease.
					void closeContext?.enroll();
				}
				contextHeartbeatMissing = !identity;
				if (!active && !pending) {
					const candidate = readCommand();
					if (candidate && !dispatchedRuns.has(candidate.runId)) pending = candidate;
				}
				observeModel(ctx);
				await refreshModel(ctx);
				const command = active ?? pending ?? readCommand();
				if (!command || (!active && dispatchedRuns.has(command.runId))) {
					pending = undefined;
					releaseHold();
					if (retired && existsSync(join(config.directory, "pause.json"))) publishPauseStatus(retired.command);
					return;
				}
				if (!active) pending = command;
				if (command.sessionId !== sessionId || command.pid !== process.pid ||
					ctx.sessionManager.getSessionId() !== sessionId) {
					throw new Error("Managed task command belongs to a different OMP session or process.");
				}
				if (!active && command.model !== (ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null)) {
					throw new Error("The OMP model changed before the task started. Restore the selected model and retry.");
				}
				// Use OMP's native capability metadata before its provider boundary can omit images.
				if (!active && command.images.length && !ctx.model?.input.includes("image")) {
					if (command.mode === "task" && command.goalReportRequired && command.runtimeId && command.occupancyId && refreshPause(command) &&
						!holdDesired && !agentPauseGate.paused) { refuseBeforePrompt(command); return; }
					throw new Error("The selected OMP model doesn't accept images. The task attachments were kept but not sent. Choose a model that accepts images, then retry the task manually.");
				}
				if (!active && Date.now() >= command.expiresAt) {
					throw new Error("The task request expired before OMP accepted it. Retry the task.");
				}
				const liveLease = refreshPause(command);
				if (active?.mode === "subagents" && active.childDispatch?.detached.size) {
					const dispatch = active.childDispatch;
					const jobs = ctx.getAsyncJobSnapshot();
					if (!jobs) throw new Error("OMP couldn't report the status of background jobs. Trackr won't retry them.");
					for (const job of jobs.recent) observeJob(dispatch, job.id, job.agentId, job.type, job.status);
					if (dispatch.terminal && ctx.isIdle() && !ctx.hasPendingMessages() && !jobs.delivery.delivering &&
						!jobs.delivery.pendingJobIds.some(id => dispatch.detached.has(id)) &&
						!jobs.running.some(job => job.agentId && dispatch.detached.has(job.agentId))) {
						if (dispatch.confirmed.size !== active.agents.length)
							throw new Error("The subagents stopped, but OMP couldn't confirm every assignment was complete. Trackr won't retry them.");
						publishCompletion(active, { ...dispatch.terminal, configuredChildren: [...dispatch.confirmed.values()] });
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
				// A recovered backend cannot renew an orphaned command. Don't
				// accept a new managed prompt without its original live lease.
				if (command.runtimeId && command.attemptId && !liveLease) return;
				dispatchedRuns.add(command.runId);
				retired = undefined;
				resetChildEvidence();
				// OMP expands mentions before before_agent_start; this marker
				// survives expansion and excludes unrelated manual prompts.
				active = {
					...command, subtasks: [], promptObserved: false, started: false,
					marker: `[Trackr managed run ${command.runId} task ${command.taskId}]\n\n`,
				};
				beginActivity(active, ctx);
				if (active.mode === "diagnostic" || active.mode === "reconcile") {
					const previous = pi.getActiveTools();
					const required = active.mode === "diagnostic" ? diagnosticTools : reconcileTools;
					if (!required.every(name => name === "read" ? nativeRoster(name).builtin : nativeRoster(name).privateTool))
						throw new Error("Cannot verify the read-only reconciliation tools.");
					// Diagnostics use the builtin only for native file approval inspection;
					// the admission hook refuses every generic read in that mode.
					const allowed: string[] = [...required];
					if (active.mode === "diagnostic" && nativeRoster("read").builtin) allowed.push("read");
					active.restoreTools = previous;
					await pi.setActiveTools(allowed);
					if (pi.getActiveTools().some(name => !allowed.includes(name)) || !required.every(name => pi.getActiveTools().includes(name)))
						throw new Error("Cannot restrict this command to read-only reconciliation.");
				}
				if (active.goalReportRequired || active.mode === "subagents") {
					const claim = join(config.directory, `dispatch-${active.runId}.json`);
					writeFileSync(claim, JSON.stringify({taskId:active.taskId, sessionId, pid:process.pid}), {flag:"wx",mode:0o600});
				}
				if (active.mode === "subagents") {
					if (!nativeRoster("task").builtin)
						throw new Error("The built-in OMP task tool is missing or disabled in this session.");
					active.childDispatch = { claimed: new Set(), spawning: new Map(), calls: new Map(), confirmed: new Map(), detached: new Map(), waits: new Set() };
				}
				if (active.mode === "todo_setup") {
					if (!ctx.todos) throw new Error("Running this plan requires an OMP session with native todo support.");
					active.todoGuard = todoGuard(await ctx.todos.snapshot());
				}
				if (active.mode === "todo_item") {
					active.todoGuard = active.todoProof;
					const snapshot = await checkedTodo(ctx, active);
					const next = snapshot.phases.flatMap(phase => phase.tasks).find(item => item.status !== "completed");
					if (next?.content !== active.todoItem.content || !["pending", "in_progress"].includes(next.status))
						throw new Error("Todo items must start in order. You can't skip blocked or unfinished items.");
					stageTodo(active,{op:"start",task:active.todoItem.content});
					await applyTodo(ctx,active);
				}
				if (disposed) return;
				pending = undefined;
				// SDK delivery bypasses the composer and any Usage overlay without
				// dismissing UI, clearing a draft, or interrupting an active turn.
				// This API returns void; only agent_start can acknowledge acceptance.
				const text = active.marker + command.prompt;
				if (command.mode !== "diagnostic" && closeContext && host && typeof command.projectId === "string" && typeof command.agentId === "string" && typeof command.attemptId === "string") {
					// Carry provenance out of band on this exact submission, not via the marker.
					void host.send({runId:command.runId,projectId:command.projectId,taskId:command.taskId,agentId:command.agentId,attemptId:command.attemptId,
						ownerPublicPrompt:command.ownerPublicPrompt===true && command.mode==="task" && command.images.length===0,
						...(command.mode === "task" && typeof command.requestBodyStart === "number" && Number.isSafeInteger(command.requestBodyStart) &&
							command.requestBodyStart >= 0 && command.requestBodyStart < command.prompt.length ?
							{requestBodyStart:active.marker.length + command.requestBodyStart} : {}),
						disclosedPrompt:typeof command.disclosedPrompt === "string" ? command.disclosedPrompt : null},text,command.images).catch(fail);
				} else pi.sendUserMessage(command.images.length ? [{type:"text",text},...command.images] : text);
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
            sessionActivity.child = undefined;
            scope.changed();
        }
		if (!ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		if (active?.mode === "subagents" && !stopping && !failed)
			fail("The OMP bridge shut down before the subagents finished. Trackr won't retry their assignments.");
		disposed = true;
		closeContext?.();
		closeContext = undefined;
		listener?.close();
		listener = undefined;
		connector?.close();
		connector = undefined;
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
			activityScope(ctx)?.changed("started");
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
		try { observeModel(ctx); } catch (error) { fail(error); return; }
		if (!active?.started || failed || stopping || !ctx.hasUI || ctx.sessionManager.getSessionId() !== sessionId) return;
		// SDK continuation and async-work waits are not terminal completions.
		if (event.willContinue === true || ctx.hasPendingMessages()) {
			const scope = activityScopes.get(config.directory);
			if (scope?.runId === active.runId) scope.continuation = true;
			return;
		}
		const command = active;
		const message = event.messages.findLast((entry) => entry.role === "assistant");
		const content: { type: "text"; text: string }[] = [];
		let remaining = 64 * 1024;
		// Diagnostic transcript and file locators remain private. Only its
		// validated, explicitly submitted goal report crosses to public history.
		if (message && command.mode !== "diagnostic") for (const block of message.content) {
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
			if (command.restoreTools && (command.mode === "task" || command.mode === "subagents")) {
				// Never overwrite a concurrent roster change in a retained session.
				const current = pi.getActiveTools();
				const previous = command.restoreTools;
				if (current.length === previous.length - 1 && previous.every(name => name === "todo" || current.includes(name)))
					await pi.setActiveTools(previous);
				command.restoreTools = undefined;
			}
			const completion = {
			runId: command.runId, taskId: command.taskId, sessionId,
			projectId: command.projectId ?? null, runtimeId: command.runtimeId ?? null,
			occupancyId: command.occupancyId ?? null,
			attemptId: command.attemptId ?? null, goalReport: command.goalReport ?? null,
			effectCheckpoint: command.mode === "task" && command.goalReportRequired ?
				(command.effect ?? {class:"unknown_dispatch"}) : null,
			diagnostic: command.mode === "diagnostic" && command.diagnosis ? { originalAttempt:command.originalAttempt,
				matched:command.diagnosis.observed !== "unverified" && (command.diagnosis.observed !== "matches" || fileMatches(ctx,command.checkpoint)) } : null,
			pid: process.pid, terminal: true, subtasks: command.subtasks,
			taskList: command.taskList ?? null,
			loopStatus: command.loopStatus ?? null,
			todoProof: null, todoChildVerified: false,
			message: message ? { role: "assistant", provider: message.provider, model: message.model, stopReason: message.stopReason, content } : null,
			};
			if (command.mode !== "diagnostic" && closeContext && host && message?.stopReason === "stop" && content.length === 1 && command.projectId && command.agentId && command.attemptId) {
				const target = {runId:command.runId,projectId:command.projectId,taskId:command.taskId,agentId:command.agentId,attemptId:command.attemptId};
				command.discloseCompletion = receipt => {
					if (receipt === completion.message) host.publish(target,message,content);
				};
			}
			if (command.mode === "subagents") {
				const dispatch = command.childDispatch;
				if (!dispatch || dispatch.claimed.size !== command.agents.length ||
					dispatch.confirmed.size + [...dispatch.detached.values()].filter(p => !dispatch.confirmed.has(p.name)).length !== command.agents.length)
					throw new Error("The root agent finished, but OMP couldn't confirm that every configured subagent started. Trackr won't retry their assignments.");
				if (dispatch.detached.size) {
					dispatch.terminal = completion;
					return; // Native jobs can finish after the parent's scheduling turn.
				}
				publishCompletion(command, { ...completion, configuredChildren: [...dispatch.confirmed.values()] });
				releaseHold(command);
				active = undefined;
				return;
			}
			if (command.mode === "todo_setup" || command.mode === "todo_item") {
				if (!message || message.stopReason !== "stop" || ![command.model, ...(command.modelHistory ?? []),
					...Array.from(modelReceipts.values()).filter(receipt => receipt.outcome === "applied" &&
						receipt.runId === command.runId && receipt.taskId === command.taskId)
						.flatMap(receipt => [receipt.previousModel, receipt.model])].includes(`${message.provider}/${message.model}`))
					throw new Error("Trackr couldn't verify a successful final turn from the selected root model. It didn't apply the pending todo completion.");
				command.todoCompletion = completion;
				return;
			}
			if ((command.mode === "diagnostic" || command.mode === "reconcile") && command.restoreTools) {
				// Keep the admission hook closed until the tool roster is restored.
				const current = pi.getActiveTools();
				const required = command.mode === "diagnostic" ? diagnosticTools : reconcileTools;
				if (required.every(name => current.includes(name)) &&
					current.every(name => name === "read" || required.some(tool => name === tool)))
					await pi.setActiveTools(command.restoreTools);
			}
			publishCompletion(command, completion);
			releaseHold(command);
			active = undefined;
		} catch (error) { fail(error); }
	});
}
