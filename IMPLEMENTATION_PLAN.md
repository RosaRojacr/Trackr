# Trackr Experimental: unified workspace, OMP plans, and multi-agent workflows

Status: implementation plan, not implemented functionality. This is the consolidated scope agreed in the design discussion. Implement one feature slice at a time and pass its verification gate before proceeding. Coordinate each slice's contract/data/UI changes; do not accumulate them into one untested final cutover. Workspace/project and OMP todo synchronization remain a paired product milestone, but are built and checked sequentially. Intermediate development checkpoints are not deployment authorization or permission to ship incomplete rename-only/UI-only features.

Development checkpoint: workspace/project identity acceptance REOPENED after the user's compliance review. The isolated evidence in `verification/workspace-identity/receipt.json` does not establish product completion: the review launch used a private Herdr session and forced reduced motion, normal creation exposed manual binding, navigation blocked on acknowledgement, and deletion did not synchronize both live surfaces. Workspace corrections take priority; unfinished gate 2 Meta-to-Todo migration and subsequent gates remain paused. No deployment approval is implied.

Corrective implementation checkpoint: automatic create/rename/delete, native-default `Workspace N` creation without a binding form, fresh-workspace import, event-driven membership, responsive client-local selection and normal-motion tab scrolling have passed isolated real-service checks. `verification/workspace-correction/receipt.json` records CPU-only PTY/SIXEL and browser-code/happy-dom evidence, CLI/MCP/FastAPI lifecycle checks, restart/public-handle reuse, lost acknowledgements, real persistence-failure recovery, and deletion that reaps owned execution while retaining history. The reproducible Herdr companion is `native/herdr-workspace.patch` with provenance in `native/herdr-workspace.json`. This does **not** complete intended-session acceptance: installed Herdr `0.8.0` lacks the required durable identity/event capability, and its upgrade/handoff has not been authorized or performed. The installed application/database, actual default Herdr session and existing review window remain untouched. No replacement private window is presented as the intended review build; gate 1 remains open and gates 2–11 remain paused.

Unattended workspace follow-up: transient mutation/creation guards no longer dim eligible dashboard controls, normal pending creation no longer shows uncertainty, and the footer has no status prose or provisional-name message. Actual held-request PTY frames and CPU browser checks are retained in `verification/workspace-ui-stability/`; the pre-fix binary fails the same control-stability scenario. Real native events and preblocked FastAPI changefeeds prove create/rename/delete in both directions, exact-operation replay, last-workspace removal and restart recovery. Review deployment remains isolated: the matching Herdr review client is opened alongside Trackr so both display the same durable workspace identities. This does not authorize or perform replacement of the installed/default Herdr session.

Requested task-agent lifecycle checkpoint: task creation now provisions the exact selected credential-available OMP model immediately in the bound Herdr workspace, with readable `Workspace.Model N` names, same-model reuse, latest-workspace-model menu defaults and last-reference deletion. Luna/Sol/Terra/Astra were exercised through the real catalog, CLI and CPU-only TUI; isolated FastAPI→Rust→Herdr→OMP checks covered collision allocation, model rebinding, duplicate/reorder behavior, abrupt-backend-restart recovery and successful selected-Luna execution. This is the requested temporary ownership rule before context curation, not completion of the full agent roster, concurrency or Todo milestones. Evidence and deployment scope are recorded in `verification/task-agent-lifecycle/receipt.json`; desktop/browser visual verification was not performed.

Codex default-version checkpoint: Herdr/OMP and Trackr prefer the provider-advertised Luna 6, Sol 6.1 and Terra 6.1 variants, while preserving Astra and exact existing task/session selections. GPT-6.1-Luna is not advertised and is not fabricated. The Trackr-compatible OMP companion now negotiates Codex client 0.166.0; native policy/pause support remains intact. Both real PTY menus and real selected-model task completions passed, including legacy explicit-selection preservation. Managed creation now also waits for native interactive readiness so a pending launch name cannot expire after success. Deployment and rollback evidence are in `verification/codex-model-defaults/receipt.json`; this is not a full OMP-version upgrade or completion of later redesign gates.

Persisted-agent recovery correction: unfinished agent-backed tasks now acquire missing idle agents at backend startup and before Play's quota gate, without changing saved models/content or sending prompts. This repairs pre-provisioning tasks and normal-shutdown restarts; Done/human-only tasks remain excluded. Root-cwd validation no longer mistakes a foreground plugin Git subprocess for the owned OMP root. Isolated real FastAPI/CLI/native-agent and CPU-only TUI evidence is recorded in `verification/task-agent-recovery/receipt.json`.

Managed-endpoint correction: duplicate standalone/managed connectors now hand the existing session controller to the first managed root's configured backend before enrollment. This closes the old standalone lease rather than publishing a root-ready identity that exists only on another Trackr installation. Both extension load orders have regression coverage; two isolated real backends, FastAPI, matching CLI, delayed Play and same-session recall passed with quota guards unchanged. Deployment and ownership-cleanup evidence is in `verification/endpoint-handoff/receipt.json`. Human routing remains an explicit authorization boundary, not an automatic successor choice.

Historical Gate 2 native checkpoint: the prerequisite was first resolved in an isolated companion while installed OMP `18.2.6` still lacked the authoritative snapshot and revision/source-guarded durable transition API. `native/omp-todo.patch` supplied the capability; native build, durability/replay regressions, SDK and HUD evidence are in `verification/todo-native-capability/`. Trackr's real CLI/FastAPI/native bridge, manual edits, guarded TUI write-back, replay/stale rejection, session/restart isolation, quarantined import and ordinary managed-task association were exercised in `verification/todo-synchronization/`. Managed association is observe-only and does not grant question permissions. Actual TUI response-loss recovery preserved the exact binding request across project navigation. At that checkpoint neither installed OMP nor live Trackr binaries/services had been replaced; later deployment is recorded above and does not imply completion of remaining redesign gates.

## 1. Release boundary

- Frozen pre-redesign release: `Trackr Nov 02`.
- Earlier `Trackr Oct 30` remains untouched and read-only.
- New redesign work continues in the Experimental checkout; keeping it separate avoids invalidating the running backend's working directory and installed launch configuration.
- Nov 02 preserves current source, lockfiles/vendor, installed executable provenance, a consistent SQLite backup, saves, and the final renderer acceptance evidence. Its exact TUI baseline is SHA-256 `c9c2fb322386d96930dd70b34fa2053142c909d9d53008a8953684a9de197ea7`.
- The frozen backend is rebuilt from the captured source solely for a self-contained static-asset path; the exact previously installed backend is also preserved. The freeze receipt records both identities and verification.
- Frozen launch must clone data into a separate writable runtime; never run or migrate the preserved database in place. Experimental retains its own writable data and installed service on port 18002. Default Nov 02 launch uses port 18004; Oct 30 uses 18003.
- Current installed binaries/configuration and live services are not replaced by this planning/freeze operation. Future redesign builds and tests use private caches and disposable state, not the user's running tasks.
- A snapshot is not a system image: OMP/Herdr, credentials, fonts, external context files, operating-system libraries and session services remain external dependencies. Do not execute the same preserved task from multiple restored releases concurrently.

