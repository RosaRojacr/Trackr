import { closeSync, constants, fstatSync, openSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { basename, dirname, isAbsolute, join } from "node:path";
import type { ExtensionAPI, ExtensionContext } from "@oh-my-pi/pi-coding-agent";

type Image = { type: "image"; data: string; mimeType: "image/png" };
type Request = { operation_id: string; pid: number; incarnation: string; session_file: string; pane_id: string; expires_at_ms: number; images: Image[]; todo_window?: string };
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const incarnation = () => {
    const stat = readFileSync("/proc/self/stat", "utf8");
    return `${readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim()}:${process.pid}:${stat.slice(stat.lastIndexOf(")") + 1).trim().split(/\s+/)[19]}`;
};
function privateJson(path: string): unknown {
	const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
	try {
		const stat = fstatSync(fd);
		if (!stat.isFile() || stat.uid !== process.getuid?.() || stat.nlink !== 1 || (stat.mode & 0o077) !== 0 || stat.size > 48 * 1024 * 1024) throw new Error("The screenshot request must be a private, regular file you own. It can't exceed 48 MiB or have extra hard links.");
		return JSON.parse(readFileSync(fd, "utf8"));
	} finally { closeSync(fd); }
}
function atomicJson(path: string, value: unknown) {
	const temporary = `${path}.${process.pid}.tmp`;
	writeFileSync(temporary, JSON.stringify(value), { mode: 0o600, flag: "wx" });
	try { renameSync(temporary, path); } catch (error) { unlinkSync(temporary); throw error; }
}

/** Transform the guarded native input into an ordinary image-only user prompt.
 * No managed task, model selection, synthetic text, clipboard or desktop action. */
export function installScreenshots(pi: ExtensionAPI, onTodoScreenshot?: (window: string, images: Image[], ctx: ExtensionContext) => () => void) {
    const key = Symbol.for("herdr-trackr.screenshots.v2");
    const registry = globalThis as unknown as Record<symbol, boolean | undefined>;
	if (registry[key]) return;
	registry[key] = true;
    pi.registerCommand("trackr-screenshots", {
        description: "Receive an image-only prompt from Trackr for this session",
        handler: async (_args, ctx) => { ctx.ui.notify("Use Prompt Agent with Screenshots (Alt+Shift+X) in Trackr. This command only accepts requests from Trackr for this session.", "error"); },
    });
	let published: string | undefined;
	const removeCapability = () => { if (published) { try { unlinkSync(published); } catch {} published = undefined; } };
	const publish = (ctx: ExtensionContext) => {
		removeCapability();
		const sessionFile = ctx.sessionManager.getSessionFile();
		if (!ctx.hasUI || !sessionFile || !process.env.HERDR_PANE_ID) return;
        published = join("/tmp", `herdr-trackr-screenshots-${process.pid}.json`);
        atomicJson(published, { version: 2, pid: process.pid, incarnation: incarnation(), pane_id: process.env.HERDR_PANE_ID, session_file: sessionFile, ...(onTodoScreenshot && ctx.mode === "tui" && ctx.agent.kind === "main" ? { todo_screenshots: true } : {}) });
	};
	pi.on("session_start", (_event, ctx) => { publish(ctx); });
	pi.on("session_switch", (_event, ctx) => { publish(ctx); });
	pi.on("session_shutdown", () => { removeCapability(); });
	pi.on("input", (event, ctx) => {
		if (!event.text.startsWith("/trackr-screenshots ")) return;
        const token = event.text.slice("/trackr-screenshots ".length);
        const decoded = Buffer.from(token, "base64url");
        const path = /^[A-Za-z0-9_-]+$/.test(token) && decoded.toString("base64url") === token ? decoded.toString("utf8") : "";
		let request: Request | undefined;
		const validPath = isAbsolute(path) && basename(dirname(path)) === "Screenshots" && /^\.screenshot-prompt-[0-9a-f-]{36}\.json$/.test(basename(path));
		try {
			if (!validPath || !ctx.hasUI || event.images?.length) throw new Error("Invalid screenshot request. No screenshots were pasted.");
			request = privateJson(path) as Request;
			if (!request || !uuid.test(request.operation_id) || basename(path) !== `.screenshot-prompt-${request.operation_id}.json` || request.pid !== process.pid || request.incarnation !== incarnation() || request.pane_id !== process.env.HERDR_PANE_ID || request.session_file !== ctx.sessionManager.getSessionFile()) throw new Error("The screenshot request doesn't match this agent or session.");
			if (!Number.isSafeInteger(request.expires_at_ms) || Date.now() > request.expires_at_ms) throw new Error("The screenshot paste request expired. The images are still Armed.");
			if (!ctx.model?.input.includes("image")) throw new Error("The screenshots are still Armed. To send them, select a model that accepts images.");
			if (!Array.isArray(request.images) || request.images.length < 1 || request.images.length > 20 || request.images.some(image => image.type !== "image" || image.mimeType !== "image/png" || typeof image.data !== "string" || !image.data)) throw new Error("A screenshot request must include 1 to 20 valid PNG images.");
			if (request.todo_window !== undefined && (typeof request.todo_window !== "string" || !uuid.test(request.todo_window) || ctx.mode !== "tui" || ctx.agent.kind !== "main" || !onTodoScreenshot)) throw new Error("Screenshot To-do requires the main terminal session for this Trace Helper window. The images are still Armed.");
			// Validate the turn before acknowledging the paste; commit the in-memory
			// route only after the receipt has been written successfully.
			const commitRoute = request.todo_window !== undefined ? onTodoScreenshot!(request.todo_window, request.images, ctx) : undefined;
			atomicJson(path.replace(/\.json$/, ".receipt.json"), { operation_id: request.operation_id, status: "pasted", pid: process.pid, incarnation: incarnation(), session_file: request.session_file, error: null });
			commitRoute?.();
			return { text: "", images: request.images };
		} catch (error) {
			const message = error instanceof Error ? error.message : String(error);
			if (validPath && request?.operation_id && uuid.test(request.operation_id)) {
				try { atomicJson(path.replace(/\.json$/, ".receipt.json"), { operation_id: request.operation_id, status: "rejected", pid: process.pid, incarnation: incarnation(), session_file: ctx.sessionManager.getSessionFile(), error: message }); } catch {}
			}
			ctx.ui.notify(message, "error");
			return { handled: true };
		}
	});
}
