import { randomUUID } from "node:crypto";
import type { ExtensionAPI, ExtensionContext, ExtensionAskDialogResult, ToolDefinition } from "@oh-my-pi/pi-coding-agent";
import type { TUI } from "@oh-my-pi/pi-tui";

type AskOption = { label: string; description?: string | null; preview?: string | null };
type AskQuestion = {
	id: string; question: string; options: AskOption[]; header?: string | null;
	multi: boolean; allow_custom_input: boolean; recommended?: number | null;
};
type AskResult = {
	id: string; selected_options: string[]; custom_input?: string | null;
	note?: string | null; timed_out?: boolean | null;
};
type QuestionAnswer =
	| { kind: "submit"; results: AskResult[] }
	| { kind: "chat" }
	| { kind: "prompt_user_to_complete_task"; outcome: "finished" | "cannot_complete"; response?: string }
	| { kind: "routing"; choice: string }
	| { kind: "manual"; output: unknown; error?: string };
type Question = {
	id: string; project_id: string | null; title: string; intent: string;
	source: { kind: "omp"; session_id: string; tool_call_id: string }
		| { kind: "prompt_user_to_complete_task"; task_id: string; attempt_id: string }
		| { kind: "recovery"; task_id: string; attempt_id: string; operation_id: string }
		| { kind: "routing"; decision_id: string }
		| { kind: "manual"; run_id: string; attempt_id: string };
	questions: AskQuestion[]; choices: { id: string; label: string }[];
	status: "pending" | "answered" | "cancelled"; answer: QuestionAnswer | null; error: string | null;
};
type UserPresence = "active" | "afk";
type QuestionOptions = {
	apiUrl: string; managed?: boolean; allowAsk?: () => boolean; canContinue?: () => boolean;
	enrollmentOnly?: boolean;
	// A private root with no admitted work is still a native interactive
	// terminal. Only its owning bridge can attest that going local is safe.
	managedWork?: () => boolean;
	isOpen?: () => Promise<boolean>;
};
type QuestionIdentity = Readonly<{
	session_id: string; instance_id: string; cwd: string; session_file: string | null;
}>;
type QuestionBridge = {
	readonly apiUrl: string;
	nativeOffline: (transportFailed?: boolean) => boolean;
	enroll: (ctx: ExtensionContext) => Promise<void>;
	refreshPolicy: () => Promise<void>;
	currentIdentity: (ctx: ExtensionContext) => QuestionIdentity | undefined;
};
type Registration = {
	ctx: ExtensionContext; session_id: string; instance_id: string; title: string; cwd: string; session_file: string | null;
	apiUrl: string; life: AbortController; enrolled: boolean; established: boolean; heartbeatAt: number; enrolling?: Promise<void>;
	dashboardOpen: boolean; synchronized: boolean; communicationFailed: boolean; presenceRevision: number; indicator?: string;
};
type NativeDetails = {
	chatRedirect?: boolean; options?: string[]; selectedOptions?: string[]; customInput?: string;
	note?: string; timedOut?: boolean; results?: (NativeDetails & { id: string })[];
};

export const unattended = "This is an unattended Trackr execution, not an interactive conversation. " +
	"Do not ask the user questions, request confirmation, or stop to wait for input. " +
	"Use the task instructions, repository conventions, available evidence, and conservative reasonable defaults. " +
	"Apply this same unattended contract to every child you dispatch. " +
	"Do not invent user answers or treat missing approval as authorization. " +
	"If essential information or authorization cannot be obtained without the user, report the concrete blocker in your final result instead of waiting.";

class TrackrInteractionDeniedError extends Error {
	readonly code = "HUMAN_INTERACTION_DENIED";
	constructor(reason: string) { super(reason); this.name = "HumanInteractionDeniedError"; }
}

function interactionDenied(error: unknown): boolean {
	return typeof error === "object" && error !== null &&
		"code" in error && error.code === "HUMAN_INTERACTION_DENIED";
}

