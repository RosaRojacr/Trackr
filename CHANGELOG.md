# Changelog

## Unreleased (`0.1.0` development)

- After a reboot, `/trackr` can open from a restored OMP pane without closing it. An unused, paused agent that stopped at tab creation no longer blocks other conversations from reopening. Trackr keeps AFK mode and does not replay interrupted tasks.

- Native Context keeps the last verified tree and usage visible during a request. New categories and authored edits remain available while the agent works, and Edit no longer opens a creation form for protected content.
- Context renames built-in categories in the same private editor as authored categories, without changing provider inputs. Narrow breakdowns show token counts and small percentages; partly measured categories show a subtotal instead of a blank.
- Right-click a workspace tab or the header of a named Graph lane to rename or delete that specific workspace or agent. Rename changes only the name; the existing deletion guards still apply.
- The Agents dialog now has a keyboard-selectable **Edit** action between Details and Delete. Compact rename dialogs, cursor-anchored menus and short-window graph controls keep their labels and outlines visible near viewport edges.

- Human-readable application branding is now `Trackr`, including browser/native headers, prompts, help, notifications and new installation titles. Machine identifiers such as `herdr-trackr`, `herdr_trackr` and `herdr-trackr-fastapi`, executable names, imports, paths and serialized formats remain unchanged. The exact systemd ownership marker `Herdr Trackr launcher {identity} {fingerprint}` and existing configured window titles are preserved; renaming ownership markers would break launcher reuse and updater verification. This source change does not claim Mainline deployment.
- Kanban, Graph and ordinary task references now number tasks from 1 within each agent's FIFO order instead of across the project. Task UUIDs, persisted ordering and execution behavior are unchanged.
- Kanban's Done column shares the same border alignment and height as To do and Doing; its Clean-up control no longer offsets the column.
- Trackr’s source and Trackr-authored patch additions are now available under the [MIT License](LICENSE), attributed to Trackr contributors. Third-party terms are unchanged.
- The public repository includes the application, CLI clients, adapter, vendored Rust dependencies, and companion patches. Runtime data and private workstation tools are excluded.
- Both public Cargo packages default to the core build. The documented `--no-default-features` commands also select that build; private review implementations are not distributed.
- The installer refuses to overwrite a locally edited OMP extension or take over another configuration’s extension directory. Reinstall and prefix relocation verify the owning config and exact extension bytes; an unverifiable older extension must be moved aside explicitly.
- Project listing reads membership, bindings and selection from one SQLite snapshot, so a project retired during native discovery cannot disappear halfway through a launcher health check.
- Native Graph no longer reports a previously hovered portal after rotation or camera changes. An explicitly selected connection remains selected. Hovering a workflow node animates its title without recoloring its outline.
- Creating a managed agent in a full project roster returns the documented 409 capacity conflict even when the model catalog is offline.
- Context assignment now returns 404 for a task outside the addressed project, 422 for an inactive Ask User target, and 404 for a missing badge on cancellation. These refusals no longer surface as workflow validation or provider outages.
- When native Ask requires an HTML form, the connector reports that it cannot synchronize that form before creating a broker question. Ordinary offline Ask and structured native Ask retain their original paths.
- AFK and Active show only their first help sentence. Delete no longer shows a hover tip; confirmation behavior is unchanged.
- Clicking a task-kind button selects it and puts keyboard focus on it. Arrow navigation can preview another button without changing the task kind; Enter applies the focused choice.
- The Linux Herdr companion now holds the pane shell during the final occupant check and rename or focus, as it already did for guarded close. If the shell cannot be held or the selected occupant changed, it refuses the action instead of targeting a replacement. Requires a rebuilt companion; the Trackr wire contract is unchanged.
- The operator quickstart uses an isolated native session, explicit companion executables, disposable data and loopback ports. The companion version label alone does not establish native guard support.
- Browser screenshot status ignores stale Refresh replies. After an ambiguous screenshot action, Prompt stays disabled until a fresh valid screenshot read; ordinary board refresh and failed reads cannot lift the lock.

This is not a release tag, redistribution decision or deployed-version claim.

## Deployment update

- **Added Context Menu for agents** — Inspect the selected agent’s published task information in the terminal or browser, search it, and organize a working copy into categories and subcategories without changing the original.
- **Miscellaneous UI changes** — Improved keyboard navigation and focus indicators, clarified workspace and agent controls, and made task numbering consistent within each agent’s queue.
- Drag an inactive task or its checklist to another agent’s Graph lane to reassign it and choose its queue position in one move.
- Managed tasks now report whether they achieved their goal, not just whether the agent’s turn ended. Verified results can settle after a restart; work with uncertain side effects is not replayed automatically.
- Removed the standalone Workflow editor, commands, and API. Kanban, Graph, task connections, and task-local loops remain. Back up the database before upgrading; retired Workflow records are preserved offline and are not run.

## Deployment update

Trackr can enable the live editor for new workspaces without moving existing terminal sessions. Editor-enabled backends now drop inherited capabilities at launch so the private editor socket can open under a user service. Existing workspaces stay on their original terminal service; stock sessions do not gain live editing.

## Deployment update

Read and edit supported agent context from the Context menu. Save and load authored categories and their entries as presets. On appropriately configured installations, managed agents can use `trackr-mcp connect alma`; success requires the live agent to verify a translation. ALMA remains optional. Paired upgrades can now verify retained legacy history against the original enrollment backup without granting the new receiver access to old sessions. This update includes the portable installer source and its tests. It does not distribute native companions or a downloadable installer archive.

## Deployment update

- Keep separate Context drafts while switching entries, save them individually or together, and see when text is read-only. With a compatible private companion, `trackr-context inputs` can change verified inputs for future requests without rewriting past requests or source files.
- Context keeps the selected tab on refresh and lets you scroll Metadata without losing an inline draft. Switching from Graph to Kanban no longer hides cards behind Details.
- Restart recovery can finish interrupted worker cleanup and resume an authorized retry after its recovery terminal exits. An exited worker with incomplete subagent evidence is not replayed. Resource holds no longer consume the recovery deadline. Cleaning up completed prerequisites preserves a dependent task’s result.
- `check-paired-runtime` leaves the private session directory untouched. Startup can clear stale sockets without waiting on a busy listener or removing a socket that is still starting.
- Trackr adjusts task concurrency under memory and CPU pressure and resumes held work gradually as resources recover.
- Assistant Messages keeps published replies readable during work. Human-task and question dialogs show the active question and progress alongside the response controls.
- Opening Trackr from a supported Herdr pane selects its workspace. Agent model changes are checked against the enrolled session, and the dashboards no longer show a misleading monthly quota meter.
- Added a public source verifier for offline builds, regression suites, API compatibility, companion checksums and release contents.