## 2. Product invariants and terminology

1. A Trackr Project and a Herdr Workspace represent one workspace identity. One-to-one durable binding, not name matching or whichever tab is currently selected.
2. Project owns work; an agent/session executes or observes it. Changing process/session bindings does not change task ownership.
3. Use **Todo list**, **Phase**, and **Todo item** throughout the UI and public contracts instead of Meta Task/Meta child. Preserve existing configured specialist execution when migrating; do not merely rename its labels or discard its agents/models.
4. A checklist item is not automatically an independently scheduled task. Explicit execution links connect plan items to executable work.
5. Graph, per-agent Kanban, mixed Kanban, API and OMP integrations read the same persisted identities and state. Views never become separate queues or duplicate task stores.
6. Agent identity/color, task status, execution dependency, checklist containment and display order are different concepts.
7. Preserve existing work, history, connection revisions, contexts, failure evidence and explicit user authority. No implicit broadening of agent ownership, context sharing or permission to execute.

## 3. Unified project/workspace identity and migration

### Proposed structure

- Workspace/project binding: stable Trackr project ID, stable external workspace ID, display name, working-directory configuration, binding status and revision.
- Agent identity: stable project-owned ID, readable label/short code, persistent color, role/model configuration and explicit session binding. Runtime PID/session instance is not the agent's identity.
- Task definition: stable ID, project, responsible agent or explicit Unassigned, instructions/completion requirements, behavior, priority, context references and execution configuration.
- Todo list: source/session/branch/list-generation identity, phases/items, normalized status, blocker notes, execution links and revision.
- Workflow definition/revision: task/control nodes, dependency edges, branch scopes and bounded loop regions.
- Run/attempt: immutable definition revision, run ID, branch/fork activation, loop iteration, attempt ID, durable outcomes and accepted output references.

Do not duplicate existing records to introduce these concepts. Extend the existing Rust/store/workflow contracts where possible.

### Binding lifecycle

- Audit every existing project, task workspace reference and active/retained session before migration. A project can currently refer to more than one workspace and multiple projects may refer to one workspace; neither case can be silently collapsed.
- Produce a mapping/conflict report. Unambiguous bindings may migrate transactionally. Ambiguous projects remain intact and non-dispatchable until an explicit mapping is recorded; never auto-merge by display name.
- Create, rename, and delete from either surface synchronize one live workspace identity automatically. Normal creation requires no identity/binding form and allocates a default `Workspace N` name; rename remains a separate ordinary action. Persist pending/failed cross-system operations; discover confirmed identities before retrying uncertain creation. Repeated notifications must not create duplicates or rename loops.
- Selection and focus remain client-local. Switching a Trackr tab must not steal OMP focus or move running work.
- Confirmed deletion from either surface removes the counterpart from both live tab lists. Retain required history separately, not as broken live tabs; never mistake connectivity failure for deletion or terminate unrelated sessions. Coordinated deletion preserves scoped impact/authorization safeguards without a manual identity ceremony.
- Import/load creates fresh identities and automatically provisions a fresh counterpart. An imported session/workspace ID is not authority to operate on the original participant.
- Name changes do not move directories, alter filesystem paths, merge contexts or rebind agents.
- Workspace membership and naming do not require execution permission or an explicitly entered working directory. Execution configuration and conversation authority remain separate concerns.
- Use authoritative lifecycle notifications and startup/reconnect reconciliation for prompt membership updates. Strengthen Herdr's supported identity/event capabilities where required rather than exposing endpoint/incarnation/source-witness inputs in normal UI.
- Review launches connect to the intended user Herdr session, use normal animation settings, and keep the installed application/database untouched. Development smoke mutations use disposable owned workspaces only.

Acceptance: create/rename/delete work automatically in both directions with one counterpart and no binding menu; default names are `Workspace N`; existing Herdr workspaces appear without manual refresh; restart/reconnect do not duplicate or capture identities; temporary disconnection does not delete work. Smooth tab scrolling matches the preserved baseline. Rapid selection remains responsive and stale replies cannot replace the selected project's contents or reroute its mutations. Verify the real TUI through CPU-only PTY/SIXEL and inspect persisted/API state before launching the normal review window.

## 4. Canonical OMP todo synchronization

OMP is authoritative for its live session todo transitions; Rust stores the acknowledged projection, bindings and history. Trackr is authoritative for workflow execution and scheduling. There must not be two independently writable checklist authorities.

- Consume successful structured todo results and manual `/todo` edits, not rendered prose or terminal scraping. Failed tool calls do not advance Trackr state.
- Reconcile on session activation, switch, branch, resume, reconnect and shutdown, not only on tool completion. Explicit list replacement/removal and empty snapshots must propagate.
- Preserve pending, in-progress, completed, abandoned and blocked with blocker reason. Do not map abandonment to successful execution or lost connectivity to completion.
- Scope identities to session, branch, list generation and run association. OMP currently targets todo items by content; do not mistake content or display numbering for a globally stable ID. The bridge needs explicit identity reconciliation rather than guessing renames by similar text.
- Trackr edits carry the expected revision and session instance. Apply through the supported OMP transition path; display its acknowledgement and normalized snapshot. Stale edits fail visibly and refresh rather than overwriting a newer plan.
- Ensure manual edits and acknowledgements are durable across resume. The documented RPC `set_todos` is an in-memory operation, not by itself a complete persistence/interactive-session integration contract.
- Preserve historical completed/abandoned items when OMP resume normalizes its live list. Separate current-list projection from historical execution evidence; do not resurrect removed items into the live session.
- Multiple sessions in a project retain separate lists. An observed interactive session can synchronize its plan without granting Trackr permission to inject prompts or schedule work into it.
- Explicitly associate delegated executions with parent items where known. Ordinary tasks also display plans created by OMP; the Todo list task type is not the only surface allowed to show one.
- Preserve OMP's one-active-item invariant within each list. It does not restrict simultaneous execution across agents; checklist progress and runtime progress are separate indicators.

Acceptance: native tool and manual edits round-trip; duplicate/out-of-order delivery is harmless; restart/branch switches cannot mix lists; stale/offline state is visible; no cross-project writes or invented completion.

## 5. Task setup and menu overhaul

### Project/workspace setup