// Lucide coffee/keyboard artwork (ISC, https://lucide.dev/license), rasterized
// from https://github.com/lucide-icons/lucide/tree/main/icons; labels stay native text.
// Copyright (c) 2026 Lucide Icons and Contributors
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
const presenceIcons = {
	coffee: "iVBORw0KGgoAAAANSUhEUgAAADAAAAAwEAYAAAAHkiXEAAAFZklEQVR42u2ba0xURxTHz1ke2pZVI7uwD7Gt1dZINQQ0rZTwodo2GgKEYEmkaauVZRvSmFogKiTaZKM8tDZFWiWKJsaWAlUWCGm1TfmAJkSwlKi1FbQI9y5wd6kvCuF1+sVLza7Xu7CX3VXn92WTmTOz58w/OzNnZhaAwXiaQaU75NS9WUJzQgLG0RiEHz4sllMTBkJfZqbxrq5U+1p9vb+2f+zhX+3NEpp7ejjOZhMEIvFTLPf39t5G+V/A/YCl6o1GvV6rRfTX9t5G5WsHnnaYAD6GCeBjFBcA30ELXOc4d8v9rb23CVS6Q+oCADCbcQvshsEHtoFdEAhgNvt7ewaDwWAwvIXbGSFn4SwDaRERWKIyTPxZXAxJ0EPn4+NpF2TAoF7v60BmjBswhEsGB2EpfkLNPT1QR10w2toKX2MAbLBab73geFlzpaYmsiqyCnFkZKrdywowOfAHAn4cX9TWRu1UBdvmz/f1uPgL+DlUYEJnJx6DXFTn5upH9aOhP5865XZ7OQM+3FZuj6qooIuwjs6mpfk6YH8HF8EIVBcX64d1CzXm7dsREREnJqTs5ROx+1ONrwN7XKDrEAypOTm22b037YcKCuTs5aegx+x0carIxRdwCdvHL4aEjF3FrKDx5cvxxYkkoo0b8TDa6ExmJpXRfsgPDpZqj7/Tb6qFKSmG9Yb1oUOnT7vUe+rgky6AVHxcKpfaXxkVhVcDwvH5+nr6ifJhkdHobIcfwT5c1dHxj3rgZuiNyEjnxZodxk0TY7WxOuzdtjZaOt5HXQkJaMLPwOK6C6KjkE0XFi+eGzd/nVCVmOhczwTwkEkhSmktVJaVSdkhh0P4bHKyczkTQCHIqtqjOnrypKRBGpSBOibGuZgJoBCzfwlYRocuX5Y0aKQ8WOK6RjABFALNaEbzIzYjPWCDftfFngmgEMNpY5cwJTJS0iAPz8AzNptzMRNAIRAm4sdXpadLGnwIS+DshQvOxUwAD+FNvEmwREdDPH4F0RkZUnb0Fq2gMKvVuZwJME14nucFISYGuhHhvbo6qYwY18JWjLh2rfcN3SbtBlcBFL8TftLor+yv7K8MCRn9i9bQmhUrsGEiUJWdng4Z+DFYtmyhIxJHETz0gp2IDqpq4O3s7JUrERFHR53N2FGETHzT5gv4FF4vKDDu11doO3fskDJjU5DSNMJx+KCw0LBP952mIy9PzpxNQR4izvHQrxqBPTk5Bkd4jabBaoV02OHOfSMTQI4m6IR59+5BECbCqe5uKIf3QWhtFXc1thO67zVDVqvUHC+HvACiA3HwEtwKCXGutifaE+2JarWmVlOrqb1719fj5S6OBkeDo2HOnGEYgYdeV+2DSuDu3DEe0G/VaufOfaDmSwAA+P8fBps98UN2DcDNeAL+5Xmp+uGmsSwMXbbMR+M4baabuSqNrAB0kM5Bd0uLVD0epzOU+ogM0E+ZbuaqNPK7oPvPLyQD2YUX4QeTSbwhmmmHPcXTzFVpZAUQ372Izy9cHK2nb6lw1izxas5fhVAqc1UaWQEm7zCT6RVsz8mRshPvRHEoIBjPNTdzf9vKBX1JCafuKxqYvXq1uFjPdEBi5spZ+hx9jthYPtZ2W9hUWgoZqmywnD9PR2A3PGcwuDR0M3NVmilnsPwsW5fwTVGR+Pxiph30GunwJs3bu9fYqP8jLGjnTm997ZQzYfHBEdyGVthTVOT1gVIaMXP9VXdFG5if7+2v9/gMhzfxJntLcjLcRDWkFheLrwC8HYjbAT8sc90283O9pD9KddTSQkQUFKQ713tMqEpKmnwFIF5Gd1ApxC5YIJXQKYZM5iourt6a4xkMBoPBkOI/ScYh1FsLgf8AAAAASUVORK5CYII=",
	keyboard: "iVBORw0KGgoAAAANSUhEUgAAADAAAAAwEAYAAAAHkiXEAAADx0lEQVR42u2bXUgUURTH/2dd+lJ7KG3dNYuKfaitnvqCIlo0ipR66y3pY3et7YPo48nCBDEiCMK+xkwoIguCghYqWushoYQgq9WKwD5wZ3aZCQpZStRuDzVFMw2TuOtt9f5eBu7cc+8958w951yYCwgEAoFAIBCMRciuA2OMMUYUv5bwfpwRCjm6cZXVbt3KVmIK7fP5MAsT2ZvcXN6KcOMtvpA3laJLeMoOxGIA5eHYlSup8b2RT5slydvgbfA29PVZiVs64MNBbb223uNxfu7fy6ovX2Y1mIvZfj9vfbMF8qOatj17Nlg14KN75eUl+0v2T/0Sj5v6GRt+fPEOh3Is8U6Lt7ayTZiA8atW8VYoW6FavET3gwduqchfsKS0lIiIiDH9vcMoENcS2z5uCIWE4dODHjkURVE0LRi0FZDrlSdqc3t7PK4oqsqY8SmHlOfatEgkGU1Gk1GXi7eCvNHtIPuVG2rfrVuWdlutnFDDjx4Z5U07gM3BV2yaN89qQmdZzqtvpwIBV5mrzFWWTPI2AG90O/SPc3bieChk1Y+txXQc8vmM7aYcoHvMaqDiYre7sJBsq6exylDt5/jnkQUZwZnuAeP5iZ1qe0UFrWADcEkSSlCMaUQA66GucNjT6GksWHTz5miVH74BLZKI3dbSkecndqrtPT0m+YvKC22Zfc7Idvmh2k+EIM6kPQSx9wCwfTsFcASpP7cwToXDAIBFo1d+qIgqKM2IKijLEA7gjHAAZ9KehO3gXadzr/MNjPgOoJkAcO4ca8IR5Ho8rAZBpNxutpx2Y5ck/e/y6UaEIM6MeAjiXaePdJ1vhzgHpBlxDsgyhAM4IxzAmYwnYWPdrZd/vBW34kdylmXWRk4kq6qKe4tOFy6NRDI1X8Z3gLHuzvR8w0Vfp77uTM8nQhBnMu6AP+tuWeatsB2/QtDPdWd8PmODOAcMD3EOyDLMDriKh+jv7bUSEH/E/R39Z2bLDhZ2NTmAXiMHzV1dVuMMbv7W4Zh1/vz7NWqdWud281acN7odcjoGHgNNTVb96A56UNfZaWo3NsihxF01f88eVsMWovvkSd4KjhaoliZDCgY9jUW5hYd+O8q0A/SLBTSbJFrX0cF74VmPCwdwPBp1S65JBdUXLhhfmxyg3+gYrO/Pp1hFBVXiNh7ev89bj2yDluM0WlpbB8qdczG5stJ4L+BXP7uB9CtKSovSot0NBHCYHuPsli2sHhtxfcECrMAcfMrL460wN34mVzqDNuyIxVBKR7G4uVn/4q0MLxAIBAKBQDC2+Q4n/xNGwedz4wAAAABJRU5ErkJggg==",
};

function errorText(error: unknown): string {
	return error instanceof Error ? error.message : String(error);
}

class QuestionRequestError extends Error {
	constructor(readonly status: number, detail: string) {
		super(`Trackr ${status}: ${detail}`);
	}
}

// Connection failures and unavailable gateways have no presence authority.
// A responding backend's rejection or malformed policy is not an offline grant.
class QuestionNetworkError extends Error {}
async function questionFetch(url: string, init: RequestInit): Promise<Response> {
	let response: Response;
	try { response = await fetch(url, init); }
	catch (error) { throw new QuestionNetworkError(errorText(error), { cause: error }); }
	if ([502, 503, 504].includes(response.status)) throw new QuestionNetworkError(`Trackr unavailable (HTTP ${response.status})`);
	return response;
}

function delay(ms: number, signal: AbortSignal): Promise<void> {
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	if (signal.aborted) { reject(signal.reason); return promise; }
	const abort = () => { clearTimeout(timer); reject(signal.reason); };
	const timer = setTimeout(() => { signal.removeEventListener("abort", abort); resolve(); }, ms);
	signal.addEventListener("abort", abort, { once: true });
	return promise;
}

async function request<T>(registration: Registration, path: string, body?: unknown, signal = registration.life.signal): Promise<T> {
	const response = await questionFetch(`${registration.apiUrl}${path}`, {
		method: body === undefined ? "GET" : "POST",
		headers: body === undefined ? undefined : { "Content-Type": "application/json" },
		body: body === undefined ? undefined : JSON.stringify(body),
		signal: AbortSignal.any([signal, AbortSignal.timeout(3000)]),
	});
	if (!response.ok) throw new QuestionRequestError(response.status, await response.text());
	return await response.json() as T;
}

