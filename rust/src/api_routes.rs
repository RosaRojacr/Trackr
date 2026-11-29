// The HTTP router and OpenAPI exporter expand this same manifest. A route cannot
// be added here without its wire contract. Empty brackets mean no request/body.
// Types resolve only in the exporter; default builds do no schema work. Keep
// registration order and handlers here, not in a second route inventory.
// New project/context/orchestration APIs extend this table and their own
// authoritative wire types; anonymous JSON envelopes belong in openapi.rs.
// [project] documents the optional UUID query scope and scope lookup errors.
macro_rules! api_routes {
    ($apply:ident) => {
        $apply! {
            "/api/task-images/import" {
                post import_task_images [crate::types::TaskImageImportRequest] => [crate::types::TaskImageImportResponse], 200, [400, 422, 500], "Atomically import 1..20 explicit regular local image files from the backend host in input order. Require absolute paths, ~/ paths (intentional backend HOME expansion) or local file:// URLs; relative paths and query selectors reject. PNG, JPEG, GIF and WebP are recognized by magic, not extension. Preserve exact bytes as image content blocks, at most 10 MiB each and 32 MiB decoded total. No URL fetch, writes, task/project context, execution or receipt";
            }
            "/api/screenshots" {
                get screenshot_state [] => [crate::screenshots::ScreenshotState], 200, [409, 422, 500], "Read application-wide Screenshots/Armed PNG filenames, Archived count and nullable pending_prompt operation; finish archiving any exact native paste receipt. Root is the backend workdir/Screenshots, not project cwd. No project query selectors";
            }
            "/api/screenshots/take" {
                post take_screenshot [crate::routing::Empty] => [crate::screenshots::ScreenshotState], 200, [409, 422, 500, 503], "Capture the entire Wayland compositor output layout via grim at its native default resolution, without crop or resize, into workdir/Screenshots/Armed. Requires grim and screencopy support. Explicit user action; no automatic capture or project selector";
            }
            "/api/screenshots/prompt" {
                post prompt_agent_with_screenshots [crate::screenshots::ScreenshotPrompt] => [crate::screenshots::ScreenshotState], 200, [404, 409, 422, 500, 503], "Paste all Armed PNG images as one image-only native user prompt to the explicitly selected project owner. Managed UUID resolves only its unique exact live runtime; native targets require exact pane/workspace/tab/name guards. Requires this connector, matching native session, image-capable model and an empty composer. Native input acceptance archives that captured batch; rejection leaves it Armed. Pending/unknown outcomes fence another screenshot prompt without replay; capture and archive-only Clear remain available. No task creation, playback/model change, implicit owner or prompt text";
            }
            "/api/screenshots/clear" {
                post clear_screenshots [crate::routing::Empty] => [crate::screenshots::ScreenshotState], 200, [409, 422, 500], "Move every Armed PNG to Archived without deleting images or prompting any agent. Never overwrites an archived filename. No project selector";
            }
            "/api/presence" {
                get get_user_presence [] => [crate::types::UserPresence], 200, [422, 500], "Read durable backend-wide Active/AFK mode; no project selector";
                put set_user_presence [crate::types::UserPresence] => [crate::types::UserPresence], 200, [409, 422, 500, 503], "Persist global human availability and defer human-dependent work without starting playback; no project selector";
            }
            "/api/maintenance" {
                get get_maintenance [] => [crate::maintenance::MaintenanceState], 200, [409, 422, 500, 503], "Read durable backend-wide admission-only maintenance ownership; current work can finish, queued work waits. No project selector";
            }
            "/api/maintenance/acquire" {
                post acquire_maintenance [crate::maintenance::MaintenanceRequest] => [crate::maintenance::MaintenanceState], 200, [409, 422, 500, 503], "Persist and fence admission-only maintenance for this operation UUID before acknowledgement. Same-owner replay is safe; another owner conflicts. Does not pause active turns or change desired Play/Pause. No project selector";
            }
            "/api/maintenance/release" {
                post release_maintenance [crate::maintenance::MaintenanceRequest] => [crate::maintenance::MaintenanceState], 200, [409, 422, 500, 503], "Release only this operation UUID's maintenance hold; another owner conflicts and already-clear release is idempotent. Wake eligible dispatch without fabricating Play or retrying failed tasks. No project selector";
            }
            "/api/questions" {
                get list_questions [] => [crate::questions::QuestionList], 200, [409, 500], "List global pending shared questions; never infer ownership from selected project";
                post publish_question [crate::questions::PublishQuestion] => [crate::questions::Question], 200, [404, 409, 422, 500], "Publish exact native Ask data for an enrolled session/tool call";
            }
            "/api/questions/{id}" {
                get get_question [] => [crate::questions::Question], 200, [404, 409, 422, 500], "Read one canonical question including its immutable terminal answer";
            }
            "/api/questions/{id}/answer" {
                post answer_question [crate::questions::QuestionAnswer] => [crate::questions::Question], 200, [404, 409, 422, 500, 503], "Commit the first valid answer through the guarded source transition; identical replay is safe";
            }
            "/api/questions/{id}/cancel" {
                post cancel_question [crate::questions::CancelQuestion] => [crate::questions::Question], 200, [404, 409, 422, 500], "Cancel only the originating OMP instance's unanswered request";
            }
            "/api/question-sessions" {
                post register_question_session [crate::questions::QuestionSessionInput] => [crate::questions::QuestionSession], 200, [409, 422, 500], "Enroll or heartbeat an exact OMP instance; 45-second lease, heartbeat at most every 15 seconds";
            }
            "/api/question-sessions/{instance_id}/close" {
                post close_question_session [crate::routing::Empty] => [crate::routing::Empty], 200, [404, 409, 422, 500], "Close an OMP instance and cancel only its outstanding OMP requests";
            }
            "/api/todo-sources" {
                get list_todo_sources [] => [crate::todos::TodoSources], 200, [409, 422, 500], "List global native todo sources without publication tokens; no project selector";
                post publish_todo_source [crate::todos::TodoPublication] => [crate::todos::TodoSource], 200, [404, 409, 422, 500], "Publish or heartbeat an exact token-owned native todo source; never grants project authority";
            }
            "/api/todo-sources/{source_id}/close" {
                post close_todo_source [crate::todos::TodoSourceToken] => [crate::todos::TodoSource], 200, [404, 409, 422, 500], "Close the token-owned source without deleting history or completing work";
            }
            "/api/projects/{project_id}/todo-bindings" {
                get list_todo_bindings [] => [crate::todos::TodoBindings], 200, [404, 409, 422, 500], "List todo source bindings for the explicit path project; never selected project";
                post bind_todo_source [crate::todos::BindTodoSource] => [crate::todos::TodoBinding], 200, [404, 409, 422, 500], "Explicitly accept a source with observe or edit capability and exact source, workspace and binding revision guards";
            }
            "/api/projects/{project_id}/todo-bindings/{binding_id}" {
                delete unbind_todo_source [crate::todos::UnbindTodoSource] => [crate::todos::TodoBinding], 200, [404, 409, 422, 500], "Deactivate an exact revision-guarded binding; preserve history and unresolved delivered effects";
            }
            "/api/projects/{project_id}/todo-lists" {
                get list_todo_lists [] => [crate::todos::TodoLists], 200, [404, 409, 422, 500], "Read current and historical native projections in persisted creation order (oldest first) for the explicit path project. Ordinary graph projection selects the last exact task_id match with workflow null, including absent or historical lists; never infer ownership from title or shared agent. Preserve presence, freshness and native status; closed includes abandoned, not execution success";
            }
            "/api/projects/{project_id}/todo-lists/{list_id}/history" [todo_history] {
                get todo_history [] => [crate::todos::TodoHistory], 200, [404, 409, 422, 500], "Read immutable accepted snapshots and transition evidence in ascending event order; optional limit defaults to 50, maximum 100, cursor is last event ID";
            }
            "/api/projects/{project_id}/todo-lists/{list_id}/transitions" {
                get list_todo_transitions [] => [crate::todos::TodoTransitions], 200, [404, 409, 422, 500], "Read durable pending, applied, replayed, rejected and uncertain transition outcomes for an exact project list";
                post create_todo_transition [crate::todos::CreateTodoTransition] => [crate::todos::TodoTransition], 200, [404, 409, 422, 500], "Submit guarded native intent through an explicit edit binding and current live committed source; operation UUID replay-safe, never optimistic local changes";
            }
            "/api/todo-sources/{source_id}/poll" {
                post poll_todo_source [crate::todos::TodoSourceToken] => [crate::todos::TodoCommands], 200, [404, 409, 422, 500], "Poll at most one native command as its token-owned source; delivery rechecks source, binding and workspace authority";
            }
            "/api/todo-sources/{source_id}/receipts" {
                post receipt_todo_source [crate::todos::TodoReceiptInput] => [crate::todos::TodoTransition], 200, [404, 409, 422, 500], "Atomically record a token-owned native receipt and current projection; late delivery never rolls back source sequence";
            }
            "/api/queue" [project] {
                get queue_state [] => [crate::types::QueueState], 200, [], "Read all active_task_ids in deterministic admission order (empty when idle, no singular alias), desired playback, independent automatic usage hold and durable admission-only maintenance ownership. Maintenance lets current work finish while queued work waits; Play records intent and cannot bypass it. Outstanding completions take precedence over recovered persistence errors, which do not resume playback";
                post control_queue [crate::types::QueueControl] => [crate::types::QueueState], 200, [404, 409, 422, 500, 503], "Set playback intent; Play cannot bypass admission-only maintenance and waits for its owning operation to release. Play during a quota hold arms automatic resumption, Pause prevents it. Unlike maintenance, ordinary Pause also pauses active managed turns at model/tool boundaries. On Linux the backend best-effort inhibits idle lock and sleep across all projects/workspaces while any ordinary QueueState.playing is true, any nonterminal workflow is resumed/stepping (including quota waits), or any orchestration/routing work is active and unpaused. Active/AFK and dashboard visibility do not affect inhibition. Pause, cancel, terminal completion, failure or project closure releases handles only when no other project/scope requests playback; backend shutdown releases them too. D-Bus failures log diagnostics without changing playback. No system timeout changes or forced unlock; explicit user lock remains allowed";
            }
            "/api/usage" {
                get usage_state [] => [crate::usage::UsageStatus], 200, [], "Read backend-wide provider quota windows, automatic hold and reset schedule";
            }
            "/api/usage/policy" {
                put set_usage_policy [crate::usage::UsageGuardPolicy] => [crate::usage::UsageStatus], 200, [409, 422, 500], "Persist usage guard enablement and inclusive 5-hour/weekly thresholds without changing user playback intent";
            }
            "/api/projects" {
                get list_projects [] => [crate::types::ProjectList], 200, [500], "List persisted projects and the selected project, including committed imports whose native workspace provisioning is not yet confirmed";
                post create_project [crate::types::CreateProject] => [crate::types::Project], 201, [409, 422, 500], "Create one project and native workspace automatically; omitted/null name allocates Workspace N; preserve operation UUID for exact retries";
            }
            "/api/project-changes" [project_changes] {
                get project_changes [] => [crate::types::ProjectChanges], 200, [422, 500], "Watch live workspace membership and synchronization errors; optional after UUID waits up to 20 seconds for a new opaque revision";
            }
            "/api/projects/{id}" {
                patch update_project [crate::types::UpdateProject] => [crate::types::Project], 200, [404, 409, 422, 500], "Revision-checked no-focus rename of the bound workspace and project; operation UUID is replay-safe";
                delete delete_project [] => [crate::types::ProjectList], 200, [404, 409, 422, 500, 503], "Close the corresponding native workspace and remove its live project after scoped cleanup; preserve history separately, including when deleting the last workspace";
            }
            "/api/projects/{id}/parallelism" {
                put control_project_parallelism [crate::types::ProjectParallelism] => [crate::types::Project], 200, [400, 404, 409, 422, 500, 503], "Set strict integer max_parallel_tasks in 1..16 (intentional default 1, serial), including while ordinary, workflow, routing, list or cleanup ownership is active. Path project only; query selectors reject. Raising admits eligible work in persisted priority order when same-owner, physical-agent, prerequisite and exclusive barriers permit. Lowering below active count only holds new admissions; running work is never cancelled or restarted. Does not press Play or clear Pause. Project identity, pending-write and unknown-outcome fences still apply";
            }
            "/api/projects/{id}/agent-limit" {
                put control_project_agent_limit [crate::types::ProjectAgentLimit] => [crate::types::Project], 200, [400, 404, 409, 422, 500], "Set required strict integer max_agents in 1..65535 (intentional project default 16). Path project only; query selectors reject. A limit below current managed roster count rejects with 409. Creation at capacity rejects atomically with 409. Independent of max_parallel_tasks and playback; existing agents and tasks are never removed";
            }
            "/api/projects/{id}/reconcile" {
                post reconcile_project [crate::routing::Empty] => [crate::types::Project], 200, [404, 409, 422, 500, 503], "Read authoritative workspace snapshot; restore a cleanly closed queue paused only when its exact binding is Ready. Missing directories require restoring the configured path. Unknown creation or close outcomes remain quarantined and are never repeated; failed actor ownership is never replaced";
            }
            "/api/projects/selected" {
                put select_project [crate::types::SelectProject] => [crate::types::ProjectList], 200, [404, 422, 500], "Persist the selected project; omitted board scope uses this selection";
            }
            "/api/project-saves" [project] {
                post save_project [crate::routing::Empty] => [crate::project_saves::SavedProject], 201, [404, 409, 422, 500], "Save the addressed project into the configured saves directory without changing execution or selection";
                get list_project_saves [] => [crate::project_saves::ProjectSaveList], 200, [422, 500], "List available project saves globally; optional project_id is ignored";
            }
            "/api/project-load" {
                post load_project [crate::project_saves::LoadProject] => [crate::project_saves::LoadedProject], 201, [404, 409, 422, 500], "Validate one save filename before workspace discovery or import writes. Import a fresh selected project with managed Doing paused and archives non-executable. Once committed, return 201 with its exact UUID, workspace_binding.status and warnings even if native provisioning fails or is uncertain. Read back this UUID via GET /api/projects; do not repeat Load. Only ready confirms a native workspace";
            }
            "/api/project-history" [project] {
                get project_history [] => [crate::project_saves::ArchivedProjectHistory], 200, [404, 409, 422, 500], "Read imported historical evidence without restoring executable claims";
            }
            "/api/spaces" {
                get list_spaces [] => [crate::types::SpaceList], 200, [503], "List available workspaces, excluding Trace Helper's independently owned workspace";
            }
            "/api/models" {
                get list_models [] => [crate::model_catalog::ModelCatalog], 200, [503], "List credential-available model selectors and provider metadata";
            }
            "/api/hierarchy" {
                get hierarchy [] => [crate::types::HerdrHierarchy], 200, [500, 503], "Read live workspace/tab/pane/agent hierarchy independently of tasks. focused_agent_id is the exact focused agent or null; Trace Helper is excluded by workspace creation identity. Read-only nullable managed_agent_id identifies an exact named owned runtime. Read-only nullable occupancy_id identifies the exact live occupation of the pane; retain it from selection for rename/delete. native_mutable controls direct rename only. Force deletion independently queue-resolves exact owned managed/shared slots; these annotations never grant adoption";
            }
            "/api/hierarchy/tabs" {
                post create_tab [crate::types::CreateTab] => [crate::types::HerdrHierarchy], 200, [404, 409, 422, 500, 503], "Create a no-focus tab only in a verified project workspace, inheriting its configured cwd";
            }
            "/api/hierarchy/agents" {
                post create_agent [crate::types::CreateAgent] => [crate::types::HerdrHierarchy], 200, [404, 409, 422, 500, 503], "Start an OMP agent with the required exact credential-available model selector in a verified workspace pane; names preserve spaces, dots and case, contain 1..=512 characters, and reject surrounding whitespace/control characters";
            }
            "/api/hierarchy/agents/{id}" [native_agent] {
                put update_native_agent [crate::types::UpdateNativeAgent] => [crate::types::HerdrHierarchy], 200, [400, 404, 409, 422, 500, 503], "Rename the exact opaque native pane ID in place using required workspace_id, tab_id, expected_name and expected_occupancy_id retained from the originally selected hierarchy row. Optional project_id pins the project. Reject stale or foreign targets, unverified occupancy and managed/shared/quarantined roots. The pinned native receiver atomically rechecks occupancy and name. Name only: exactly 1..512 characters, no surrounding whitespace or controls. No adoption, restart, model/color/playback edit or automatic retry; unknown outcomes require readback";
                delete delete_native_agent [] => [crate::types::HerdrHierarchy], 200, [400, 404, 409, 422, 500, 503], "Force-delete the exact native owner, including active work. Supply workspace_id, tab_id, expected_name and the originally selected expected_occupancy_id for live targets; optional project_id pins scope. Omit occupancy only for authenticated historical absence, never to close a live or returned shell. Queue-resolve/cancel exact owned managed/shared slots; native_mutable governs only rename. The receiver compares the original occupancy or exact returned owned shell at close. A final-pane close confirms an empty no-focus Terminal tab first. Keep past tasks, results, workflows and journals; rosters suppress only the exact scoped tombstone. Retained shared tasks do not automatically replace a deleted worker. No automatic replay; unreachable is not absent";
            }
            "/api/hierarchy/agents/{id}/focus" [native_agent_focus] {
                post focus_native_agent [crate::types::NativeAgentTarget] => [crate::types::HerdrHierarchy], 200, [400, 404, 409, 422, 500, 503], "Focus an exact live agent in the explicitly addressed ready project. Required project_id query and workspace/tab/name guards; same-source physical identity and focused pane confirmed by fresh snapshot. Never replay an uncertain focus";
            }
            "/api/managed-agents" [project] {
                get list_managed_agents [] => [crate::types::ManagedAgentList], 200, [404, 409, 422, 500, 503], "List nondeleted durable named managed agents in the addressed project, including unassigned identities provisioned with an owned idle Herdr/OMP runtime at creation. Periodic reconciliation, including while paused, retires owners confirmed absent from the bound Herdr workspace and legacy owners without a runtime or outstanding explicit provisioning intent. An unavailable or incomplete inventory is not proof of deletion; same-name native panes are never adopted. Retired metadata remains historical, never roster capacity or assignment eligibility";
                post create_managed_agent [crate::types::CreateManagedAgent] => [crate::types::ManagedAgent], 201, [404, 409, 422, 500, 503], "Create an independent named identity with exact credential-available model and lowercase #rrggbb color; immediately provision its idle runtime in the verified workspace/cwd. A full project roster returns 409 managed_agent_conflict before model discovery; capacity is rechecked when inserting the identity. Herdr receives the configured name exactly, without project prefix, sequence suffix or word splitting. Installed Herdr rejects duplicate live names globally: surface the collision, never adopt an existing agent or invent a suffix. Stable UUID ownership and retained metadata never merge by name. Native /exit or closing the exact owned Herdr agent retires that owner instead of restarting it. An unreachable server, changed source, or incomplete identity is not proof of deletion. Errors and unknown outcomes require readback";
            }
            "/api/managed-agents/{id}" [project] {
                get get_managed_agent [] => [crate::types::ManagedAgent], 200, [404, 409, 422, 500, 503], "Read one durable roster agent; stale or cross-project IDs reject";
                put update_managed_agent [crate::types::UpdateManagedAgent] => [crate::types::ManagedAgent], 200, [404, 409, 422, 500, 503], "Replace required name, color and exact credential-available model, including during active managed execution. A confirmed model switch applies to subsequent model boundaries while retaining current-call provenance, owner identity, pause state, existing native process/session/conversation/context and past execution evidence; never creates a replacement agent or session. Task-reassignment safety remains unchanged. Native/backend confirmation precedes successful model-change acknowledgement; errors or unknown outcomes must not be treated as success";
                delete delete_managed_agent [] => [], 204, [404, 409, 422, 500, 503], "Force-delete the exact managed owner in any permission/activity state: stop its admission, cancel/drain owned execution and remove exact owned native runtimes and roster projection. Tasks, results, workflows and conversations are retained, not blockers. A paused nonadmissible owner tombstone preserves historical identity while excluding it from lists, capacity, new assignments and automatic reconciliation; retained tasks require explicit reassignment before execution. Unrelated owners, panes and saved session history are untouched. Only confirmed cleanup succeeds; unreachable or unknown outcomes are errors";
            }
            "/api/managed-agents/{id}/playback" [project] {
                post control_managed_agent [crate::types::ControlManagedAgent] => [crate::types::ManagedAgent], 200, [404, 409, 422, 500, 503], "Set named-agent permission only (paused = !playing); project Play is still required and quota/project Pause dominate. Pause holds active managed turns at model/tool boundaries without cancellation. Default limit 1 waits behind a paused FIFO owner; parallel limits 2..16 let independent ready owners proceed; stale or cross-project IDs reject";
            }
            "/api/context-spaces" {
                get list_context_spaces [] => [crate::types::ContextSpaceList], 200, [500], "List shared persisted context spaces in stable creation order";
                post create_context_space [crate::types::CreateContextSpace] => [crate::types::ContextSpace], 201, [409, 422, 500], "Create a file-backed shared context space without overwriting a different existing file";
            }
            "/api/context-spaces/{id}" {
                get get_context_space [] => [crate::types::ContextSpace], 200, [404, 500], "Read one shared context space";
                put update_context_space [crate::types::UpdateContextSpace] => [crate::types::ContextSpace], 200, [404, 409, 422, 500], "Replace one context space after checking its revision and file contents";
                delete delete_context_space [] => [], 204, [404, 409, 500], "Delete an unassigned context space without deleting its file";
            }
            "/api/tasks/{id}/context-spaces" [project] {
                get list_task_context_spaces [] => [crate::types::TaskContextSpaceList], 200, [404, 500], "List context spaces assigned to one owned task";
                post assign_task_context_space [crate::types::AssignContextSpace] => [crate::types::Task], 200, [404, 409, 422, 500, 503], "Assign a shared context to a managed task in the addressed project. Missing or foreign task: 404; active tasks and native observations: 409; inactive Ask User external target: 422";
            }
            "/api/tasks/{id}/context-spaces/{context_id}" [project] {
                delete unassign_task_context_space [] => [crate::types::Task], 200, [404, 409, 422, 500, 503], "Remove an exact shared context assignment in the addressed project. Missing or foreign task, context or assignment: 404; active tasks and read-only native observations: 409";
            }
            "/api/tasks" [project] {
                get list_tasks [] => [crate::types::TaskList], 200, [404, 500], "UI task numbers start at 1 within each resolved agent's FIFO order across statuses, including native observations and connection-only tasks; ownerless tasks form a separate sequence. Numbers repeat across agents and are not identifiers. UUIDs and the complete persisted list remain authoritative for API identity and reorder requests. Confirmed native terminal errors, aborts and length limits return status=done with execution_state=failed and execution_error; this does not mark their work successful or change managed retry. Read the atomic snapshot in persisted mixed chronological order: managed tasks and read-only native Herdr prompt/steering observations with native_source provenance. New ordinary native prompts follow completed/history observations and precede unfinished managed work, preserving older observed prompt order. Steering follows its observed or corroborated managed parent and earlier steering for that parent, never becoming managed queued work. Every non-null source requires steering:boolean and parent_prompt_id:string|null; legacy missing fields load as false/null (absence of captured classification). Steering means a persisted user-attributed user message explicitly marked steering:true. Its parent is the nearest preceding non-steering native prompt entry ID on the same ancestry, including managed prompts, not a Task UUID; null if none or for ordinary prompts. Native titles use OMP Prompt - Nov 4, 14:32 or OMP Steering - Nov 4, 14:32 (ASCII hyphen): persisted native message creation time in the backend local timezone at projection, English short month, unpadded day, 24-hour HH:MM. Missing/invalid timestamps use the matching OMP Prompt/OMP Steering - time unavailable, never current time. Save/import preserves titles and classification; live observations refresh legacy labels. Managed titles are unchanged. Native descriptions retain exact persisted message text; images retains attachments. Steering is independently visible using existing observation boxes and follows its prompt group's evidence, not a new TaskKind or executable task. Active observations enter Doing directly, outside the managed queue. Nullable native_source.todo contains exact-prompt committed journal checklist phases and initializing/latest source entry IDs; it grants no Todo edit/source authority and never attaches by shared session. Observations never execute or own agents; explicit Duplicate/replay Connect creates separate managed copies. default_model ignores observations. Includes ordering version, exact managed agent bindings and read-only subagents: captured native child identity, role, assignment, status and nullable result, not roster membership or authority to dispatch. Read-only nullable loop_progress reports the current admitted Agentic Loop iteration and elapsed_ms counted by its existing deadline after existing usage-wait exclusion, never child count. Live snapshots advance; persisted iteration-boundary/final evidence freezes after terminal outcome or restart. Fresh attempts/duplicates reset progress; save/import retains historical evidence. Null means no captured progress, not proof of zero iterations. Read-only nullable execution_activity is fresh owned managed execution evidence: running means a model request, tool or owned verifier is in flight, including after Pause is requested; paused means a confirmed boundary hold with no such work; waiting means an active attempt without current work or a hold. It never replaces retained execution_state. Null means unavailable or stale live evidence, never inferred activity from permission, project Play or a historical Running row. Evidence is fenced to the current task/project/owner/admission and native run/session/process identities and is not persisted as execution authority. Save/import clears live activity to null, including historical Task snapshots, instead of reviving or rejecting that read-only evidence";
                post create_task [crate::types::CreateTask] => [crate::types::Task], 201, [404, 409, 422, 500, 503], "Create a task and immediately provision or reuse its assigned workspace agent without executing. trigger_mode accepts fifo (default), fifo_entry_connection_only_exit, connection_only_entry_fifo_exit and connection_only. Null/unknown modes reject. Connection-only entry requires a fresh selected saved Connection per attempt, never manual Doing or FIFO retry. A completed Connection-only exit stops automatic continuation on that owner; an explicit manual FIFO-entry start or selected Connection starts a new segment. Selected targets still obey prerequisites, project playback, owner pause and capacity. Workflow task operations accept only fifo. Optional prerequisite_ids defaults to [], rejects null, and accepts at most 64 unique ordinary-task UUIDs in this project; self/cycles/unknown/foreign/native references reject with 422. blocked_by is read-only; only persisted Done satisfies prerequisites. Named agent_id selects an independent durable roster identity and inherits its exact current selected model when model is omitted/null; conflicting models reject. Change an owner's model through the managed-agent update route, preserving its existing native context. Omitted/null agent_id uses Shared model agent mode: omitted/null model inherits default_model, mapping only openai-codex gpt-5.6-luna to gpt-6-luna, gpt-5.6-sol/gpt-6-sol to gpt-6.1-sol and gpt-5.6-terra/gpt-6-terra to gpt-6.1-terra. Explicit selectors stay exact; unavailable preferences fail visibly. First shared-model agent task requires explicit selection. Human-only and Ask User tasks cannot have named assignment. Default (standard) accepts omitted/null task_config for ordinary work or a native configuration: type:todo_list for a checklist, or type:subagents with 1..16 uniquely named child assignments. Neither is a task kind. Configuring children does not dispatch them; admitted execution must prove their native completion. Configured checklists execute sequentially: null/omitted item execution means root-agent work, explicit assignments retain their specialist/model. Success requires all native items completed; explicit phases [] is zero-work native initialization. Optional images is an array of OMP objects with type:image, data:strict standard base64 and mimeType:image/png,image/jpeg,image/gif or image/webp; omitted means [], null rejects. Maximum 20 images, nonempty decoded content, 10 MiB each and 32 MiB total; HTTP body cap 48 MiB. Images persist through duplicate/save/load and managed execution";
            }
            "/api/tasks/completed" [explicit_project] {
                delete cleanup_completed_tasks [] => [crate::types::CleanupCompletedResponse], 200, [400, 404, 409, 422, 500, 503], "Atomically delete every persisted Done task in the explicitly addressed project, irrespective of owner, returning deleted_ids in board order. Empty boards succeed. Detach deleted Done prerequisites from surviving tasks in the deletion transaction, preserving their other prerequisites and status. Refuse unresolved routing and unconfirmed owned runtime cleanup; never cancel active work, alter playback, or prompt an agent. Native observations are removed and suppressed only in Trackr; Herdr history is unchanged";
            }
            "/api/tasks/order" [project] {
                put reorder_tasks [crate::types::ReorderTasks] => [crate::types::TaskList], 200, [404, 409, 422, 500, 503], "Reorder managed IDs within the existing managed slots of the persisted mixed order using the snapshot's expected ordering version; include every task ID exactly once and keep every native observation at its current absolute index";
            }
            "/api/tasks/{id}/duplicate" [project] {
                post duplicate_task [crate::routing::Empty] => [crate::types::Task], 201, [404, 409, 422, 500, 503], "Duplicate as fresh To-do, immediately provisioning or reusing its exact-model managed agent without starting playback. Managed tasks copy configuration, images, contexts, prerequisite_ids and trigger_mode, not execution history, connections or connection admission grants; connection_only copies must receive their own selected Connection. blocked_by is recomputed. Native observations, including offline/archived saved prompts, create independent managed Standard fifo tasks from the exact persisted user-prompt description, images and model, without native_source, checklist/session state or authority over the original session";
            }
            "/api/task-lists" [project] {
                post create_task_list [crate::types::CreateTaskList] => [crate::types::TaskList], 200, [404, 409, 422, 500, 503], "Generate and persist a task list with selected-model workspace agents provisioned for its model-driven tasks; new generation rejects during admission-only maintenance";
            }
            "/api/tasks/{id}" [project] {
                patch update_task [crate::types::UpdateTask] => [crate::types::Task], 200, [404, 409, 422, 500, 503], "Update a managed task; title is required, and omitted or null description clears it. trigger_mode accepts fifo, fifo_entry_connection_only_exit, connection_only_entry_fifo_exit or connection_only; omission preserves, null rejects, changing while active rejects. Mode edits grant nothing; Connection-only entry requires a selected saved Connection each attempt, not manual Doing or FIFO retry. Omitted prerequisite_ids preserves dependencies, [] clears, null rejects. Accept at most 64 unique ordinary-task IDs in this project; self/cycles/unknown/foreign/native IDs reject with 422. blocked_by is read-only; only persisted Done satisfies prerequisites. Admission obeys project capacity and same-owner exclusion. Omitted agent_id preserves assignment; null selects Shared model agent mode. Named assignment fixes model; conflicting mode/model and in-flight retargeting reject. Human-only and Ask User tasks cannot have named assignment. Changing assignment/model provisions or reuses the exact owned workspace agent, never an observation. Omitted images preserves, [] clears, nonempty replaces, null rejects; creation limits apply. Read-only native observations reject with 409";
                delete delete_task [] => [], 204, [404, 409, 422, 500, 503], "Bodyless task deletion. A Done task can be deleted even when referenced: atomically detach its prerequisite links and retain all dependent tasks. Referenced unfinished tasks reject with 409 before cancellation or cleanup. Native observations: remove only the Trackr row and durably suppress its exact source prompt, including Running/Doing observations; never cancel native work, alter Herdr session/history or pause managed playback. Archived observations can also be removed locally. Managed tasks: cancel unresolved routing decisions referencing this task without an answer, choice or traversal; retain history and await owned routing cleanup. Related routing cancellation pauses playback until Play. Uncertain cleanup retains ownership and rejects deletion. Active shared-agent tasks reject before cancellation; a last-reference active task retains safe cancellation. Release Shared model agents only after their last task reference; named roster base runtimes remain owned and idle until roster deletion. If active-task cancellation closes a named owner's root, restore its idle runtime before success without a prompt or Play; failed restoration is an error. Task-local context runtimes still close with their task";
            }
            "/api/tasks/{id}/status" [project] {
                patch set_task_status [crate::types::SetStatus] => [crate::types::TaskStatusResult], 200, [404, 409, 422, 500, 503], "Change managed task status; explicit Todo/Doing requeue may authorize a replacement for a deleted shared worker, unlike project Play. Deleted named owners still require reassignment. Connection-only entry modes reject manual Doing/start with 409, because only a selected Connection authorizes its next attempt. New Doing admission rejects unresolved prerequisites with 409 before cancellation or cleanup. Only persisted Done, including explicit manual Done, satisfies prerequisites; skipped, failed, deleted, running and Todo do not. Already Running or Done work is not retroactively blocked. New admission also rejects during maintenance, and otherwise starts after safe cleanup and quota checks. Limit 1 preserves legacy preemption; parallel mode may preempt only a conflicting same-owner task, never unrelated owners. Capacity, paused-target and exclusive-barrier conflicts reject before cleanup or order changes. Read-only native observations reject with 409 before cancellation. While AFK, eligible user-interaction tasks return a confirmed deletion receipt instead of a Task";
            }
            "/api/workflows" [project] {
                get list_workflows [] => [crate::openapi::WorkflowList], 200, [500, 503], "List versioned workflow definitions";
                post create_workflow [crate::workflow::WorkflowDefinition] => [crate::workflow::Workflow], 201, [404, 409, 422, 500, 503], "Create a durable conditional workflow";
            }
            "/api/workflows/validate" {
                post validate_workflow [crate::workflow::WorkflowDefinition] => [crate::openapi::WorkflowValidation], 200, [422], "Validate graph, conditions, bounded loops and logical arrow limits without writing";
            }
            "/api/workflows/{id}" [project] {
                get get_workflow [] => [crate::workflow::Workflow], 200, [404, 422, 500, 503], "Read a current workflow revision";
                put revise_workflow [crate::workflow::RevisionInput] => [crate::workflow::Workflow], 200, [404, 409, 422, 500, 503], "Publish an immutable revision; existing runs remain pinned";
                delete delete_workflow [] => [], 204, [404, 409, 422, 500, 503], "Delete the exact workflow definition UUID in the path; retained run references prevent deletion";
            }
            "/api/workflows/{id}/runs" [project] {
                post start_workflow [crate::workflow::StartInput] => [crate::workflow::WorkflowRun], 201, [404, 409, 422, 500, 503], "Create a paused run with explicit inputs; new workflow starts reject during admission-only maintenance";
            }
            "/api/workflow-runs" [project] {
                get list_workflow_runs [] => [crate::openapi::WorkflowRunList], 200, [500, 503], "List durable workflow runs";
            }
            "/api/workflow-runs/{id}" [project] {
                get get_workflow_run [] => [crate::workflow::WorkflowRun], 200, [404, 422, 500, 503], "Inspect a pinned graph, visits, attempts, outputs and history";
            }
            "/api/workflow-runs/{id}/control" [project] {
                post control_workflow [crate::workflow::Control] => [crate::workflow::WorkflowRun], 200, [404, 409, 422, 500, 503], "Control or reconcile a workflow run; new resume/step admission rejects during maintenance while already-active work can finish. Writes are never automatically retried. On Linux the backend best-effort inhibits idle lock and sleep for nonterminal resumed/stepping workflows, including quota waits, OR-aggregated with ordinary QueueState.playing and active unpaused orchestration/routing work across all projects/workspaces. Active/AFK and dashboard visibility do not affect inhibition. Pause, cancel, terminal completion, failure or project closure releases handles only when no other project/scope requests playback; backend shutdown releases them too. D-Bus failures log diagnostics without changing playback. No system timeout changes or forced unlock; explicit user lock remains allowed";
            }
            "/api/workflow-runs/{id}/complete" [project] {
                post complete_workflow [crate::workflow::Completion] => [crate::workflow::WorkflowRun], 200, [404, 409, 422, 500, 503], "Complete an exact waiting manual attempt; stale or conflicting receipts fail";
            }
            "/api/connection-defaults" {
                get connection_defaults [] => [crate::routing::ConnectionDefaults], 200, [422], "Read managed code directory and connection bounds without creating files";
            }
            "/api/connection-files/browse" {
                post browse_connection_files [crate::routing_code::BrowseInput] => [crate::routing_code::BrowseResponse], 200, [422], "Browse local code files with bounded recursion; never execute or compile";
            }
            "/api/connection-files/inspect" {
                post inspect_connection_file [crate::routing_code::InspectInput] => [crate::routing_code::InspectResponse], 200, [422], "Inspect source, digest, language, runtime and finite return contract without execution";
            }
            "/api/connections" [project] {
                get list_connections [] => [crate::openapi::ConnectionList], 200, [500, 503], "List shared source routing groups";
                post create_connection [crate::routing::SaveBody] => [crate::routing::Connection], 200, [404, 409, 422, 500, 503], "Save routing between tasks assigned to any agents in this project. kind:unconditional means zero conditions, model:null, code:null and human_message_mode:written: parent completion resolves choice:all and atomically resets/selects every exact destination without interval skips, respecting each prerequisite and admission gate. kind:composite requires composition:{operator:and|or,conditions:[2-4 distinct human/linked_code/pre_coded/llm_judge entries]}, root description empty, model/code null, written mode and no shared option conditions. Each child has description/model/human_message_mode/code/criteria; Judge/Precode criteria map every option UUID to its text, Human/Linked use an empty map. AND intersects child selections; OR unions them. Human is actually answered before automation. Timeout applies per condition. Composite results are normal or canonical selection:N (decimal option-order bitmask 1-31), with selected UUIDs and child receipts in context. Composite selection always grants only exact selected targets, without interval resets. Singular kinds retain exclusive ordered branch/loop semantics. A selected choice grants one attempt to a Connection-only-entry target. Normal/unselected choices grant nothing; Save itself grants nothing. Code requires explicit approval; generate the Precode single-condition projection and supply its generation_id even inside a composite. Native endpoints reject with 409 unless replay_native_tasks:true (default false), which creates/provisions one managed Standard To-do per distinct native endpoint from its exact saved prompt/model and atomically saves rewritten references. Originals remain immutable, no playback starts, and failures roll back tasks/connections and compensate ownership. Read resulting refs and refresh tasks; never automatically retry an uncertain Save";
            }
            "/api/connections/{id}" [project] {
                get get_connection [] => [crate::routing::Connection], 200, [404, 422, 500, 503], "Read a connection revision and approved code provenance";
                put update_connection [crate::routing::SaveBody] => [crate::routing::Connection], 200, [404, 409, 422, 500, 503], "Revise a connection using expected_revision; preserve source, option IDs and bounds. Use unconditional for zero conditions, existing singular kinds for one, or composite with an explicit and/or operator and 2-4 distinct condition configurations. Composite AND intersects per-condition selected destinations; OR unions them. Human answers first; each condition retains its model, code approval, criteria and per-condition timeout. Unconditional and composite fanout select exact targets without interval skips; each target retains prerequisites and admission gates. Singular kinds retain exclusive selection. Save/revision never grants execution authority. Generate a single Precode projection and approve its generation_id when that condition is enabled. Native destinations require explicit replay_native_tasks:true (default false) and become independently provisioned managed copies of exact saved prompts/models. Copies and new revision save together, with rollback/ownership compensation on failure. Original observations and historical revisions stay immutable. Response contains resulting refs; refresh tasks. Never starts playback";
                delete delete_connection [] => [], 204, [404, 409, 422, 500, 503], "Remove future routing while retaining historical evidence";
            }
            "/api/connection-generations" [project] {
                get list_connection_generations [] => [crate::openapi::GenerationList], 200, [500, 503], "List generation jobs to reconcile uncertain responses before retrying";
                post create_connection_generation [crate::routing::GenerationInput] => [crate::routing::Generation], 200, [404, 409, 422, 500, 503], "Start asynchronous code generation from kind:pre_coded only. For a composite, project its Precode condition onto the shared source/options/labels/bounds, moving its criteria map into options[].condition; do not submit composition. Poll then explicitly approve the returned generation_id on singular or composite Save. New generation rejects during admission-only maintenance. Generation may read native saved prompt endpoints without creating replay tasks or controlling original sessions; saving those endpoints additionally requires replay_native_tasks:true";
            }
            "/api/connection-generations/{id}" [project] {
                get get_connection_generation [] => [crate::routing::Generation], 200, [404, 422, 500, 503], "Read generation status, source and digest";
            }
            "/api/connection-generations/{id}/cancel" [project] {
                post cancel_connection_generation [crate::routing::Empty] => [crate::routing::Generation], 200, [404, 409, 422, 500, 503], "Cancel a generation job without activating code";
            }
            "/api/connection-decisions" [project] {
                get list_connection_decisions [] => [crate::openapi::DecisionList], 200, [500, 503], "Inspect human waits, outcomes, context and diagnostic receipts";
            }
            "/api/connection-decisions/{id}/resolve" [project] {
                post resolve_connection_decision [crate::routing::ResolveInput] => [crate::routing::Decision], 200, [404, 409, 422, 500, 503], "Submit one exact human choice, including normal; stale receipts fail";
            }
            "/api/connection-decisions/{id}/control" [project] {
                post control_connection_decision [crate::routing::DecisionControl] => [crate::routing::Decision], 200, [404, 409, 422, 500, 503], "Reconcile or cancel a decision; cancellation never authorizes dispatch";
            }
        }
    };
}

pub(crate) use api_routes;