Configure workspace identity/directory, managed agent roster, default model, explicit instructions/context defaults, allowed delegation and concurrency limits once. Show inherited settings and their origin. Existing per-task context isolation remains intact; sharing a workspace does not imply sharing conversation history.

### New/Edit task

- Start with title, instructions and completion requirements.
- Inherit the active project; replace redundant Workspace/Tab/Agent construction with a responsible-agent selector. Unassigned work is allowed but not dispatchable.
- Separate binding an observed conversation from granting managed execution authority. Never commandeer a busy or unrelated pane.
- Behavior-specific sections: Task; Todo list with phases/items and optional explicit execution assignments; Loop with termination/limits; Human action with confirmation; Ask user with exact target binding.
- A secondary Execution section exposes inherited model, explicit override, context assignments and session policy. Do not silently reuse a retained conversation under a conflicting model.
- Preserve one draft across behavior changes and show validation without erasing hidden values. In-flight definitions are immutable; changes create a later revision rather than changing running work.
- Preserve current Meta Task ordered specialist steps as linked executable work during migration. Remove the artificial 2–5 cap from general todo lists while retaining documented resource bounds; do not silently parallelize migrated steps.

### Navigation and actions

- Keep project/workspace tabs and a single shared Graph/Kanban selector.
- Add an Agents surface for roster, color key, bindings, busy/waiting state and authorized delegation settings.
- New menu: Task, Todo list, Split, Join, Loop, Human action and Ask user. Add Todo item is a separate contextual action inside a list, not a second New Task action.
- Connect creates an explicit dependency. Add/move item changes containment. These actions must not be interchangeable.
- Keep Edit, Duplicate, Delete, Save/Load, Orchestrate, Decisions and Refresh; define their scope from selection. Duplicate clears execution/session claims and creates fresh identities, not another live owner.
- Replace the single-current-task playback assumption with project Play/Pause and explicit per-agent controls. Clearly label Pause, Cancel task, Cancel branch and Cancel run; previews enumerate the affected owned work.
- Orchestrate submits validated agent assignments, plan groups, splits/joins and bounded loops into the same model, without executing the proposed work during planning.
- Use existing context-assignment contracts in task setup. Remove unused inactive toolbar placeholders rather than suggesting an unavailable context operation.
- Inspector tabs expose details, dependencies, todo/source binding, assigned context, attempts/activity and structured outputs as appropriate. Join inspectors show branch progress, conditions, winner and cancellation acknowledgements.
- Preserve keyboard access and focus identity; update all shortcuts/help, forms, tooltips, legends, errors, accessibility labels and narrow-terminal variants. Hidden controls must not leave active hitboxes.

Acceptance: every menu action has a real backend contract; drafts survive mode changes; running work cannot be retargeted; TUI/browser/CLI/MCP affordances agree; no dead controls or old Meta terminology remains after cutover.

## 6. Concurrent execution and agent activation

The current ordinary queue and SQLite index allow one Doing task per project. Replace that invariant deliberately: one active managed execution lease per agent/session, with bounded concurrent execution across agents. Keep one serialized authority for project mutations while executing independent work asynchronously; do not create competing schedulers.

- A task is ready only when its dependencies, conditions, ownership, project/agent playback intent, quota and resource constraints permit it.
- Priority orders ready tasks; row position never creates an implicit dependency. Migrated FIFO work receives explicit order-preserving dependencies.
- Project concurrency limits include delegated work. Reserve capacity for forks/delegation without deadlocking a waiting coordinator; its session lease remains held even when it is not consuming an executing-worker slot.
- Activation targets a permitted managed agent or a bounded permitted child role. Busy agents queue work; unrelated user sessions are not interrupted. Record requester, parent task, branch, inputs and receiving identity before dispatch.
- Make delegated work visible. It belongs to its parent branch for completion/cancellation, not a hidden fire-and-forget process.
- Parallel writers require isolated worktrees or explicit non-overlapping/exclusive resource ownership. Published outputs identify their producer run/attempt. No silent source merge or shared-directory overwrite.
- Task states distinguish queued, ready, running, waiting/blocked, cancelling, succeeded, failed, cancelled and skipped. Keep these distinct from OMP todo statuses and project playback intent.
- Preserve quota and human-intervention behavior. Independent branches may continue only under the explicit failure policy; do not turn every isolated failure into either global cancellation or silent success.
- Persist attempt claims and terminal receipts. Duplicate/stale receipts cannot finish a newer attempt. On restart, reconcile uncertain owned work and pause rather than blindly replaying external side effects.

Acceptance: two real agents overlap on isolated work; a third obeys the cap; same-agent execution serializes; delegation is visible/bounded; pause and quota cannot start new work accidentally; restart does not duplicate dispatch.

## 7. Split, Join, conditions and races

Extend the existing workflow All/Any joins and structured result predicates; do not implement another engine beside them. The authoring UI exposes neutral control nodes and explicit scopes.

### Split and cohort

A Split activates selected branches and records the cohort for that run/fork activation/loop iteration. A Join names that scope and its expected incoming endpoints. Unselected branches are recorded explicitly, not guessed from missing results. A required activated branch that later fails/cancels/skips cannot count as success. Later graph edits do not silently add branches to an in-flight cohort.

### Join modes

- **All successful:** every required branch succeeds; otherwise take configured failure handling when success is impossible.
- **All finished:** every required branch reaches a terminal outcome; continue with all outcome statuses, not a false all-success result.
- **All successful + conditions:** success plus an explicit predicate group.
- **First successful result:** first accepted eligible success wins; failed candidates cannot win. If no branch can succeed, take failure handling rather than wait forever.
- **First finished:** first eligible terminal outcome wins, including failure/cancellation. Its status is explicit and the downstream route must handle it.

Join rules can expose a condition group independently of the join mode. A condition based on unavailable loser output cannot be used to declare an immediate race winner; validate data availability and require an explicit waiting dependency when necessary.

### Conditions

Use typed output references and bounded All/Any predicate groups: equality, existence, and supported ordered comparisons with validation. No arbitrary shell evaluation or prose interpretation in a gate. An LLM judgment is an explicit evaluation task producing structured output.

- Missing/wrong-type data is a visible error, distinct from a false predicate.
- A condition over immutable completed outputs takes a true/false route once evaluated.
- Waiting on changing external state is explicit, with an event/poll source, deadline and timeout route; a false completed result must not poll forever.
- Display each input value, result and reason in the inspector. Human approval is tied to the exact run/attempt and cannot leak across retries or loops.
- Loops remain bounded, with explicit back-edges and iteration identity. Revalidate existing restrictions on Any joins inside loops; do not remove them until activation/iteration semantics make them unambiguous.

### Winner and cancellation policy

For First-result joins, configure whether losing branches continue or are cancelled; default the race preset to cancellation. Persist one winner atomically using backend acceptance order, not client clocks. Persist the continuation's eligibility once; this is not a claim of exactly-once external side effects.