function nativeQuestions(questions: AskQuestion[]) {
	return questions.map(question => ({
		id: question.id, question: question.question, multi: question.multi, allowCustomInput: question.allow_custom_input,
		...(question.header == null ? {} : { header: question.header }),
		...(question.recommended == null ? {} : { recommended: question.recommended }),
		options: question.options.map(option => ({
			label: option.label,
			...(option.description == null ? {} : { description: option.description }),
			...(option.preview == null ? {} : { preview: option.preview }),
		})),
	}));
}

function nativeAnswer(details: NativeDetails, questions: AskQuestion[]): QuestionAnswer | undefined {
	if (details.chatRedirect) return { kind: "chat" };
	const results = details.results ?? (details.selectedOptions === undefined ? undefined : [details]);
	// Native Ask can return a validation error (no details), rather than an answer.
	if (!results) return undefined;
	if (results.length !== questions.length) throw new Error("Ask returned the wrong number of answers.");
	return { kind: "submit", results: results.map((result, index) => {
		const question = questions[index];
		if ("id" in result && result.id !== question.id) throw new Error("Ask returned an answer for a different question.");
		if (result.customInput !== undefined && !question.allow_custom_input) {
			throw new Error("Ask returned a custom answer for a question that only accepts listed options.");
		}
		return {
			id: question.id,
			selected_options: (result.selectedOptions ?? []).map(label => {
				// Native Ask sanitizes carriage returns for display. Map its original
				// option positions back to the exact authored labels, never display text.
				const option = result.options?.indexOf(label) ?? -1;
				if (option < 0 || !question.options[option]) throw new Error("Native Ask returned an unknown option.");
				return question.options[option].label;
			}),
			...(result.customInput === undefined ? {} : { custom_input: result.customInput }),
			...(result.note === undefined ? {} : { note: result.note }),
			...(result.timedOut === undefined ? {} : { timed_out: result.timedOut }),
		};
	}) };
}

function trackrAnswer(question: Question, result: ExtensionAskDialogResult): QuestionAnswer | undefined {
	// Chat/dismiss is Later for an authored Trackr request, not a domain answer.
	if (result.kind === "chat") return undefined;
	if (result.results.some(item => item.note !== undefined && item.note !== "")) {
		throw new Error("This request doesn't accept notes. Enter your text in the response or error field instead. Your note wasn't submitted or discarded.");
	}
	const get = (id: string) => {
		const item = result.results.find(entry => entry.id === id);
		if (!item) throw new Error(`Missing answer for “${id}”.`);
		return item;
	};
	switch (question.source.kind) {
		case "recovery": {
			const answer=get("decision");
			return {kind:"submit",results:[{id:"decision",selected_options:answer.selectedOptions,custom_input:answer.customInput}]};
		}
		case "prompt_user_to_complete_task": {
			const selected = get("outcome");
			const label = selected.selectedOptions.length === 1 && selected.customInput === undefined ? selected.selectedOptions[0] : undefined;
			const outcome = label === "Finished" ? "finished" : label === "Cannot complete" ? "cannot_complete" : undefined;
			if (!outcome) throw new Error("Choose Finished or Cannot complete. Enter any details in Response.");
			const response = get("response").customInput;
			return { kind: "prompt_user_to_complete_task", outcome, ...(response === undefined ? {} : { response }) };
		}
		case "routing": {
			const selected = get("choice");
			const matches = selected.selectedOptions.length === 1 && selected.customInput === undefined
				? question.choices.filter(choice => choice.label === selected.selectedOptions[0]) : [];
			if (matches.length !== 1) throw new Error("Select one of the listed routes. You can't enter a custom route.");
			return { kind: "routing", choice: matches[0].id };
		}
		case "manual": {
			const text = get("output").customInput;
			if (text === undefined || text.trim() === "") throw new Error("Enter the manual output as JSON. Use null if there's no value.");
			let output: unknown;
			try { output = JSON.parse(text); } catch { throw new Error("The manual output isn't valid JSON. The request is still pending."); }
			const error = get("error").customInput;
			return { kind: "manual", output, ...(error === undefined ? {} : { error }) };
		}
		case "omp": throw new Error("This question belongs to another OMP session. Open it there.");
	}
}

