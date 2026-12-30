// Managed by herdr-trackr-launch (herdr-trackr/omp-launch-v2).
import { lstatSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname } from "node:path";
import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";
const questionsModule = __TRACKR_QUESTIONS_MODULE_JSON__;
const todosModule = __TRACKR_TODOS_MODULE_JSON__;
const screenshotsModule = __TRACKR_SCREENSHOTS_MODULE_JSON__;

const launcher = __TRACKR_LAUNCHER_JSON__;
const config = __TRACKR_OWNING_CONFIG_JSON__;
const apiUrl = __TRACKR_API_URL_JSON__;
const dashboardUnit = __TRACKR_DASHBOARD_UNIT_JSON__;
const statePath = `${config}.extension.json`;
const shellQuote = (value: string) => `'${value.replace(/'/g, "'\\''")}'`;
const recoveryHint = `Check any task that ran or may have run. Never retry it automatically. To disable the Trackr extension, run ${shellQuote(launcher)} --config ${shellQuote(config)} extension disable and restart OMP. To start OMP without extensions, run omp --no-extensions.`;

function extensionEnabled(): boolean {
	try {
		if (!lstatSync(statePath).isFile()) throw new Error("state must be a regular file, not a symlink");
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ENOENT") return true;
		throw error;
	}
	const state: unknown = JSON.parse(readFileSync(statePath, "utf8"));
	if (!state || typeof state !== "object" || Array.isArray(state) ||
		Object.keys(state).length !== 1 || !("enabled" in state) || typeof state.enabled !== "boolean") {
		throw new Error('expected exactly {"enabled":true} or {"enabled":false}');
	}
	return state.enabled;
}

function hasManagedBridge(): boolean {
	// prepare_agent supplies this explicit, private bundle before discovery.
	// Decide at load time: session_start is too late to register slash commands,
	// and sharing a registry across independently deployed bundles is unsafe.
	for (let index = 1; index < process.argv.length; index++) {
		if (process.argv[index] === "--") break;
		if (process.argv[index] !== "--extension") continue;
		const path = process.argv[++index];
		if (path && basename(path) === "bridge.ts" &&
			dirname(dirname(path)) === tmpdir() &&
			/^herdr-trackr-[a-f0-9]{32}$/.test(basename(dirname(path)))) return true;
	}
	return false;
}

export default async function trackr(pi: ExtensionAPI) {
	// The explicitly loaded managed bridge remains independent of this preference.
	try {
		if (!extensionEnabled()) return;
	} catch (error) {
		console.error(`Trackr couldn't load the extension. Invalid settings in ${statePath}: ${error instanceof Error ? error.message : String(error)}. ${recoveryHint}`);
		return;
	}
	if (!hasManagedBridge()) {
        const [{ installQuestions }, { installTodos, installExternalSubagents }, { installScreenshots }] = await Promise.all([
            import(questionsModule), import(todosModule), import(screenshotsModule),
        ]);
        installScreenshots(pi);
		const questions = installQuestions(pi, {
			apiUrl,
			isOpen: async () => {
				try {
					const result = await pi.exec("systemctl", ["--user", "is-active", "--quiet", dashboardUnit], { timeout: 2000 });
					return result.code === 0 && !result.killed;
				} catch { return false; }
			},
		});
		const todos = installTodos(pi, {
			get apiUrl() { return questions.apiUrl; },
			nativeOffline: questions.nativeOffline,
			questionIdentity: ctx => questions.currentIdentity(ctx),
		});
		installExternalSubagents(pi, statePath, todos);
	}
	pi.registerCommand("trackr", {
		description: "Open Trackr, check whether the extension will load next time, or disable it on restart",
		handler: async (args, ctx) => {
			const action = args.trim();
			if (action && action !== "status" && action !== "disable") {
				ctx.ui.notify("Usage: /trackr [status|disable]. Restart OMP for /trackr disable to take effect.", "error");
				return;
			}
			try {
				const result = await pi.exec(launcher, ["--config", config, ...(action ? ["extension", action] : [])], { timeout: action ? 5000 : 130000 });
				if (result.killed) {
					ctx.ui.notify(`The Trackr command timed out. Check its status before trying again. ${recoveryHint}`, "error");
					return;
				}
				if (result.code !== 0) {
					ctx.ui.notify(`${result.stderr.trim() || result.stdout.trim() || "Trackr launcher failed."} ${recoveryHint}`, "error");
					return;
				}
				ctx.ui.notify(result.stdout.trim() || "Trackr dashboard is ready.", "info");
			} catch (error) {
				ctx.ui.notify(`Couldn't run the Trackr command: ${error instanceof Error ? error.message : String(error)}. ${recoveryHint}`, "error");
			}
		},
	});
}