- Stop queued losing-branch work; request cancellation of running members and owned descendants.
- Cancel only that fork's losing regions. Never infer cancellation from screen position, kill all work on an agent, cancel shared prerequisites still needed elsewhere, or touch another run/session.
- Validate cancellation boundaries before launch. Reject ambiguous shared-node scopes rather than guessing ownership.
- Default to waiting for cancellation acknowledgement before downstream execution. Show `Winner selected; stopping remaining work`. A timeout leaves an explicit unresolved cleanup state, not a fabricated cancellation or automatic unsafe continuation.
- Preserve losing outputs as history. Late receipts cannot change the winner or dispatch the continuation again.
- Cancellation cannot undo completed writes/network actions. Prefer read-only or isolated race branches and publish only the winner's artifacts through an explicit integration step.

Acceptance: exercise every mode, true/false/type-error/timeout predicates, simultaneous winners, all-candidate failure, duplicate/late receipts, nested delegation, sibling-only cancellation, uncertain cancellation, retries and repeated loop iterations.

## 8. Graph presentation

Use the user's mockup as the structural direction: readable top-to-bottom main flow, visible grouped items, explicit parallel branches and a distinct loop return route.

- Task/agent identity: persistent accent plus readable agent name/short code. Status uses separate marks/text; color is never the only identifier.
- Neutral Split/Join nodes display their rule and progress, e.g. `All successful · 2/3 · Waiting for Reviewer`. Multi-agent list groups do not pretend to have one owner.
- **Required TODO topology: actual root, phase and item nodes.** Each list has a visible main node labelled `TODO` (with its task/list title). Each ordered OMP phase is a separate child node labelled with its Roman numeral, exact phase title and OMP-equivalent progress, e.g. `I. Release freeze · 2/4`. Every checklist item is its own selectable child node connected to that phase. A phase heading plus bullet text inside one large card does not satisfy this requirement.
- Mirror the supplied OMP tree structurally: TODO root → `I. [phase title] · n/N`, `II. [phase title] · n/N`, … → each phase's individual item nodes in source order. Preserve full item text, pending/active/completed/blocked/abandoned state, blocker information and execution associations. Roman numerals and display positions are labels, not identity.
- Completion counts use the same semantics as OMP's canonical list presentation, with explicit state distinctions; never independently count a cancelled execution as a completed checklist item. A display-only OMP preview limit or timed hiding of finished rows must not remove graph nodes.
- Every hierarchy level is expanded and present by default. Do not substitute hover tooltips, the inspector, clipped summaries, or automatic collapsed groups for the requested visible nodes. Wrap long text and grow/layout nodes so labels remain readable. Large trees occupy a pannable/zoomable canvas; off-screen render culling is permitted, semantic omission is not. Explicit user collapse remains available with accurate counts and an Expand all action.
- Use subtle group boundaries to reinforce parentage, but retain the distinct phase nodes and child-item nodes. Keep sibling order and visual attachment unambiguous; a completion updates state/counts without shuffling the tree.
- Add structural acceptance cases for multiple phases, `2/4` progress, long multiline items, blocked/abandoned/completed items, empty phases and large lists. Verify one graph root per list, one phase node per canonical phase and one item node per canonical item, with correct parent links and counts after tool updates, manual edits and reconnects.
- Execution edges and checklist containment have different treatments. Numbering/containment never creates scheduling semantics.
- Keep node geometry and camera stable on status updates. Relayout only structural changes and preserve selection/focus by identity.
- Optional agent-lane grouping and clickable legend highlight/filter without changing execution. Ghost dependency endpoints/badges explain cross-agent work hidden by filters.
- Opaque card/group interiors and inspector regions mask the background. Bound clipping and hit testing follow the same camera transform as rendering.

## 9. Kanban and numbering

Per-agent boards and Mixed are filters/groupings of the same task collection, not copied boards or independent queues.

- Agent board shows assigned work and explicit cross-agent blockers. Mixed shows every agent, optional agent swimlanes and workflow/control items.
- Preserve familiar To do / Doing / Done structure with explicit waiting/failure/cancellation badges or outcome sections; cancelled/abandoned work is never presented as successful Done. Counts and progress distinguish successful from merely terminal outcomes.
- Use stable project task references such as `T-042`; they do not change on reassignment/reorder.
- Workflow stage is a dependency/layout grouping, not a promise of sequential execution. Queue position is a local ready-work priority. Hierarchical todo labels such as `2.3` are display labels, not persistent IDs.
- Mixed ordering: dependency stage (bounded loops treated as groups), then explicit priority, then a stable tie-break. Same-stage items are peers and may run simultaneously.
- Dragging changes priority or explicit assignment only through labelled actions. It cannot silently rewrite dependencies or move ownership to a different project.

## 10. Procedural grid and rendering budget

Use a very faint neutral dot grid beneath graph content. Agent accents are reserved for identity. Grid visibility and snapping are independent; adding a grid does not silently enable snapping.

For world spacing s, zoom z and camera translation (tx, ty), dot centers are x = tx + k(zs), y = ty + j(zs). Compute the visible integer index range and enumerate dots, including dot-radius clipping at boundaries; do not scan every viewport pixel with modulo.

- Choose every second/fourth/etc. world intersection at distant zooms to maintain a minimum screen spacing. Keep origin stable when changing density; account for fractional and negative camera coordinates.
- Compute positions from the transform each frame, not accumulated rounded offsets. No animated grid.
- Keep dots out of foreground occupancy/span/projection calculations. Composite only into genuinely exposed graph background; transparent text pixels inside an opaque card are not exposed background.
- Use a bounded reusable background mask/clip representation or an equivalent proven compositing order. Reuse a suitable neutral palette entry without changing foreground color semantics.
- Procedural generation can be cheap, but dots still add SIXEL bytes and decoder work. Do not assume a static mathematical pattern is free on the terminal.
- Separate header/graph invalidation and cache stable group geometry. Design any retained-image/damage transport against terminal erase/overlap behavior rather than merely skipping retransmission after a clear.
- Retain current allocation bounds and exact foreground output. Do not lower resolution, drop labels/edges, or conceal work to meet a benchmark.

Acceptance: compare grid off/on and old/new renderer at 1917x2160 and 3834x2160, aligned and fractional zoom, sparse/dense graphs, multiple active agents, tab scrolling, long lists and cancellation bursts. Record median/p95, CPU, RSS, allocations and wire bytes; distinguish PTY completion from actual display latency. Maintain readability and document any regression rather than claiming universal improvement.

## 11. Implementation sequence and ownership boundaries

### Confidence and risk