/** Each agent UI owns its lease; duplicate extensions in one session share its controller. */
export function installQuestions(pi: ExtensionAPI, initialOptions: QuestionOptions,
	notePolicyNotice?: (sessionId: string, payload: object) => void,
	noteAskDeclaration?: (native: object, definition: object) => void): QuestionBridge {
	// Stock OMP can gate Trackr Ask, but only the bundled runtime can
	// enforce the policy across all native dialogs for managed work.
	if (initialOptions.managed && typeof pi.setHumanInteractionPolicy !== "function") {
		throw new Error("Managed Trackr sessions require the bundled OMP with native human-interaction policy support.");
	}
	// v1 belongs to the retired public-UI adapter, not this native-policy ABI.
	const key = Symbol.for("herdr-trackr.questions.v2");
	type AskExecution = ToolDefinition<InstanceType<ExtensionAPI["pi"]["AskTool"]>["parameters"]>["execute"];
	type Controller = QuestionBridge & {
		configure: (options: QuestionOptions) => void; bind: (api: ExtensionAPI) => void;
		executeAsk: AskExecution; openQuestions: (args: string, ctx: ExtensionContext) => Promise<void>;
		denialReason: () => string | undefined;
	};
	type Registry = {
		controllers: WeakMap<ExtensionAPI, Controller>; sessions: Map<string, Controller>;
		managed?: QuestionOptions; managedOwner?: ExtensionAPI;
	};
	const globals = globalThis as typeof globalThis & { [key: symbol]: Registry | undefined };
	const registry: Registry = globals[key] ??= { controllers: new WeakMap(), sessions: new Map() };
	const existing = registry.controllers.get(pi);
	if (existing) { existing.configure(initialOptions); return existing; }
	if (initialOptions.managed && !registry.managed) {
		registry.managed = initialOptions;
		registry.managedOwner = pi;
	}
	let options = initialOptions;
	let current: Registration | undefined;
	let timer: Timer | undefined;
	let polling = false;
	let asksWaiting = 0;
	let queue = Promise.resolve();
	let presented: { kind: "omp" | "trackr"; abort: AbortController } | undefined;
	const deferred = new Set<string>();
	let lastFailure: string | undefined;
	let tui: TUI | undefined;
	let mode: UserPresence | undefined;
	let modeFresh = false;
	let reachable = false;
	let modeRequest: Promise<void> | undefined;
	let policyEpoch = 0;
	const clients = new Map<ExtensionAPI, { ctx?: ExtensionContext }>();
	const ownsSession = (_api: ExtensionAPI, ctx: ExtensionContext) =>
		registry.sessions.get(ctx.sessionManager.getSessionId()) === controller;
	const policyOptions = () => registry.managed ?? options;
	const policyOwner = () => {
		const ctx = clients.get(pi)?.ctx;
		return ctx ? registry.sessions.get(ctx.sessionManager.getSessionId()) : undefined;
	};
	const denialReason = (): string | undefined => {
		const owner = policyOwner();
		if (owner && owner !== controller) return owner.denialReason();
		if (controller.nativeOffline()) return undefined;
		return mode === "afk"
			? `Trackr user presence is AFK. ${unattended}`
			: !modeFresh ? "Trackr user presence is unavailable; human interaction is disabled until authoritative presence reconnects."
			: policyOptions().managed && !policyOptions().allowAsk?.() ? unattended : undefined;
	};
	const applyPolicy = () => {
		// Authorization is independent of the native tool roster and xd://
		// presentation. Never overwrite a user's explicit selection to deny Ask.
		for (const [api, client] of clients) {
			// A session's polling owner also owns its deny-wins policy. A
			// duplicate API delegates presence/gating to that owner and releases
			// its own policy instead of leaving an unpolled denial behind.
			const owner = client.ctx && registry.sessions.get(client.ctx.sessionManager.getSessionId());
			const reason = owner && owner !== controller ? undefined : denialReason();
			api.setHumanInteractionPolicy?.(reason ? { allowed: false, reason } : undefined);
		}
	};
	const refreshPolicy = async () => {
		const owner = policyOwner();
		if (owner && owner !== controller) return owner.refreshPolicy();
		if (modeRequest) return modeRequest;
		const revision = policyEpoch;
		const apiUrl = options.apiUrl.replace(/\/$/, "");
		const pending = (async () => {
			try {
				const response = await questionFetch(`${apiUrl}/api/presence`, { signal: AbortSignal.timeout(3000) });
				if (!response.ok) throw new QuestionRequestError(response.status, await response.text());
				const presence: unknown = await response.json();
				if (!presence || typeof presence !== "object" || !("mode" in presence) ||
					(presence.mode !== "active" && presence.mode !== "afk")) throw new Error("Trackr returned an invalid presence status.");
				if (revision === policyEpoch) {
					reachable = true;
					mode = presence.mode;
					modeFresh = true;
					applyPolicy();
					if (current) updateIndicator(current);
				}
			} catch (error) {
				if (revision === policyEpoch) {
					reachable = !(error instanceof QuestionNetworkError);
					modeFresh = false;
					if (current) current.communicationFailed = true;
					applyPolicy();
					if (current) updateIndicator(current);
					throw error;
				}
			}
			// A handoff detaches the old request. Its callers still need the new
			// authority, not a stale success or an unrelated transport failure.
			if (revision !== policyEpoch) await refreshPolicy();
		})();
		modeRequest = pending;
		try { await pending; } finally { if (modeRequest === pending) modeRequest = undefined; }
	};
	const requireInteraction = async () => {
		await refreshPolicy();
		const reason = denialReason();
		if (reason) throw new TrackrInteractionDeniedError(reason);
	};
	const updateIndicator = (registration: Registration) => {
		if (current !== registration || registration.life.signal.aborted) return;
		const indicator = !controller.nativeOffline() && registration.dashboardOpen && (registration.synchronized && modeFresh || registration.communicationFailed)
			? `${registration.synchronized && modeFresh ? "connected" : "disconnected"}:${mode ?? "unknown"}` : undefined;
		if (registration.indicator === indicator) return;
		registration.indicator = indicator;
		const connected = indicator?.startsWith("connected:");
		const label = `Trackr ${connected ? "Connected" : "Disconnected"} | User ${mode === "afk" ? "AFK" : mode === "active" ? "Active" : "Unknown"}`;
		if (indicator && (typeof pi.pi.Image !== "function" || typeof pi.pi.truncateToWidth !== "function" || typeof pi.pi.visibleWidth !== "function")) {
			// Stock OMP need not expose the private TUI image or layout helpers.
			registration.ctx.ui.setWidget("trackr-questions", [label, ""], { placement: "bottom" });
			return;
		}
		registration.ctx.ui.setWidget("trackr-questions", indicator ? (surface, theme) => {
			const dot = theme.fg(connected ? "success" : "error", "●");
			const iconName = mode === "afk" ? "coffee" : mode === "active" ? "keyboard" : undefined;
			const icon = iconName ? new pi.pi.Image(presenceIcons[iconName], "image/png", {
				fallbackColor: () => theme.fg("dim", `[${iconName} icon unavailable]`),
			}, { maxWidthCells: 2, maxHeightCells: 1, budget: surface.imageBudget, imageKey: `trackr-presence:${iconName}` },
			{ widthPx: 48, heightPx: 48 }) : undefined;
			return {
				render: (width: number) => {
					const artwork = icon && width >= 4 ? icon.render(4)[0] : "";
					const iconWidth = artwork ? Math.max(2, pi.pi.visibleWidth(artwork)) : 0;
					if (iconWidth >= width) return [pi.pi.truncateToWidth(`${dot} ${label}`, width), ""];
					const text = pi.pi.truncateToWidth(`${dot} ${label}`, Math.max(0, width - (artwork ? iconWidth + 1 : 0)));
					return [text + (artwork ? ` ${artwork}` : ""), ""];
				},
				invalidate() { icon?.invalidate(); },
			};
		} : undefined, { placement: "bottom" });
	};
	const dashboardIsOpen = async (settings: QuestionOptions) => {
		if (!settings.isOpen) return false;
		try { return await settings.isOpen(); } catch { return false; }
	};
	const refreshPresence = async (registration: Registration) => {
		const settings = options;
		const revision = ++registration.presenceRevision;
		const open = await dashboardIsOpen(settings);
		if (current !== registration || registration.life.signal.aborted ||
			options !== settings || registration.presenceRevision !== revision) return;
		registration.dashboardOpen = open;
		if (!open) lastFailure = undefined;
		updateIndicator(registration);
	};
	const canPresent = (ctx: ExtensionContext, explicitFocus?: unknown) => {
		if (!ctx.ui.askDialog || !tui || typeof tui.hasOverlay !== "function" || typeof tui.getFocused !== "function" ||
			tui.hasOverlay() || !ctx.isIdle() || ctx.hasPendingMessages() || ctx.ui.getEditorText().trim()) return false;
		const focused = tui.getFocused();
		return (typeof pi.pi.CustomEditor === "function" && focused instanceof pi.pi.CustomEditor) ||
			(explicitFocus !== undefined && focused === explicitFocus);
	};
	const controller: Controller = {
		get apiUrl() {
			const owner = policyOwner();
			return owner && owner !== controller ? owner.apiUrl : options.apiUrl.replace(/\/$/, "");
		},
		nativeOffline(transportFailed = false): boolean {
			const owner = policyOwner();
			if (owner && owner !== controller) return owner.nativeOffline(transportFailed);
			const policy = policyOptions();
			return (!reachable || transportFailed) && (!policy.managed || policy.managedWork?.() === false);
		},
		refreshPolicy,
		currentIdentity(ctx) {
			const session = ctx.sessionManager.getSessionId();
			const owner = registry.sessions.get(session);
			if (owner && owner !== controller) return owner.currentIdentity(ctx);
			const registration = current;
			if (controller.nativeOffline() || !registration || !registration.enrolled || !registration.synchronized ||
				registration.apiUrl !== controller.apiUrl ||
				registration.life.signal.aborted || registration.session_id !== session ||
				registration.ctx.sessionManager.getSessionId() !== session ||
				registration.cwd !== ctx.cwd ||
				registration.session_file !== (ctx.sessionManager.getSessionFile() ?? null)) return undefined;
			return Object.freeze({
				session_id: registration.session_id, instance_id: registration.instance_id,
				cwd: registration.cwd, session_file: registration.session_file,
			});
		},
		denialReason,
		executeAsk: (...args) => executeAsk(...args),
		openQuestions: (args, ctx) => openQuestions(args, ctx),
		bind(api) {
			if (clients.has(api)) return;
			const client = { ctx: undefined as ExtensionContext | undefined };
			clients.set(api, client);
			const activate = async (_event: unknown, ctx: ExtensionContext) => {
				client.ctx = ctx;
				const session = ctx.sessionManager.getSessionId();
				if (!registry.sessions.has(session)) registry.sessions.set(session, controller);
				applyPolicy();
				// Interactive roots already have a background presence poll. A
				// standalone startup must not wait for the HTTP timeout.
				if (ctx.hasUI && !policyOptions().managed) return;
				try { await refreshPolicy(); } catch { /* refreshPolicy has applied the appropriate local/managed policy. */ }
			};
			api.on("session_start", activate);
			api.on("session_switch", activate);
			api.on("session_branch", activate);
			api.on("session_shutdown", (_event, ctx) => {
				if (!ctx.hasUI) return;
				clients.delete(api);
				registry.controllers.delete(api);
				if (registry.managedOwner === api) {
					registry.managed = undefined;
					registry.managedOwner = undefined;
				}
				if (ownsSession(api, ctx)) registry.sessions.delete(ctx.sessionManager.getSessionId());
				api.setHumanInteractionPolicy?.(undefined);
			});
			api.on("before_agent_start", async (_event, ctx) => {
				if (!controller.nativeOffline() || !ctx.hasUI) {
					try { await refreshPolicy(); } catch { /* Current policy reflects this probe. */ }
				}
				const reason = denialReason();
				if (reason && ownsSession(api, ctx)) {
					const message = Object.freeze({ customType: "trackr-unattended", content: reason, display: false });
					// The private root callback never enters the shared question-policy registry.
					if (api === pi && ctx.hasUI) notePolicyNotice?.(ctx.sessionManager.getSessionId(), message);
					return { message };
				}
			});
			api.on("tool_call", async event => {
				if (event.toolName !== "ask") return;
				if (controller.nativeOffline()) return;
				try { await requireInteraction(); }
				catch (error) { if (!controller.nativeOffline()) return { block: true, reason: errorText(error) }; }
			});
			api.on("session_stop", async (event, ctx) => {
				if (!ownsSession(api, ctx) || controller.nativeOffline()) return;
				try { await refreshPolicy(); } catch { return; }
				if (mode !== "afk" || event.signal.aborted || policyOptions().canContinue?.() === false ||
					ctx.hasPendingMessages()) return;
				const last = event.messages.findLast(message => message.role === "assistant");
				if (!last || last.stopReason !== "stop") return;
				const work = event.outstandingWork;
				if (!work || work.pendingAsync || work.pendingMessages || work.todoReminder.awaitingProgress || work.todoReminder.exhausted) return;
				const remaining = work.todos.filter(todo => !todo.blocker);
				if (!remaining.length) return;
				return { continue: true, additionalContext: `${unattended}\nOutstanding authorized work recorded by OMP:\n${JSON.stringify(remaining)}` };
			});
		},
		configure(next) {
			// Only the live managed root may replace a prior managed endpoint.
			// Children and duplicate standalone discovery cannot take ownership.
			if (options.managed && next !== registry.managed) return;
			if (next.managed && !registry.managed) {
				registry.managed = next;
				registry.managedOwner = pi;
			}
			if (options.apiUrl.replace(/\/$/, "") !== next.apiUrl.replace(/\/$/, "")) {
				policyEpoch++;
				mode = undefined;
				reachable = false;
				modeFresh = false;
				modeRequest = undefined;
			}
			options = next;
			applyPolicy();
			if (next.managed && presented?.kind === "trackr") presented.abort.abort();
			if (current) {
				current.dashboardOpen = false;
				updateIndicator(current);
			}
		},
		async enroll(ctx) {
			const owner = registry.sessions.get(ctx.sessionManager.getSessionId());
			if (owner && owner !== controller) {
				// Reuse the session owner, not its standalone backend. Its start()
				// closes the old lease and enrolls on the managed root's endpoint.
				if (options.managed) owner.configure(policyOptions());
				return owner.enroll(ctx);
			}
			await start(ctx);
			const registration = current;
			if (!registration || registration.session_id !== ctx.sessionManager.getSessionId()) {
				throw new Error("Trackr registration belongs to a different OMP session.");
			}
			if (!registration.enrolled || !registration.synchronized || Date.now() - registration.heartbeatAt >= 10000) {
				try { await enroll(registration); } catch (error) {
					if (!(error instanceof QuestionRequestError && error.status === 409 &&
						registration.established && current === registration)) throw error;
					await close();
					await start(ctx);
					const replacement = current;
					if (!replacement || replacement === registration) throw error;
					await enroll(replacement);
				}
			}
		},
	};
	registry.controllers.set(pi, controller);
	controller.bind(pi);
	const notifyFailure = (registration: Registration, error: unknown, explicit = false) => {
		if (current !== registration || registration.life.signal.aborted) return;
		registration.synchronized = false;
		registration.communicationFailed = true;
		updateIndicator(registration);
		const message = errorText(error);
		if (options.managed) {
			if (lastFailure !== message) console.error(`Ask is disabled until Trackr reconnects. Question sync failed: ${message}`);
		} else {
			if (!registration.dashboardOpen && !explicit) return;
			if (explicit || lastFailure !== message) registration.ctx.ui.notify(`Question sync stopped. Reconnect to Trackr to resume. Error: ${message}`, "error");
		}
		lastFailure = message;
	};
	const serialize = async <T>(work: () => Promise<T>): Promise<T> => {
		const previous = queue;
		const { promise, resolve: release } = Promise.withResolvers<void>();
		queue = promise;
		await previous;
		try { return await work(); } finally { release(); }
	};
	const enroll = async (registration: Registration) => {
		if (registration.enrolling) return registration.enrolling;
		registration.enrolling = (async () => {
			registration.title = pi.getSessionName() || `OMP ${registration.session_id}`;
			try {
				const enrolled = await request<{ session_id: string; instance_id: string }>(registration, "/api/question-sessions", {
					session_id: registration.session_id, instance_id: registration.instance_id,
					title: registration.title, cwd: registration.cwd, session_file: registration.session_file,
				});
				if (enrolled.session_id !== registration.session_id || enrolled.instance_id !== registration.instance_id) throw new Error("Trackr enrolled a different session instance.");
				if (current !== registration || registration.life.signal.aborted) return;
				registration.enrolled = true;
				registration.established = true;
				registration.heartbeatAt = Date.now();
				registration.synchronized = true;
				registration.communicationFailed = false;
				if (lastFailure && !options.managed && registration.dashboardOpen) registration.ctx.ui.notify("Trackr resumed syncing questions. Ask any cancelled questions again.", "info");
				lastFailure = undefined;
				updateIndicator(registration);
			} catch (error) {
				registration.enrolled = false;
				registration.synchronized = false;
				registration.communicationFailed = true;
				updateIndicator(registration);
				throw error;
			}
		})();
		try { await registration.enrolling; } finally { registration.enrolling = undefined; }
	};
	const close = async () => {
		const registration = current;
		if (!registration) return;
		current = undefined;
		if (registry.sessions.get(registration.session_id) === controller) registry.sessions.delete(registration.session_id);
		if (timer !== undefined) registration.ctx.clearTimer(timer);
		timer = undefined;
		registration.life.abort();
		presented?.abort.abort();
		deferred.clear();
		lastFailure = undefined;
		registration.ctx.ui.setWidget("trackr-questions", undefined);
		if (!options.managed) {
			registration.ctx.ui.setStatus("trackr-questions", undefined);
			registration.ctx.ui.setWidget("trackr-question-surface", undefined);
		}
		tui = undefined;
		if (controller.nativeOffline() && !registration.established) return;
		try {
			// Closing is independent of the now-aborted presentation lifetime.
			await request(registration, `/api/question-sessions/${registration.instance_id}/close`, {}, AbortSignal.timeout(3000));
		} catch (error) {
			const message = `Trackr couldn't close this session's registration. It expires within 45 seconds. Error: ${errorText(error)}`;
			if (options.managed && !controller.nativeOffline(error instanceof QuestionNetworkError)) console.error(message);
			else if (!(error instanceof QuestionNetworkError) && await dashboardIsOpen(options)) registration.ctx.ui.notify(message, "error");
		}
	};
	const terminal = async (registration: Registration, id: string, signal: AbortSignal): Promise<Question> => {
		while (!signal.aborted) {
			const question = await request<Question>(registration, `/api/questions/${id}`, undefined, signal);
			if (question.id !== id) throw new Error("Trackr returned a different question.");
			if (question.status !== "pending") return question;
			await delay(750, signal);
		}
		throw signal.reason;
	};
	const commit = async (registration: Registration, question: Question, answer: QuestionAnswer): Promise<Question> => {
		try {
			return await request<Question>(registration, `/api/questions/${question.id}/answer`, answer);
		} catch (error) {
			// A conflict or a lost HTTP response may mean another answer already won.
			// Read the authoritative record; never return our uncommitted local answer.
			const winner = await request<Question>(registration, `/api/questions/${question.id}`);
			if (winner.status !== "pending") return winner;
			throw error;
		}
	};
	const cancel = (registration: Registration, question: Question, reason: string) => request<Question>(
		registration, `/api/questions/${question.id}/cancel`, { instance_id: registration.instance_id, reason }, AbortSignal.timeout(3000),
	);
	const presentTrackr = async (registration: Registration, question: Question, explicitFocus?: unknown) => serialize(async () => {
		if (current !== registration || policyOptions().managed || asksWaiting || registration.life.signal.aborted) return;
		const local = new AbortController();
		const stopWatching = new AbortController();
		const signal = AbortSignal.any([local.signal, registration.life.signal]);
		let failedWhileOpen = false;
		let herdrBlocked = false;
		presented = { kind: "trackr", abort: local };
		try {
			await requireInteraction();
			const fresh = await request<Question>(registration, `/api/questions/${question.id}`);
			if (fresh.id !== question.id || fresh.source.kind === "omp") throw new Error("Trackr returned a different question or source.");
			await requireInteraction();
			// Fetching must not create a window in which a newly opened picker,
			// editor draft, or running turn can be replaced by this selector.
			if (fresh.status !== "pending" || current !== registration || options.managed || asksWaiting ||
				signal.aborted || !canPresent(registration.ctx, explicitFocus)) return;
			registration.ctx.ui.setStatus("trackr-question-source", `Trackr: ${fresh.title}`);
			herdrBlocked = true;
			pi.events.emit("herdr:blocked", { active: true, label: `Trackr: ${fresh.title}` });
			const dialog = registration.ctx.ui.askDialog!(nativeQuestions(fresh.questions), { signal, timeout: 0 })
				.then(value => ({ kind: "local" as const, value }), error => ({ kind: "error" as const, error }));
			const remote = terminal(registration, fresh.id, AbortSignal.any([signal, stopWatching.signal]))
				.then(value => ({ kind: "remote" as const, value }), error => ({ kind: "error" as const, error }));
			const outcome = await Promise.race([dialog, remote]);
			if (outcome.kind === "remote") { local.abort(); await dialog; return; }
			if (outcome.kind === "error") {
				failedWhileOpen = !signal.aborted;
				local.abort();
				await dialog;
				throw outcome.error;
			}
			if (!outcome.value) { deferred.add(fresh.id); return; }
			const answer = trackrAnswer(fresh, outcome.value);
			if (!answer) { deferred.add(fresh.id); return; }
			const winner = await commit(registration, fresh, answer);
			if (winner.status === "cancelled") registration.ctx.ui.notify(winner.error || "This Trackr request was cancelled. No answer was applied.", "warning");
		} catch (error) {
			if (interactionDenied(error)) return;
			if (!registration.life.signal.aborted && (failedWhileOpen || !signal.aborted)) {
				deferred.add(question.id);
				registration.ctx.ui.notify(`Trackr couldn't finish this request. Use /trackr-questions to reopen it. ${errorText(error)}`, "error");
			}
		} finally {
			stopWatching.abort();
			local.abort();
			if (herdrBlocked) pi.events.emit("herdr:blocked", { active: false });
			presented = undefined;
			registration.ctx.ui.setStatus("trackr-question-source", undefined);
		}
	});
	const tick = async () => {
		const registration = current;
		if (!registration || polling || registration.life.signal.aborted) return;
		polling = true;
		try {
			await refreshPolicy();
			if (current !== registration || registration.life.signal.aborted) return;
			await refreshPresence(registration);
			if (current !== registration || registration.life.signal.aborted) return;
			if (!registration.enrolled || !registration.synchronized || Date.now() - registration.heartbeatAt >= 10000) await enroll(registration);
			const ctx = registration.ctx;
			if (current !== registration || policyOptions().managed || denialReason() || presented || asksWaiting || !canPresent(ctx)) return;
			const pending = await request<{ questions: Question[] }>(registration, "/api/questions");
			if (current !== registration || registration.life.signal.aborted) return;
			const ids = new Set(pending.questions.map(question => question.id));
			for (const id of deferred) if (!ids.has(id)) deferred.delete(id);
			const next = pending.questions.find(question => question.source.kind !== "omp" && question.status === "pending" && !deferred.has(question.id));
			if (next && current === registration && !presented && !asksWaiting) void presentTrackr(registration, next);
		} catch (error) {
			if (current !== registration || registration.life.signal.aborted || registration.apiUrl !== controller.apiUrl) return;
			if (error instanceof QuestionRequestError && error.status === 409 &&
				registration.established && current === registration) {
				// A closed/expired instance is never revived. Reconnect this loaded
				// session with a fresh identity; old questions stay terminal.
				await close();
				await start(registration.ctx);
				return;
			}
			if (error instanceof QuestionNetworkError && controller.nativeOffline(true)) {
				reachable = false;
				modeFresh = false;
				applyPolicy();
				registration.synchronized = false;
				updateIndicator(registration);
				return;
			}
			await refreshPresence(registration);
			if (!registration.life.signal.aborted) notifyFailure(registration, error);
		} finally { polling = false; }
	};
	const start = async (ctx: ExtensionContext) => {
		const session = ctx.sessionManager.getSessionId();
		const owner = registry.sessions.get(session);
		if (owner && owner !== controller) return;
		if (!ctx.hasUI) return;
		if (current?.session_id === ctx.sessionManager.getSessionId() && current.apiUrl === options.apiUrl) return;
		await close();
		registry.sessions.set(session, controller);
		const registration: Registration = {
			ctx, session_id: ctx.sessionManager.getSessionId(), instance_id: randomUUID(),
			title: "", cwd: ctx.cwd, session_file: ctx.sessionManager.getSessionFile() ?? null,
			apiUrl: options.apiUrl.replace(/\/$/, ""),
			life: new AbortController(), enrolled: false, established: false, heartbeatAt: 0,
			dashboardOpen: false, synchronized: false, communicationFailed: false, presenceRevision: 0,
		};
		current = registration;
		if (!options.managed) {
			ctx.ui.setStatus("trackr-questions", undefined);
			ctx.ui.setWidget("trackr-questions", undefined);
			ctx.ui.setWidget("trackr-question-surface", surface => {
				tui = surface;
				return { render: () => [], invalidate() {} };
			});
			if (!ctx.ui.askDialog) {
				await refreshPresence(registration);
				notifyFailure(registration, new Error("This version of OMP doesn't have the required Ask dialog. Use OMP 18.2.6."));
				return;
			}
		}
		timer = ctx.setInterval(() => tick(), 1000);
		if (policyOptions().managed) await tick();
		else void tick();
	};
	pi.on("session_start", (_event, ctx) => start(ctx));
	pi.on("session_switch", (_event, ctx) => start(ctx));
	pi.on("session_branch", (_event, ctx) => start(ctx));
	pi.on("session_shutdown", async (_event, ctx) => {
		if (ctx.hasUI && current?.session_id === ctx.sessionManager.getSessionId()) {
			await close();
		}
	});
	pi.on("before_agent_start", (_event, ctx) => {
		if (ctx.hasUI && current?.session_id === ctx.sessionManager.getSessionId() && presented?.kind === "trackr") presented.abort.abort();
	});
	const openQuestions = async (args: string, ctx: ExtensionContext) => {
			const owner = registry.sessions.get(ctx.sessionManager.getSessionId());
			if (owner && owner !== controller) return owner.openQuestions(args, ctx);
			if (args.trim()) { ctx.ui.notify("Usage: /trackr-questions (no arguments)", "error"); return; }
			if (policyOptions().managed) { ctx.ui.notify("Managed workers can only sync their own approved HumanCheckpoint questions through Ask.", "warning"); return; }
			const registration = current;
			const focused = tui?.getFocused();
			if (!registration || asksWaiting || presented || !canPresent(ctx, focused)) {
				ctx.ui.notify("Open questions in an enrolled OMP session when it's idle, the editor is empty, and no selectors are open.", "warning");
				return;
			}
			deferred.clear();
			try {
				await requireInteraction();
				await refreshPresence(registration);
				await enroll(registration);
				const pending = await request<{ questions: Question[] }>(registration, "/api/questions");
				const next = pending.questions.find(question => question.source.kind !== "omp" && question.status === "pending");
				if (next) await presentTrackr(registration, next, focused);
				else ctx.ui.notify("No pending questions from Trackr.", "info");
			} catch (error) {
				await refreshPresence(registration);
				notifyFailure(registration, error, true);
			}
	};
	pi.registerCommand("trackr-questions", {
		description: "Reopen pending Trackr questions dismissed with Later, Escape, or Chat",
		handler: openQuestions,
	});
	const native = new pi.pi.AskTool({ hasUI: true, settings: pi.pi.settings } as ConstructorParameters<typeof pi.pi.AskTool>[0]);
	// The native schema, not the supplied payload, determines which tool will
	// actually present and format the answer. Never publish for an HTML-only Ask.
	let structuredAsk: boolean | undefined;
	const executeAsk: AskExecution = async (toolCallId, params, signal, onUpdate, ctx) => {
			const owner = registry.sessions.get(ctx.sessionManager.getSessionId());
			if (owner && owner !== controller) return owner.executeAsk(toolCallId, params, signal, onUpdate, ctx);
			// Before publishing a shared question this is still an ordinary
			// native call. Never replay it locally after an ambiguous publication.
			let delegated = false;
			const runNative = () => {
				signal?.throwIfAborted();
				if (!ctx.invokeTool) throw new Error("The native OMP Ask tool is unavailable.");
				delegated = true;
				return ctx.invokeTool(params, { signal, onUpdate });
			};
			if (controller.nativeOffline()) return runNative();
			try { await requireInteraction(); }
			catch (error) { if (controller.nativeOffline()) return runNative(); throw error; }
			if (!ctx.hasUI || !ctx.invokeTool || !ctx.ui.askDialog) throw new Error("Synchronized Ask requires an interactive session in OMP 18.2.6.");
			asksWaiting++;
			if (presented?.kind === "trackr") presented.abort.abort();
			try { return await serialize(async () => {
				const registration = current;
				if (!registration || registration.session_id !== ctx.sessionManager.getSessionId()) throw new Error("This OMP session isn't enrolled with Trackr. Start or resume an enrolled session.");
				signal?.throwIfAborted();
				try {
					await requireInteraction();
					await enroll(registration);
					await requireInteraction();
				} catch (error) {
					registration.life.signal.throwIfAborted();
					if (error instanceof QuestionNetworkError && controller.nativeOffline(true)) return runNative();
					throw error;
				}
				if (structuredAsk === undefined) {
					const schema = native.parameters.toJsonSchema({ fallback: ctx => ctx.base });
					structuredAsk = Array.isArray(schema.required) && schema.required.includes("questions");
				}
				if (!structuredAsk) throw new Error("Synchronized Ask requires a structured native questions schema. Trackr can't sync HTML forms.");
				// OMP 18.2.6 Ask appends Other for both single- and multi-select,
				// independently of authored option labels. Publish that capability.
				const questions: AskQuestion[] = params.questions.map(question => ({
					...question, multi: question.multi ?? false, allow_custom_input: true,
				}));
				let question: Question;
				try {
					question = await request<Question>(registration, "/api/questions", {
						instance_id: registration.instance_id, tool_call_id: toolCallId, intent: "Ask", questions,
					});
				} catch (error) {
					// A lost publish response can leave an unknown canonical ID.
					// Retire this exact lease instead of keeping that request alive.
					if (!(error instanceof QuestionRequestError) && current === registration) { await close(); await start(ctx); }
					throw error;
				}
				const format = async (winner: Question) => {
					if (winner.status !== "answered" || !winner.answer) throw new Error(winner.error || "The shared Ask request was cancelled.");
					const answer = winner.answer;
					if (answer.kind !== "submit" && answer.kind !== "chat") throw new Error("Trackr returned an answer for a different type of request.");
					if (answer.kind === "submit" && (answer.results.length !== questions.length ||
						answer.results.some((result, index) => result.id !== questions[index].id))) {
						throw new Error("The answers from Trackr don't match the questions or their order.");
					}
					// Use the native formatter, with a per-call UI adapter, not a global
					// monkeypatch. Disable repeat speech and notifications only here.
					const formatter = new pi.pi.AskTool({
						hasUI: false,
						settings: { get: (name: string) => name === "speech.enabled" ? false : pi.pi.settings.get(name as Parameters<typeof pi.pi.settings.get>[0]) },
					} as ConstructorParameters<typeof pi.pi.AskTool>[0]);
					const result = await formatter.execute(toolCallId, params, signal, onUpdate, {
						hasUI: true,
						sessionManager: ctx.sessionManager,
						modelRegistry: ctx.modelRegistry,
						model: ctx.model,
						isIdle: () => ctx.isIdle(),
						hasQueuedMessages: () => ctx.hasPendingMessages(),
						abort: () => { throw new Error("Trackr returned a cancellation instead of a confirmed answer."); },
						ui: { ...ctx.ui, askDialog: async displayQuestions => answer.kind === "chat" ? answer : ({
							kind: "submit", results: answer.results.map((result, index) => ({
								id: displayQuestions[index].id, selectedOptions: result.selected_options,
								question: displayQuestions[index].question,
								options: displayQuestions[index].options.map(option => option.label),
								multi: displayQuestions[index].multi ?? false,
								customInput: result.custom_input ?? undefined, note: result.note ?? undefined, timedOut: result.timed_out ?? undefined,
							})),
						}) },
					});
					// Native batch formatting can omit selected options when free text
					// is present. The model must receive the complete committed answer,
					// not only a version-dependent human-readable summary.
					if (answer.kind === "submit") {
						result.content.push({ type: "text", text: `Canonical shared answer:\n${JSON.stringify(answer)}` });
					}
					return result;
				};
				if (question.status !== "pending") return format(question);
				try { await requireInteraction(); } catch (error) {
					const ended = await cancel(registration, question, errorText(error));
					if (ended.status === "answered" && !signal?.aborted) return format(ended);
					throw error;
				}
				const local = new AbortController();
				const stopWatching = new AbortController();
				const nativeSignal = AbortSignal.any([local.signal, registration.life.signal, ...(signal ? [signal] : [])]);
				presented = { kind: "omp", abort: local };
				const localResult = ctx.invokeTool!(params, { signal: nativeSignal, onUpdate })
					.then(value => ({ kind: "local" as const, value }), error => ({ kind: "error" as const, error }));
				const remote = terminal(registration, question.id, AbortSignal.any([stopWatching.signal, registration.life.signal]))
					.then(value => ({ kind: "remote" as const, value }), error => ({ kind: "error" as const, error }));
				try {
					const outcome = await Promise.race([localResult, remote]);
					if (outcome.kind === "remote") { local.abort(); await localResult; return await format(outcome.value); }
					if (outcome.kind === "error") throw outcome.error;
					const answer = nativeAnswer(outcome.value.details as NativeDetails, questions);
					if (!answer) {
						const ended = await cancel(registration, question, "Native Ask rejected the question before answering.");
						return ended.status === "answered" ? await format(ended) : outcome.value;
					}
					return await format(await commit(registration, question, answer));
				} catch (error) {
					local.abort();
					await localResult;
					const ended = await cancel(registration, question, errorText(error)).catch(async cancelError => {
						ctx.ui.notify(`Trackr couldn't cancel question ${question.id}. Closing the session registration. Any stale requests expire within 45 seconds. Error: ${errorText(cancelError)}`, "error");
						// Never renew a lease with an abandoned, uncancelled Ask.
						if (current === registration) { await close(); await start(ctx); }
						return undefined;
					});
					if (ended?.status === "answered" && !signal?.aborted) return await format(ended);
					throw error;
				} finally {
					stopWatching.abort();
					local.abort();
					presented = undefined;
				}
			}); } catch (error) {
				if (!delegated && !signal?.aborted && !interactionDenied(error)) ctx.ui.notify(`Ask couldn't sync with Trackr, so it didn't return a local answer. Error: ${errorText(error)}`, "error");
				throw error;
			} finally { asksWaiting--; }
	};
	if (!initialOptions.enrollmentOnly) {
		const declaration = {
			name: "ask", label: native.label, description: native.description, parameters: native.parameters,
			approval: native.approval, strict: native.strict, loadMode: native.loadMode, execute: executeAsk,
		};
		pi.registerTool(declaration);
		noteAskDeclaration?.(native, declaration);
	}
	return controller;
}