Confidence is high in the ownership/hierarchy/view separation, moderate in implementation feasibility until the first end-to-end slices are exercised, and lowest in migration ambiguity, durable interactive OMP write-back and cancellation under concurrency. This is not a schedule estimate or a claim that those risks are already solved. Revisit dependent designs when a gate reveals a false assumption; do not push uncertainty into later features.

### Sequential feature gates

The frozen Nov 02 baseline and recovery verification are complete. Start new implementation with stage 1 below; do not implement later stages concurrently with an unverified prerequisite.

| Order | Feature slice | Required evidence before continuing |
| --- | --- | --- |
| 1 | Unified project/workspace identity and minimal inherited project setup | Disposable create/rename/reconnect/restart round-trips; ambiguous mappings remain intact and non-dispatchable; selection never retargets work; existing serialized execution is unchanged. Establish minimal session/source identities, not the entire agent-management UI. |
| 2 | Canonical OMP todo synchronization and Meta-to-Todo migration | First prove read-only snapshots from real tool/manual updates and reconnects. Then prove revision-checked write-back and persistence in a separate gate. Verify phase/item status and counts, branch isolation, removal/replacement and no stale overwrite. Preserve legacy ordered specialist execution while migrating every affected label/schema/caller; do not add parallelism here. |
| 3 | Actual TODO root/phase/item graph | Real synchronized lists produce distinct selectable root, Roman-numbered phase/progress and item nodes, all expanded by default. Verify long titles, all statuses, multiple phases, stable layout and fullscreen performance before adding multi-agent graph behavior. Stages 1–3 form the first coherent workspace/todo milestone. |
| 4 | Agent roster, assignment and task setup | Stable agent identity/color, observed-versus-managed bindings, inherited project/model settings and scoped menus work. Reassignment does not duplicate work or capture a busy conversation. Keep execution serialized while validating ownership and forms. |
| 5 | Per-agent and Mixed Kanban | Views show identical underlying task identities/statuses, stable references and explicit cross-agent blockers. Switching/filtering/reordering cannot change ownership or create dependencies; verify keyboard and narrow-layout behavior. |
| 6 | Bounded concurrent execution | Two explicitly independent tasks on fixed managed agents overlap; same-agent work serializes; caps, project/agent pause, quota holds, isolated writes and restart reconciliation hold. Replace the one-Doing-per-project constraint only with tested leases/attempt identities. Preserve migrated FIFO dependencies. No dynamic spawning or races yet. |
| 7 | Explicit Split and All-successful/All-finished Join | Static branches activate once; joins wait for the correct run/iteration cohort, distinguish success from terminal failure and dispatch their continuation once. Exercise unequal durations, failed/skipped required branches, duplicate receipts and restart. |
| 8 | Agent activation and delegation | An agent activates permitted existing/child agents, work appears in the correct branch, busy agents queue safely, and nested work respects limits without coordinator deadlock. Unrelated sessions remain untouched. |
| 9 | Conditions on joins and bounded loop integration | Typed All/Any predicates have correct true/false/missing/wrong-type behavior; external waits have explicit deadlines; human approvals and prior-iteration outputs cannot satisfy the wrong gate. |
| 10 | First-result joins and scoped cancellation | Simultaneous completions choose one durable winner; all-candidate failure terminates correctly; only losing owned branches stop; late results cannot relaunch work; uncertain cancellation remains visible. This is the highest-risk runtime slice and is not bundled with basic parallelism. |
| 11 | Procedural grid and final visual/performance refinement | Grid off/on checks prove hierarchy/foreground visibility, fractional/negative-pan placement, bounded memory and measured fullscreen CPU/wire cost. Verify the complete mixed-agent workflow and all menus, without hiding nodes or reducing quality. |

Menus, help, schemas and affected clients evolve with each feature, not as one last catch-up overhaul. A stage can have smaller internal checkpoints (especially stage 2); none may be called complete with a stub, mock integration, silent fallback or inconsistent caller.

### Gate procedure and stop criteria

For each slice: name the observable contract and failure cases; implement it end to end on disposable state; run focused behavioral checks and the actual runtime smoke; run required cross-crate/API parity validation when interfaces change; compare rendering/resource evidence when relevant; retain the evidence and a recoverable checkpoint; then move to the next feature.

Stop that slice and resolve it before proceeding if ownership is ambiguous, state diverges after restart, duplicate delivery repeats an effect, a destructive operation reaches unrelated work, a UI action lacks a matching contract, or an unexplained material performance regression appears. Do not mask the failure by narrowing tests or deferring the broken contract.

Development checkpoints may be reviewed independently. Deployment remains separately authorized and requires a complete coherent checkpoint with matching migration/binaries/clients and rollback data. Keep workspace/project and OMP todo synchronization together in the first product milestone as requested; a successful identity-only experiment is not a separately shipped integration.

One integration owner controls shared contracts. Independent work inside the currently active slice may be delegated after its contracts settle, but later feature slices do not start before its gate passes. Run shared validation after writers in that slice finish, not during overlapping edits.

Likely affected boundaries: `rust/src/types.rs`, `store.rs`, `queue.rs`, `workflow.rs`, `routing.rs`, `executor.rs`, `questions.rs`, `api.rs`, `mcp.rs`, `rust/assets/omp_bridge.ts`, `omp_questions.ts`, launcher integration, `rust/src/bin/tui/`, `rust/static/`, `agent_tools/src/bin/`, `trackr_fastapi/openapi.json` and existing documentation. Locate actual callers with language-server references where available; these paths are scope, not permission to replace working subsystems wholesale.

## 12. Verification and release gate

- Use disposable projects, workspaces, agents, databases and ports; never the user's live tasks as execution fixtures. Never edit or build inside either frozen release.
- Cover identity collisions, stale edits, session/branch changes, arbitrary todo lengths, real concurrent dispatch, shared-resource exclusion, conditions, cancellation races, restart recovery, loops, import/export and rollback boundaries.
- Test observable contracts and plausible failures, not label strings or source wiring. Keep regression tests for races/isolation/state transitions; use throwaway smoke drivers for ordinary feature proof and remove them afterward.
- At each interface-changing feature gate, run both Cargo crates' all-target checks/tests, regenerate OpenAPI and run adapter tests as required by repository conventions. Exercise real Rust endpoints and FastAPI forwarding with matching TUI/CLI/MCP clients; Python remains transport-only. Repeat integrated acceptance at a release checkpoint; do not reserve all validation for the end.
- Respect the workstation's prohibition on desktop/compositor/browser testing. Verify native interaction with CPU-only actual-TUI PTY/SIXEL runs and compare output/layout evidence. Browser contracts/build/layout logic can be checked without desktop automation; explicitly report the absence of browser visual verification rather than claiming it.
- Preserve renderer controls and raw measurements. No compilation/profiling/decoding alongside timed workloads.
- Before deploying an authorized checkpoint: every feature included in that checkpoint works end to end, schemas/callers/docs agree, ambiguous mappings are not silently resolved, migration and protected-data checks pass, and the candidate has a rollback receipt. The final redesign still requires all features in this plan; checkpoints do not reduce that scope. Never use the Nov 02 preserved database as the migration destination.
- Deployment is a separate controlled operation using verified binaries and a backup of the pre-migration writable database. Once new-version writes exist, rolling back only the executable is unsafe; restore the matching data snapshot or use a separately verified reverse migration.

Definition of done: a project/workspace presents the same work and acknowledged todo progress in OMP, Graph and agent/Mixed Kanban; independent agents run concurrently under explicit dependencies; joins choose and explain outcomes correctly; losing branches cancel only within their authorized scope; state survives restart; menu actions and external contracts agree; performance is measured honestly.

### Experimental iteration 001 checkpoint

Ordinary Graph now groups complete task/checklist/Loop blocks into named, identity-colored lanes in both native and browser clients, with orthogonal cross-lane routing in either direction. This is presentation over current actual native/live managed identities, not the durable assignable roster in this plan. Same-model tasks still share existing model slots; same-project queue execution remains serial.

Real Luna condition handoffs exposed and fixed two ownership/observation defects: a same-model Connection evaluator could remove the source's retained agent during cleanup, and operation-local evaluator prompts without persisted task rows could appear as native user tasks. Operation-local slots now isolate cleanup; exact executor witnesses identify internal prompts, with read-only provenance retained across cleanup races. Both matching and nonmatching real conditions and retained source/destination identities were exercised through isolated Rust/FastAPI/CLI, alongside CPU-only actual-TUI/SIXEL lane verification. See `verification/agent-lanes-iteration-001/receipt.json`.

At iteration 001, stable project-owned roster/assignment, durable colors, bounded per-agent concurrent dispatch and explicit cross-agent dependency/exclusion semantics remained outstanding. Lane presentation and successful serial conditional handoff were not concurrency evidence. No Experimental-to-Main promotion was requested or performed.

### Experimental iteration 002 checkpoint

Project-owned named managed agents now have stable UUIDs, editable names/exact lowercase colors and immutable credential-available models. Explicit task/workflow assignment owns independent same-model conversations; omitted/null creation assignment intentionally retains the visible Shared model agent mode. Native/browser Agents controls and task selectors, HTTP/MCP schemas, `trackr-agent`, task/loop flags and packaged OpenAPI share this contract. Named lanes retain identity/color offline and disambiguate duplicate names/models/colors with UUIDs. Save format 7 remaps roster identities and typed task/workflow/history references into fresh paused imports; original runtime authority is not adopted.

Real Luna source/destination execution and same-model judges proved matching and nonmatching conditional handoff, retained owner isolation and absence of evaluator-prompt tasks. Actual native CRUD/assignment, strict input rejection, omitted-versus-null patch behavior, all five MCP roster operations, foreign-project rejection, save/load and paused backend restart passed against private Rust/FastAPI/Herdr state. Two read-only Luna audits ran. Verification exposed and repaired indistinguishable labels, short mutation/startup deadlines, color coercion, overlapping native model arrows, orphaned UUID wrapping and stale imported workspace inspector labels. Browser Agents now follows Orchestrate like the native toolbar, preserving New Task → Connect → Edit.

Both Cargo crates passed all-target checks/tests (807 application tests, one ignored; 19 agent-tool tests), the 11 adapter tests and production CPU DOM contract passed, and generated OpenAPI matches the packaged schema. Actual CPU-only PTY/SIXEL captures cover both lane directions, offline imports and 100×45/180×70 layouts. PNG ANSI text is reconstructed; no browser/desktop visual automation was used. Five disposable projects, all owned native resources, services, private session/journals, saves and smoke drivers were removed. Evidence: `verification/agent-roster-iteration-002/receipt.json`.

The overall end condition is still unmet. Ordinary same-project execution remains serial. Next slices must provide agent/Mixed Kanban and bounded per-agent execution leases with explicit dependencies/exclusions, project/agent playback controls, truthful active-state projections, safe cancellation and restart reconciliation. Preserve existing FIFO work deliberately rather than treating row position as independent readiness. Continue testing real overlapping named-agent work and concurrent conditional release; serial handoff alone is insufficient. Experimental only: no merge, promotion or installation was performed.

### Experimental iteration 003 checkpoint

Ordinary Kanban now defaults to Mixed and offers project-local agent navigation in both clients (`B` or the agent control). Durable roster identities, task-evidenced native identities, Unassigned and explicitly unavailable selections retain canonical task numbers, statuses and ownership. Idle roster members remain selectable. Graph always shows all lanes; workflow views are unchanged. Selection follows visible IDs through refreshes, and project/view switches retain the local filter. Filtered drag/reorder and Connection authoring reject rather than acting on a subset; saved results outside the filter are revealed without reassignment.

Saved cross-agent endpoints reveal their exact task in Mixed. Native Connections now matches browser read-only saved-record inspection: `⋮` → `Inspect connection` exposes full conditions/endpoints/revision without enabling edits. Narrow native rows prioritize the endpoint and keep compact menu actions visible. Two Luna reviews identified missing project-wide Play/Pause disclosure; both clients now state that hidden work remains in the project queue. Verification also corrected filtered deletion-ghost placement, stale canonical-number geometry keys and insufficiently readable native filter hints. Six focused native regressions and the production browser DOM contract defend the navigation/guard boundaries.

Both Cargo crates passed all-target checks/tests (813 application tests, one ignored; 19 agent-tool tests), as did the 11 adapter tests and production CPU DOM contract. Real Rust/FastAPI/CLI plus actual native PTY/SIXEL verified 180×70 and 100×45 layouts, equal-name agents, canonical numbers 1/3, idle/native/Unassigned/unavailable views, hidden-action rejection, project-local restoration, four Graph lanes and complete saved condition inspection. All durable task fields/order/statuses and the Connection remained unchanged; playback stayed paused. Only live native binding IDs differed from the baseline taken before the intentional private-backend restart. No HTTP/MCP/OpenAPI/save-schema state was added for navigation, and browser/desktop automation was not used.

Both disposable projects, all live tasks/agents/Connections/native tabs/workspaces and owned runtime bindings were removed through the real API. Private services, database/retired receipts, Herdr session, OMP journals and smoke drivers were removed; ports 19291/19292 were closed. Evidence and ten CPU-only captures: `verification/agent-views-iteration-003/receipt.json`.

The overall end condition remains unmet: same-project execution is still serial. Next is bounded per-agent dispatch with explicit dependency/exclusion readiness, project/agent playback controls, truthful multi-active projections, ownership-safe cancellation and restart reconciliation. Prove real overlapping named-agent execution and concurrent conditional release; neither lanes nor serial conditional handoff establish concurrency. Experimental only; no merge, promotion or installation was performed.

### Experimental iteration 004 checkpoint

Before widening dispatch, a regression reproduced an old completion finishing a newer admission of the same task. Ordinary execution now captures the existing durable attempt UUID and fences completion, retry, cancellation, loop progress, owned AFK transitions and running-task replacement against that exact admission and lifecycle state. Generic reads, task JSON, imports and synthetic operations grant no ordinary authority. In-memory loop admission/freezing is attempt-aware; stale completion pauses without clearing newer progress, deferring its failure or advancing routes. Terminal/reset/restart retains the pointer for historical routing/human provenance; successful fresh admission rotates it.

Two actual read-only Luna audits ran. The persistence review exposed an independently callable routing helper accepting an unadmitted task snapshot as completion; its new regression failed before repair. Completion routing is now crate-internal and requires captured authority plus persisted Done/Succeeded. UUID minting moved into the successful admission transaction, removing the public minting helper and obsolete completion wrapper. Ten focused regressions cover stale completion/progress/retry/cancel, manual replacement, AFK/question isolation, serialization/import authority, loop-map isolation and exactly-once routing.

Both Cargo crates passed all-target checks/tests (823 application tests, one ignored; 19 agent-tool tests), all 11 adapter tests passed, and the locked OpenAPI generator produced the unchanged packaged document. Actual CLI → FastAPI → Rust → private Herdr/OMP execution used two named Luna owners and a same-model judge. Graceful interruption/restart remained paused without replay; explicit Play retried the same task with a fresh UUID, then exactly one successful conditional receipt released the other owner. A real loop completed two iterations, retried under the same task ID with progress reset to iteration 1, and retained frozen final evidence across another paused restart. No public payload/schema or UI control changed.

The disposable project, all three tasks, both roster identities, Connection and owned native hierarchy were removed through the API. Live database counts and native hierarchy were empty. Private services stopped; the database/retired receipts, Herdr session, OMP journals, venv and smoke scripts were removed, and ports 19301/19302 closed. Evidence: `verification/agent-attempts-iteration-004/receipt.json`. No browser/desktop/compositor automation, merge, promotion or installation occurred.

The overall end condition remains unmet, and stage 6 is not complete: same-project execution still uses one active ordinary task and the one-Doing constraint. Next is bounded per-agent dispatch with explicit dependency/exclusion readiness, deliberate FIFO migration, truthful multi-active projections, project/agent playback controls and ownership-safe cancellation/recovery. Real overlapping independent agents and concurrent conditional release must be proved before claiming concurrency.

### Experimental iteration 005 checkpoint

Named agents now have durable, independent playback permission (`paused`), exposed consistently through native/browser Agents controls, the scoped HTTP playback route, strict MCP control, `trackr-agent play|pause`, lane/selector status and packaged OpenAPI. Agent Play changes permission only: it never starts a paused project or clears quota. Agent Pause prevents admission and holds active managed turns at their next model/tool boundary without cancelling the attempt. Project pause, owner pause and quota compose independently. The current serial queue deliberately waits at a paused FIFO owner rather than bypassing it; direct Doing rejects a paused target before preemption or order mutation. Save format 8 preserves permission, while version 7/older missing values intentionally migrate to false; imports retain pause with fresh identities and paused project playback.

Two actual read-only Luna audits ran. Regressions reproduced and repaired browser Agent Play incorrectly requiring a ready workspace, and long native roster names hiding the controlled UUID. Native roster identity/status now precedes the name on separate rows. The reported compact-button visibility concern was not reproduced at 80×24: actual controls remained readable and actionable, while the existing 12×8 regression ensures unrenderable buttons leave no mouse hitboxes.

Both Cargo crates passed all-target checks/tests (836 application tests, one ignored; 19 agent-tool tests), the 11 adapter tests and production CPU DOM contract passed, and the official locked OpenAPI generator refreshed the packaged schema. Real CLI/native/MCP → FastAPI → Rust → private Herdr/OMP execution used two same-model Luna owners and a Luna judge. A paused FIFO owner did not start; attempting to start it manually returned 409 without interrupting another active Luna task or changing its attempt/order. An in-flight tool drained while its owner's next tool remained held, with the same execution attempt. Project Pause beat Agent Play, Agent Pause beat Project Play, and final permission release completed exactly one conditional cross-agent handoff without evaluator-task leakage. Save/import preserved independent permissions and rejected foreign ownership; paused backend restart retained the gate, and explicit owner Play released the pending real Luna task without replaying the prior handoff.

Actual CPU-only PTY/SIXEL verification covered 180×70, 100×45 and 80×24 controls, duplicate long names, keyboard/mouse playback, colored Graph permission labels and the cross-agent route. Five captures and the receipt are retained at `verification/agent-playback-iteration-005/`. Both disposable projects, all live tasks/roster identities/Connections/attempts and owned native hierarchy were deleted through the API. Private services, database/retired receipts, saves, Herdr session, OMP journals, venv and smoke drivers were removed; ports 19311/19312 are closed. No browser/desktop/compositor automation, promotion, merge or installation occurred.

The overall end condition remains unmet: same-project ordinary execution still has one active task and the one-Doing constraint. Per-agent playback is complete, but bounded per-agent dispatch, explicit dependency/exclusion readiness, deliberate FIFO migration, truthful multi-active state and concurrent conditional release remain. Prove real overlapping independent agents and ownership-safe cancellation/recovery before claiming concurrency.

### Experimental iteration 006 checkpoint

Ordinary tasks now have explicit `prerequisite_ids` and derived read-only `blocked_by`. Up to 64 distinct ordinary tasks in the same project may be prerequisites; self references, cycles, unknown/foreign/native IDs and null arrays reject. Creation defaults to `[]`; update omission preserves and `[]` clears. Only persisted Done satisfies a prerequisite. New admission checks readiness before preemption, cleanup or reordering; referenced producers cannot be deleted individually. Unresolved tasks may yield to later ready work, while an eligible paused owner remains the existing FIFO barrier. AFK admission retains referenced human prerequisites and can run unrelated ready tasks without inventing answers.

Native/browser create and edit author dependencies atomically, show blocked state separately from failure, and expose canonical prerequisite identities. HTTP, MCP, CLI, shared schemas, packaged OpenAPI and documentation match. Ordinary MCP task tools retain their existing configured-project scope rather than accepting a per-call `project_id`. Save format 9 preserves/remaps prerequisite graphs, recomputes live blockers and rejects invalid graphs before creating a project; older formats migrate absent prerequisites to empty arrays.

Two actual read-only Luna audits ran. Runtime verification used real named Luna owners, a Luna judge and CLI/native/MCP through FastAPI into an isolated Rust backend. A consumer ordered before its producer waited while later ready work ran. Rejected manual admission and referenced-producer deletion preserved another active task's attempt and order. A conditional choice skipped a required producer but left its cross-agent target Todo/Idle with no attempt; explicitly completing the producer released the target exactly once, without another decision. Save/import generated fresh IDs and remapped blockers; paused backend restart preserved them, and explicit Play completed the imported producer/consumer. AFK retained a human prerequisite and its blocked dependent while unrelated Luna work completed; manually starting the retained human rejected before interrupting that work.

Verification exposed two native presentation defects: an empty-prerequisite preamble hid ordinary descriptions, and a verbose blocker-count prefix hid task names in narrow columns. Empty tasks no longer get the preamble; blocked cards use a short label while the inspector retains the full count and IDs. A narrow-caption regression and actual PTY captures confirm the repair. An incorrectly chosen clipped-picker test viewport was corrected to a genuinely clipped 40×16 layout; no picker defect was claimed. The live MCP smoke also caught and corrected documentation that incorrectly promised per-call scope.

Both Cargo crates passed all-target checks/tests (857 application tests, one ignored; 22 agent-tool tests). All 11 adapter tests and the production CPU DOM contract passed; the official locked OpenAPI generator refreshed the packaged schema. CPU-only native PTY/SIXEL verification at 180×70 and 100×45 exercised keyboard/mouse creation and editing, blocked cards, exact prerequisite identity/status and colored cross-agent Graph routing. Native-observation rejection and legacy-save migration were covered by unit tests, not claimed as live smoke scenarios.

All disposable projects, tasks, roster identities, Connections and owned native hierarchy were removed through the API. Live database counts and hierarchy were empty. Private services stopped; the database and retired receipts, saves, scripts, venv, Herdr session and OMP journals were removed, and ports 19321/19322 closed. Seven captures and the receipt are retained at `verification/agent-readiness-iteration-006/`. No desktop/browser/compositor automation, promotion, merge or installation occurred.

The overall end condition remains unmet: same-project ordinary execution still uses one active task and the one-Doing constraint. Explicit prerequisite readiness is complete; bounded per-agent dispatch, resource exclusion, deliberate FIFO migration, truthful multi-active state and concurrent conditional release remain. Real overlapping independent agents and ownership-safe cancellation/recovery must be proved before claiming concurrency.

### Experimental iteration 007 checkpoint

Same-project ordinary execution now supports an explicit persisted `max_parallel_tasks` limit of 1..16. The intentional default 1 retains serial/FIFO and paused-head behavior; higher limits admit independent ready owners in canonical priority order without inventing dependencies. Transactional capacity/owner checks replace the single-Doing constraint. Named identities, shared-model fallback and aliased physical owners remain serial within their own resource. Captured task/attempt ownership fences completion, cancellation, retry and deletion; `QueueState.active_task_ids` reports every active owner in admission order with no singular compatibility alias.

Native Agents → P, browser Agents, the idle-only project HTTP control, strict MCP envelope and `trackr-project parallelism ID LIMIT` share the same contract. Neither configuration nor navigation presses Play. Existing prerequisites still require Done, while saved Connection sources block later automatic admission until the conditional outcome resolves. Earlier owners may overlap the source; actual judge execution waits for their drain. Human/workflow/list/routing operations remain exclusive. Save format 10 preserves the limit and remaps imported dependencies under fresh identities with playback paused; older missing limits intentionally migrate to 1.

Three actual read-only Luna audits covered runtime/persistence, native controls and browser/API/MCP/CLI. Regressions reproduced and repaired late native save success closing a reopened editor, missing compact input focus/cursor, and shutdown falsely retiring unconfirmed individual cleanup after broad close. Integration also repaired promotion drain checks that ignored plural active owners and refused unsupported ownership payloads, without invoking promotion. Real import deletion and post-restart parallelism exposed five-second CLI lifecycle timeouts; CLI/native project mutations and import now use the existing 120-second native deadline. The delayed-response regression failed before repair, and the repaired CLI confirmed a real 24.229-second imported-workspace deletion.

Actual named Luna owners ran bounded commands simultaneously in one disposable workspace. Evidence proves the two-owner capacity limit, same-owner follow-up exclusion, per-agent pause with a live independent peer, rejected capacity/policy mutations without changed attempts, and exact active-peer deletion. Deletion retained its existing explicit-Play requirement and did not cancel the survivor. Graceful backend shutdown drained both live owners and their command processes; restart stayed paused, and explicit Play retried both with fresh attempt UUIDs. A fan-in target remained unadmitted after only one producer completed.

Both matching and nonmatching conditions ran through real Luna judges. The matching source finished while an earlier ordinary owner remained active; later tasks had no attempts. Native timestamps place the earlier owner's final receipt at 05:33:14.930Z and the isolated judge's creation at 05:33:19.993Z. The selected route skipped a required producer but left its target Todo/Idle and blocked; explicit producer execution released the target without a second decision. The nonmatching judge chose `normal` and ordinary producer/target execution completed. Save/import was exercised twice with preserved limit 2, fresh IDs, remapped prerequisites and no autoplay.

Both Cargo crates passed all-target checks/tests: 887 application tests passed, one ignored; 24 agent-tool tests passed. All 11 FastAPI adapter tests, 39 updater tests and the production CPU DOM contract passed. The official locked OpenAPI generator refreshed the packaged schema. CPU-only native PTY/SIXEL verification exercised real mouse/keyboard limit saves, mixed/per-agent multi-active views, colored lanes, selected cross-agent route controls and compact 80×8 input focus. Browser verification used production CPU DOM execution, not browser/desktop/compositor automation. Legacy migration, aliased physical ownership, exclusive-operation conflicts, manual same-owner preemption and uncertain shutdown cleanup were unit-test boundaries, not claimed as live scenarios.

All three disposable projects, their tasks/roster identities/Connections/receipts and owned native hierarchy were removed. Before teardown, all 13 remaining authored tasks had real Succeeded results; the separately deleted active peer was intentionally cancelled. Live database counts and workspace/tab/pane/agent lists were empty. Exact private services stopped, no matching runtime processes remained, ports 19331/19332 closed, and private databases, retired receipts, saves, scripts, venv, Herdr state and OMP journals were removed. Seven captures and detailed evidence remain at `verification/agent-concurrency-iteration-007/receipt.json`.

The requested multi-agent execution/UI end condition is now met in Experimental: actual concurrent owners, colored lanes, conditional cross-agent routing, explicit dependency readiness, coherent controls and ownership-safe recovery are verified. No merge, promotion or installation occurred; the installed service and frozen releases were untouched.
