# Lightweight rendering and scheduling design

**Status:** Architecture proposal with implemented, measured subsets. Sections 12–13 record accepted changes, rejected experiments and acceptance limits; the full architecture and all performance gates are not complete.

**Scope:** Trackr native graph, project tabs, input/presentation scheduling, terminal transport, and background project activity. This document records the researched design and a reproducible evaluation protocol. It does not authorize deployment, a renderer rewrite, API changes, or changes to graph/gesture semantics.

[DESIGN.md](DESIGN.md) remains authoritative for existing behavior. [AGENTS.md](AGENTS.md) governs safety and interface parity. Recommendations are design judgments, not measured speedup claims. Numerical thresholds are proposed engineering gates; only the explicitly scoped results in sections 12–13 are achieved measurements.

## 1. Objective and meaning of optimal

Make interaction latency depend primarily on visible and changed work, rather than total graph size or queued historical frames. Bound memory, background wakeups, and terminal traffic without reducing visual fidelity or changing task execution.

No finite benchmark proves global optimality. Here, **best measured tradeoff** means:

1. Behavioral and visual correctness gates pass.
2. Latency and resource gates pass on the declared workload matrix.
3. Controlled ablations show which mechanisms earn their complexity.
4. No tested configuration materially improves latency, CPU, memory, or output traffic without a meaningful cost elsewhere.
5. The selected configuration is the simplest non-dominated candidate within the measured uncertainty.

Passing against the old installed binary alone is insufficient. Compare against current Experimental source, individual optimization stages, and simpler alternatives. Report unsupported or unmeasured conditions explicitly.

### Non-goals

- Importing Chromium, Qt, or a generic scene-graph framework.
- Changing routing order, port/lane rules, FIFO semantics, graph data, or hit ownership.
- Silently disabling animation, removing labels/edges, lowering resolution, or switching to text-only mode to meet a performance target.
- Retaining a bitmap of the entire graph or a complete renderer for every project.
- Adding threads per project/edge, unlimited pending snapshots, or caches without byte accounting.
- Treating GPU utilization, average FPS, or test counts as evidence of responsiveness.

## 2. Evidence and provenance

The [installed-app report](verification/resource-mission-rnzid3p3/report.json), [graph summary](verification/resource-mission-rnzid3p3/graph-summary.json), [backend controls](verification/resource-mission-rnzid3p3/backend-idle-scaling.json), and [tab report](verification/.tabs-lag-ZcUFvV/summary.json) are the baseline evidence.

| Observed scenario | Result | Interpretation boundary |
|---|---|---|
| 1,000 tasks, no authored edges | Median pan about 12.85 ms | Application-side PTY completion |
| 1,000 tasks, 3,942 authored edges | Median pan about 19,441 ms | CPU time approximately wall time; not a display measurement |
| Graphical tabs in Kanban | Paced median about 12–13 ms | Text-only contrast about 1.1 ms, not an equivalent-quality candidate |
| Graphical tab input at 100 Hz | About 1.0–1.5 seconds final backlog | Rendering historical work can outlive input |
| 100 empty projects, no UI client | About 88.5% of one core | Cached database work; physical read bytes were zero |
| Graph trials | Maximum observed RSS below 77 MiB | No observed swap/major faults; not a future memory allowance |

Baseline viewport: 160×50 cells, 9×20 pixels per cell, 1440×1000 pixels. Graph fixtures used standard To-do/Idle tasks and forward authored connections at offsets 1, 5, 17, and 35, within four authored ports plus FIFO. Playback remained paused.

Recorded executable SHA-256 identities:

- TUI: `7f74ea83cf1501eda2ed7760c5061266310d56d3a27ab283f6eb27506f9c5dc3`
- Backend: `8788b72abc87f279a29e84cc5d89050dec19653c147d279d4159236b7a3f75c3`

Limitations: small sequential samples; no confidence intervals; some timings identify the next completed synchronized output rather than the exact event's frame; no Foot decode/composition or input-to-photon timings. A debugger stack identified JSON equality inside arrow drawing but was not a statistical profile. Historical temporary harness scripts were removed; hashes are provenance, not runnable tooling.

**Installed and Experimental are different baselines.** Experimental already includes bounded world-route/run retention, viewport clipping, glyph caches, raster reuse, input batching, and synchronized output. Verify each baseline's executable identity. Do not attribute proposed or source-only improvements to the installed measurements.

## 3. Architecture

### 3.1 Ownership and representations

Keep the current Rust model and project mutation owners. Rendering consumes an immutable, internally consistent view; it does not own a second mutable task database.

Separate these representations and their validity:

1. **World geometry:** node bounds, resolved identities, ordered routes, compact route runs, portal metadata, and optional visibility index.
2. **View state:** project/view identity, camera, per-column transforms, clips, selection, hover, and current animation time.
3. **Paint representation:** stable ordered primitives referencing retained geometry, text runs, and styles.
4. **Raster resources:** glyph masks, bounded surfaces/tiles, palette and sampling identity, encoded output.
5. **Submitted terminal state:** the last fully submitted text/image composition, independently valid from application raster caches.

Use explicit revision domains and existing structures, not a general dependency engine. A revision advances only for a relevant semantic change. Every mutation path must participate; counts, pointer identity, or a hash alone are not valid substitutes for exact cache validity. Preserve current exact-key checking until replacement invalidation is proven, including same-count edits.

| Change | Invalidate | Must remain reusable |
|---|---|---|
| Pan/zoom | Camera, visibility, affected raster/output | World route geometry |
| Hover/selection/shimmer | Affected style/overlay and output | Layout and routes |
| Tab-strip scroll without project selection | Header composition/output | Graph geometry and raster where terminal state permits |
| Label edit | Text; layout/routes if bounds change | Unaffected geometry |
| Topology/node-position edit | Geometry generation and dependent index/raster | Unrelated UI regions |
| Palette/font/cell metrics change | Dependent raster, encoding, terminal state; layout if metrics affect it | Only resources whose full validity survives |
| Project switch/resize/terminal reset | Relevant view, clipping, output lifetime; geometry if layout changes | No resources from a mismatched project/generation |

Panning can change every viewport pixel while leaving every world route unchanged. Geometry retention does not imply that rasterization or transmission is unnecessary.

### 3.2 Routing and visibility

Build on `WorldRoutes`, `CachedRoute`, `RouteRun`, and `PreparedRoutes` in [connection.rs](rust/src/bin/tui/connection.rs). Do not add a competing route cache.

- Resolve exact endpoint identities and reusable obstacle information outside repeated painting work.
- Keep protected-head planning and route tie order deterministic. Current route dependencies make independent per-edge caching or parallel planning unsafe without a proven dependency model.
- Initially invalidate the complete route generation when required. Partial rerouting is a later optimization requiring equivalence evidence.
- Cache hits must not rebuild obstacle grids or reroute.
- If profiling shows the retained-route scan matters, index conservative segment/run bounds using column buckets or intervals first. Use a general spatial index only if these are inadequate.
- Query in the appropriate world/column coordinate system; expand bounds for stroke width, halos, caps, and filtering. Then use existing precise clipping.
- An edge crossing the viewport remains visible even when both endpoints are offscreen.
- Deduplicate index results and restore original paint/hit order. Retain navigation portal metadata independently of visible ink.

Cold open and topology edits are separately budgeted paths. Optimize repeated identity/obstacle work before adding concurrency. If necessary, use one bounded geometry job and a replaceable pending generation, with cooperative cancellation at bounded checkpoints. Reject stale results before publication. Display and hit-test a coherent snapshot; never mix new nodes with stale routes or expose stale project actions. Any temporarily unavailable geometry-dependent action must have explicit behavior, not silently act on old coordinates.

### 3.3 Rasterization and cache policy

Extend [graph_raster.rs](rust/src/bin/tui/graph_raster.rs) and [edge_text.rs](rust/src/bin/tui/edge_text.rs), retaining current layering, canonical text layout, high-resolution glyph policy, and viewport-bounded allocation.

- Account incrementally for bytes and entries; include strings, glyph vectors, masks, surfaces, and metadata.
- Prefer simple selective eviction, such as a clock policy, over whole-cache clearing. Benchmark its bookkeeping cost against the simpler policy.
- Set a single-entry admission limit so an unusually large label cannot flush the working set. An uncached exact render is valid; omitting content is not.
- Separate compulsory working buffers from optional retained caches. Document the combined worst-case bound, not merely each cache's cap.
- Retain at most a bounded active/recent working set across project switches and zoom buckets. Evict obsolete resources and release unnecessary capacity.
- Consider viewport tiles/overscan only after measuring remaining raster work. Include filter/halo gutters and palette/sampling identity. Never allocate full-world pixels.
- Pixel reuse across pan is exact only when sampling phase, clip, style, and composition agree. Fractional transforms are not automatically reusable integer translations.

Candidate cache budgets are experimental variables, not hardcoded recommendations. Select the smallest budget near the measured latency/CPU plateau. Do not hide working-surface memory or terminal-resident images outside the accounting.

### 3.4 Input and presentation scheduling

Extend existing batching in [mod.rs](rust/src/bin/tui/mod.rs). Separate semantic input reduction from presentation scheduling.

- Process semantic events in order. Preserve drag threshold history, wheel credit, reversals, clamping, modifiers, pointer anchors, and target identity.
- Button/key/paste/modal/view/resize transitions are ordering barriers. Update hit geometry before a dependent action.
- Keep at most one active render/output transaction and one replaceable pending state; no frame queue per input or timer tick.
- A bounded event batch provides fairness, not a requirement to paint after every batch.
- Use monotonic deadlines and current elapsed animation time. Skip obsolete animation samples rather than catching up with multiple frames.
- Sleep when clean; invisible animations must not require presentation. Do not freeze visible animations as an unannounced optimization.
- Keep one ordered owner of terminal writes. Finish a partly written protocol transaction; only entirely unsent work may be replaced.
- A blocked writer must not produce unbounded input/snapshot accumulation. Measure input-to-model latency and pending age under backpressure, not just queue length.

Prepare expensive work before entering synchronized-output mode, and close the mode on normal/error shutdown. Synchronized output prevents partial presentation; it does not provide vsync, throughput control, or a display acknowledgment.

### 3.5 Terminal image lifetime and damage

Coordinate [graphics.rs](rust/src/bin/tui/graphics.rs), `graph_raster.rs`, and the run loop. Currently a raster cache hit can still send a complete SIXEL image, while clearing the terminal invalidates retained images and text differences.

Implement a single damage model for text and image ownership:

1. Track the last successfully submitted composition, not a discarded intermediate frame.
2. Begin with independent header/graph/overlay dirty regions.
3. Damage includes old and new bounds, exposed underlying content, and halo/filter expansion.
4. Compose all affected layers in existing order. Transparent pixels do not erase old content.
5. Invalidate after clears, resize/cell metric changes, alternate-screen transitions, palette changes, or uncertain terminal state.
6. Use a small bounded set of replacement rectangles; merge or redraw the complete affected region when fragmented.

Foot/SIXEL is the supported baseline. Foot may allocate and copy surviving image fragments on overwrite, so byte reduction alone cannot validate patching. Cursor origins are cell-based and SIXEL bands are six pixels high; padding and clipping must account for both. Patches need explicit palette identity and must not rely on undocumented register history. Palette-only commands do not recolor Foot's previously decoded pixels.

If partial output cannot be proven correct on the installed terminal, retain correct full-region output and report the unaccepted optimization. Never claim display/terminal efficiency from a discard-only PTY sink.

### 3.6 Background project activity

Preserve queue actors' mutation ownership, per-project serialization, independent project execution, and durable deadline semantics. Replace unconditional idle polling with notifications and shared deadline scheduling, using existing Tokio infrastructure where practical.

- Cache shared presence through its authoritative mutation path.
- Maintain aggregate activity from real state changes instead of per-project endpoint sweeps where possible.
- Reconstruct pending deadlines on startup, handle earlier inserted deadlines, and fence cancellation/replacement.
- A sleeping project must wake for new work, resume, relevant presence/usage changes, completion, or a deadline.
- Reconnection must reconcile authoritative state; notifications are not a substitute for persistence.
- Preserve pause, timeout, failure, cancellation, restart, and lost/duplicate notification behavior.

Changes to public activity endpoints or payloads require the full interface-parity work in AGENTS.md. Prefer internal changes where sufficient; do not introduce an undocumented fallback polling mode.

### 3.7 Optional extensions, outside exact-output acceptance

| Extension | Admission condition | Costs requiring separate acceptance |
|---|---|---|
| Semantic LOD: summaries, counted bundles, collapsed plans | Overview readability or genuinely visible dense-ink cost warrants it | Information visibility, aggregate hit targets, selection/drill-down, deterministic transitions and hysteresis |
| Vello CPU sparse-strip/SIMD renderer | Raster stage remains dominant after retention/culling | Raster/text/color differences, dependency/binary size, memory and small-scene overhead |
| GPU renderer | End-to-end measurements justify it, preferably with direct presentation | Device lifecycle, driver compatibility, staging/readback, power and memory |
| Retained-image terminal protocol | Positive graphics capability detection | Placement/deletion/eviction, text layering, remote/multiplexer behavior, terminal-resident memory |

Kitty keyboard support is not evidence of Kitty graphics support. GPU rasterization followed by CPU SIXEL encoding still requires readback and terminal transport. A new backend cannot remove semantic routing work. These extensions must not be bundled into the exact-output comparison as if quality were unchanged.

## 4. Implementation sequence and exit gates

| Stage | Work | Required evidence before proceeding |
|---|---|---|
| A: trustworthy baseline | Identify installed and Experimental executables; reproduce workloads with trace correlation | Raw timings, state verification, build/fixture manifest; limitations recorded |
| B: remove dominant work | Validate existing route retention; optimize cold routing; independently remove empty-project polling | Warm camera route rebuilds zero; cold edits measured; idle and scheduler correctness gates pass |
| C: bounded responsiveness | Revisions, independent UI invalidation, latest-state pacing | Barrier/reversal/drag cases pass; no growing frame backlog; semantic input remains responsive |
| D: raster/output efficiency | Selective eviction, coherent image lifetime, measured spatial/region reuse | Pixel/state equivalence, bounded memory, bytes and CPU improve without shifting cost downstream |
| E: choose configuration | Ablations, budget sweeps, held-out workloads, endurance | Non-dominated candidate, all applicable gates, explicit remaining limitations |
| F: optional backend/LOD | Only separately authorized extensions | Separate quality/compatibility/resource comparison; no reuse of exact-output acceptance label |

Stages are dependency gates, not permission to implement everything. Stop adding mechanisms when measurements show no useful return. Backend and rendering work may proceed independently, but final validation uses their combined candidate.

## 5. Verification safety and build identity

All runs use the Experimental checkout, isolated build outputs, a separate loopback port, disposable databases/saves, and explicitly owned processes. Never use the live application's port 18002 or its tasks as fixtures. Never modify/build/install into frozen releases. Follow repository instructions over historical acceptance examples in DESIGN.md.

**Desktop, compositor, Foot-window, and browser testing are prohibited on this workstation.** The local protocol uses CPU-only PTY/SIXEL verification. Actual terminal/display acceptance requires a separately authorized environment; do not launch it here. Missing display evidence is a declared gate limitation, not a fabricated pass.

Record for every candidate:

- Source revision or source manifest, patch identity, executable SHA-256, compiler/toolchain, dependency lockfile, build profile/features/flags.
- OS/kernel/CPU, affinity, cgroup limits, memory availability, CPU governor where observable, background load, font files/hashes, palette, locale, terminal capabilities and viewport.
- Fixture generator version/seed and serialized fixture hash, ordered input trace, candidate settings, timestamps and animation clock policy.
- Warm/cold classification, timeout policy, instrumented versus uninstrumented build, and whether the sink decodes or only drains output.

Use equivalent release builds. Do not compare a debug candidate with a release baseline. Do not globally drop filesystem caches or change host-wide power settings on the user's workstation. Define application-cold as a fresh process/empty application caches; OS-cold testing is a separate environment condition.

## 6. Correctness protocol

Correctness is a veto: an incorrect faster result is not a candidate.

### 6.1 Reference and comparison levels

Use current authoritative behavior and deterministic uncached/full-composition paths as oracles. A known defect in the baseline is not a contract to preserve; document the intended correction and test it separately.

- **Model:** compare tasks, connections, ordering, project selection, and execution state before/after navigation. Inspect state through the real backend/API, not only internal counters.
- **Geometry/interaction:** compare canonical routes, port/lane assignments, tie order, portals, clipping, hit targets, and resulting gestures against the reference.
- **Raster:** with identical fonts/palette/clock, compare decoded final RGBA pixels and text-cell composition at the same logical state. Exact-output stages allow no unexplained pixel differences. Protocol bytes may differ while pixels remain identical.
- **Temporal behavior:** intermediate frames may be omitted, but final state, animation time, and action ordering must agree. Use scripted clock samples for deterministic comparisons and real time for performance trials.
- **Terminal lifecycle:** a standalone SIXEL decoder is not a Foot emulator. Patch erasure, text overlap, resize/reflow, and retained-image lifetime require either a faithful tested model plus authorized real-terminal confirmation, or remain unaccepted.

### 6.2 Required edge cases

1. Same-count node/edge edits, reordered equal-span routes, endpoint changes, and successive cache-hit/miss transitions.
2. Backward/long routes; both endpoints offscreen with a visible middle; boundary-touching halos and clips; protected heads and lane overflow; Kanban portals and independent column scroll.
3. All supported zoom levels; fractional pan and wheel reversal; minimum/maximum zoom clamping; resize and metric/palette/font changes.
4. Unicode combining marks, wide symbols, emoji/fallback fonts, long wrapped labels, selected/hovered nodes, and existing glow/layer order.
5. Drag threshold crossed then reversed; drag/zoom/drop; click after camera motion; wheel credit across boundaries; modifiers, paste, resize, modal, and project-switch barriers.
6. Delete/move content under an overlay; close a tooltip; text overwriting an image; transparent patches; complete reset; output error mid-transaction and safe shutdown.
7. Slow geometry completion after a newer edit/project switch; cancellation and superseded generations; no stale hit targets or cross-project publication.
8. Cache capacity overflow and a single oversized entry; uncached regeneration; no missing glyphs or per-frame eviction/rebuild storm hidden by averages.
9. Backend sleep/wake, earlier deadline insertion, pause/resume, presence/usage changes, cancellation versus timeout, duplicate notifications, restart recovery, and independent projects. Use isolated harmless command effects, never paid/live agents.

Keep deterministic regression tests only for plausible behavioral failures. Use temporary scenarios for performance and parameter exploration rather than fragile wall-clock unit assertions. Update existing tests the contract actually changes. Interface changes require both crates' all-target checks/tests, API/OpenAPI/client parity, and real isolated end-to-end exercise per AGENTS.md. No code test/build is required merely for this document.

## 7. Performance workload matrix

### 7.1 Core workloads

| ID | Workload | Required variants |
|---|---|---|
| G | Graph navigation | 100/500/1,000 tasks; zero authored edges and valid offsets 1/5/17/35; dense counts 342/1,942/3,942; warm pan, zoom, cold open, topology edit |
| T | Project tabs | 15/100 tabs crossed with 10/1,000 active tasks; Kanban and dense graph; paced input and 100 Hz, 600-event burst |
| I | Idle backend | 1/10/100 empty projects; no UI client, then one client; paused and empty-running states |
| A | Activity | One active project among many dormant ones; presence change, deadline, completion and reconnect without unrelated polling |
| V | Visibility | Fixed visible subgraph with increasing offscreen graph; edges crossing viewport; then deliberately dense visible ink |
| M | Memory/endurance | Repeated pan/zoom/project-switch cycles, label churn, oversized labels, cache overflow, resize/reset |
| P | Output pressure | Immediate drain and rate-limited PTY drains; continuous input, barriers, cancellation and clean shutdown |

Use the measured 160×50 / 9×20 viewport first. Add 80×30 / 9×20 and 160×50 / 13×30 capability-emulated viewports to expose fixed overhead versus pixel scaling. Exercise supported scale extremes and fractional scales. Declare unsupported geometry explicitly rather than silently changing the workload.

Use valid port limits. Do not fabricate an impossible fully connected graph. Add held-out fixtures with long/backward routes, unequal label heights, and mixed connection types so optimizations do not specialize to forward-offset fixtures.

Test beyond 1,000 tasks, for example 5,000 with valid bounded degree, as stress/capacity exploration after core gates pass. Report this separately from the reference acceptance target.

### 7.2 Timing boundaries and instrumentation

Capture monotonic timestamps with sequence/generation IDs through a separate bounded diagnostic channel; do not inject diagnostics into terminal output. Instrumentation is opt-in and should not add per-pixel/per-cell logging.

| Metric | Definition |
|---|---|
| Input acceptance | PTY injection to model application of that event |
| Latest-state completion | Injection to completion of the submitted frame whose applied-input watermark covers that event |
| Barrier completion | Injection to the specific action's committed state/response; not merely an arbitrary next frame |
| Frame work | Snapshot/visibility, route construction if any, paint preparation, raster, palette/encode, and output stages separately |
| Output completion | Last byte of a complete synchronized transaction received by the PTY sink |
| Burst settling | Last event injection to final desired state in completed output |
| Presentation | Actual terminal/display presentation; unavailable in local PTY tests |

A merged frame may cover several events; record first/latest sequence IDs and superseded unsent frames. A diagnostic frame-complete timestamp cannot stand in for sink receipt. Correlate the side channel with ordered complete output transactions, final camera/project state, and model barriers. Do not count an unrelated animation frame as input completion.

Capture TUI and backend CPU time separately, peak/steady RSS (and PSS if available), allocation bytes/counts where tooling permits, cache bytes/hits/misses/evictions, route builds, geometry scan/candidate counts, output bytes, write-block time, pending-state age, queue high-water marks, wakeups, read syscalls, faults and swap. Include terminal CPU/RSS only in authorized terminal trials.

Run detailed profiling separately from primary timing trials. Quantify instrumentation overhead with paired enabled/disabled runs; if material, report performance from the low-overhead build and attribution separately. A single debugger stack is never a CPU percentage.

### 7.3 Trial procedure and statistics

1. Create an isolated fixture; verify counts, valid topology, selected project and paused playback. Save the normalized initial state.
2. Launch the recorded backend/TUI pair with identical capability replies and viewport. Establish a complete initial frame and no unexplained pending input.
3. For cold trials, time fresh application startup/open and first geometry generation separately from readiness. For warm trials, explicitly warm routes/glyphs/output, then begin measurement; record the warmup trace and excluded samples.
4. Replay the same ordered trace at fixed arrival times. Do not wait for each response in burst trials: that hides queueing. Test paced interactions separately.
5. Correlate events and completed frames; verify final camera, selection, gesture outcome, and unchanged task/connection data where appropriate.
6. Sample resource usage throughout. For idle controls, settle first, then collect at least 60 seconds. For memory, run at least 30 minutes and 100 complete navigation/churn cycles; report both duration and cycle count.
7. Repeat each primary comparison in at least five independent process runs, alternating/randomizing baseline/candidate order. Target at least 1,000 warm event observations per condition across runs. Use at least 30 independent cold trials for cold medians/p95 exploration; do not present their p99 as reliable.
8. Record timeouts, dropped/missing observations, failed state checks and incomplete runs. Never remove slow valid samples or count timeout as a fast completion. Use a declared 120-second per-operation safety timeout for the historical slow baseline; retain censored samples as failures/lower bounds and mark percentiles indeterminate if censoring affects them.
9. Report per-run and pooled p50/p95/p99 where sample size supports them, worst latency, deadline-miss fraction, settling time, and CPU/memory/bytes. Give run-clustered bootstrap confidence intervals for comparisons; retain autocorrelation by resampling runs or trace blocks, not treating frames as independent.
10. Investigate materially different run distributions. Repeat the affected comparison under documented conditions instead of averaging away interference.

For output-pressure trials use a fast sink, then drain rates at approximately 2×, 1× and 0.5× the candidate's measured unconstrained byte demand. These are synthetic transport conditions, not claims about Foot speed. Throughput-limited output may miss interactive targets; bounded memory, coherent writes, semantic ordering and recovery remain mandatory. Do not mistake PTY buffering for terminal processing capacity.

## 8. Acceptance gates

The numerical latency targets apply to warm reference-viewport core workloads on the recorded workstation with a non-throttled PTY sink. Other viewports and stress cases must be reported, not silently folded into a favorable average.

| Gate | Proposed requirement |
|---|---|
| C1 Correctness | All applicable Section 6 checks pass; no unexplained model/geometry/pixel differences |
| L1 Warm responsiveness | p95 application frame work ≤16.7 ms, p99 ≤33.3 ms; separately report input-to-model and input-to-output, not an inferred 60 FPS display claim |
| L2 Input and backlog | p95 input-to-model ≤16.7 ms in warm traces; final burst settling ≤33.3 ms with fast sink; at most one active and one pending presentation state |
| L3 Cold path | Reference dense graph cold open and topology edit p95 ≤500 ms from model-ready geometry request to coherent submitted result; cold trials also report startup/network time separately; UI must continue accepting input if work is asynchronous |
| W1 Work elimination | Zero route/obstacle rebuilds on unchanged warm camera traces; tab-only scrolling does not rebuild graph geometry; unchanged static state emits no recurring images |
| B1 Idle | 100 empty projects without clients average <1% of one core after settling; independently report one-client cost and demonstrate no per-project periodic SQLite scan |
| M1 Memory | Explicit combined cache/scratch/pending-frame bound; no budget overrun or growing retained state across cycles; no >10% peak-RSS regression against current Experimental on matched core workloads without an explicitly approved tradeoff |
| M2 Endurance | In equivalent settled checkpoints, no continuing growth in live resource counts; investigate >5% RSS growth between first and last post-warmup thirds rather than declaring allocator growth a leak automatically |
| R1 Non-regression | No >5% and >1 ms p95 latency regression, and no >5% CPU/byte regression, on matched unaffected core cases unless an explicit tradeoff is approved; uncertainty crossing a threshold requires more evidence |
| T1 Terminal correctness | Authorized real-terminal lifecycle/patch tests pass before claiming partial-update compatibility or visible smoothness; otherwise mark this gate unverified |

Thresholds are deliberately falsifiable. A miss triggers investigation and a documented design/target decision; do not retrospectively change a target to label the same result a pass. Cold target feasibility is not established by the existing report.

A stable cache bound is stronger evidence than RSS alone. Report allocator high-water retention separately from live retained resources. For timing, a confidence interval straddling a gate is inconclusive; obtain more trials rather than claiming a pass. Correctness failures veto a candidate regardless of aggregate improvements.

A settled ordinary Graph can consume equal task/queue, hierarchy, Todo, workflow/connection listing and activity readbacks without presenting. The comparison uses full ordered values, not row counts. Polling and request settlement continue; scope/focus transitions, errors, real changes and visible animation still draw. An offscreen selected or hovered route retains its identity without scheduling recurring frames.

## 9. Testing whether the implementation is the best measured tradeoff

### 9.1 Ablations

Use temporary benchmark controls or separate candidate builds, not permanent user-facing configuration for every experiment. Each variant must retain equivalent semantics and quality.

| Comparison | Question |
|---|---|
| Installed → current Experimental → each new stage | Which improvements already exist, and what does new work add? |
| Cached versus uncached reference; cold versus warm | Is routing avoided, or merely postponed/hidden? |
| Exact key comparison versus proven revisions | Does revision bookkeeping repay its correctness/maintenance cost? |
| Full retained scan versus simple buckets versus richer index | Is index maintenance worthwhile across both sparse and dense visible workloads? |
| Existing cache policy versus selective eviction | Are tail-latency cliffs removed without excess per-hit overhead? |
| Current batching versus latest-state pacing | Are CPU and backlog reduced without delaying barriers or losing wheel/drag semantics? |
| Full affected-region output versus bounded patches | Are bytes saved, and does real terminal CPU/memory also improve? |
| Current scheduler versus event/deadline scheduling | Does idle cost flatten with project count while deadlines and wakeups remain correct? |

Disable one mechanism at a time from the complete candidate, and also measure incremental additions to the simpler baseline. This exposes interactions that a single removal order can miss. Keep text-only, reduced-motion, LOD and changed-resolution results in separate quality classes.

### 9.2 Parameter sweep

Predeclare a compact search space before choosing a winner:

- Optional raster/glyph cache budgets: 16/32/64 MiB where the implementation can honor them, with compulsory geometry/scratch reported separately.
- Eviction policy: existing policy versus simple clock/selective eviction.
- If tiling exists: 128/256/512 pixel nominal tiles and 0/1 tile overscan, recording actual cell/band alignment and halo allocation.
- Frame cadence: 30/60 Hz while changing; clean state remains event-driven. Report 30 Hz as a different presentation cadence, not a 60 Hz gate pass.
- If patching exists: merged rectangles versus full-region output at several declared changed-area/fragmentation thresholds.

Prune failing/correctness-invalid candidates early. Tune on the core fixture set, then evaluate the chosen configuration on held-out topology/label/input traces without retuning. No need for the complete Cartesian product: screen individual parameters, then test meaningful interactions such as budget×tile size and cadence×transport pressure.

### 9.3 Decision rule and stopping condition

For each candidate publish a vector of p95/p99 latency, cold latency, settling time, CPU time, peak/steady memory, bytes, binary/dependency impact and implementation complexity. Do not collapse these into one unexplained score.

A candidate is dominated when another passes the same correctness/quality gates, is no worse within measured uncertainty on all required metrics, and materially improves at least one. Among non-dominated candidates, prefer the simpler design and smaller cache if differences are within noise. Use the R1 margins as the initial materiality thresholds for latency/CPU/bytes; predeclare any workload-specific margin before the run.

Stop when all applicable gates pass, held-out workloads agree, each retained optimization has a demonstrated benefit or necessary correctness role, and neighboring tested parameter choices offer no material free improvement. Report this as **best among tested configurations on the declared workload**, never universally optimal.

If the winning result requires an unacceptable visual, memory, dependency or terminal-compatibility cost, reject it rather than hiding the tradeoff. A raster optimization that merely moves CPU into Foot is not an end-to-end win until that cost is measured.

## 10. Evidence package, release decision and cleanup

Create a fresh `verification/` run directory for implementation evaluation. Preserve:

- `manifest.json`: identities, environment, capability replies, settings, fixtures, input traces and timeout policy.
- Raw per-event/per-frame timing and resource samples with units, sequence IDs and warm/cold labels.
- `correctness.json`: observable state comparisons, pixel/geometry differences and each gate's pass/fail/unverified status.
- `summary.json`: per-run statistics, confidence intervals, censoring, deadline misses and ablation/parameter tables.
- Separate profiler evidence, decoded representative frames, and authorized terminal/display observations if available.
- `decision.md`: chosen configuration, rejected alternatives, measured tradeoffs, remaining bottlenecks and exact scope of acceptance.
- `cleanup.json`: owned processes stopped, disposable runtime data removed, and user/frozen state untouched.

Keep fixtures or a deterministic generator/input trace sufficient to reproduce results. Retain small evidence artifacts; remove throwaway harness scaffolding after preserving what reproduction needs. Never remove user work or historical evidence to make a benchmark directory tidy.

No automatic installation is part of this protocol. A local CPU-only pass supports an application-side performance claim, not a visible-smoothness or Foot partial-update claim. T1 remains unverified until an authorized environment supplies that evidence. Any release involving changed terminal lifecycle must explicitly resolve that gate; otherwise ship only the independently accepted stages that preserve existing transport behavior.

## 11. Primary research sources

These sources motivate mechanisms; none establishes a Trackr speed multiplier. Upstream main-branch documents evolve, so record retrieval/version identity when adopting implementation details.

1. [Qt Quick scene graph renderer](https://doc.qt.io/qt-6/qtquick-visualcanvas-scenegraph-renderer.html): retained geometry, transform roots, batching and ordering constraints.
2. [Chromium: How cc Works](https://raw.githubusercontent.com/chromium/chromium/main/docs/how_cc_works.md): property state, ordered paint, raster invalidation, damage, scheduling and tile lifetimes.
3. [Salsa overview](https://salsa-rs.github.io/salsa/overview.html): deterministic incremental computation and input identity; a conceptual reference, not a dependency recommendation.
4. [Skia cache controls](https://api.skia.org/classSkGraphics.html): byte/entry limits and single-allocation admission.
5. [Foot control sequences](https://codeberg.org/dnkl/foot/raw/branch/master/doc/foot-ctlseqs.7.scd) and [SIXEL implementation](https://codeberg.org/dnkl/foot/raw/branch/master/sixel.c): supported protocols, palette modes and image overwrite/lifetime costs.
6. [Synchronized output](https://raw.githubusercontent.com/contour-terminal/contour/master/docs/vt-extensions/synchronized-output.md): atomic presentation boundaries, capability query and lack of standardized timeout/presentation fence.
7. [Chromium wheel queue](https://raw.githubusercontent.com/chromium/chromium/main/components/input/mouse_wheel_event_queue.cc): compatibility-aware event coalescing and outstanding work.
8. [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/): upload/placement separation, cropping, capability detection and deletion.
9. [Vello architecture](https://raw.githubusercontent.com/linebender/vello/main/ARCHITECTURE.md): current sparse-strip CPU/GPU renderers versus compute-centric research renderer.
10. [wgpu buffer mapping](https://docs.rs/wgpu/latest/wgpu/struct.Buffer.html#mapping-buffers): CPU/GPU access and readback synchronization.
11. [yFiles large-graph guidance](https://docs.yworks.com/yfiles-html/dguide/large_graph_performance/): LOD, virtualization, layout and interaction tradeoffs.
12. [Tokio DelayQueue](https://docs.rs/tokio-util/latest/tokio_util/time/struct.DelayQueue.html): deadline-driven wakeups and timer-wheel storage.

## 12. Measured first-stage implementation

### Retained changes and rejected work

- **Idle actors:** remove unconditional per-project 100 ms presence/deadline database polling. Observe presence through acknowledged actor notifications, dispatch notifications to every owner before awaiting slow cleanup, and load the earliest persisted deadline through a partial index after relevant mutations. Existing deadlines retain bounded 100 ms wall-clock observation; active native/routing usage waits retain their necessary clock checks. Empty actors have no periodic project timer. This is not support for out-of-band database mutation.
- **Graph degree calculation:** count borrowed task-edge endpoint identities instead of cloning all world edges and serializing endpoints on every frame. Preserve endpoint value equality and separate source/target directions. No new cache or invalidation protocol. Isolated stage profiling reduced median degree work from 6.676 ms to 2.173 ms.
- **Tab-wheel presentation:** retain immediate semantic event processing and one dirty presentation state. Pace only compatible repeated tab-wheel events at the existing 16 ms frame-start interval. Reversal, pointer/modifier changes, buttons, resize, other input and accepted network updates remain presentation barriers. Do not apply this policy to DAG zoom/pan: integer zoom anchoring depends on draw boundaries.
- **Rejected:** scanning each raster source row for transparency before fractional projection helped some low zooms but regressed common scales and aggregate zoom timing. No production rasterizer change was retained.

The existing Experimental route cache already removed the installed build's roughly 19-second dense-pan pathology before these changes. It remains intact; this stage does not claim that earlier improvement as new work. No partial SIXEL transport, GPU backend, LOD, full-world bitmap, cache eviction redesign or new dependency was introduced.

### Controlled measurements

Evidence: [manifest](verification/optimization-study/manifest.json), [combined results, decisions and gate assessment](verification/optimization-study/results.json), [paired-run process record](verification/optimization-study/paired-manifest.json), and [real backend smoke](verification/optimization-study/backend-smoke.json).

Five independent process pairs per UI workload alternate AB/BA order against the same isolated backend. Dense graph: 1000 tasks, 3942 edges; tabs: 100 projects and a small active graph. Viewport: 1440×1000 pixels, 160×50 cells. Every paired run preserved tasks/connections and paused execution. Paused idle controls use separate 60-second windows with no UI.

| Measure | Untouched Experimental | Candidate |
| --- | ---: | ---: |
| Dense pan, pooled p95 | 31.8 ms | 26.1 ms |
| Dense zoom, pooled p95 | 47.6 ms | 42.8 ms |
| Paced tabs, pooled p95 | 19.9 ms | 20.0 ms |
| Six-second tab burst, median process CPU | 6.30 CPU-s | 5.06 CPU-s |
| Tab burst, median output | 22.19 MB | 17.42 MB |
| Two-second zoom burst, median process CPU | 2.25 CPU-s | 2.18 CPU-s |
| Zoom burst, median output | 4.54 MB | 5.65 MB |
| 100 empty paused projects, CPU share of one core | 75.73% | 0.067% |
| 100 empty paused projects, read syscalls/second | 14,094 | 76 |
| One empty paused project, CPU share of one core | 0.583% | 0.050% |

Burst accounting includes the fixed two-second drain window. MB means decimal bytes. Idle read syscalls are not physical disk reads; physical read bytes were zero in these windows. A separate candidate-only control with 100 empty **playing** projects measured 0.467% of one core and 131 read syscalls/second; no tasks existed or executed, and all projects remained playing. That control ran during memory endurance, not paired latency measurements, and has no matched baseline.

Run-paired bootstrap intervals are descriptive with only five pairs. Mean per-run p95 deltas were −4.79 ms for pan (95% interval −5.60 to −3.96), −5.14 ms for zoom (−6.55 to −4.17), and −0.05 ms for paced tabs (−0.68 to +0.74). Mean paired tab-burst changes were −20.1% CPU and −21.9% bytes.

**Transport tradeoff:** zoom-burst output increased about 21% in the paired comparison. Faster rendering produced 66–74 intermediate frames instead of 59–62 during the fixed-rate trace, with the same final 175% zoom. Retain the allocation reduction for its measured interaction benefit, but do not describe it as a universal terminal-traffic improvement. Actual terminal decoding cost remains unmeasured.

These are application-side CPU-only PTY measurements, not input-to-photon latency. Paced samples measure return after the next completed output and include roughly up to 5 ms of harness polling overhead; background animation can confound frame association. There are no event-to-frame IDs, reliable final-state settling watermark, defensible p99 estimate, or display/compositor measurements. Paired deltas and independent stage profiling are stronger evidence than absolute sub-frame thresholds.

### Correctness and acceptance boundary

Both Rust crates passed locked/offline all-target checks and tests: 552 application tests and 20 agent-tool tests. Retained regressions cover earlier paused-deadline rearming, deadline expiry without actor-read wakeups, presence propagation despite blocked cleanup, tab credit/presentation barriers, and endpoint identity/direction. A real HTTP/SQLite smoke expired a short paused workflow without queue reads, preserved its completed output, did not dispatch its successor, left the later deadline intact until cancellation, and acknowledged AFK/Active presence across 100 projects.

The 100-empty-project idle CPU gate passes for the exercised states. Matched-run peak RSS shows no material regression. The 30-minute endurance run completed 100 pan/zoom/reset cycles with application state preserved. First/last post-warm thirds had median RSS of 122,432/123,064 KiB: 0.52% growth, below the proposed 5% investigation threshold; peak RSS was 123,116 KiB. This supports the exercised camera workload, not every proposed label/project-churn workload or an unlimited-duration leak-free claim.

The full 16.7 ms warm-frame target is **not met**, particularly at fractional zoom. Dense cold entry remains about 0.67–0.71 seconds, missing the 500 ms target. Broad independent-layer invalidation, exact input/model/settling latency, the full hardware/workload matrix and real-terminal acceptance remain unverified or unimplemented. Fractional raster projection remains a measured next bottleneck; do not select a speculative rewrite without another experiment.

No deployment, live port 18002 access, frozen-release mutation or desktop testing was performed. Reproduction scripts, raw samples and executable identities remain in the evidence directory. `results.json` combines the proposed summary/correctness/decision reports rather than duplicating them under separate filenames.

## 13. Panning follow-up

The user reported satisfactory tab sliding but slow panning. Isolated profiling found approximately 10–12 ms of raster composition versus 1 ms of SIXEL encoding at normal zoom. Header controls contributed substantially even while their geometry was unchanged.

Retained changes:

- Reuse exact icon supersampling masks, keyed by icon kind/state, dimensions, cell metrics and density. Position, exclusion, colors and palette lookup remain fresh. One FIFO cache is bounded to 32 entries and 256 KiB of mask capacity; oversized masks are not admitted. No terminal image lifetime change or input pacing change.
- Avoid `hypot` for straight/interior portions of rounded buttons, where the existing signed-distance expression reduces exactly to `max(dx, dy)`. Corner computation remains unchanged.
- Compute fractional projection column coordinates and source bounds once per call rather than once per row. Preserve traversal, floating-point accumulation, clipping and palette ordering.

A last-clip memo experiment showed no convincing normal-pan gain and was removed. The independent fractional-only experiment helped zoomed panning modestly but did not improve normal panning.

Three alternating process pairs per workload, using the same synthetic graph and CPU-only PTY protocol as section 12:

| Panning measure | Previous optimized build | Follow-up |
| --- | ---: | ---: |
| Normal zoom median | 22.66 ms | 19.24 ms |
| Normal zoom p95 | 25.10 ms | 23.00 ms |
| Fractional zoom median | 36.86 ms | 30.43 ms |
| Fractional zoom p95 | 40.87 ms | 32.19 ms |

All navigation preserved tasks/connections and paused execution. A separate tab-scroll smoke preserved state; its single burst measured 4.84 → 3.06 CPU-s with similar output volume, not a multi-run sliding-performance guarantee. A 60-second, 100-cycle pan/zoom/reset smoke also preserved state; sampled RSS was approximately 119 MiB without growth from first to last sample. Cache bounds and exact cached-versus-fresh pixels/palettes across geometry, clipping, color and eviction transitions have regression coverage. Both crates passed checks and all tests: 554 application and 20 agent-tool tests.

Evidence and experiment variants: [panning results](verification/panning-study/results.json). Three pairs provide limited precision; timings still include harness polling and are not input-to-photon measurements. These improvements do not establish the full 60 FPS target or real-terminal acceptance.

## 14. Bounded parallel renderer and main deployment

The four-build experiment selected exact bounded parallel filtering plus packed
palette lookup (D), rather than scalar weight reuse. Main now includes that
renderer with fallible worker startup, fallible bulk scratch reservations, and
an explicit 2 MiB stack request per worker. At most three workers accompany the
caller. Sample buffers, column geometry and palette snapshots retain their
2 MiB logical scratch budget; stacks, OS guards/rounding and small standard-library
control allocations are additional.

Startup and allocation may overlap, but no projection work is dispatched until
every required worker and buffer is ready. Any checked acquisition failure closes
the owned channels, joins idle workers and uses the exact serial path without
changing pixels or palette state. Channels remain owned inside the scoped closure
so teardown precedes joining. Worker/programmer panics after dispatch are not
silently caught or retried. This is not global OOM recovery: other allocations,
standard-library control allocation, OS overcommit and invariant failures remain
outside the recovery guarantee.

Whole-buffer preflight variants were rejected after lower sustained throughput.
The selected version preserves the earlier startup/allocation overlap. In its
matched two-minute fractional-pan trace it completed 5,606 frames versus 5,716
for earlier hardened D, using 163.84 versus 163.87 CPU-seconds. Slow-reader
throughput was 950 versus 949 frames. These are single sustained comparisons,
not a universal throughput guarantee; all exploratory outcomes remain retained.
No input scheduling or terminal transport changes were made: redraw coalescing
already exists, while slow synchronous output remains a responsiveness limit.

Final-build verification passed 338 release TUI tests, including deterministic
allocation/startup failure, exact serial fallback and panic shutdown contracts.
Successful parallel equivalence is forced even on single-CPU test hosts. Eighteen
application comparisons (two process pairs per workload across baseline, earlier
hardened D and release) and four two-minute sustained trials succeeded against a
disposable instance of the installed backend. All 20 final graphics comparisons
matched exactly; navigation preserved synthetic tasks/connections and paused
execution. Sampled release thread count did not exceed seven, and post-warm RSS
varied within approximately 2.8 MiB. A sampler exit race encountered in an earlier
variant was recorded and fixed; its completed application probe was not a crash.

| Final paired measurement | Optimized baseline | Deployed renderer |
| --- | ---: | ---: |
| Normal-pan median | 19.04 ms | 18.70 ms |
| Fractional-pan median | 31.86 ms | 26.70 ms |
| Normal-workload zoom median | 32.43 ms | 26.65 ms |
| Paced tab-scroll median | 16.41 ms | 16.77 ms |

Two pairs provide limited tail precision. Fractional-pan pooled p95 was 36.05 ms,
versus 36.80 ms baseline and 31.71 ms earlier hardened D: not every metric
improved. Affected paced CPU was approximately 7–10% above baseline. Slow-reader
release completion remained about 451 ms. The 16.7 ms target, global crash freedom,
long-duration leak freedom and actual display latency are not established.

The user authorized main deployment. Only the installed TUI and its ownership
manifest were replaced, with rollback copies retained; only the dashboard service
was restarted. The live TUI executable hash matched the verified release. Backend
PID, backend/launcher/configuration/extension bytes and inodes were unchanged.
No database/saves migration or desktop testing was performed. Per-file renames
are atomic, but the executable/manifest pair is not a filesystem transaction.

Evidence, rejected variants, final executable identity and deployment receipt:
[renderer deployment](verification/renderer-deployment/report.json).

## 15. Exact sparse projection candidate

The quarter-window/fullscreen investigation motivated skipping provably
transparent filter work rather than increasing parallelism. The candidate trims
transparent source rows, computes conservative occupied-X unions over each output
row's original source tap rows, and filters only intersecting column footprints.
Only storage index zero proves transparency; background-colored opaque samples,
halos and fractional edge taps remain participating samples. Surviving pixel
arithmetic and row-major palette allocation are unchanged, including physically
clipped pixels. Recycled worker result fringes are reset to transparent indices.
All-zero sources return without modifying the existing composition.

No heap allocation/cache, dependency, worker count, scratch budget, image extent
or terminal transport was added. The aligned 1:1 path is unchanged. Canonical
canvas clearing and full output encoding remain; this is not a dirty-tile renderer.

Three counterbalanced process pairs at each of three sizes and three zooms
produced 54 sparse application trials. At the largest controlled terminal
(240x70 cells, 2160x1400 pixels), measured pan results were:

| Zoom | Installed median | Candidate median | Installed p95 | Candidate p95 | CPU reduction |
| --- | ---: | ---: | ---: | ---: | ---: |
| 75% | 18.52 ms | 13.03 ms | 34.11 ms | 22.98 ms | 55% |
| 113% | 20.60 ms | 14.95 ms | 36.17 ms | 27.50 ms | 46% |

Aligned 100% median remained essentially unchanged across sizes. Output bytes
were essentially unchanged: saved computation does not establish reduced terminal
decoding cost. Not all tails improved: at 160x50 cells and 113%, p95 increased
16.99 to 23.59 ms despite lower median and CPU. This needs attention before treating
the candidate as a universal responsiveness improvement.

Five process pairs for a 1000-node graph (20 trials) found pan medians approximately
2% higher, zoom medians essentially unchanged and fractional zoom CPU about 5%
lower. The unchanged aligned-pan control recorded approximately 7.5% higher CPU;
do not claim a universal CPU reduction from these results.

All 341 release TUI tests passed, including new sparse edge-footprint, saturated
palette, recycled-stripe, empty-composition and native-overlay clearing cases.
All 92 comparable settled pan/release graphics comparisons matched exactly.
Initial selected-node captures were retained but not treated as equal-input
comparisons: title gradients depend on elapsed time even with reduced-motion
scheduling, and baseline repeats also differ. Exact frozen-reference contracts
separately verify pixel indices and palette state.

These are CPU-only PTY output timings, not event-tagged input-to-photon or actual
fullscreen desktop measurements. The candidate remains in source and as a retained
executable; the installed application was not changed by this experiment.
Raw results, failures/limitations, reproduction scripts and candidate identity:
[sparse projection](verification/sparse-projection/report.json).

## 16. Trace-guided packed sparse projection

Worker-admission experiments were rejected: serializing small occupied workloads
or reducing them to two participants was slower than the original sparse
candidate. Those changes are not retained. Their evidence remains in
[sparse admission](verification/sparse-admission/report.json).

Temporary phase tracing then exercised 2400 pans with steady and varied 20/80 ms
pacing. The historical approximately 500 ms stall cadence did not recur and is
not causally attributed or declared eliminated. The traces did identify retained
dense work: initializing full-width worker buffers and scanning transparent
fringes during ordered commit. The packed prototype reduced median startup from
0.763 to 0.095 ms and commit from 0.887 to 0.433 ms in the steady-80-ms trace.
These phase figures describe the traced prototype, not the final release binary.

The retained implementation stores only each row's conservative occupied samples
plus its original X span. Recycled chunks clear their lengths, not viewport-sized
pixel contents. Commit consumes the packed samples in original row/X order,
including palette effects outside the physical clip. Empty rows retain their
row positions; partial final stripes cannot expose prior chunk contents. Bulk
exact-size row extension avoids per-sample vector growth checks.

Worker admission/count, filter arithmetic, transport, image extent, and aligned
copy behavior are unchanged. New span storage is included in the existing 2 MiB
logical projection scratch budget. All ten bulk reservation points remain
fallible before dispatch; partial startup and programmer-panic behavior are
unchanged. There is no cross-frame cache or new dependency.

After removing all production instrumentation, five counterbalanced process
blocks (60 application trials, 300 pans per case/variant) produced:

| Case | Installed p95 | Prior sparse p95 | Packed p95 | Packed median |
| --- | ---: | ---: | ---: | ---: |
| 160x50 cells, 113% | 13.82 ms | 11.72 ms | 10.21 ms | 8.36 ms |
| 240x70 cells, 113% | 23.43 ms | 17.21 ms | 14.60 ms | 12.23 ms |
| 240x70 cells, 75% | 21.68 ms | 14.61 ms | 12.83 ms | 10.78 ms |
| 160x50 cells, 100% | 7.37 ms | 7.74 ms | 7.46 ms | 6.15 ms |

Each fractional sparse case improved p95 over both controls in all five blocks.
Aggregate process CPU per pan fell approximately 44%, 56%, and 63% versus the
installed renderer for the first three rows. Every measured sparse sample
contained one completed frame, with stable alternating-position wire hashes.

Three dense-graph blocks (18 trials) retained essentially identical fractional
pan medians versus prior sparse: 26.97 ms; p95 was 31.74 versus 31.45 ms.
The unchanged dense 100% control varied upward: installed/packed median
19.17/19.73 ms and p95 22.85/23.89 ms. This is not a universal speedup claim.

All 341 release TUI tests passed, including expanded allocation-failure coverage
and existing sparse, saturated-palette, reused/partial-stripe, clipping and panic
contracts. All 112 comparable settled graphics comparisons matched exactly.
Temporary instrumentation was removed before acceptance measurements; traces and
their source snapshots are retained separately. No desktop/compositor testing
or deployment occurred. PTY completion is not input-to-photon latency, and finite
process blocks do not establish freedom from future stalls.

Raw traces, matched results, source/binary identities and limitations:
[packed projection](verification/stall-trace/report.json).

The user subsequently authorized deployment. The verified packed binary
(`7238da1d59e098c4a5dbc81e27cb2e7de148ace3894664c2b48790cefcac3d5e`)
and ownership manifest were installed with per-file atomic replacements and
rollback copies. The normal installed launcher opened the dashboard; its live
TUI executable hash matched the candidate. The existing backend remained running
with PID 156590 and a healthy projects endpoint. Backend/launcher/configuration/
extension bytes and inodes were unchanged. No database/saves migration occurred.
Deployment and rollback receipt:
[packed deployment](verification/stall-trace/deployment-20261102T023801Z/receipt.json).

## 17. Fullscreen buffer and SIXEL efficiency

The previous 240x70-cell measurements did not establish responsiveness at larger
fullscreen sizes. The combined raster still scales with viewport area: a changed
tab/header snapshot invalidates the shared image, and each painted frame clears
the terminal and retransmits the image even when its cached pixels are unchanged.
Fractional graph transforms also retain their canonical rasterization cost.
This explains a shared CPU cost for graph and tab interaction; it does not
attribute unmeasured terminal-decoder or compositor latency.

The retained candidate removes duplicate zero initialization of reused output
and canonical pixel buffers while preserving capacity. SIXEL encoding reads six
bounded row slices per complete band and skips all-transparent columns before
updating color planes; partial bands retain bounded tail handling. Column X
coordinates use `u32` within the existing caller dimension bounds, reducing an
entry from 16 to 8 bytes on this x64 build. No palette, image extent, filtering,
resolution, worker policy, animation, or transport behavior changes.

Three counterbalanced process pairs per case compared the installed packed
renderer with the final candidate. The synthetic paused fixture contains four
nodes, three human connections, and 100 project tabs. Half-width is 213x108 cells
(1917x2160 physical pixels); fullscreen-sized is 426x108 (3834x2160).
These are controlled PTY geometries, not measurements of the user's desktop.

| Case | Installed median / p95 | Candidate median / p95 |
| --- | ---: | ---: |
| Half-width graph, 113% | 18.09 / 19.71 ms | 15.66 / 17.65 ms |
| Fullscreen-sized graph, 113% | 30.94 / 34.69 ms | 25.74 / 28.71 ms |
| Half-width graph, 75% | 14.92 / 17.75 ms | 12.61 / 14.38 ms |
| Fullscreen-sized graph, 75% | 26.24 / 29.73 ms | 21.61 / 24.76 ms |
| Fullscreen-sized graph, 100% | 21.49 / 24.35 ms | 17.55 / 20.21 ms |
| Half-width tabs | 16.71 / 22.27 ms | 17.06 / 21.29 ms |
| Fullscreen-sized tabs | 23.19 / 29.10 ms | 19.56 / 24.01 ms |

Graph cases contain 120 paced pans per variant; tab cases contain 240 paced
events per variant plus three 600-event bursts. The graph timing stops at
completed synchronized output before native text decoding. Tab timing includes
the probe's native text decoding. Neither measures terminal SIXEL decoding,
desktop display, input-to-photon latency, or event-tagged completion. Half-width
tab medians did not improve. Fullscreen-sized rendering still exceeds a 16.7 ms
frame budget; the full-frame invalidation/retransmission architecture remains.

In the reused-encoder corpus, retained column capacities occupied 191488 bytes
before and 95744 after. This is not a halving of total process memory: fullscreen
113% median peak RSS was 95360 versus 94048 KiB. All 3600 reused encoder cases and
an additional width-65540 tail case matched legacy wire bytes. Two regression
tests cover shrink/regrow/density transitions and complete/partial SIXEL bands,
transparent gaps, run boundaries, and reuse. All 343 release TUI tests passed.

The final 42 application trials preserved fixture state; every graph sample
produced one completed frame and each process retained its two alternating pan
hashes. All 36 final settled graphics comparisons matched SIXEL bytes exactly;
including the initial candidate, all 72 comparisons and 84 trials passed.
No desktop/compositor testing or deployment occurred. The installed packed
renderer remains unchanged; the private backend and build cache were removed.
Raw trials, synthetic fixture, source/binary identities, oracle results, and
limitations: [fullscreen efficiency](verification/fullscreen-efficiency/report.json).

The user subsequently authorized deployment and launch. The verified compact
candidate (`c9c2fb322386d96930dd70b34fa2053142c909d9d53008a8953684a9de197ea7`)
and ownership manifest were installed with per-file atomic replacements and
rollback copies. The normal launcher opened Trackr; the live TUI executable
matched the candidate hash. Backend PID 156590 remained active and its projects
endpoint returned HTTP 200 with valid JSON. Backend, launcher, configuration,
and extension bytes/inodes were unchanged; no database/saves migration occurred.
Receipt and rollback location:
[fullscreen deployment](verification/fullscreen-efficiency/deployment-20261102T032744Z/receipt.json).

## 18. Quota-aware fractional projection scheduling

The earlier rotating-buffer pipeline retained a sequential caller-filtering
chunk before ordered commits. A pending commit-only-caller experiment improved
some unconstrained runs, but its two-participant fallback made no meaningful
difference under a strict 15%-of-machine CPU ceiling: Rust's
`available_parallelism()` reported two CPUs for a 2.4-core quota.

The retained scheduler treats the caller separately from filtering capacity.
When at least two CPUs are available, it uses up to three filtering workers
and one ordered-commit caller; one available CPU retains serial projection.
Height, the four-participant maximum and the existing combined 2 MiB optional
scratch budget still bound allocation. All worker startup and fallible scratch
allocation finish before projection mutates output or palette. Recycled buffers,
row-major palette commits, filtering arithmetic and shutdown/panic behavior
remain unchanged. No renderer, resolution, animation, public interface or
persistent CPU policy was added.

The real native TUI, isolated backend, headless Herdr and probe shared one
temporary cgroup with `cpu.max = 240000 100000`: 15% of this workstation's
16 logical CPUs. The baseline was the previously retained rotating-buffer
renderer, SHA-256 `6659a47d98e386935ec245f91da8446221ba0c33c9678c987d06f7480e0b641e`.
The retained candidate is `1fd2d1b8be937cbdf2137363891e4108b4f615dd9beebfdb4ef4a6129fecb569`.
Two counterbalanced process pairs per primary case used a paused synthetic
2,048-task/1,536-connection project at 3834×2160 PTY pixels.

| Case | Baseline median / p95 | Candidate median / p95 |
| --- | ---: | ---: |
| Fullscreen 75% | 25.43 / 29.98 ms | 24.20 / 27.26 ms |
| Fullscreen 112.5% | 30.86 / 34.15 ms | 27.96 / 32.35 ms |
| Fullscreen 250% | 29.07 / 33.19 ms | 27.10 / 31.31 ms |
| Sustained fullscreen 112.5% | 31.44 / 35.83 ms | 28.56 / 32.99 ms |

The first three rows contain 120 pan samples per variant; sustained input
contains 360 per variant. Every timed pan waits for the complete SIXEL raster
matching its pre-settled target position. Primary pan CPU increased about
1–3%, rather than decreasing. The shared cgroup enforced the ceiling throughout;
whole-run CPU accounting includes probe and service work, not only TUI filtering.

Four-task fullscreen and compact 25% controls improved modestly; the aligned
100% control remained essentially unchanged. An initial diagonal 112.5% pan
p95 regression (35.24→40.45 ms) did not repeat in the longer jitter-paced
follow-up: 360 pans per variant measured median 32.16→30.79 ms and p95
35.39→34.47 ms. That follow-up's 72 zoom samples per variant still had a worse
p95 (41.39→45.03 ms), despite a better median. Zoom tails are mixed; neither
uniform smoothness nor freedom from future stalls is established.

All 38 retained-candidate trials preserved API task/connection state and paused
playback. Their 76 settled graph/pan/release/zoom-return SIXEL pairs matched
bytes exactly, including palettes. Existing palette-order, recycled-stripe,
resource-failure and panic regressions passed; both crates' all-target checks
and tests passed (710 application tests, one ignored; 18 agent-tool tests).
A decoded actual fullscreen raster was inspected CPU-only. No desktop,
compositor or browser testing, installation, or application restart occurred.
The isolated project, workspace, services, quota and temporary files were
removed after verification.

These are drained-PTY output timings, not terminal decode/composition or
input-to-photon measurements. Synthetic paused workloads do not exhaust graph
topologies or active execution. Earlier profiling still leaves substantial
canonical rasterization cost unexamined at finer granularity; this iteration
does not establish that further improvement is impossible.
Raw results, identities, resource accounting, exact fidelity and cleanup:
[quota-aware graph scheduling](verification/graph-performance-20261106-budget-validation/receipt.json).

## 19. Measured header solid-ink reuse

The next investigation split the approximately 2.4 ms header stage into tabs,
buttons and icons using a private instrumented source copy. At fullscreen
112.5%, 24 matched pan frames measured median times of 1.48, 0.95 and 0.076 ms,
respectively. Tab work included 0.49 ms palette preparation and 0.28 ms output
quantization. Additional cache diagnostics found all 264 warm button lookups
hit: 25 retained masks occupied 125640 bytes within the existing 256 KiB budget.
Increasing that cache was therefore not justified for this workload.

The retained change keeps two local optional palette indices per button paint.
Only a visible pixel with all sixteen samples in the fill or stroke resolves
its corresponding index; subsequent fully covered pixels reuse it. Partial
coverage retains the original backdrop lookup and blend. Laziness preserves
row-major first-use allocation, including completely clipped controls. Palette
identity never escapes that button paint. There is no additional heap allocation,
persistent cache, changed mask admission, reduced sampling or interface change.
With matched cache-trace instrumentation on both versions, diagnostic button
medians were 1.16→0.69 ms. These timings are not pooled with uninstrumented
production comparisons.

The baseline is the iteration-1 renderer
`1fd2d1b8be937cbdf2137363891e4108b4f615dd9beebfdb4ef4a6129fecb569`;
the retained build is
`4a5f1664946c82f54f89cdd96a0f71076c0e18c2881c10052972fc2be59f58f5`.
Both ran against the same isolated paused 2,048-task/1,536-connection fixture.
The native TUI, backend, headless Herdr and probe shared `cpu.max = 240000 100000`,
enforcing 15% of this machine's 16 logical CPUs. No compilation, tests or image
decoding overlapped timed runs.

| Case | Baseline median / p95 | Candidate median / p95 |
| --- | ---: | ---: |
| Fullscreen 100% | 16.87 / 19.60 ms | 16.43 / 18.22 ms |
| Fullscreen 75% | 24.31 / 28.92 ms | 23.60 / 27.10 ms |
| Fullscreen 112.5% | 28.45 / 36.11 ms | 27.48 / 32.61 ms |
| Fullscreen 250% | 26.57 / 28.86 ms | 25.99 / 28.91 ms |
| Four-task fullscreen 75% | 14.33 / 15.74 ms | 13.81 / 14.38 ms |
| Compact 2,048-task 25% | 14.55 / 16.32 ms | 14.14 / 16.03 ms |

Three counterbalanced process pairs per case improved every pair's median.
The fractional fullscreen cases contain 180 pans per variant; the remaining
cases contain 90. Exact process CPU per pan fell about 1–5% across these cases.
Timing waits for the complete SIXEL raster matching each requested pre-settled
position; it measures drained-PTY output, not terminal decode or display latency.

Two-pair diagonal/sustained follow-ups were mixed: diagonal 112.5% improved,
but the first diagonal 250% run regressed. A longer jitter-paced repeat with
360 pans per variant did not reproduce that regression: median 26.76→26.46 ms,
p95 29.90→29.11 ms. Longer sustained 112.5% measured median 28.15→27.85 ms,
p95 31.47→30.92 ms. Its 72 zoom samples per variant still had a worse p95,
33.08→41.44 ms. These results do not establish a universal speedup or freedom
from future stalls; synthetic paused fixtures do not exhaust active workloads.

All 56 uninstrumented trials preserved paused playback and API task/connection
state. Their 112 settled Graph SIXEL comparisons matched bytes, including
palettes. Eight comparable Kanban pairs also matched. Two early Kanban captures
were taken with different loaded task counts (0 versus 2,048), not comparable
render states; the corrected probe waits for the API count before capture.
Existing header color/position/clipping/geometry tests passed, as did both
crates' all-target checks/tests (710 application tests, one ignored; 18 tool
tests). The actual native graphical raster was decoded and inspected CPU-only.

Disposable project/workspace state, services, profiler entry/build artifacts,
CPU quota and temporary files were removed. No browser, desktop or compositor
testing, installation, or existing application restart occurred. Header palette
lookup and remaining button clipping costs remain possible measured targets;
this finite matrix does not establish that no further improvement is possible.
Evidence: [header solid-ink reuse](verification/graph-performance-20261106-header-stages/receipt.json).

## 20. Paint-local exact-color reuse

The next experiment counted repeated quantizer inputs, not merely geometry
cache hits. A private instrumented TUI measured 24 matched pan frames each with
one and 16 real disposable project/workspace pairs. Nontransparent header
samples repeated the preceding exact RGB input bits 95.8% of the time with one
project (12,395 of 12,941 samples per median frame) and 96.3% with 16 projects
(84,712 of 87,935). The add-project control is an additional tab silhouette.

The retained change remembers only the preceding three floating-point bit
patterns and their quantized index, local to `TabRaster::paint`. It runs after
palette fitting, during a read-only palette emission pass. Transparent gaps
cannot invalidate that mapping. Raw bits preserve signed-zero/NaN distinctions
of the existing key; no clamping, approximate equality, color quantization,
palette precedence, coverage or cache limit changes. There is no additional
heap allocation or persistent cache.

The iteration-3 baseline is
`4a5f1664946c82f54f89cdd96a0f71076c0e18c2881c10052972fc2be59f58f5`;
the retained candidate is
`e4b1c8c68cc4f16956c38b34fec48d181160a6335a23f4a0e2c5c38971839032`.
Actual native TUI trials used an isolated paused 2,048-task/1,536-connection
project, 3834×2160 PTY pixels, and a shared `cpu.max = 240000 100000` ceiling
for backend, headless Herdr, TUI and probe: 15% of this machine's 16 logical CPUs.
The extra projects were created/deleted through the matching real CLI; none
used the user's hierarchy. No compilation, tests or image decoding overlapped
timed runs.

| Projects / zoom | Baseline median / p95 | Candidate median / p95 |
| --- | ---: | ---: |
| 16 / 100% | 23.25 / 27.73 ms | 20.18 / 25.58 ms |
| 16 / 112.5% | 36.41 / 44.06 ms | 34.53 / 39.66 ms |
| 16 / 250% | 33.93 / 39.41 ms | 33.58 / 40.29 ms |
| 1 / 100% | 18.32 / 25.73 ms | 18.05 / 22.83 ms |
| 1 / 75% | 25.35 / 28.79 ms | 25.51 / 28.92 ms |
| 1 / 112.5% | 31.32 / 36.66 ms | 30.60 / 38.20 ms |
| 1 / 250% | 29.65 / 34.71 ms | 28.47 / 31.56 ms |

Each row used two counterbalanced process pairs. Crowded rows contain 120 pans
per variant; one-project rows contain 60. Crowded aggregate pan CPU fell about
11.9%, 5.1% and 0.4%, respectively. Four-task fullscreen and compact 25% controls
were essentially unchanged. Comparisons wait for the complete SIXEL raster
matching each pre-settled requested position; these are drained-PTY timings,
not terminal decode/composition or input-to-photon measurements.

Longer jitter-paced crowded repeats improved horizontal 250% median/p95
33.94→32.77 / 37.57→36.40 ms and diagonal 250% 34.32→31.81 /
39.94→37.24 ms. Sustained 112.5% improved median 35.97→34.59 ms but worsened
pan p95 40.96→43.10 ms and zoom p95 40.53→63.80 ms. Tails remain mixed;
the finite paused-fixture matrix does not establish universal smoothness.

All 48 uninstrumented trials preserved paused playback and API task/connection
state. All 96 settled Graph and 24 loaded Kanban SIXEL pairs matched bytes,
including palettes. The production-comparison probe waits for loaded task and
selected-task connection counts before its initial Kanban capture. One earlier
diagnostic Kanban comparison had connection counts 0 versus 1 and is explicitly
not comparable; all eight diagnostic Graph pairs matched.

Both crates' all-target checks/tests passed (710 application tests, one ignored;
18 agent-tool tests), including existing header color/position/clipping/geometry
coverage. The actual crowded-header graphical raster was decoded and inspected
CPU-only. All disposable projects/workspaces, services, profiler entry/build
artifacts, CPU quota and temporary files were removed. No installed application,
shared user runtime or frozen release changed; no browser/desktop test occurred.
Palette input collection and remaining header exclusion work remain untested
optimization targets. Evidence:
[paint-local exact-color reuse](verification/graph-performance-20261106-palette-locality/receipt.json).

## 21. Exact-key palette input collection

Iteration 4's measured input locality motivated duplicate suppression in
`Palette::prepare_header_colors`, not another persistent cache. A paint-local
preceding raw-bit key now bypasses repeated input-memo lookups and duplicate
set insertions. The first occurrence is still classified and inserted into the
clamped-color/ramp set, even after the 16,384-entry raw-input memo fills.
Consecutive duplicate suppression does not change admitted-key order, set
membership or deterministic sorted fitting samples. No heap allocation, palette
budget, color precedence, coverage, resolution or interface change was added.

Raw bits are essential: two inputs which clamp to the same RGB can belong to
different hue families. The new
`repeated_header_inputs_keep_color_families_after_memo_overflow` regression
fills the memo with cheap distinct raw inputs, then compares adjacent versus
separated clamped aliases. It checks the decoded on-ramp shade and complete
emitted palette definitions. It passed on the original collector before the
change and on the optimized collector afterward; it protects a feature
invariant rather than claiming an original rendering bug.

Baseline:
`e4b1c8c68cc4f16956c38b34fec48d181160a6335a23f4a0e2c5c38971839032`.
Retained build:
`9a07113437772871eb3790317e2fabafef9a8b0c543c5d668392a700a9d8d532`.
Real native PTY/SIXEL trials used the same paused 2,048-task/1,536-connection
fixture, 3834×2160 terminal pixels, and one or 16 disposable real projects.
Backend, headless Herdr, TUI and probe shared `cpu.max = 240000 100000`,
enforcing 15% of this machine's 16 logical CPUs.

| Projects / zoom | Baseline median / p95 | Candidate median / p95 |
| --- | ---: | ---: |
| 16 / 100% | 20.85 / 23.48 ms | 19.65 / 23.32 ms |
| 16 / 112.5% | 31.76 / 36.76 ms | 30.43 / 33.01 ms |
| 16 / 250% | 30.80 / 36.51 ms | 29.89 / 34.53 ms |

Two counterbalanced process pairs per crowded case contain 120 pans per variant.
All six crowded process-pair medians improved; aggregate pan CPU fell about
3.8%, 4.0% and 2.8%. Six one-project/sparse/compact controls used two pairs and
60 pans per variant each. These results were mixed: one-project 100% median
changed 16.99→17.13 ms, 75% 24.01→23.62 ms, 112.5% 29.04→28.03 ms and
250% 26.99→26.81 ms. The initial one-project 250% p95 worsened
31.91→35.21 ms; a longer jitter-paced repeat measured a slightly worse median
26.29→26.58 ms but better p95 29.89→29.12 ms.

Longer crowded sustained 112.5% improved median/p95
31.64→30.61 / 35.53→35.31 ms. Crowded diagonal 250% improved median
29.94→29.18 ms, but p95 was slightly worse, 32.92→33.23 ms, and zoom
p95 worsened 32.04→39.06 ms. No universal latency or tail improvement is claimed.

All 48 uninstrumented trials preserved paused playback and API task/connection
state. Every timed pan matched its pre-settled target raster; all 96 settled
Graph and 24 loaded Kanban SIXEL pairs matched bytes, including palettes.
Both crates' all-target checks/tests passed: 711 application tests, one ignored;
18 agent-tool tests. All 35 targeted graph-raster tests passed, including the
new overflow/family regression. No compilation, tests or image decoding
overlapped timed runs. The actual crowded-header graphical raster was decoded
and inspected CPU-only.

All 16 created project/workspace pairs, services, temporary CPU quota and
runtime files were removed. No installed application, frozen release or shared
user runtime changed; no browser/desktop/compositor testing occurred. These
are drained-PTY output timings, not display/input-to-photon measurements.
Remaining graph-cell paint costs and mixed tails warrant investigation;
this finite matrix does not establish that further improvement is impossible.
Evidence: [exact-key palette collection](verification/graph-performance-20261106-palette-collection/receipt.json).

## 22. Fullscreen fractional-paint ablations (2026-11-07)

Two small, exact-output renderer changes were tested and **rejected**. The
retained `graph_raster.rs` SHA-256 is
`f90a5fd65372cd4f7457a20c8b412ad5b7a4a0dc72ac397056d6187fe13ff370`;
the retained local release TUI SHA-256 is
`3f18c0077b76b99c2fe2d626d703ae6be316bc763fc8e4e19133ba197fb1c111`.
Neither candidate was installed or left in the source.

The first change stored each column's two horizontal edge-tap weights rather
than recalculating them for every occupied source pixel. At 426×108 cells,
9×20 pixels per cell, 112.5% Graph zoom and a paused disposable 2,048-task /
1,536-connection graph, two counterbalanced 20-pan pairs measured baseline
median 30.26/30.70 ms versus candidate 30.93/31.02 ms. Aggregate process CPU
in the pairs was 770/800 versus 810/810 ms. Its p95 improved in this small
sample, but the regression in both medians and CPU did not earn the larger
column structure. Settled first-pair Graph and pan SIXEL output matched bytes;
the second pair's captures differed across run times and do not establish
fidelity.

The second change wrote graph-shape fill/AA pixels directly using the
already-clipped raster bounds, eliminating repeated `Canvas::pixel` checks.
Independent rounded-card and connector-coverage tests passed. At 112.5% zoom,
two counterbalanced 20-pan pairs measured baseline median 31.37/32.12 ms
versus candidate 30.82/30.47 ms, but p95 was 37.64/38.58 versus
39.61/38.78 ms. At aligned 100% zoom, medians and p95 were mixed:
baseline 19.55/20.14 and 23.63/25.11 ms versus candidate 19.92/19.65 and
23.62/27.55 ms. All four 112.5% settled Graph/pan captures and all four
aligned pan captures matched bytes. The candidate added an unchecked-write
invariant without a consistent tail improvement, so it was reverted.

Both variants used the same isolated real backend, fullscreen CPU-only PTY
probe and exact source-matched baseline built in a private source copy.
Every completed probe preserved paused playback and API task/connection state.
The existing independent fractional projection oracle and both crates'
all-target checks/tests passed; the retained baseline was rebuilt and its
projection oracle rerun after restoration. The probe's legacy native-text
status parser was adapted only in a temporary copy to recognize the current
Graph zoom label. Times end when the synchronized SIXEL frame reaches the
drained PTY, not when a terminal finishes decoding or displaying it. These
finite, unthrottled process pairs do not settle perceived input-to-photon lag.
The next useful direction is profiling graph-cell/shape work and terminal
decode with matching fullscreen fixtures, not adding more projection metadata
without a measured gain.

## 23. Rounded-card interior span trial (2026-11-07)

The 112.5% fullscreen stage profile measured foreground graph-card painting
at 2.68 ms out of a 21.15 ms render. An exact-output candidate filled the
conservatively interior rectangle of each rounded card by row span while
retaining the original edge/AA painter and its row-major palette allocation.
The margin excluded at least one canonical pixel from every border. Existing
independent card/connector coverage and four-way projection contract tests
passed, and all complete 75%, 100%, and 112.5% settled Graph/pan SIXEL
captures matched bytes between variants.

The trial was **rejected**. Two counterbalanced process pairs at 426×108
cells, 9×20 pixels per cell, 20 pans per process and a paused disposable
2,048-task / 1,536-connection graph produced these medians (baseline →
candidate, in ms):

| Zoom | Pair 1 | Pair 2 | p95 / CPU interpretation |
| --- | ---: | ---: | --- |
| 75% | 26.09 → 26.06 | 26.08 → 26.01 | p95 mixed; CPU about equal |
| 100% | 20.43 → 18.24 | 18.38 → 18.41 | one p95 worsened 22.61 → 24.84 |
| 112.5% | 30.20 → 30.76 | 30.43 → 29.57 | CPU rose 790/780 → 820/810 ms |
| 250% | 26.86 → 26.27 | 25.79 → 25.96 | p95 worsened 28.79/31.55 → 32.69/37.36 |

The 250% initial Graph captures matched, but one pan capture differed
between runs; no claim of full byte parity at that scale follows from
these samples. Every completed real-backend PTY run preserved paused
playback and API task/connection state. The existing probe's outdated
native zoom parser was adjusted only in a temporary copy. The candidate
binary SHA-256 was
`eabe240e588586b720aa6c5bac698a566d815ed24894c3c5a1e6d5153faf0ccb`;
the source was restored exactly to
`f90a5fd65372cd4f7457a20c8b412ad5b7a4a0dc72ac397056d6187fe13ff370`.
No installed application or frozen release was changed. One owned
project/workspace, its isolated backend and all temporary files were
removed after verification.

Changing the shape hot loop alone has not delivered a consistent fullscreen
tail improvement. The full viewport is still cleared and transmitted in
SIXEL on redraw; terminal decode/composition and input-to-photon delay
remain unmeasured on this workstation. Do not trade exact image coverage
or add a more complex card painter on these PTY timings alone.

## 24. Exact uniform-footprint projection shortcut (2026-11-07)

**Retained:** `ProjectFilter::pixel` now returns the source palette index
without computing area-filter weights when every source tap inside a fully
interior footprint is the same nonzero index. Clipped footprints, empty
space, and mixed/AA boundaries keep the old filter and its row-major
palette allocation. This targets the projection stage (6.66 ms median at
112.5% in the earlier 2,048-task profile), rather than the unsuccessful
rounded-card painter experiments above.

A private copy of the archived 1,000-task / 999-connection project and its
tabs was selected on an isolated Rust backend at port 18183. At 426×108
cells (9×20 pixels each), four source-matched sequential runs per zoom,
20 paced pans each, yielded the following median/p95 milliseconds and
aggregate exact process CPU milliseconds. Every sample contained exactly
one complete synchronized frame. Each pair lists baseline → candidate;
the ABBA or BAAB process order was counterbalanced.

| Zoom | Pair 1 median / p95 / CPU | Pair 2 median / p95 / CPU |
| --- | --- | --- |
| 75% | 41.98 → 42.10 / 56.89 → 50.15 / 966 → 944 | 43.99 → 40.87 / 60.33 → 52.88 / 980 → 933 |
| 100% | 30.71 → 29.65 / 39.20 → 38.34 / 631 → 626 | 31.82 → 30.89 / 45.97 → 44.13 / 663 → 633 |
| 112.5% (shown as 113%) | 50.07 → 48.53 / 62.68 → 61.35 / 1256 → 1165 | 51.02 → 48.95 / 56.74 → 58.66 / 1186 → 1170 |
| 250% | 49.64 → 50.26 / 67.26 → 59.82 / 1318 → 1267 | 51.74 → 47.57 / 64.53 → 63.07 / 1274 → 1159 |

The aligned 100% branch does not execute this shortcut: its ~1 ms
baseline/candidate difference is a direct indicator of process/timing
noise, **not** evidence of a 100% speedup. At 112.5%, the measured CPU
reduction is 1.4–7.3% over the 20-pan windows; median wall latency is
1.54–2.07 ms lower. At 250% the median and sparse-case tails are mixed,
so the result is a modest CPU improvement, not a claim of smooth 60 fps.
Two sparse 426×108 pairs at 113% gave opposing median/CPU changes
(20.08 → 21.79 ms, 434 → 475 ms; then 20.79 → 19.80 ms,
536 → 503 ms). A compact 160×50 comparison showed no material 113%
regression. Sparse behavior therefore remains uncertain.

The initial Graph and released-pan SIXEL frames were byte-identical
between all four variants at every zoom. A single intermediate pan hash
varied independently at 75% and 250%; do not claim every transient
frame is identical. The independent unhoisted projection oracle, parallel
stripe ordering and five four-way contract tests passed, along with a new
flat-ink/edge/clip/palette differential regression. The final rebuilt
release reproduced the measured candidate's Graph and released-pan
frames in a separate six-pan real-backend smoke. All runs preserved
paused execution and API task/connection state.

Baseline binary SHA-256:
`3f18c0077b76b99c2fe2d626d703ae6be316bc763fc8e4e19133ba197fb1c111`.
Measured candidate:
`2d75941446a1de4cbb6ac442d76c520d836dd64a7b26c78684fb813008654b55`.
Final formatted/rebuilt release:
`7a59b30b3a1a157a165afcb356b99167ab232a3c43f68d940b957e0863d58257`.
The application was not installed; no frozen release or user runtime was
modified. These measurements stop at drained PTY output, not terminal
SIXEL decoding, display composition, or input-to-photon latency.

## 25. Axis-aligned stroke distance on fullscreen Graph (2026-11-07)

**Retained:** `graph_segment` uses the perpendicular distance for the
interior of horizontal and vertical shafts, with a Euclidean endpoint
distance only at caps. Zero-length and diagonal segments retain the
general projection. `paint_graph_shape` still owns clipping, 4×4 AA
samples, backing-color blends and row-major palette allocation. The
existing independent connector-stroke oracle compares exact pixels and
palette contents across crossings, caps, fractional offsets, three
densities and diagonal controls; it passed.

Profiling a disposable, archived 1,000-task / 999-connection graph at
426×108 cells and 112.5% zoom identified the largest render stage:
Graph-cell strokes took **18.24 ms** per pan (median, 1,555 cells).
Native view construction took 5.31 ms, the full raster took about
35.48 ms, foreground boxes/text 4.41 ms, and projection 5.10 ms.
These are synchronous CPU-only PTY timings, not display measurements.
The source-matched instrumented candidate reduced the stroke stage to
**9.19–9.30 ms**, with identical settled Graph, intermediate pan and
released SIXEL bytes for all process pairs at 75%, 100%, 112.5%, 250%.

At full size, two counterbalanced 20-pan pairs per zoom measured
baseline → candidate medians (ms):

| Zoom | Pair 1 | Pair 2 |
| --- | ---: | ---: |
| 75% | 38.38 → 29.98 | 36.08 → 29.08 |
| 100% | 27.19 → 22.60 | 28.42 → 22.98 |
| 112.5% (shown as 113%) | 43.39 → 35.06 | 44.88 → 34.63 |
| 250% | 44.33 → 33.95 | 45.48 → 34.58 |

The independent final **production TUI** binary, using the same private
real Rust backend, reproduced the 113% improvement in two pairs:
44.03 → 34.95 ms and 44.88 → 35.05 ms; p95 fell
52.11 → 40.67 ms and 56.55 → 49.17 ms. A 250% pair measured
44.79 → 33.61 ms. Every completed pan yielded one synchronized frame,
and initial Graph, pan and released SIXEL captures were byte-identical
within each zoom between the pre-change and final production binaries.
Playback stayed paused; task and connection API state remained unchanged.

An archived five-task sparse control at 113% gave mixed fullscreen
medians (17.56 → 19.44 ms, then 17.89 → 16.83 ms) but both tails
improved; compact 160×50 cases did not show a material regression.
Thus the benefit is strongest for dense paths, not a universal sparse
latency guarantee. The local release SHA-256 is
`609a35622b7d888a64996e8eee244051b75c5376b95527cda4d9526a46e10b8c`;
the retained renderer source SHA-256 is
`2e06233091c3cb469e804e53aab67c3896a4a15dccb24aadc162a51a96ab2399`.
The pre-change release was
`7a59b30b3a1a157a165afcb356b99167ab232a3c43f68d940b957e0863d58257`.
No application was installed.

The private archived projects had disconnected historical workspace
bindings. A separate temporary backend suppressed the unrelated native
workspace-list error **only for this read-only offline smoke fixture**;
the production backend and TUI source retain their normal error semantics.
No new native workspace or task agent was created. The fixture backend,
private binaries, recordings and database were removed afterward.
At roughly 35 ms to drained PTY output, larger fullscreen graphs are
still short of 60 fps; actual terminal SIXEL decode/composition and
input-to-photon latency remain unknown without prohibited desktop testing.

## 26. Rejected route-cache and shaft-AA trials (2026-11-07)

Two additional exact-output candidates did **not** justify their added
state or control flow. The retained renderer and local release SHA-256
remain, respectively,
`2e06233091c3cb469e804e53aab67c3896a4a15dccb24aadc162a51a96ab2399`
and
`609a35622b7d888a64996e8eee244051b75c5376b95527cda4d9526a46e10b8c`.

The first candidate cached canonical FIFO continuation cells in the
existing `TaskGraphCache` layout rather than rebuilding the route vectors
on each pan. Although route geometry is camera-independent and initial
Graph/released-pan SIXEL captures matched bytes, two counterbalanced
full-size 113% pairs showed baseline medians 33.97/34.00 ms versus
candidate 34.17/34.27 ms. The 100% pair was 22.25 → 22.71 ms,
and 250% 32.74 → 32.75 ms; p95/CPU were mixed. Retaining a vector
per task pair would add persistent memory without a measured pan gain.

The second candidate replaced sixteen identical 4×4 AA distance tests
by four perpendicular tests on the strict interior of straight shafts.
The independent connector-stroke coverage/palette oracle passed, and
all settled Graph/released-pan captures matched the baseline at
75%, 100%, 113% and 250%. Two counterbalanced 113% pairs measured
baseline medians 34.24/33.97 ms versus candidate 34.41/34.33 ms.
At 75% the candidate regressed from 29.35 to 31.53 ms and p95 from
35.97 to 47.69 ms; the small 250% median gain
(33.60 → 32.55 ms) came with worse p95 (41.05 → 49.90 ms).
One intermediate 113% pan hash differed between independent processes;
no claim of every transient frame matching follows.

Both trials used a disposable archived 1,000-task / 999-connection
read-only project, isolated real Rust HTTP backend and CPU-only fullscreen
PTY at 426×108 cells, with 20 pans per process. As in §25, only the
private backend suppressed an unrelated stale native workspace-list
error so the archived offline project could be displayed. Every
completed probe preserved API tasks/connections and paused playback.
The backend, database, logs, scripts and trial binaries were removed;
production source and release binary were never changed by either
candidate. With the stroke improvement retained from §25, next
investigations should target the measured 5.1 ms projection and
4.4 ms foreground-box/text stages or quantify terminal decoding,
not add unmeasured viewport route caches.

## 27. Rounded-card interior span trial (2026-11-07)

A private renderer experiment replaced distance/clip checks for the
provably solid core of each rounded Graph card with one row-slice fill.
The core excluded the rounded corners and a one-canonical-pixel margin
on every side; boundary pixels retained the original 4×4 samples,
blend order and palette allocation. The existing independent oracle
for overlapping cards, clipped corners, translated origins and
densities 1–3 compared exact pixels and palette contents and passed.

A private release-mode stage benchmark drew 24 cards (70×3 cells each)
in a 426×108-cell source viewport at 9×20 pixels/cell, for 80 warmed
measurements. Candidate card paint median was 2.024 ms; the identical
benchmark against the original painter was 2.588 ms (repeat 2.602 ms).
This artificial viewport contains more painted cards than the
archived Graph case; the entire measured real foreground-box **and**
text stage was only 4.41 ms in §25. An approximately 0.57 ms gain in
this intentionally box-heavy stage cannot by itself close the
approximately 18 ms gap to 60 fps, and adding an optional solid-span
contract to every graph shape is not warranted. The candidate was
discarded before an end-to-end pan trial; no whole-frame speedup or
full-frame fidelity is claimed. Production renderer and release binary
remain unchanged from §25.

## 28. Resumed large-graph candidate verification (2026-11-09)

This resumes the retained candidate rather than restarting optimization:
browser mounted-layout zoom reuse, indexed native corridor boundaries, and
bounded large-viewport projection scaling. At 4,194,304 output viewport
pixels the participant ceiling becomes eight instead of four, subject to
available CPUs and height. Optional scratch rises from 2 to 4 MiB only
above four participants. Worker stacks remain separate 2 MiB requests
(up to seven workers); allocation/startup rejection precedes mutation,
and palette commits retain row-major order.

The retained native matrix contains three order-rotated runs of each of
four cases and three binary variants, forty pan inputs per run. Its
median-of-run-median results, in milliseconds, are:

| Case | Baseline | Indexed, four ceiling | Indexed, large eight ceiling |
| --- | ---: | ---: | ---: |
| 426×108, 112.5%, vertical | 41.176 | 41.194 | 38.829 |
| 426×108, 100%, vertical | 28.203 | 27.637 | 27.578 |
| 160×60, 112.5%, vertical | 18.373 | 18.311 | 17.413 |
| 240×80, 112.5%, horizontal | 16.814 | 15.920 | 15.810 |

The large fractional case shows a roughly 5.7% median latency reduction
between the retained baseline and candidate. These are observations of
the named retained binaries, not an isolated proof of each source
change's contribution. Three runs on one fixture do not establish
general superiority: fullscreen 100% p95 changed 32.245→33.597 ms and
compact fractional p95 changed 24.045→24.242 ms. Smaller viewports keep
the four-participant ceiling, so their differences must not be credited
to eight-way projection. CPU tick resolution is 10 ms; small CPU deltas
are inconclusive. The old probe's approximately two-second first-post-`v`
timing included queued Kanban startup; §29 separates loaded Kanban from
the subsequent Graph transition and corrects that interpretation.

All 24 retained baseline/candidate settled SIXEL comparisons match
exactly across the four cases and three runs. The current source was
rebuilt in release mode and exercised against the same isolated real
backend through a CPU-only PTY. Its 3834×2140 decoded fullscreen raster
matches the retained candidate throughout the graph region; the only
RGB difference is a 5×7-pixel header-control region outside the graph.
Five projection ordering/failure/panic contracts and the strict corridor
scan-oracle regression passed in the resumed run. Recovered full-suite
results supplied with the recovery context remain separate from these
new targeted checks; they were not rerun merely to reconfirm them.

The production browser render/route functions also passed CPU DOM smoke
checks for card focus/local reading position, same-count content
invalidation, project-generation invalidation, rotated layout retention,
wheel-anchor arithmetic, frozen picking, Graph path retention and
screen-space hit/glow widths, plus Kanban endpoint rerouting and logical
portal focus/hover/click preservation. Three counterbalanced surrogate
runs with 1,000 cards and forty zooms measured median-of-run-medians
7.620→1.345 ms; element creation fell from 280,120 to zero. These checks
do not model browser layout/paint, scroll clamping or input-to-photon
latency. No browser, desktop, GPU or compositor testing was performed.

The end condition “little room for improvement” is **not demonstrated**.
The retained dense-scene trace still measures about 8.92 ms of route
rasterization and 4.16 ms of fractional projection per warmed frame;
its longest authored-route planning sample is 320.65 ms. Those
instrumented stages are diagnostics, not additive whole-frame timings
or a matched sparse/dense performance comparison. Next work should
attribute dense route-paint and cold-entry costs before changing code.
Do not repeat the rejected viewport-route-cache/shaft-AA experiments in
§26 or add unmeasured allocation. The candidate remains unmerged and
undeployed for the separately owned merge task.

Reproduction inputs, hashes, paired samples, stage traces, CPU smoke
sources and decoded output are retained under
`verification/graph-performance-20261109-resume/`; the receipt records
the isolated runtime cleanup and explicitly bounded measurement scope.

## 29. Cold route obstacle broad phase (2026-11-09)

Private per-frame attribution separated cold startup from warm rendering.
The initial dense **Kanban** draw made 3,942 orthogonal-route calls and
2,012,436 segment-clearance probes: about 2,491 ms in routing, including
2,235 ms in clearance tests and 2,440 ms in crossing search (nested,
not additive). The subsequent cold Graph draw spent about 258 ms in
routing; its start/tip row probes accounted for about 199 ms. Warm Graph
attachment lookup was only 0.009 ms across 62 calls, versus 8.74 ms across
3,124 segment paints. Attachment preparation and further corridor-plan
indexing were therefore not justified by this fixture.

`RouteObstacleIndex` groups the original obstacle order into blocks of
sixteen. Conservative block bounds reject impossible point/segment
intersections; surviving blocks use the original exact scalar predicate.
No rectangle is removed or reordered, and crossing-candidate generation,
tie-breaking, protected heads, ports, BFS and cache invalidation are
unchanged. The bounds vector is local to one route, absent at N≤16;
its payload is `16 × ceil(N/16)` bytes, separate from the existing
obstacle vector and `Vec` metadata. A differential boundary oracle covers
empty/small/partial blocks, signed coordinates, zero/negative dimensions,
points and horizontal/vertical/rectangular probes.

With the same attribution instrumentation, cold Kanban routing changed
2,491→551 ms and clearance 2,235→316 ms, retaining exactly 2,012,436
clearance calls. Cold Graph routing changed approximately 258→144 ms.
These single diagnostic traces attribute the change; they are not the
end-to-end acceptance result.

Three alternating-order CPU-only PTY pairs per case used a paused real
isolated backend, 1,000 tasks, 999 connections and 3,942 authored options.
The probe now waits for a completed frame containing the expected loaded
task count before sending `v`. Median loaded-Kanban startup results:

| Viewport | Original | Obstacle index | Process CPU, original→index |
| --- | ---: | ---: | ---: |
| 426×108, later 112.5% Graph | 3212.63 ms | 1139.28 ms | 2930→850 ms |
| 426×108, later 100% Graph | 3043.70 ms | 1137.96 ms | 2740→840 ms |
| 160×60, later 112.5% Graph | 2917.18 ms | 924.58 ms | 2650→670 ms |
| 240×80, later horizontal Graph | 2978.14 ms | 999.95 ms | 2700→730 ms |

These include process/UI/backend observation startup, not only routing.
First-post-`v` frame timing is retained as a diagnostic: periodic frames
can precede the causally requested Graph frame (one compact baseline
reported 28.83 ms versus roughly 300 ms in other cases). It must not be
treated as a general Graph-completion latency measurement. In particular,
the older §28 approximately two-second “cold Graph entry” was contaminated
by still-running Kanban construction.

Warm pan results are mixed and are **not** a claimed speedup: the indexed
full112/full100/compact/horizontal medians were
37.97/27.97/17.43/16.27 ms versus 38.87/27.44/17.42/15.49 ms.
The cold-only index is not rebuilt on a matching cached-route pan.
Three four-task control pairs measured 10.38→10.22 ms pan and
8.379→8.378 ms first-post-`v`; all nine control SIXEL comparisons matched.

The final candidate also replaces each crossing trial's six-point heap
vector with a stack array, extending the retained vector only for the
winning trial. This removes approximately two million temporary candidate
allocations in the profiled cold case without changing point order or
adding state. Three subsequent fullscreen pairs against the index-only
build measured loaded Kanban 1245.08→1213.41 ms, with both reporting
940 ms median CPU. The small latency difference is inconclusive; the
allocation removal itself is structural. Both builds' warm pan shifted
to approximately 42 ms in this later batch, so no cross-batch warm-pan
or first-post-`v` gain is attributed to the stack-array change.

All 36 dense index comparisons and nine small-control comparisons match
exact settled SIXEL bytes. The final stack-array build adds 21 exact
comparisons across all four dense cases and the small control: **66 total**.
CPU-decoded native output was inspected; API tasks/connections and paused
playback were preserved across the corresponding smoke runs. No browser,
desktop or compositor was used. Final crate checks, tests, binary/source
hashes, reproduction inputs, raw samples, traces and cleanup are recorded
in `verification/graph-performance-20261109-obstacles/receipt.json` and
its evidence archive. No merge, deployment or installed-service restart.

The end condition remains unproven: warm pan is still around 38–42 ms
on this dense fullscreen case. Next attribution should separate warm
shape coverage/AA work from palette/blend work using actual route input.
Do not repeat the rejected tap-reduction/FIFO-cache/rounded-core trials
in §§26–27 or introduce unmeasured persistent caches.

## 30. Per-shape exact blend reuse (2026-11-09)

A private warm-scene trace measured 3,112 route shapes, 262,876 candidate
pixels and 140,382 nonzero partial-coverage blends per median frame.
Keeping just the last backdrop/result for each coverage count would
reuse 118,684 blends (84.5%). Other shapes showed 95.0% reuse across
17,032 blends. The dominant repeat is a palette-indexed backdrop plus
one of the sixteen possible nonzero coverage counts, not a repeated
geometry query.

`paint_graph_shape` now keeps seventeen `(u16, u16)` slots on its stack
(68-byte payload; compiler frame overhead is separate). Each coverage
count remembers only its latest raw backdrop index and resolved ink.
The fill/background are fixed within the call and existing palette
entries do not change during painting. First uses still perform the
original decode, integer blend and palette lookup in pixel order.
Exact slots remain valid as the palette grows; saturation aliases are
stable once full. The cache does not survive the shape call. No geometry,
tap, clipping, opacity, overdraw order, palette budget or heap allocation
changed. A new scalar-oracle regression covers overlapping backdrops
through palette growth/saturation and exhaustion of the bounded palette
lookup memo; the existing coverage/port/projection contracts also passed.

With diagnostic instrumentation, the last 25 painted Graph frames
measured route paint at 9.64→6.51 ms, excluding idle/returned-Kanban frames.
The candidate trace also counted potential future same-fill fast paths,
so this is attribution, not a standalone uninstrumented timing claim.
Acceptance used the real isolated Rust backend and production TUI in a
CPU-only PTY: three alternating-order pairs per case, forty warmed pan
inputs per process. Median of per-process pan medians:

| Observed case | Baseline | Blend reuse |
| --- | ---: | ---: |
| Fullscreen 25% | 88.23 ms | 81.44 ms |
| Fullscreen 62.5% | 40.71 ms | 38.80 ms |
| Fullscreen 75% | 34.29 ms | 32.77 ms |
| Fullscreen 87.5% | 35.29 ms | 33.87 ms |
| Fullscreen 100% | 28.10 ms | 25.83 ms |
| Fullscreen 112.5% | 43.21 ms | 37.09 ms |
| Fullscreen 150% | 35.15 ms | 32.42 ms |
| Fullscreen 250% | 38.48 ms | 34.31 ms |
| Compact 112.5%, 1,000 tasks | 18.87 ms | 17.78 ms |
| Horizontal 112.5%, 1,000 tasks | 18.07 ms | 17.08 ms |
| Compact 112.5%, four tasks | 10.27 ms | 10.00 ms |

These are next-drained-synchronized-frame timings, not terminal decode,
compositor or input-to-photon latency. Three runs on one machine/fixture
do not establish confidence intervals. Fullscreen 100% p95 worsened
39.73→42.13 ms despite its median improvement; the other tested cases'
median p95 values improved. CPU accounting uses 10 ms process ticks.
No builds/tests from this run overlapped performance probes; other live
sessions remained untouched.

Zoom calibration caught a harness mistake before interpreting results:
wheel bursts accumulate half-step credits after the first event. The
initial raw two/six-event cases reached 87.5%/150%/62.5%, not their
original 75%/250%/25% filenames. Raw files remain unchanged and the
receipt maps them to observed labels. Additional trials used 3/11-event
bursts and asserted the actual native 75%/250%/25% labels, covering
resolution densities 1–3. No application zoom behavior was changed.

All **78 settled** Graph/released-pan/returned-Kanban SIXEL comparisons
matched exact bytes across the tested zooms, viewports and small control.
Three first-loaded Kanban snapshots were not comparable: visible
connection content differed before independent connection observations
settled. Their raw images and side-by-side evidence remain archived.
They are not counted as successful fidelity comparisons. Later probes
capture Kanban after the complete Graph/pan interaction and verify mode
transition from the actual rendered zoom label. All corresponding API
task/connection snapshots remained unchanged and playback paused.

The end condition is still unproven. A candidate-only diagnostic counted
185,666/262,876 route candidate pixels already holding the exact,
non-glowing fill index. Avoiding redundant coverage there is a hypothesis
requiring separate quantization/alias and output proofs, not an implemented
speedup. At actual 25%, pan still takes about 81 ms with roughly 443 MiB
TUI peak RSS; inverse-viewport source-area work also warrants attribution.
Do not repeat the rejected FIFO-cache/tap-reduction/rounded-core trials.

Final crate checks/tests, binary identity handling, reproduction inputs,
corrected zoom metadata, raw samples, profiler sources and cleanup are
recorded in `verification/graph-performance-20261109-blends/receipt.json`
and its evidence archive. No browser/desktop/compositor testing, merge,
deployment, connector changes or installed-service restart.

## 31. Strict exact-fill coverage avoidance (2026-11-09)

`paint_graph_shape` now avoids coverage geometry and writes when the
backdrop already holds its exact opaque fill index. Eligibility is
computed once per shape: matching RGB-percent channels, zero glow,
no precise palette definition, no unfilled header reservation, and an
existing exact mixed-key mapping to that index. All other pixels retain
the original center-distance decisions, sixteen coverage taps and blend
memo. This adds no allocation or persistent state.

For each RGB channel, the shared quantizer is
`Q(f) = floor((100*f + 127)/255)`. Exhaustive integer evaluation of all
256 channel values and coverage counts 0–16 (4,352 pairs) confirms that
blending `floor(255*Q(f)/100)` toward `f`, using the original rounded
sixteen-tap arithmetic, still quantizes to `Q(f)`. Channel independence
and the existing mixed-key mapping therefore preserve both ink and
palette state. This proof does not cover nearest-color aliases.

Raw-index equality alone is unsafe: in a saturated palette, percentage
colors `(2,2,9)` and `(3,3,10)` resolve fill RGB `(25,2,9)` to the second
slot, but blending it over that slot at 12/16 coverage resolves to the
first. The strict gate deliberately retains the original blend here.
Regressions compare scalar-oracle output/palette state for this real
alias counterexample and for low-RGB exact fills mixed with transparency.

### Corrected acknowledgement protocol

The initial 42-process matrix preserved all 63 settled native-raster
comparisons, but its next-synchronized-frame timing was not sufficient:
at 25%, some inputs accepted queued/cached frames before the pan rendered,
producing misleading sub-30-ms medians. Those raw results are archived
but excluded from timing acceptance.

Acceptance was repeated with a 250-ms drain before each measured input
and an acknowledgement requiring changed native SIXEL payload, not just
another synchronized frame. The bounce sequence no longer repeats its
turning-point coordinate. Actual rendered zoom labels are asserted.
Three alternating-order baseline/candidate pairs per case, forty pan
inputs per process, against the isolated real Rust backend:

| Dense case | Baseline median | Exact-fill median | Baseline p95 | Exact-fill p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 91.03 ms | 81.44 ms | 108.47 ms | 95.60 ms |
| Fullscreen 75% | 36.97 ms | 34.19 ms | 50.86 ms | 43.63 ms |
| Fullscreen 100% | 28.75 ms | 26.30 ms | 40.71 ms | 39.17 ms |
| Fullscreen 112.5% | 38.44 ms | 36.23 ms | 52.02 ms | 49.44 ms |
| Fullscreen 250% | 34.53 ms | 31.29 ms | 45.92 ms | 43.43 ms |
| Compact 112.5% | 16.93 ms | 17.33 ms | 24.73 ms | 21.78 ms |
| Horizontal 112.5% | 16.02 ms | 15.80 ms | 22.30 ms | 24.96 ms |

Figures are medians of three per-process statistics, not pooled samples
or confidence intervals. Compact median and horizontal p95 did not
improve; this is not a universal latency improvement. Process CPU uses
10-ms ticks. No terminal decoding, compositor or input-to-photon timing
is claimed. Inspected session/user cgroup CPU quotas were `max 100000`;
historical quota-limited/next-frame-only cohorts are not interchangeable
with this comparison. No own builds/tests overlapped performance probes.
All 63 corrected dense Graph/released-pan/returned-Kanban comparisons
matched exact SIXEL bytes; task/connection API state stayed unchanged
and playback remained paused.

### Remaining source-area attribution

A uniquely named private profiler uses the final exact-fill painter
without overwriting the production executable. Medians over the last
25 painted Graph frames, excluding cached/idle/returned-Kanban frames:

| Diagnostic stage/count | 112.5% | 25% |
| --- | ---: | ---: |
| Canonical pixels initialized, all scene groups | 24,558,120 | 110,593,080 |
| Output pixels initialized | 8,204,760 | 8,204,760 |
| Source buffer cells | 30,699 | 601,092 |
| Terminal draw, including source preparation | 5.36 ms | 11.64 ms |
| Source buffer reset, within terminal draw | 0.11 ms | 2.28 ms |
| Graphics finish | 18.96 ms | 55.94 ms |
| Raster render, within graphics finish | 17.38 ms | 45.27 ms |
| Canonical clear/resize | 1.77 ms | 8.77 ms |
| Route painting | 2.53 ms | 5.80 ms |
| Foreground painting | 4.13 ms | 11.33 ms |
| Projection | 3.90 ms | 5.56 ms |
| Whole-source trim, within projection | 0.04 ms | 2.23 ms |
| Occupied row spans, summed worker wall time | 4.37 ms | 14.16 ms |
| SIXEL encoder | 2.45 ms | 3.52 ms |
| Snapshot update | 0.12 ms | 2.57 ms |

Nested timers and medians are not additive; summed worker wall time is
not projection wall time or process CPU. Each source `Cell` is 40 bytes.
These diagnostics identify real low-zoom source clearing/foreground/
buffer costs, not a proven replacement algorithm. Retained occupancy
metadata or source-buffer ownership reuse would require separate output,
palette-order, allocation-bound and all-scale performance proofs.
The end condition remains unproven; do not repeat the rejected
FIFO-cache/tap-reduction/rounded-core trials in §§26–27.

Final small-control results, checks, binary identity, CPU-decoded native
previews, reproduction sources and owned cleanup are recorded in
`verification/graph-performance-20261109-exact-fill/receipt.json` and its
evidence archive. No browser/desktop/compositor testing, connector repair
change, merge, deployment or installed-service restart.

The separate four-task/three-connection compact control used the same
acknowledgement protocol and three alternating pairs: median pan
10.53→10.35 ms, p95 14.24→13.86 ms. Its nine settled comparisons also
matched, giving **72/72** acceptance comparisons. Initial task/connection
loading snapshots were not used for fidelity. Both crates passed locked
all-target checks/tests: **761 application tests passed, one ignored;
19 agent-tool tests passed**. The standalone 4,352-pair proof passed.
CPU-decoded native graphics layers at 25% and 112.5% were inspected;
ordinary ANSI text and rendered zoom labels are retained separately.

## 32. Rejected parallel source clearing (2026-11-09)

The next experiment targeted §31's 8.77-ms canonical clear. It retained
initialized high-water storage across scene groups, returned only the
exact active slice, and cleared reused prefixes of at least 32 million
pixels with at most four participants. Up to three scoped workers each
requested 2 MiB of stack; failed/partial startup left unstarted chunks
for the caller after joining. There was no persistent pool or scratch
pixel vector. Temporary regressions covered scene-size transitions and
partial startup, and all 41 raster tests passed.

The real backend/production TUI trial used the corrected changed-native-
raster protocol: three alternating pairs at each of seven dense cases,
forty pan inputs per process. All 63 settled SIXEL comparisons matched
exact bytes, but fullscreen 25% median latency changed **78.43→79.61 ms**,
while mean process CPU per input changed **76.50→102.50 ms** (medians of
the three process statistics). Median p95 changed 118.00→115.90 ms;
that small tail difference does not justify the CPU cost without a
median gain. Other tested scales did not establish a useful benefit.

The entire experiment, including initialized-high-water storage, helper
functions, worker limits and its now-obsolete tests, was removed.
Original source initialization and active slice ownership remain.
No extra clearing workers/resources are retained. This is evidence
against this particular resource allocation, not proof of a hardware
bandwidth bottleneck. Do not repeat it without new attribution.
Raw samples and rejected source are retained alongside the subsequent
text-run experiment in
`verification/graph-performance-20261109-source-work/receipt.json`.

## 33. Deferred blank text runs (2026-11-09)

The retained change targets foreground source work instead of adding
clearing workers. `paint_text` counts pending plain ASCII spaces without
building a string or repeating inner-loop shape/Unicode-width parsing.
On a nonspace symbol it materializes the pending prefix; before shaping
it materializes the trailing suffix. Every shaped run therefore retains
its exact original bytes, padding, origin, style and cache key. Other
Unicode whitespace remains on the original symbol path. ASCII-space-only
runs allocate no text string and avoid scanning an allocated space string.

Blank runs still perform their original palette lookup and draw any
underline/strike-through. Removing those operations would change visible
decorations or palette first-use order. Fade/hidden/skip/style boundaries,
special graph icons, clipping, glyph shaping and projection are unchanged.
There is one local space count, no new persistent state/cache, no added
workers and no change to the original source initialization policy.
A regression compares a fully padded bidirectional glyph run, blank
decorations and emitted palette definitions against direct glyph/line
painting; the retained 40-test raster suite passed.

The uninstrumented production trial used the same real isolated backend,
1,000 tasks/999 connections/3,942 options, actual zoom assertions, 250-ms
drains and changed-native-raster acknowledgements. Three alternating-order
pairs per case, forty warmed inputs per process:

| Case | Baseline median | Deferred median | Baseline p95 | Deferred p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 84.32 ms | 77.67 ms | 124.17 ms | 120.08 ms |
| Fullscreen 75% | 34.50 ms | 33.77 ms | 40.58 ms | 39.25 ms |
| Fullscreen 100% | 27.40 ms | 26.80 ms | 32.89 ms | 31.18 ms |
| Fullscreen 112.5% | 36.29 ms | 35.48 ms | 42.73 ms | 42.11 ms |
| Fullscreen 250% | 33.98 ms | 33.39 ms | 41.26 ms | 39.69 ms |
| Compact 112.5%, 1,000 tasks | 17.82 ms | 18.72 ms | 23.13 ms | 22.77 ms |
| Horizontal 112.5%, 1,000 tasks | 17.24 ms | 17.83 ms | 24.02 ms | 24.33 ms |
| Compact 112.5%, four tasks | 11.52 ms | 11.54 ms | 14.39 ms | 14.12 ms |

At 25%, mean process CPU per input changed 83.50→75.25 ms (median of the
three process means). CPU did not improve uniformly: 100% changed
18.50→19.25 ms and 250% 43.00→43.50 ms. Compact/horizontal medians
worsened slightly; the small control was effectively flat. The benefit
is concentrated in large source views, not a universal latency/CPU win.
Figures are medians of per-process statistics on one machine/fixture,
not confidence intervals. CPU uses 10-ms ticks. Other live sessions were
preserved; no own builds/tests overlapped performance probes. These are
PTY acknowledgements, not terminal decoding/display/input-to-photon times.

All **72/72** settled Graph/released-pan/returned-Kanban comparisons
matched exact SIXEL bytes. First-loaded Kanban is not used for fidelity
because independent task/connection observations may race. Corresponding
task/connection API state stayed unchanged and playback remained paused.
The rejected source-clearing trial has separate raw results and is not
counted as an accepted optimization.

Matched private baseline/candidate profiles add the same text-paint timer
and scoped global allocator counter to both builds. Counters cover
UI-thread Rust alloc/alloc_zeroed/realloc calls while `paint_text` runs;
requested bytes include realloc requests, not live/resident memory or
native-library allocations. Last 25 actual large-source Graph paints:

| Diagnostic | 112.5% original | 112.5% deferred | 25% original | 25% deferred |
| --- | ---: | ---: | ---: | ---: |
| Text painting | 0.84 ms | 0.56 ms | 8.87 ms | 3.88 ms |
| Foreground painting, including text | 4.40 ms | 4.09 ms | 11.95 ms | 6.81 ms |
| Rust allocation/reallocation calls | 1,337 | 32 | 5,633 | 84 |
| Requested allocation bytes | 88,944 | 960 | 1,464,528 | 2,520 |
| Source buffer cells | 30,699 | 30,699 | 601,092 | 601,092 |

These instrumented single-process profiles are attribution, not the
uninstrumented latency acceptance above. Allocator hooks add overhead;
nested timers/medians are not additive. Unique explicit diagnostic
binary names preserve the production executable. No allocator hook,
feature switch or diagnostic counter is retained in production.

The end condition remains unproven: fullscreen 25% still takes roughly
78 ms, and its final profile still spends 10.25 ms clearing canonical
storage before foreground/projection work. Source buffers still contain
601,092 forty-byte cells. Source-area/ownership costs warrant further
attribution; neither the failed clearing trial nor a speculative sparse
representation proves that those costs can safely be removed.
Durable inputs, both trials, matched profiler sources, checks, decoded
native output and owned cleanup are recorded in
`verification/graph-performance-20261109-source-work/receipt.json`.
No browser/desktop/compositor testing, interface/connector change, merge,
deployment or installed-service restart.

Final locked all-target checks/tests passed for both crates:
**762 application tests passed, one ignored; 19 agent-tool tests passed**.
Application tests ran serially, after all performance probes. The native
25% and 112.5% graphics layers were CPU-decoded and inspected; their ANSI
screen transcripts and an independently exercised decoder are archived.
The measured root executable remained byte-identical after uniquely named
private profiler builds. Disposable project/workspace, services/session,
input data, temporary sources and unique diagnostic build outputs are
removed as recorded in the final receipt; normal Cargo caches remain.

## 34. Bounded snapshot cell-vector reuse (2026-11-10)

Ratatui 0.29's `Buffer` derives `Clone`; its default `clone_from` replaces
the cell vector. `Snapshot::update` now reuses an existing vector only
when its capacity already fits the incoming cell count. It copies the
complete rectangle and clones every cell. Otherwise the original optional
buffer clone path remains, including exact-sized allocation on growth,
absence and first capture. The scene buffer is never mutated.

This avoids amortized vector-capacity doubling. A snapshot may retain its
largest captured vector after shrink until its optional buffer is cleared
or the snapshot is discarded. Heap-backed graphemes still require their
ordinary clones; no blanket zero-allocation claim is made. There are no
extra workers, ownership transfers, independent cache generations or new
limits. Other snapshot fields and cache matching remain unchanged.

An emitted-output regression exercises A→B→A transitions through changed
skip/style/heap-grapheme cells, identical cell contents with changed
rectangle origin/dimensions, shrink/regrow and absent/present buffers.
Every reused result is compared with a fresh rasterizer's native output.
The equal-content rectangle case specifically exposes a missed area copy
that could otherwise produce a stale cache hit on return to A.

A throwaway program linked against the actual compiled Ratatui dependency
isolated clone cost with 601,160 cells (1,582×380), including sparse inline
symbols. Three alternating pairs of 100 warmed updates measured median
per-update time **2.394→1.564 ms**. Original cloning made one cell-vector
allocation/request of 24,046,400 bytes per update; fitting-vector reuse
made none in this inline-symbol fixture. This is primitive attribution,
not application latency or a claim about arbitrary heap-backed graphemes.

Uninstrumented real-backend/native-TUI acceptance used three alternating
pairs per case, forty warmed inputs per process, actual zoom assertions,
250-ms drains and changed-native-raster acknowledgements:

| Case | Baseline median | Reuse median | Baseline p95 | Reuse p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 70.97 ms | 70.01 ms | 108.02 ms | 102.72 ms |
| Fullscreen 75% | 32.64 ms | 31.59 ms | 36.81 ms | 37.62 ms |
| Fullscreen 100% | 24.56 ms | 24.53 ms | 30.68 ms | 30.46 ms |
| Fullscreen 112.5% | 33.70 ms | 33.40 ms | 38.65 ms | 40.13 ms |
| Fullscreen 250% | 32.84 ms | 32.29 ms | 38.19 ms | 35.82 ms |
| Compact 112.5%, 1,000 tasks | 17.14 ms | 16.61 ms | 20.53 ms | 20.80 ms |
| Horizontal 112.5%, 1,000 tasks | 15.90 ms | 15.92 ms | 21.22 ms | 20.39 ms |
| Compact 112.5%, four tasks | 10.64 ms | 10.58 ms | 13.23 ms | 13.11 ms |

At 25%, median process peak RSS changed **442.0→421.6 MiB**. Other dense
cases increased by roughly 0.2–2.8 MiB, consistent with intentional
retention after shrink. CPU/tails did not improve uniformly: 25% mean CPU
was flat at 68.50 ms/input; compact CPU increased 15.25→16.50 ms, and
75%/112.5%/compact p95 worsened slightly. These are medians of three
per-process statistics on one machine/fixture, not confidence intervals.
CPU uses 10-ms ticks. No terminal decoding/display/input-to-photon timing
is claimed, and earlier cohorts are not interchangeable comparisons.

All **72/72** settled Graph/released-pan/returned-Kanban native SIXEL
comparisons matched bytes exactly. First-loaded Kanban is excluded because
independent observations may race. Task/connection API snapshots remained
unchanged and playback stayed paused. Own builds/tests did not overlap
performance probes; unrelated sessions and the installed app were left
alone. Reproduction sources, primitive/real samples and final verification
are retained in `verification/graph-performance-20261110-snapshots/receipt.json`.

Matched private profiles scope the same UI-thread Rust allocator counter
around `Snapshot::update` in both builds. Last 25 actual Graph paints:

| Diagnostic | 112.5% original | 112.5% reuse | 25% original | 25% reuse |
| --- | ---: | ---: | ---: | ---: |
| Snapshot update | 0.128 ms | 0.088 ms | 2.658 ms | 1.684 ms |
| Allocation/reallocation calls | 1 | 0 | 1 | 0 |
| Requested allocation bytes | 1,227,960 | 0 | 24,043,680 | 0 |
| Captured vector capacity, cells | 30,699 | 38,340 | 601,092 | 601,092 |
| Active captured cells | 30,699 | 30,699 | 601,092 | 601,092 |

Requested bytes are not live/resident memory, and the instrumentation
adds overhead. These single-process profiles are attribution, not the
uninstrumented acceptance. Camera metadata independently confirmed real
panning: 21 distinct X values in each selected baseline/candidate sample,
−25…−5 at 112.5% and −26…−6 at 25%; Y stayed fixed. Source-cell counts
equaled the reported source rectangle width×height in every selected frame.

The end condition remains unproven. The final 25% profile still spends
8.95 ms clearing canonical storage and captures 601,092 forty-byte cells.
One unimplemented hypothesis is to compute exact occupied source-row
spans once, share them with projection, then clear only those spans after
projection. Any trial must include unsampled margins, preserve original
canvas coordinates/palette order, bound metadata and retain a correct
resource-failure path. This is not a claimed speedup or a new algorithm
in this change. Do not repeat the rejected parallel-clear trial in §32.

Both crates passed final locked all-target checks/tests: **763 application
tests passed, one ignored; 19 agent-tool tests passed**. The final suite
includes the strengthened identical-content/different-area transition.
A fresh release rebuild remained byte-identical to the measured candidate.
Native 25%/112.5% graphics layers were CPU-decoded and inspected after
tests; the standalone archived decoder was exercised and pixel-matched.
Final artifact hashes and owned project/workspace, services/session,
temporary-source/data and unique diagnostic-build cleanup are recorded
in the receipt. No browser/desktop/compositor test, interface/connector
change, merge, deployment or installed-service restart.

## 35. Shared exact source rows and post-projection clearing (2026-11-10)

The retained trial implements §34's bounded source-row hypothesis, not a
new layout/projection algorithm. Minified groups with at least 32×1024²
source pixels compute exact first/last occupied columns once per row.
Fractional whole-source trimming and per-output-row column bounds read
those immutable rows; sampling, original coordinates, AA, crop, geometry,
palette first-use/commit order and the existing worker policy are unchanged.

After projection, every occupied source span is cleared, including rows
and columns outside the physical viewport's sampling footprint. Canonical
storage keeps its already-allocated initialized high-water length, with
the entire initialized slice zero between groups/frames. Each new Canvas
borrows only its exact active prefix; growth initializes only new cells.
This retains no additional canonical allocation or content-cache epoch.
Noneligible groups, metadata-budget rejection and allocation failure use
the original source scans plus a full active-prefix clear after projection.

The reusable row payload is eight bytes per row, capped at 1 MiB. It is
independent of the existing 2/4 MiB projection scratch cap: at most 5 MiB
optional payload at the large-viewport tier, excluding existing worker
stacks, vector/control overhead and allocator bookkeeping. There are no
additional workers. Dense canonical storage itself is not made sparse.

The original scalar oracle now also exercises shared rows across palette
saturation, density, clipping, source origins/offsets and scan-block edges.
Two new regressions defend unsampled-margin clearing, transparent sources,
metadata rejection and persistent initialized storage through shrink/grow.
The latter compares emitted native output with a fresh rasterizer across
25%, 100%, 62.5%, 112.5% and 25% again. All 65 targeted renderer/four-way
contract tests passed.

Uninstrumented real-backend/native-TUI acceptance used three alternating
pairs per case, forty warmed inputs per process, actual zoom assertions,
250-ms drains and changed-native-raster acknowledgements:

| Case | Baseline median | Shared rows median | Baseline p95 | Shared rows p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 71.09 ms | 66.75 ms | 99.66 ms | 94.19 ms |
| Fullscreen 37.5% | 46.28 ms | 46.22 ms | 58.70 ms | 59.00 ms |
| Fullscreen 50% | 39.95 ms | 40.02 ms | 48.69 ms | 47.58 ms |
| Fullscreen 75% | 31.61 ms | 31.57 ms | 37.60 ms | 36.21 ms |
| Fullscreen 100% | 25.01 ms | 25.32 ms | 29.80 ms | 30.28 ms |
| Fullscreen 112.5% | 33.51 ms | 33.34 ms | 40.31 ms | 39.20 ms |
| Fullscreen 250% | 31.65 ms | 31.44 ms | 37.67 ms | 38.28 ms |
| Compact 112.5%, 1,000 tasks | 16.65 ms | 17.06 ms | 20.64 ms | 20.89 ms |
| Horizontal 112.5%, 1,000 tasks | 16.13 ms | 16.09 ms | 22.36 ms | 21.17 ms |
| Compact 112.5%, four tasks | 10.40 ms | 10.40 ms | 13.21 ms | 13.02 ms |

At 25%, mean process CPU changed 69.00→53.25 ms/input (−22.8%); at 37.5%,
45.00→37.75 ms (−16.1%). Metadata is disabled at the measured 50% source
size, where CPU stayed 35.00 ms. This is not a universal wall/tail gain:
37.5% latency was flat and its p95 slightly worse; 100% and compact medians
also worsened. Values are medians of three per-process statistics, not
confidence intervals. CPU uses 10-ms ticks; terminal decoding/display and
input-to-photon latency are excluded. No builds/tests overlapped probes.

All **90/90** settled Graph/released-pan/returned-Kanban SIXEL comparisons
matched bytes exactly. First-loaded Kanban remains excluded because of
independent-observation races. Task/connection API snapshots were unchanged
for dense and small fixtures and playback stayed paused. Nine matched
profiler and three source-observer settled comparisons also matched bytes.

Matched private profiles selected the last 25 actual Graph paints:

| Diagnostic | 25% original | 25% shared rows | 37.5% original | 37.5% shared rows |
| --- | ---: | ---: | ---: | ---: |
| Canonical prepare | 8.988 ms | <0.001 ms | 3.949 ms | <0.001 ms |
| Row metadata | — | 9.433 ms | — | 5.339 ms |
| Projection | 5.387 ms | 1.274 ms | 3.318 ms | 1.476 ms |
| Post-projection clearing | — | 0.222 ms | — | 0.164 ms |
| Column-bound scopes, summed worker wall | 14.061 ms | 0.092 ms | 7.116 ms | 0.100 ms |
| Cleared pixels, all groups | 110,593,080 | 3,873,235 | 50,934,240 | 3,496,222 |
| Active metadata rows | 0 | 7,080 | 0 | 4,760 |
| Retained row capacity, bytes | 0 | 56,640 | 0 | 38,080 |

Worker-wall sums are neither additive wall time nor process CPU. Profiles
are single-process attribution, not production acceptance. At 50%, metadata
remained absent and both versions cleared 29,630,520 pixels; the ordinary
clear moved from prepare (2.254 ms) to after projection (1.791 ms).
Every selected baseline/candidate sample had 21 distinct real camera-X
states, so these were not repeated no-op frames.

A separately gated diagnostic compared complete indexed source images
exactly using row boundaries plus all enclosed pixels, not hashes. On all
25 selected 25% transitions the indexed image changed, although recorded
source geometry/final normalized Canvas clip and emitted palette definitions
at strength 18 were identical. The latter two observations are not complete
per-primitive/cache keys and do not establish byte-identical canonical
reuse. This diagnostic alone does not prove every indexed-pixel difference
affects the final projection. The observer was excluded from timing builds.

The end condition remains unproven: exact metadata scanning alone still
costs 9.433 ms at 25%. Tracking conservative write spans at primitive/row
boundaries might avoid the full-source read, but is unimplemented and must
cover every glyph/shape/direct-write path, unsampled margins and resource
fallback before any speedup can be claimed. Do not substitute unsafe pan
reuse or repeat §32's rejected parallel-clear experiment.

Sources, matched diagnostics, actual samples, verification and owned
cleanup are retained in `verification/graph-performance-20261110-source-rows/receipt.json`.
No browser/desktop/compositor test, interface/connector change, merge,
deployment or installed-service restart.

Both crates passed final locked all-target checks/tests: **765 application
tests passed, one ignored; 19 agent-tool tests passed**. Application tests
ran serially after all probes. A fresh release rebuild remained byte-identical
to the measured candidate after uniquely named private diagnostic builds.
Native 25%/112.5% graphics layers were CPU-decoded and inspected; separate
ANSI screen transcripts are archived. The portable archived decoder was
executed and pixel-matched. Owned project/workspace, services/session,
temporary source/data and unique diagnostic-build cleanup are recorded
in the final receipt; normal dependency/build caches remain.

## 36. Bounded write spans instead of full-source scans (2026-11-10)

The retained trial removes §35's full-source metadata scan. All canonical
destination stores funnel through `Canvas::pixel` and `Canvas::stamp`;
glyph, AA shape, legacy halo and tab/control painters use those sinks.
An optional bounded row slice records each accepted physical pixel or
replicated span there. `SourceRow` now belongs to the shared Canvas module;
every existing Canvas literal explicitly supplies tracking or `None`.
The similarly named workflow Canvas is a different type and is unchanged.

Bounds conservatively include every write, including zero overwrites.
They need not shrink when ink is erased: extra transparent samples resolve
to no ink and do not allocate palette colors. Projection still samples
the original dense source and commits in its original order; cleanup
clears all recorded spans, including unsampled margins. Coordinates,
geometry, AA, clipping and the canonical zero-between-groups invariant
are unchanged. This is not a sparse raster or a canonical-content cache.

Tracking is still limited to minified groups with at least 32×1024² source
pixels. The existing eight-byte row payload/1 MiB cap, 2/4 MiB projection
scratch and worker/stack ceilings are unchanged. Row allocation happens
before painting; rejection keeps the original projection scans and full
active-prefix clearing. Row initialization is O(height), not a source-pixel
scan. The old exact-row builder remains only as a differential-test oracle.

Two existing regressions were strengthened rather than padded with new
tests. Unsampled-margin coverage now paints through both shared sinks at
densities 1/2/3, exercises clipping, halo replication, zero overwrite/full
transparency and budget rejection, and compares output/palette order with
the independent scalar oracle before exposing old margins in a new frame.
The emitted-output shrink/regrow test forces tracking on its small buffers
and compares every frame with a fresh resource-rejected fallback renderer.
Scoped test-only policy overrides restore their previous values.
All **76** targeted graphics/renderer/four-way tests passed.

Uninstrumented real-backend/native-TUI acceptance used three alternating
pairs per case and forty warmed pan inputs per process. Actual zoom
assertions, 250-ms drains and changed-native-raster acknowledgements remain:

| Case | Exact-row median | Tracked median | Exact-row p95 | Tracked p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 67.82 ms | 57.26 ms | 99.40 ms | 64.59 ms |
| Fullscreen 37.5% | 46.36 ms | 41.28 ms | 54.97 ms | 54.55 ms |
| Fullscreen 50% | 39.23 ms | 39.15 ms | 45.61 ms | 46.40 ms |
| Fullscreen 75% | 31.35 ms | 31.60 ms | 39.64 ms | 36.38 ms |
| Fullscreen 100% | 24.67 ms | 25.07 ms | 29.82 ms | 31.83 ms |
| Fullscreen 112.5% | 33.38 ms | 33.57 ms | 40.76 ms | 40.25 ms |
| Fullscreen 250% | 31.42 ms | 32.19 ms | 37.16 ms | 37.86 ms |
| Compact 112.5%, 1,000 tasks | 16.99 ms | 17.13 ms | 21.98 ms | 22.04 ms |
| Horizontal 112.5%, 1,000 tasks | 16.20 ms | 16.79 ms | 20.40 ms | 20.48 ms |
| Compact 112.5%, four tasks | 10.20 ms | 10.30 ms | 14.33 ms | 13.62 ms |

At 25%, median latency fell 15.6% and mean process CPU changed
53.00→43.25 ms/input (−18.4%). At 37.5%, CPU changed 37.75→32.00 ms
(−15.2%). The inactive tier is not uniformly faster: 100% CPU changed
17.00→17.25 ms, 112.5% 38.25→39.00 ms, compact 16.25→17.25 ms and
horizontal 13.00→13.50 ms. The sub-millisecond median regressions and worse
100% p95 are real observations, not a claimed universal improvement.
Values are medians of three per-process statistics, not confidence
intervals. CPU uses 10-ms ticks. These timings exclude terminal decoding,
display and input-to-photon latency; no builds/tests overlapped probes.

All **90/90** settled production Graph/released-pan/returned-Kanban SIXEL
comparisons matched bytes exactly. Nine matched-profiler comparisons and
six earlier pilot comparisons also matched. First-loaded Kanban remains
excluded because of independent-observation races. Task/connection API
snapshots remained unchanged for both fixtures and playback stayed paused.

Matched private profiles selected the last 25 actual Graph paints:

| Diagnostic | 25% scan | 25% tracked | 37.5% scan | 37.5% tracked |
| --- | ---: | ---: | ---: | ---: |
| All source painting | 13.784 ms | 14.620 ms | 9.613 ms | 10.211 ms |
| Row scan / row initialization | 9.366 ms | 0.002 ms | 5.337 ms | 0.001 ms |
| Projection | 1.187 ms | 1.171 ms | 1.478 ms | 1.410 ms |
| Post-projection clearing | 0.223 ms | 0.224 ms | 0.160 ms | 0.179 ms |
| Cleared pixels, all groups | 3,873,235 | 3,873,235 | 3,496,222 | 3,496,222 |
| Active metadata payload | 56,640 B | 56,640 B | 38,080 B | 38,080 B |

Tracking adds measured paint cost rather than being free. At 112.5%,
metadata stayed absent; source painting changed 8.341→8.537 ms while
projection changed 4.066→3.916 ms. Every selected baseline/candidate
sample contained 21 distinct camera-X values. These aggregate scopes
have no per-pixel tracing; single-process attribution is not production
acceptance and should not be added across overlapping scopes.

The end condition remains unproven. The worst measured median is still
57.26 ms, and tracked 25% source painting still costs 14.620 ms in the
matched profile. Remaining source-buffer preparation/capture and painting
need attribution rather than assuming stable canonical bytes; §35's
stability diagnostic did not establish a reusable canonical-content key.
Sources, actual measurements, final checks and owned cleanup are retained
in `verification/graph-performance-20261110-write-spans/receipt.json`.
No browser/desktop/compositor test, interface/connector change, merge,
deployment or installed-service restart.

Both crates passed final locked all-target checks/tests: **765 application
tests passed, one ignored; 19 agent-tool tests passed**. Application tests
ran serially after all probes. The fresh release remained byte-identical
to the measured candidate after uniquely named private profiler builds.
Peak process RSS at 25% changed 421.92→422.94 MiB; this is not a memory
reduction. Native 25%/112.5% graphics layers were CPU-decoded and inspected,
and the portable archived decoder was executed and pixel-matched; ANSI
labels remain in separate screen transcripts. Final source/artifact hashes
and owned project/workspace, service/session, temporary-root and unique
diagnostic-output cleanup are recorded in the receipt. Normal Cargo caches
and unrelated/live resources remain untouched.

## 37. Distance-bounded opaque and empty row runs (2026-11-10)

The retained painter advances conservative horizontal runs instead of
re-evaluating every center deep inside or outside a signed-distance shape.
This is not §27's shape-specific rounded-core contract: it uses the same
distance function and AA fast-path classification for cards, segments and
arrowheads, without adding solid-core arguments to every shape.

All current production distances are horizontally 1-Lipschitz: rounded
rectangle distance; continuous capsule shaft/cap distance; point-to-segment
distance including degenerate segments; and maxima of axis-aligned arrow
inequalities with horizontal slope at most one (the side slope is 0.45).
The existing AA margin already relies on per-axis Lipschitz bounds.

For an opaque center, let `T = (-distance - margin) × density`.
When `T ≥ 2`, advancing `floor(T)` centers (clamped to the row remainder)
leaves the last skipped center at least one physical pixel inside the
original opaque fast path. For an empty center use
`T = (distance - margin) × density`; the analogous lower bound stays one
pixel outside the AA band. This does not assume monotonicity across a row.
Thin cores/gaps advance one pixel and avoid conversion/clamping work.
Boundary pixels retain every original 4×4 tap, blend memo and palette order.
Bulk stores replace only original raw-ink stores or identical-ink no-ops;
empty runs leave prior pixels untouched.

The shared `Canvas::span` sink clips physical coordinates and records
accepted row bounds once per range. It participates in the same bounded
metadata, unsampled-margin clearing and zero-between-groups lifecycle as
pixel/stamp stores. There are no new allocations, workers, cache keys,
projection changes or resource ceilings.

A new coverage regression compares with the independent sixteen-tap
oracle using a continuous triangular-wave distance that reverses inside
opaque/empty runs. Density 1/2/3, phases immediately on either side of
integer step thresholds, clipping, varied backdrops and saturated palettes
defend overstepping and palette-order changes. The existing unsampled-margin
test now exercises bulk zero overwrites and rejects out-of-clip spans
without changing pixels, then exposes all former margins in a later frame.
The targeted graphics/renderer/four-way suite passed 77 tests.

Reset alternatives were investigated first but not changed in production.
A throwaway executable linked the actual compiled Ratatui dependency,
dirtying every 79th cell in a 601,092-cell buffer before each sample.
Three alternating batches of 150 warmed samples measured original reset
at 0.758 ms, `content.fill(Cell::EMPTY)` at 1.247 ms, and whole-cell empty
assignment at 0.535 ms. Inline and heap-backed grapheme/style/skip cases
matched complete buffers. This is primitive attribution, not application
latency; the small reset opportunity was not mixed into the painter trial.
Raw native filenames retain an initial `reset-` experiment prefix, but
their recorded candidate hash identifies the distance-run implementation.

Uninstrumented real-backend/native-TUI acceptance used three alternating
pairs per case, forty warmed inputs per process, actual zoom assertions,
250-ms drains and changed-native-raster acknowledgements:

| Case | Scalar-center median | Row-run median | Scalar-center p95 | Row-run p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 58.10 ms | 56.81 ms | 63.42 ms | 62.39 ms |
| Fullscreen 37.5% | 41.39 ms | 40.18 ms | 53.48 ms | 50.91 ms |
| Fullscreen 50% | 39.23 ms | 38.00 ms | 43.49 ms | 46.05 ms |
| Fullscreen 75% | 31.11 ms | 30.89 ms | 38.79 ms | 38.05 ms |
| Fullscreen 100% | 25.63 ms | 25.34 ms | 31.25 ms | 30.26 ms |
| Fullscreen 112.5% | 33.63 ms | 32.20 ms | 39.10 ms | 37.27 ms |
| Fullscreen 250% | 32.00 ms | 30.97 ms | 37.35 ms | 35.11 ms |
| Compact 112.5%, 1,000 tasks | 17.25 ms | 15.92 ms | 21.60 ms | 19.72 ms |
| Horizontal 112.5%, 1,000 tasks | 16.34 ms | 15.66 ms | 20.75 ms | 20.77 ms |
| Compact 112.5%, four tasks | 10.73 ms | 10.55 ms | 13.48 ms | 14.70 ms |

All dense medians improved in this cohort, but CPU/tails did not uniformly
improve. Mean CPU changed 43.00→41.50 ms at 25%, 39.25→37.25 ms at 112.5%
and 17.25→16.00 ms in the compact dense case; 75% worsened
28.75→29.75 ms and horizontal worsened 13.25→13.75 ms. The worse 50% and
four-task p95 remain observations, not hidden exclusions. Values are
medians of three per-process statistics, not confidence intervals; CPU
uses 10-ms ticks. Terminal decoding/display/input-to-photon are excluded.
No builds/tests overlapped probes.

All **90/90** settled production Graph/released-pan/returned-Kanban SIXEL
comparisons matched bytes exactly; nine matched-profiler and six pilot
comparisons also matched. First-loaded Kanban remains excluded for its
independent-observation race. Both fixtures retained exact task/connection
API snapshots and paused playback.

Matched private profiles selected the last 25 actual Graph paints:

| Diagnostic | 25% scalar | 25% runs | 37.5% scalar | 37.5% runs | 112.5% scalar | 112.5% runs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Source painting | 15.352 ms | 13.847 ms | 10.497 ms | 9.675 ms | 8.624 ms | 7.100 ms |
| Projection | 1.177 ms | 1.203 ms | 1.508 ms | 1.490 ms | 4.012 ms | 4.263 ms |
| Source-buffer resize/reset | 2.314 ms | 2.339 ms | 0.944 ms | 0.937 ms | 0.106 ms | 0.106 ms |

Every selected baseline/candidate sample contained 21 distinct camera-X
values. Single-process aggregate-stage attribution has no per-pixel tracing;
overlapping scopes must not be added or substituted for production samples.
The unchanged projection's mixed timings reinforce that these are noisy
observations, not isolated guarantees for each sub-millisecond delta.

The end condition remains unproven: 25% still has a 56.81-ms median and
13.847-ms source-paint diagnostic; source-buffer preparation/capture also
remains measurable. No complete canonical reuse key has been established.
Sources, mathematical premise, primitive and native samples, final checks
and owned cleanup are retained in
`verification/graph-performance-20261110-distance-runs/receipt.json`.
No browser/desktop/compositor test, interface/connector change, merge,
deployment or installed-service restart.

Both crates passed final locked all-target checks/tests: **766 application
tests passed, one ignored; 19 agent-tool tests passed**. Application tests
ran serially after all measurement probes. A late strengthening of the
test-only rejected-span assertion changed the fresh executable's full-file
hash. The discrepancy was investigated rather than called byte-identical:
only non-loaded `.strtab` and GNU build-ID note contents differed. Entry
point, program headers, all allocated sections except build ID, and every
PT_LOAD byte after masking that note matched the measured executable
exactly. The portable ELF verifier was executed and its hashes archived.
The fresh executable then completed real 25%/112.5% native smoke runs;
all six settled comparisons matched the measured candidate's output.

Fresh native graphics were CPU-decoded and inspected; the portable decoder
was executed and pixel-matched. Ordinary ANSI labels remain in separate
screen transcripts. Both executable identities, source/artifact hashes
and owned project/workspace, service/session, temporary-root, primitive
benchmark and unique profiler-output cleanup are recorded in the receipt.
Normal caches and unrelated/live resources remain untouched.

## 38. Rejected whole-cell reset and final handoff (2026-11-10)

The final trial isolated §37's remaining reset hypothesis: after the same
source-buffer resize, replace `raster.reset()` with a loop assigning each
cell `ratatui::buffer::Cell::EMPTY`. The public empty-state semantics
preserve area, styles, skip flags and heap-grapheme cleanup; no geometry,
cache key, allocation policy or worker ceiling changed.

The primitive result was not treated as an application gain. Real-backend
native acceptance used three alternating pairs per case, forty warmed
inputs per process, actual zoom assertions, 250-ms drains and changed
native-raster acknowledgements:

| Case | Library-reset median | Whole-cell median | Library-reset p95 | Whole-cell p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 57.70 ms | 58.31 ms | 72.18 ms | 76.16 ms |
| Fullscreen 37.5% | 41.59 ms | 41.07 ms | 59.32 ms | 56.48 ms |
| Fullscreen 50% | 38.93 ms | 40.13 ms | 56.28 ms | 56.32 ms |
| Fullscreen 75% | 31.66 ms | 30.52 ms | 46.67 ms | 49.41 ms |
| Fullscreen 100% | 24.04 ms | 23.90 ms | 42.79 ms | 39.06 ms |
| Fullscreen 112.5% | 31.13 ms | 31.11 ms | 51.46 ms | 49.09 ms |
| Fullscreen 250% | 29.37 ms | 29.35 ms | 48.37 ms | 49.41 ms |
| Compact 112.5%, 1,000 tasks | 15.78 ms | 15.77 ms | 22.44 ms | 21.56 ms |
| Horizontal 112.5%, 1,000 tasks | 15.89 ms | 15.58 ms | 22.09 ms | 21.04 ms |
| Compact 112.5%, four tasks | 11.39 ms | 11.37 ms | 13.83 ms | 14.57 ms |

Dense mean CPU was lower or flat in all nine cases, including
44.25→42.50 ms/input at 25%, 30.75→29.50 ms at 75% and
39.25→38.75 ms at 112.5%. Four-task CPU worsened 9.25→9.75 ms.
These are medians of three per-process statistics, not confidence
intervals; CPU ticks are 10 ms. No builds/tests overlapped these probes.
Terminal decoding/display and input-to-photon timing remain excluded.

Matched last-25-Graph-paint diagnostics did not substantiate the expected
large-source benefit:

| Diagnostic | 25% library | 25% whole cell | 37.5% library | 37.5% whole cell | 112.5% library | 112.5% whole cell |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Source resize/reset | 2.263 ms | 2.217 ms | 0.946 ms | 0.815 ms | 0.109 ms | 0.091 ms |
| Terminal draw | 12.566 ms | 12.828 ms | 8.886 ms | 9.050 ms | 6.347 ms | 5.691 ms |
| Source painting, unchanged | 14.953 ms | 14.980 ms | 10.332 ms | 10.604 ms | 7.444 ms | 8.092 ms |

Every selected sample had 21 distinct camera-X values. These are noisy
single-process aggregate scopes, not additive production timings. At the
most expensive scale, reset saved only 0.046 ms while median/p95 worsened;
50% median and four-task p95 also worsened. Lower aggregate CPU alone does
not justify overriding the clearer library operation. **The trial was
rejected and `raster.reset()` restored; no reset optimization is retained.**

Original settled native comparisons were **88/90 byte-identical**, not
90/90. Both differences occurred in one 100% pair's released Graph and
returned Kanban: CPU decoding localized each RGB difference to the same
5×5-pixel header usage pie, with identical alpha and no graph-region
difference. The original captures and failures are retained, not suppressed.
`UsageWindow::elapsed_fraction(now)` and the header's rounded-percent icon
show the independent input: candidate capture times were in the weekly
14% bucket; baseline final/returned captures were in 15%. Reduced motion
does not freeze quota time. No production clock or usage policy was changed.

A new unmodified full-100% pair recorded real usage API state before and
after each process. All four observations stayed in 15%, and all three
settled native captures matched exactly. All nine small-control and nine
matched-profiler comparisons matched bytes. Thus the two original
clock-input mismatches remain explicitly incomparable; the repeat does
not rewrite them into a fabricated 90/90 result.

The final production renderer remains the retained iteration-9 candidate:
indexed route planning, retained browser zoom layout, bounded projection
scaling, exact blend/coverage fast paths, deferred blank text, snapshot
storage reuse, conservative source-write spans and distance-bounded row
runs. Earlier paired results are separate cohorts and must not be added
or multiplied into an unmeasured cumulative speedup.

The end condition “little room for improvement” remains **unproven**.
This trial failed to justify another low-risk change, but that is not
proof that the remaining source painting/preparation/capture can no longer
improve. Do not silently weaken that condition or deploy the candidate.
The separately owned graph merge task retains merge/deployment authority.
Raw trial inputs, CPU/tail tradeoffs, clock-difference diagnosis, restored
source and final verification/cleanup are recorded in
`verification/graph-performance-20261110-final-reset-trial/receipt.json`.

Final restored-source locked all-target checks/tests passed for both
crates: **766 application tests passed, one ignored; 19 agent-tool tests
passed**. The release rebuild was full-file byte-identical to the retained
iteration-9 executable (`43d3c2640e93269e001a344bd283f39342e3222f7bb360e9666420390658be32`);
the source View file also matched its pre-trial capture exactly.
Fresh 25%/112.5% native smoke runs against that identical baseline matched
all six settled captures. Final task/connection state stayed unchanged
and playback paused. CPU-decoded native layers were inspected; the portable
decoder was executed and matched every RGB and alpha channel, with ordinary
ANSI labels retained separately. Owned project/workspace, services/session,
temporary sources/data/binaries and unique diagnostic build outputs are
removed as recorded in the receipt; normal caches, installed services,
connector repair and unrelated/live sessions remain untouched.

## 39. Row-local native text access (2026-11-10)

The new managed run resumes §38's retained candidate; the older recovery
note's `.local`/`/tmp` paths were already removed. Its archived receipt and
sources, not a fresh implementation, establish the baseline. All six
tracked graph-source hashes matched §38, and the starting release TUI
matched its recorded SHA-256 exactly.

Fresh private aggregate scopes separated remaining source work. At 25%,
three matched process profiles measured medians of 6.301 ms for Graph
routes, 3.722 ms for text and 2.134 ms for foreground cards. Projection was
1.200 ms. Increasing projection workers/scratch is not justified by this
attribution; source work remains larger.

`paint_text` now borrows each row of the existing Ratatui cell vector once
and addresses both run-start and run-continuation cells relative to the
buffer's X origin. Ratatui's two-coordinate indexing includes containment
and row-offset work; hoisting the row selection avoids repeating it for
each of 601,092 cells in the minified fixture. It introduces no allocation,
cache, worker, resource limit, text/style change or alternate rendering path.
Shaping, padding, hidden/skip handling, icons, palette lookup order and
clipping are unchanged. The existing bidi/padding/decorations contract now
also compares exact pixels and emitted palette definitions after translating
the buffer to a nonzero origin and to coordinates near `u16::MAX`.

Private paired builds carried identical aggregate scopes, with no per-cell
or per-pixel logging. Three alternating pairs per scale selected the last
25 actual Graph paints; every selection contained 21 distinct camera-X
values:

| Text diagnostic | Coordinate access | Row-local access |
| --- | ---: | ---: |
| Fullscreen 25% | 3.701 ms | 2.501 ms |
| Fullscreen 37.5% | 1.841 ms | 1.285 ms |
| Fullscreen 112.5% | 0.553 ms | 0.516 ms |

The initial production-versus-profiler cohort and the paired private trial
each matched all 27 settled native comparisons. Instrumentation overhead
and unrelated stages were noisy, including worse private 112.5% latency;
these profiles are attribution, not production acceptance.

Uninstrumented root-build acceptance used an isolated real backend,
1,000 tasks/999 connections/3,942 options, three alternating pairs per case
and forty warmed inputs per process. The separate compact control had four
tasks. Each input followed a 250-ms drain and required a changed synchronized
native raster; zoom assertions checked the actual rendered label:

| Case | Baseline median | Row-local median | Baseline p95 | Row-local p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 54.10 ms | 52.54 ms | 60.72 ms | 57.75 ms |
| Fullscreen 37.5% | 38.41 ms | 39.21 ms | 48.94 ms | 47.96 ms |
| Fullscreen 50% | 38.29 ms | 36.41 ms | 42.69 ms | 41.51 ms |
| Fullscreen 75% | 30.95 ms | 31.20 ms | 36.55 ms | 36.55 ms |
| Fullscreen 100% | 24.91 ms | 25.06 ms | 29.45 ms | 30.41 ms |
| Fullscreen 112.5% | 31.47 ms | 32.20 ms | 38.05 ms | 37.70 ms |
| Fullscreen 250% | 30.38 ms | 30.31 ms | 35.89 ms | 36.18 ms |
| Compact 112.5%, 1,000 tasks | 16.42 ms | 16.45 ms | 20.75 ms | 20.05 ms |
| Horizontal 112.5%, 1,000 tasks | 15.79 ms | 15.80 ms | 20.63 ms | 19.64 ms |
| Compact 112.5%, four tasks | 10.93 ms | 10.94 ms | 13.63 ms | 13.77 ms |

Retain the small change for its repeatable text-stage reduction and the
measured 25%/50% benefit, not as a universal latency improvement. The
37.5% and 112.5% medians worsened about 0.8/0.7 ms; the small-control p95
also worsened. CPU was mixed: 25% changed 39.25→39.00 ms/input, 50%
33.75→32.75 ms, 37.5% 29.25→30.25 ms and 112.5% 36.75→36.25 ms.
Peak RSS at 25% changed 422.39→422.52 MiB; this is not a memory reduction.
Statistics are medians of three per-process statistics, not confidence
intervals. CPU ticks are 10 ms. No own builds/tests/decoding overlapped
probes; terminal decoding/display/input-to-photon are excluded.

All **90/90** settled production Graph/released-pan/returned-Kanban SIXEL
comparisons matched bytes exactly. First-loaded Kanban remains excluded
for its independent-observation race. Dense and small fixtures preserved
exact task/connection API snapshots and paused playback. Accepted native
25%/112.5% layers were CPU-decoded and inspected, with ordinary ANSI labels
retained separately.

The end condition remains **unproven**: even this cohort's improved 25%
median is 52.54 ms. The private row-local profile still measures 5.997 ms
of route painting, 2.501 ms of text, 2.295 ms of source resize/reset and
1.686 ms of snapshot capture. These nested scopes must not be added, and
earlier cohorts must not be combined into a claimed cumulative speedup.
Next attribution should separate route attachment/card-candidate search
from route coverage before proposing another spatial index or cache.

Sources, native samples, private profiler sources, final verification and
owned cleanup are retained in
`verification/graph-performance-20261110-row-access-attribution/receipt.json`.
No browser/desktop/compositor testing, interface/connector change, merge,
deployment or installed-service restart.

Final locked all-target checks/tests passed for both crates: **766
application tests passed, one ignored; 19 agent-tool tests passed**.
Application tests ran serially, after all measurement probes. The release
executable remained full-file byte-identical to the measured row-local
candidate (`fbcbe525cdb53d6b34215e73182c3dbe155f1e5c329d8b1cfd39a5ea785bfaa1`).
Fresh 25%/112.5% runs of that root executable matched all six settled
captures and again preserved exact task/connection state and paused playback.
The owned project, tasks, connections, workspace and session were removed;
both disposable services stopped and the smoke port closed. Unique private
profiler executables/fingerprints were removed; normal Cargo caches remain.
Reproduction inputs/sources and small native evidence are archived before
removing the temporary runtime root. Connector repair and unrelated/live
resources remain untouched.

## 40. Bounded exact axis-segment sample masks (2026-11-10)

This records the initial densities-1/2 trial. Section 41 extends admission
to density 3 after a separate sample-membership argument and acceptance run.

The preceding investigation is retained in
`verification/graph-performance-20261110-attachment-coverage/receipt.json`.
Attachment search measured only 0.037 ms of 5.927 ms of dense 25% route
painting, so no attachment index was added. Coverage diagnostics instead
found 13,552 segment calls with eight normalized endpoint geometries and
99,636 sixteen-tap AA evaluations per median frame. Repetition alone was
not treated as a valid cache key or a measured speedup.

`GraphRaster` now retains FIFO sample-count masks for the fixed-radius
0.9-pixel axis strokes. Admission requires nondegenerate axis-aligned,
finite half-grid endpoints, coordinate magnitudes at most 134,217,728
(the existing `MAX_SOURCE_PIXELS` bound), and raster density exactly 1 or 2.
Keys contain both ordered endpoints relative to the integer minimum origin,
in half-pixel units, plus density. Physical endpoint geometry already
includes cell metrics. At these binary densities every tap and endpoint
coordinate is exactly representable far inside f64's precision range;
integer translation preserves the distance inputs and membership decisions.
Density 3, irregular endpoints, diagonals, degenerate segments and rejected
admission retain scalar sampling.

Only the sixteen-tap count is reused. Center-distance decisions, strict
exact-fill eligibility, distance-bounded row runs, opaque raw-ink stores,
blending/memo lookup, clipping, palette first-use order and source-row
metadata/clearing remain original. In particular, an AA count of sixteen
is not substituted for the separate opaque fast path. Masks are constructed
for the complete unclipped local rectangle; a first clipped use cannot
poison later coverage. Colors, terminal palettes and backdrop state are
never cached. Checkbox/disclosure strokes retain their existing scalar path.

Retained mask capacities total at most **64 KiB**, with at most **32**
entries. Entry-vector capacity is additional (1,792 bytes in this build).
One fallibly allocated construction mask up to another 64 KiB may coexist
with old entries until FIFO eviction; these are logical capacity bounds,
not process RSS or allocator-residency guarantees. Metadata reservation and
mask construction precede eviction, and rejected/failed admission does not
mutate output or palette. No worker or projection/source budget changed.

The independent sixteen-tap connector oracle now compares scalar, cold
cached and warm cached output. New regressions compare every sample across
integer translations, reversal and near-limit coordinates at densities
1/2, plus complete composition/palette definitions through cache eviction,
clipping, saturation, changed colors, density 3, irregular/diagonal geometry
and oversized-mask rejection. The targeted raster suite passed **68 tests**.

Uninstrumented real-backend/native-TUI acceptance used the same disposable
1,000-task/999-connection/3,942-option fixture, three alternating pairs per
case and forty warmed inputs per process. Each input followed a 250-ms drain
and required a changed synchronized native raster; actual zoom labels were
asserted. The separate compact control contained four tasks:

| Case | Scalar median | Mask median | Scalar p95 | Mask p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 52.80 ms | 50.41 ms | 56.64 ms | 53.06 ms |
| Fullscreen 37.5% | 37.73 ms | 36.23 ms | 40.67 ms | 39.96 ms |
| Fullscreen 50% | 37.04 ms | 35.41 ms | 38.81 ms | 37.70 ms |
| Fullscreen 75% | 30.30 ms | 28.96 ms | 31.82 ms | 32.43 ms |
| Fullscreen 100% | 24.09 ms | 22.94 ms | 25.72 ms | 24.70 ms |
| Fullscreen 112.5% | 30.87 ms | 29.53 ms | 32.75 ms | 32.22 ms |
| Fullscreen 250% | 29.43 ms | 29.66 ms | 33.75 ms | 32.58 ms |
| Compact 112.5%, 1,000 tasks | 16.10 ms | 15.43 ms | 18.30 ms | 17.59 ms |
| Horizontal 112.5%, 1,000 tasks | 15.76 ms | 15.47 ms | 16.94 ms | 17.08 ms |
| Compact 112.5%, four tasks | 10.27 ms | 10.19 ms | 11.09 ms | 11.07 ms |

Retain this measured local improvement, not a universal latency claim:
75% and horizontal p95 worsened; density-3 median worsened slightly while
continuing to use scalar sampling. Dense mean CPU fell 39.00→36.00 ms/input
at 25%, 32.25→30.25 ms at 50% and 35.25→33.75 ms at 112.5%; density 3
changed 36.50→36.75 ms and the small control 8.25→8.50 ms. CPU ticks are
10 ms. Statistics are medians of three process statistics, not confidence
intervals; no own builds/tests/decoding overlapped the timing probes.
Terminal decoding/display/input-to-photon and cumulative cross-cohort
speedups are not claimed. Peak RSS differences are not a memory reduction.

All **90/90** settled production Graph/released-pan/returned-Kanban SIXEL
comparisons matched exact bytes. First-loaded Kanban remains excluded for
its independent-observation race; both fixtures preserved exact task/
connection API state and paused playback.

A separate private observer selected the last 25 actual Graph paints per
scale, each with 21 camera-X values:

| Diagnostic | 25% | 112.5% | 250% |
| --- | ---: | ---: | ---: |
| Mask lookups/frame | 13,552 | 3,092 | 1,540 |
| Warm hits/frame | 13,552 | 3,092 | 0 |
| Warm builds/frame | 0 | 0 | 0 |
| Retained payload capacity | 369 B | 1,309 B | 369 B |
| Entries | 8 | 16 | 8 |
| Entry-vector capacity | 1,792 B | 1,792 B | 1,792 B |
| Route scope | 3.479 ms | 1.457 ms | 3.386 ms |

The density-3 run retains its earlier density-1 masks but admits no density-3
masks. Per-lookup atomic instrumentation affects these single-process
diagnostic times; they are not matched baseline gains or production
acceptance. All **9/9** profiler/production native comparisons matched.

The end condition remains **unproven**: the measured 25% median is still
50.41 ms, and density-3 coverage remains entirely scalar. Nonbinary sampling
would require a separately proved membership/key admission rule, not simply
removing the density guard; source/view preparation also remains measurable.
Raw samples, complete profiler sources, retained source identities, final
verification and owned cleanup are recorded in
`verification/graph-performance-20261110-segment-masks/receipt.json`.
No browser/desktop/compositor testing, interface/connector change, merge,
deployment or installed-service restart.

Final locked all-target checks/tests passed for both crates: **768
application tests passed, one ignored; 19 agent-tool tests passed**.
Application tests ran serially after the probes. A late strengthening of
the test-only eviction trace now forces the byte budget as well as the
entry-count limit. Its final rebuild changed the executable's full-file
hash, so byte identity is not claimed: only non-loaded `.strtab` and the
GNU build-ID note differed. Entry point, program headers and all allocated
sections except that note matched; the executed portable verifier confirmed
every PT_LOAD byte identical after masking the build ID.

The measured executable is
`36d8ea805e29c203ed404a8a2f742f05614c5e4b0b83d6e7ade2673f6d8b9d8f`;
the retained rebuild is
`bc9ca59300d7f635c70f563d2af800885c9a9739a35ed6d7b28458cecade059b`.
Fresh 25%/112.5% runs of the rebuild matched all six settled captures;
the six earlier final-smoke comparisons remain separately recorded.
Exact task/connection state and paused playback survived both stages.
Fresh native layers were CPU-decoded and inspected, with ANSI labels
retained separately. Owned project/tasks/connections/workspace/session,
services and unique diagnostic outputs were removed and the smoke port
closed. Reproduction evidence is archived before removing the temporary
runtime root; normal caches, connector repair and unrelated/live resources
remain untouched.

## 41. Proved density-three sample membership reuse (2026-11-10)

The mask key, sample builder, coordinate limit, FIFO and allocation limits
from §40 remain unchanged. Admission now includes density 3 for the same
finite half-grid, nondegenerate axis strokes of fixed radius 0.9. Irregular,
diagonal, degenerate, oversized and allocation-rejected cases remain scalar.
Only sample membership/counts are reused; center-distance/opaque decisions
continue to run at the current coordinates exactly as before.

Density-three floating-point coordinates are not assumed bit-identical
under translation. An ideal tap is `(8*x + 2*sx + 1)/24`; subtracting a
half-grid endpoint leaves odd integer components `N/24`, `M/24`.
Cap membership is exactly `100*(N*N+M*M) <= 81*576`. The squared threshold
in grid units is 466.56, separated from every integer squared radius.
A conservative cap-distance gap is
`min(0.9-sqrt(466)/24, sqrt(467)/24-0.9) = 0.000424282707...`.
Straight-edge membership has a minimum 0.025 gap; endpoint-plane comparisons
have a minimum 1/24 gap.

Within the unchanged endpoint bound ±134,217,728, tap numerators are exact
binary fractions below 2^29. Division by three contributes at most 2^-26
coordinate error, with endpoint subtraction bounded by another 2^-25.
The executable argument checks a deliberately larger 2^-20 envelope,
including ample near-threshold norm/radius rounding allowance, against
the membership gap. No idealized coordinates or integer-distance shortcut
replace the production sixteen-tap calculation.

The executed Rust proof checked **9,216** independently perturbed near-cap
cases and **11,498,112** actual tap cases across **2,219** integer shifts,
all endpoint half-grid phases, exponent transitions and exact endpoint
limits whose pixel footprints cross ±2^27. Actual cap/straight decisions
matched the exact integer oracle; the largest observed coordinate error
was `9.9341075366e-9`, versus the conservative `9.5367431641e-7` envelope.
The initial pre-boundary-strengthening observation remains archived too.
The permanent cache-translation regression now covers density 3, all four
endpoint phase combinations, reversal and exact admitted boundaries.
The independent connector/composition/resource-fallback contracts passed.

Uninstrumented real-backend/native-TUI acceptance retained every previous
dense/control case and added maximum 300% zoom: three alternating pairs per
case, forty warmed pans per process, the same 1,000 tasks/999 connections/
3,942 options and separate four-task control. Actual zoom labels were
asserted; pans followed a 250-ms drain and required changed synchronized
native raster output:

| Case | Densities-1/2 median | Extended median | Densities-1/2 p95 | Extended p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 50.22 ms | 50.50 ms | 54.43 ms | 54.88 ms |
| Fullscreen 37.5% | 36.37 ms | 36.24 ms | 39.23 ms | 39.06 ms |
| Fullscreen 50% | 35.39 ms | 35.43 ms | 36.82 ms | 36.95 ms |
| Fullscreen 75% | 28.79 ms | 28.64 ms | 31.29 ms | 30.61 ms |
| Fullscreen 100% | 23.07 ms | 22.98 ms | 24.46 ms | 24.34 ms |
| Fullscreen 112.5% | 29.79 ms | 29.71 ms | 31.56 ms | 32.02 ms |
| Fullscreen 250% | 29.59 ms | 27.85 ms | 32.51 ms | 29.68 ms |
| Fullscreen 300% | 23.58 ms | 22.05 ms | 25.72 ms | 23.88 ms |
| Compact 112.5%, 1,000 tasks | 15.46 ms | 15.41 ms | 17.50 ms | 17.24 ms |
| Horizontal 112.5%, 1,000 tasks | 15.32 ms | 15.25 ms | 17.45 ms | 16.94 ms |
| Compact 112.5%, four tasks | 10.15 ms | 10.20 ms | 11.02 ms | 11.12 ms |

Retain the density-3 extension for its high-zoom benefit. Other medians
were nearly flat, not uniformly improved: 25% worsened 0.28 ms, and the
112.5%/small-control p95 also worsened. Mean CPU changed 36.75→35.75 ms/input
at 250% and 16.75→16.00 ms at 300%; the 50% control changed 29.75→30.25 ms.
CPU ticks are 10 ms. These are medians of three process statistics, not
confidence intervals, and RSS differences are not a memory-reduction claim.
No own builds/tests/decoding overlapped probes. Terminal display/decoding/
input-to-photon and cumulative cross-cohort speedups remain excluded.

All **99/99** settled production Graph/released-pan/returned-Kanban SIXEL
comparisons matched exact bytes. First-loaded Kanban remains excluded for
its independent-observation race. Both fixtures preserved exact task and
connection API snapshots and paused playback.

A separate private observer selected the last 25 actual Graph paints per
scale, each with 21 camera-X values. Warm hits were **1,540/1,540** at 250%
and **1,301/1,301** at 300%, with zero warm builds. Both retained 16 entries,
2,875 payload-capacity bytes and 1,792 entry-vector bytes, including masks
primed at density 1. Limits remain 32 entries/64 KiB payload plus metadata
and one construction mask of at most 64 KiB; no new workers or budgets.
All **12/12** profiler/production native comparisons matched bytes.

The observer's absolute scopes are attribution, not matched speedups:
250% route painting measured 1.504 ms and 300% 1.224 ms. At the still-costly
25% case, terminal draw measured 11.371 ms, including 2.215 ms of source
resize/reset, while the broader graphics-finish scope measured 26.637 ms.
These nested medians must not be added or treated as pure view CPU time.
The end condition remains **unproven**: the 25% production median is still
50.50 ms. Next attribution should split terminal/view preparation from
raster computation and protocol/output costs, rather than blindly adding
workers or repeating rejected reset/parallel-clear/attachment-index trials.

Raw proof sources/results, complete native inputs/samples, retained source
identity, final checks and owned cleanup are recorded in
`verification/graph-performance-20261110-density-three/receipt.json`.
No browser/desktop/compositor testing, interface/connector change, merge,
deployment or installed-service restart.

Final locked all-target checks/tests passed for both crates: **768
application tests passed, one ignored; 19 agent-tool tests passed**.
Application tests ran serially after the probes. The final release rebuild
was full-file byte-identical to the measured candidate
(`e14b9dcb1aabda9f91353f871abf1b1d5ca825938c68f10d0f3351ba741be1e2`).
Fresh 25%/112.5%/250%/300% runs matched all **12/12** settled captures and
again preserved exact task/connection state and paused playback. The final
250%/300% layers were CPU-decoded and inspected; ANSI labels are separate.
Owned project/tasks/connections/workspace/session, services and unique
diagnostic/proof binaries were removed, and the smoke port closed.
Reproduction evidence is archived before removing the temporary runtime
root; normal caches, connector repair and unrelated/live resources remain
untouched.

## 42. Frame attribution and borrowed record descriptors (2026-11-10)

### Scope and attribution

Continue from the density-three candidate without changing its geometry,
sample masks, palette, clipping or memory/worker limits. Split terminal
draw, DAG preparation, raster computation, encoding and output before
choosing another optimization.

The initial private observer used three alternating baseline/observer
process pairs per scale. Nested wall-clock scopes and Linux
`CLOCK_THREAD_CPUTIME_ID` separate UI-thread work from output blocking.
UI-thread CPU excludes projection and refresh workers. These initial
absolute scopes are attribution, not production speedups:

| Mean wall time | 25% | 112.5% | 300% |
| --- | ---: | ---: | ---: |
| Task-degree validation | 1.585 ms | 1.721 ms | 1.669 ms |
| Implicit FIFO continuations | 0.096 ms | 0.100 ms | 0.087 ms |
| Authored routes, including validation | 4.791 ms | 1.988 ms | 1.764 ms |
| Source buffer resize/reset | 2.304 ms | 0.110 ms | 0.018 ms |
| Raster render, including encoding | 19.899 ms | 14.826 ms | 9.371 ms |
| SIXEL encoder | 3.759 ms | 2.639 ms | 2.526 ms |
| Encoded-body write | 7.143 ms | 1.385 ms | 0.558 ms |

The 25% body write used only 0.392 ms of UI-thread CPU. Do not treat its
wall time as raster computation or add nested scopes together. FIFO
continuation rebuilding is not a useful target at approximately 0.1 ms.
All 27/27 initial observer/production settled native captures matched.

### Rejected repeated-source metadata

A bounded one-byte-per-authored-edge flag recorded source/connection-ID
repetition. Reuse required repetition in both the cached and current
immutable sequences; targets and option IDs were still compared per edge.
The private observer measured 3,942 retained flag bytes and 5,886 skipped
source comparisons across two warm validations per frame.

Despite those skips, degree validation remained approximately
1.60/1.73/1.68 ms at 25%/112.5%/300%: effectively unchanged. Early
end-to-end results were small/mixed and their latency metric was later
superseded by the probe correction below. Remove the metadata rather than
retain extra state and a new cache invariant without an intrinsic win.
The deliberate private unsafe-reuse mutant failed observable rendering
after ownership crossed a connection-record boundary; that proof and
trial sources remain in the evidence, not the production code or suite.

### Retained record-local borrowing

`State::edge_specs` now resolves configuration, source and connection ID
once per nonempty record, then emits its options using those borrowed
fields. Empty records remain lazy; disabled saved records, pinned-source
overrides, pinned ordering and the final effective preview are unchanged.
Targets and option IDs remain per-option, and the complete existing
authored-key validator remains intact.

There is no new allocation, persistent cache/metadata, worker, budget,
default, coercion or serialized interface. The rejected flag storage and
its production test expansion were removed. A temporary differential
oracle compared the actual iterator with a scalar enumeration for 4,096
combinations, checking 15,360 emitted edges across empty/malformed records,
enabled values, pinned overrides and preview states. It passed and is
archived rather than added to the permanent suite.

### Corrected measurement boundary

The old probe started its clock before a full prior-payload regex scan
and ended after ANSI/SIXEL bookkeeping. After an unchanged background
frame, it repeatedly rescanned that same payload while waiting for the
pan frame. This could amplify PTY backpressure and multi-frame tails.
Legacy examples recorded about 20–21 ms of body-write wall time with
approximately 0.4 ms of UI CPU; corrected examples recorded approximately
7.3 ms. These are diagnostic observations, not an application speedup.

The final `raw-frame-receipt-v2` probe:

- starts immediately before the input `os.write`;
- timestamps a complete synchronized frame and samples child CPU before
  ANSI/SIXEL bookkeeping;
- updates a raster generation only once per completed frame;
- selects the first subsequently changed complete raster frame;
- retains frame ordinals and input/receipt/return timestamps.

Parent bookkeeping can still induce PTY backpressure. No terminal display,
image decoding or input-to-photon claim is made. Historical elapsed-return
tables are not directly comparable with the corrected receipt metric.
This iteration's early legacy timing tables are superseded, not silently
pooled into final acceptance.

### Corrected production acceptance

Use 1,000 disposable paused tasks, 999 connections and 3,942 options; the
small control has four tasks and three connections. Three alternating
baseline/hoist process pairs per case run 40 warm changed-raster pans
after 250 ms drains: 36 processes total. Fullscreen is 426×108 cells,
horizontal 240×80 and the small control 160×60, all at 9×20 pixels/cell.
Statistics below are medians of three process statistics, not confidence
intervals:

| Case | Baseline median | Hoisted median | Baseline p95 | Hoisted p95 |
| --- | ---: | ---: | ---: | ---: |
| Fullscreen 25% | 39.54 ms | 38.87 ms | 43.25 ms | 43.13 ms |
| Fullscreen 100% | 15.95 ms | 15.36 ms | 18.18 ms | 18.75 ms |
| Fullscreen 112.5% | 22.07 ms | 22.00 ms | 23.86 ms | 23.67 ms |
| Fullscreen 300% | 15.41 ms | 14.99 ms | 16.61 ms | 16.08 ms |
| Horizontal 112.5% | 11.03 ms | 10.76 ms | 12.88 ms | 12.59 ms |
| Compact 112.5%, four tasks | 6.72 ms | 6.68 ms | 7.55 ms | 7.56 ms |

Retain the modest large-graph benefit without claiming uniform tail
improvement: 100% p95 worsened 0.58 ms, and the small control is nearly
flat. Mean process CPU changed 36.25→35.50 ms/input at 25%, 15.75→14.75 ms
at 100% and 15.25→14.75 ms at 300%; CPU ticks are 10 ms. RSS variation is
not a memory-reduction claim. No own builds, tests or decoding overlapped
the timing cohorts.

All 54/54 settled Graph/released-pan/returned-Kanban SIXEL comparisons
matched exact bytes. First-loaded Kanban remains excluded for its
independent-observation race. Both fixtures preserved exact task and
connection API snapshots and paused playback.

### Matched attribution and remaining room

A separate matched private pair per scale used the same corrected probe
and event instrumentation. Every one of 240 selected warm frames consumed
input and changed camera; the camera sequences matched between variants.
Stage attribution selected exactly the last 25 pan-caused frames per
process rather than unrelated redraws. Mean UI-thread degree-validation
CPU changed 1.550→1.338 ms at 25%, 1.632→1.423 ms at 112.5% and
1.681→1.466 ms at 300%. Authored-route CPU changed
4.616→4.549 / 1.928→1.695 / 1.846→1.551 ms respectively. These private
scopes are attribution, not production speedup estimates. All 18/18
observer/production native comparisons matched.

The end condition remains **unproven**. Corrected 25% examples still took
62.28/61.47 ms when two presentations crossed one pan input. The first
frame processed five responses and no input, reused the unchanged raster
(zero route-mask lookups), and spent about 11 ms preparing the view plus
7 ms retransmitting the body. The following frame consumed the pan and
changed camera. This is not evidence that refreshes can safely be
suppressed: terminal erasure, visible response state and hit-geometry
ordering must remain correct.

Next investigation should target response-driven presentation/input
ordering and repeated source-buffer/view work, not blindly add workers
or repeat the rejected metadata/reset/attachment-index trials. Encoding
and minified canonical-buffer scans also remain material. Recheck
world-route cache admission on workloads larger than this 1,000-task
fixture before claiming general scalability.

### Final verification and scope

Locked all-target checks/tests passed for both crates: 768 application
tests passed with one ignored; 19 agent-tool tests passed. The temporary
oracle passed again after the production checks. The final release is
full-file byte-identical to the measured candidate:
`80c748abd9fd3402f7d71bbdf2322adc0b1c7446e1f4e40e684b6c07f5d35b03`.
Fresh final 25%/100%/112.5%/300% runs matched all 12/12 settled captures
and preserved task/connection state and paused playback. Final 25% and
112.5% layers were CPU-decoded and inspected; ANSI labels are separate.

Raw inputs, legacy/corrected probe identities, trial sources, samples,
native captures, checks, retained source identity and owned cleanup are
recorded in
`verification/graph-performance-20261110-record-descriptors/receipt.json`.
No browser/desktop/compositor testing, interface/connector change,
installed-service restart, merge or deployment.

## 43. Lazy capture of original route colors (2026-11-10)

### Decision and color ownership

Investigation first checked the response-driven redraw/input boundary from
§42. Active graph drags clamp against the last rendered geometry bounds.
Moving input ahead of response/layout presentation without proving that
geometry invariant would risk stale hit/pan bounds. No scheduling,
refresh suppression or active-drag policy change was made.

The retained change removes the full source-viewport scan in
`connection::State::draw_arrows`. `RoutePaint` instead examines a cell's
original vertical foreground on its first actual authored-route write.
`Some(color)` retains the original/first vertical owner; `None` records
that a cell was visited with no original vertical owner. Without that
marker, two authored corners can synthesize `┤`, which a later crossing
would incorrectly recapture as an original FIFO-colored junction.
Capture of original glyphs remains DAG-only and restricted to the
original global viewport, even with independent column viewports.
Route order, scene emission, emphasis, hit regions and deferred emblems
are unchanged. The map remains transient; no persistent metadata,
workers, resource budgets, interfaces or compatibility paths were added.

A permanent behavioral regression checks the synthesized-junction
ownership transition, with blank/original-vertical cells and native/
character modes at a nonzero buffer origin. A temporary original-eager-
scan oracle checked **179,712 exact outcomes**: 13 original glyphs,
all 12³ incoming three-write sequences, DAG/non-DAG, native/character,
and inside/outside the original global clip. It compares the complete
Buffer, ordered arrow hits and deferred emblems; it does not claim to
inspect private Scene cells. Native byte comparisons below exercise
the actual raster output.

### Matched attribution and resource tradeoff

One private process pair per scale used shared event/stage hooks and the
corrected raw-frame-receipt-v2 probe. All 240 warm pan-selected frames
consumed input and changed camera, and camera sequences matched.
Attribution selects exactly the last 25 pan-caused frames per process.
Mean UI-thread CPU, milliseconds:

| Zoom | Original scan / paint initialization | Authored routes, including initialization |
| --- | ---: | ---: |
| 25% | 1.6864 → 0.0012 | 4.5045 → 2.6067 |
| 112.5% | 0.0945 → 0.0011 | 1.7006 → 1.8193 |
| 300% | 0.0185 → 0.0010 | 1.5934 → 1.5561 |

These overlapping diagnostic scopes are not additive production timings.
Candidate-only counting of `None` entries adds diagnostic work inside
authored-route timing; neither production executable contains hooks.
At 25%, mean map entries increased 467→954, capacity 896→1,792, and
capacity-times-tuple-size lower bounds 7,168→14,336 bytes. The candidate
included 743 `None` entries. Corresponding tuple-payload lower bounds
were 1,792→3,584 bytes at 112.5% and 896→1,792 at 300%.
These exclude bucket slack, control bytes and allocator overhead; they
are not whole-map/RSS measurements. No process-memory reduction is claimed.
All **9/9** contemporaneous private baseline/candidate native comparisons
matched, with observed before/after quota inputs stable in each pair.

### Uninstrumented production acceptance

The isolated, paused fixture has 1,000 tasks, 999 connections and 3,942
options. Three alternating pairs per case ran the actual CPU-only
PTY/SIXEL program with 40 warm pans per process. Fullscreen is 426×108
cells at 9×20 pixels; horizontal and four-task controls use 240×80 and
160×60. The corrected probe timestamps raw synchronized-frame receipt
before terminal parsing, rather than charging parser work to latency.
Values are medians of three per-process medians / nearest-rank p95s:

| Case | Median ms | p95 ms | Mean child CPU per pan ms |
| --- | ---: | ---: | ---: |
| Fullscreen 25% | 38.65 → 36.78 | 41.33 → 51.88 | 36.00 → 33.75 |
| Fullscreen 100% | 15.49 → 15.40 | 19.46 → 16.61 | 14.75 → 14.75 |
| Fullscreen 112.5% | 21.96 → 21.98 | 24.16 → 24.24 | 34.00 → 33.50 |
| Fullscreen 300% | 14.97 → 15.20 | 16.17 → 16.32 | 14.25 → 15.00 |
| Horizontal 112.5% | 10.81 → 10.81 | 12.15 → 12.22 | 12.25 → 12.25 |
| Four-task 112.5% | 6.63 → 6.70 | 7.40 → 7.45 | 8.75 → 8.25 |

A separate second 25% cohort repeated three alternating pairs with the
same 40-pan protocol. Median improved **38.85→37.04 ms** and mean child
CPU **35.50→33.50 ms**, but p95 again worsened **42.70→52.02 ms**.
The first cohort had 5/120 baseline versus 8/120 candidate multiple-frame
inputs; the repeat had 4/120 versus 9/120. The respective maximum observed
latencies improved 62.53→58.83 and 60.95→58.30 ms, but that does not cancel
the p95 regressions. No samples were removed. Both cohorts, their
single/multiple-frame distributions and phase-sensitive tails remain
separate in the evidence. The repeat matched **9/9** settled captures.

Retain this as removal of viewport-sized work with reproducible median/
CPU improvement, **not** a uniform smoothness or tail-latency win.
Response-driven presentation/input ordering remains unresolved. These
cohorts must not be added to earlier iterations as a cumulative speedup.

The baseline is an uninstrumented isolated rebuild of §42's retained
sources, not an assertion that its full-file hash equals the earlier
root executable. The original binary was overwritten by the candidate
build before the attempted baseline copy. The rebuilt baseline's early
25% Graph/released Graph/returned Kanban matched all three archived
captures from the preceding original release. Binary identities and
the exact retained source inputs are archived.

### Live input differences and final verification

The original production cohort was **51/54**, not 54/54, byte-identical.
CPU decoding localized all three differences to the live quota header:
two horizontal captures changed only 9/8 pixels as elapsed quota progress
crossed 18%→19%; one initial 112.5% capture changed a 23×14-pixel region
as reported usage changed 9%→10% and shifted the right-aligned pie.
Before/after real API observations and exact pixel bounds are retained.
No clock, usage policy, transport input, pixel mask or production behavior
was changed to force fidelity. New contemporaneous pairs with observed
stable visible quota inputs matched **6/6**; the original three
different-input captures remain explicitly incomparable, not rewritten
into passes. Dense and small task/connection snapshots remained exact
and playback remained paused.

Locked all-target checks/tests passed for both crates: **769 application
tests passed, one ignored; 19 agent-tool tests passed**. The temporary
oracle passed again. The final checked release is full-file identical
to the measured candidate:
`c12fdab523d68b819d99f9bedbdf3af120945cce90412c01ef4d131cda00c56c`.
Fresh 25%/100%/112.5%/300% baseline/final-release pairs, with observed
stable quota inputs, matched **12/12** settled native captures and
preserved task/connection state and paused playback. Final 25%/112.5%
native layers were CPU-decoded and inspected; ANSI zoom labels were
checked separately.

The end condition “little room for improvement” remains **unproven**.
Matched candidate UI-thread means still include 8.35 ms in `view.draw`,
2.23 ms resetting the source buffer and 19.13 ms in `raster.render`
at 25%; these nested scopes are not additive. The material remaining
render cost and repeated two-frame input tails prohibit a ceiling claim.
Do not repeat the rejected global reset/metadata/attachment-index trials
without a different hypothesis or bypass geometry ordering blindly.

Raw inputs, original mismatches, live quota observations, both production
cohorts, matched traces, temporary oracle, retained source identities,
checks and owned cleanup are recorded in
`verification/graph-performance-20261110-lazy-vertical-colors/receipt.json`.
The disposable project/workspace/runtime and uniquely named probe build
outputs are removed. No browser/desktop/compositor testing, interface/
connector change, installed-service restart, merge or deployment.

## 44. Direct decimal emission in SIXEL bodies (2026-11-10)

### Decision and exact-output proof

The retained change is local to `graphics::SixelEncoder`. Color selectors
(`#color`) and run lengths (`!length`) append unsigned ASCII decimal
digits directly into the existing output vector instead of entering
general formatting dispatch. The scratch array is sized for `usize`:
20 bytes here, with no new dependency, persistent cache, worker or
resource-budget change. The old `write!` path also avoided heap allocation;
this is a formatting-dispatch reduction, not an allocation-removal claim.
Sparse-column collection, zero/flat masks, RLE threshold, palette order,
partial-band handling, separators and terminator are unchanged.
Both canonical Graph and legacy connector surfaces use this encoder.

Temporary differential proofs passed:

- **1,000,063** numeric cases against standard formatting: every value
  0–1,000,000, decimal-power boundaries and `usize::MAX` boundaries,
  including append-to-existing-output behavior.
- **5,785** complete encoder bodies against the original implementation:
  empty/full/partial bands, zero and changing palettes, sparse/dense/flat
  fills, run thresholds, shrink/regrow reuse, color selectors through
  256, decimal-width boundaries, width 65,540 and a 1,000,001-column
  flat-fill case.

The existing full-band/tail/reuse wire-contract test passed on the root
source. No permanent test-only formatting API or duplicate implementation
was added to the production tree; proof sources are archived.

### Matched private attribution

Initial split profiling found roughly equal sparse-plane collection and
plane/RLE emission costs. A matched baseline/candidate pair at each scale
then used identical per-band collection/emission timers. All 240 warm
pan frames consumed input and changed camera, with matched camera
sequences. Attribution uses the last 25 pan-caused frames per process
(150 measured frames), not unrelated response redraws.
Mean UI-thread CPU, milliseconds:

| Zoom | Sparse-plane collection | Plane/RLE emission | Total encoder |
| --- | ---: | ---: | ---: |
| 25% | 1.9672 → 2.0915 | 2.0716 → 1.0912 | 4.4299 → 3.5849 |
| 112.5% | 2.0613 → 2.0401 | 0.9324 → 0.6699 | 3.3869 → 3.1063 |
| 300% | 2.1715 → 2.1649 | 0.7596 → 0.5770 | 3.3241 → 3.1364 |

Per-band timers add overhead to both builds; these are diagnostic scopes,
not production speedup estimates, and must not be compared directly with
earlier unsplit encoder timings. Existing route-map diagnostics are also
identical in both private builds. All **9/9** contemporaneous private
native comparisons matched, with observed stable quota inputs.

### Uninstrumented production acceptance

The original pre-edit root release was copied **before** building the
candidate. Its full-file SHA-256 is
`c12fdab523d68b819d99f9bedbdf3af120945cce90412c01ef4d131cda00c56c`;
this baseline does not require an isolated rebuild or renamed binary.
The fixture and corrected raw-frame-receipt-v2 protocol match §43:
paused 1,000 tasks, 999 connections, 3,942 options; 426×108 fullscreen,
240×80 horizontal and 160×60 four-task control, at 9×20 cell pixels.
Three alternating uninstrumented pairs per case use 40 warm pans each.
No builds, tests or decoding overlap timing cohorts.
Values are medians of three per-process medians / nearest-rank p95s:

| Case | Median ms | p95 ms | Mean child CPU per pan ms |
| --- | ---: | ---: | ---: |
| Fullscreen 25% | 36.65 → 35.93 | 53.94 → 52.46 | 33.50 → 32.75 |
| Fullscreen 100% | 15.39 → 15.24 | 19.40 → 16.49 | 15.00 → 14.75 |
| Fullscreen 112.5% | 21.85 → 21.70 | 24.44 → 23.73 | 34.25 → 33.50 |
| Fullscreen 300% | 14.99 → 14.94 | 16.72 → 16.49 | 14.00 → 14.50 |
| Horizontal 112.5% | 10.80 → 10.74 | 12.11 → 12.25 | 12.25 → 11.75 |
| Four-task 112.5% | 6.68 → 6.56 | 7.35 → 7.18 | 8.50 → 8.00 |

Retain the small measured latency improvement and simpler bounded
hot-path emission, not a uniform tail/CPU win: horizontal p95 worsened
and 300% child CPU increased. RSS observations do not justify a
process-memory claim. No samples were discarded or pooled with earlier
iterations as a cumulative speedup. The raw receipt is measured before
parent terminal parsing, but parent bookkeeping can still create PTY
backpressure; this is not display/input-to-photon latency.

All **54/54** settled native payload comparisons matched exactly.
Live quota observations are preserved without freezing clocks, changing
policy, masking pixels or filtering captures. Dense and small API
task/connection snapshots remained exact, and playback stayed paused.

### Final verification, scope and remaining room

Locked all-target checks/tests passed for both crates: **769 application
tests passed with one ignored; 19 agent-tool tests passed**. Both
temporary oracles passed again. The final checked release is full-file
identical to the measured candidate:
`c2029a8c6c35bbcb78bb29d9f6c18bac67564d1b1ed820bb8935abb56df52cba`.
Fresh 25%/100%/112.5%/300% baseline/final-release pairs matched **12/12**
native captures with observed stable quota inputs and unchanged paused
task/connection state. CPU-decoded final 25%/112.5% native layers were
inspected; the ANSI 113% fractional-zoom label was checked separately.

The end condition “little room for improvement” remains **unproven**.
At 25%, the matched candidate observer still measured 3.47 ms of route
rasterization, 4.70 ms of front boxes/text and 1.72 ms of scene snapshots;
view preparation was 8.36 ms, including 2.26 ms of source-buffer reset.
These nested diagnostic scopes are not additive or a proven floor.
The approximately 52-ms p95 and response/input presentation ordering
also remain material. Preserve last-rendered geometry invariants;
do not blindly suppress refreshes or repeat rejected global reset/
metadata/attachment-index trials.

Raw original/candidate identities, split traces, unchanged-protocol
samples, complete native captures, numeric/encoder proofs, source
identities, checks and owned cleanup are recorded in
`verification/graph-performance-20261110-sixel-decimal/receipt.json`.
Disposable project/workspace/session/runtime files and uniquely named
probe build outputs are removed. No browser/desktop/compositor testing,
interface/schema/adapter/connector change, shared-runtime restart,
installed-service restart, merge or deployment.

## 45. Agent-lane Graph pan and connection planning

The native renderer fills tinted lane backgrounds one clipped scanline at a time.
Camera-only frames reuse route anchors and static obstacles for the same validated
layout; frames with deletion ghosts rebuild them. FIFO links emit directly to
the painter and hit geometry. The browser planner skips obstacle construction
when all edges are FIFO links or portal pairs, and reuses its initial routes
when the workspace does not need to shift.

Two counterbalanced release-binary pairs shared one paused disposable project:
24 cards, three owner lanes, one saved connection across the middle lane.
At 1260×900, each run used six warmups and 40 measured pan events. Median time
from input to completed SIXEL output went from 6.75 to 4.36 ms; p95 went from
7.10 to 4.71 ms. All 80 paired frames matched byte for byte. This measures
drained PTY output, not terminal presentation. In a separate native PTY check,
dragging the destination beside the source replaced the two divider portals
with one continuous arrow without editing the saved connection.

## 46. Fullscreen Graph panning with tinted agent lanes

Enlarging the terminal from 1917×1080 to 3834×2160 quadruples its pixel area
without changing the graph. With three agent lanes visible, an unmodified
fullscreen pan emitted a median 223 kB graph image versus 87 kB at quarter
size. Release instruction sampling identified SIXEL encoding as the hottest
named function. Skipping transparent tiles alone was counterproductive on
this fixture: lane interiors are mostly *opaque*, even where they look empty.

The encoder now represents solid 8×6 tiles as single color runs and coalesces
them with neighboring runs before emission. Large, sparse integer-scale layers
use occupied row bounds for projection and clearing. Apart from the single
full-width rail, header palette fitting, backdrop resolution and emission visit
only the tab strip's occupied horizontal extent.

Two counterbalanced release pairs, 24 paused tasks, three owners and one saved
cross-lane connection. Each process got six warmup pans. Times are input to
completed SIXEL output at a drained private PTY; they exclude terminal decode
and presentation. Median / p95 milliseconds:

| Viewport and zoom | Before | After | Matched graph frames |
| --- | ---: | ---: | ---: |
| 1917×1080, 100% | 6.93 / 8.59 | 5.88 / 6.54 | 80/80 |
| 3834×2160, 100% | 18.26 / 20.16 | 15.26 / 18.22 | 80/80 |
| 3834×2160, one zoom step in | 31.06 / 33.33 | 27.84 / 30.34 | 60/60 |

All paired graph packets matched byte for byte. This reduces producer CPU
time, not bytes on the wire or pixels the terminal must paint.

## 47. Fullscreen pan: 10 ms target

The Experimental dashboard could use 16 logical CPUs (8 physical cores) with
no service CPU quota. Raising the service limit was not the fix. Large SIXEL
frames are now divided on six-row band boundaries; the caller and up to seven
helpers encode independent chunks, which are joined in their original order.
Frame area and available CPU count limit participation. Small frames, strided
damage packets and single-CPU execution keep their serial paths.

World and chrome painters emit uniform scanlines and filter runs rather than
recomputing every pixel. Magnified sources track occupied rows. Stationary tab
colors are fitted to the *current* palette, and only pure pan frames omit the
snapshot copy; the next ordinary render cannot reuse stale geometry or ink.

Same private paused three-lane, 24-card fixture as §46. Two counterbalanced
release pairs per case, six warmups per process. Times run from mouse input
to the end of the synchronized SIXEL frame at a drained PTY.

| Viewport / drag | Before median / p95 (ms) | After median / p95 (ms) | After ≤10 ms |
| --- | ---: | ---: | ---: |
| Fullscreen 3834×2160, 100% | 14.93 / 16.20 | 9.02 / 10.56 | 116/128 |
| Fullscreen 100%, varied positions | 14.71 / 16.24 | 9.12 / 9.94 | 93/96 |
| Fullscreen 112.5% | 27.00 / 28.45 | 15.83 / 17.16 | 0/96 |
| Quarter-size 1917×1080, 100% | 5.69 / 6.20 | 3.34 / 3.57 | 64/64 |

All 384 paired graph packets were byte-identical; separate pan reversal,
release, rotation, zoom and view-switch checks matched too. With both
binaries restricted to one CPU, all 20 paired packets also matched.
Fractional zoom still pays for area filtering and ordered palette allocation.
There is no hard 10 ms deadline, change of rendering quality or measurement
of terminal decode/compositor latency.

## 48. Fullscreen pan: fractional filtering and SIXEL band reuse

At 112.5% zoom the area filter and palette mixer dominated in-process samples.
The projector now prepares edge weights per axis, checks eight-column groups
inside mixed 32-column blocks, and writes uniform runs as spans. Saturated
palette lookups may reuse a nearest-color index across frames only when the
ordered candidate colors (including glow and index) still match. The grid
rounds horizontal positions once per batch and writes crosses by scanline.

The SIXEL encoder retains its band workers and scratch buffers. The render
thread encodes one stripe; helpers borrow the frame through shared ownership
without copying pixels. Solid tiles bypass individual column-mask assembly.
None of these paths changes palette precision, packet order, or input cadence.

Paired release executables from §47 and §48, same disposable three-lane
scene, alternating order. CPU-only PTY measurements include draining the
complete frame, not terminal decoding or compositor presentation.

| Viewport / drag | Previous median / p95 (ms) | New median / p95 (ms) | New ≤10 ms |
|---|---:|---:|---:|
| 3834×2160, 100%, repeated positions | 9.15 / 10.41 | 8.75 / 10.22 | 176/192 |
| 3834×2160, 100%, varied positions | 9.04 / 10.10 | 8.77 / 10.33 | 177/192 |
| 3834×2160, 112.5% | 15.56 / 17.77 | 14.49 / 15.81 | 0/192 |
| 1917×1080, 100% | 3.34 / 3.69 | 3.51 / 4.33 | 96/96 |

All 672 paired graph packets matched byte for byte, as did nine transition
packets and twenty fullscreen pans restricted to one CPU. The clearest gain
is fractional zoom; it still exceeds 10 ms. The varied-path p95 and the
quarter-size timings did not improve in this run.

### Task-label resolution experiment (not shipped)

Graph task outlines and glyphs share a source pixel grid. To test the cost
of glyph detail independently, the trial rasterized glyphs at half the
width and height and enlarged each sample to a 2×2 block. Font layout, card
borders, and viewport size stayed fixed.

Same paused 24-card fixture and alternating fullscreen PTY measurement as
above; 192 pans per build per zoom. At 100% the median/p95 changed from
8.51/9.56 ms to 8.32/9.62 ms; at 112.5% from 14.94/17.16 ms to
15.05/16.95 ms. Decoded frames showed visibly blockier letter strokes
without a consistent latency gain. The original glyph renderer was retained.

## 49. Pace sustained fullscreen graph pans

A stream of 120 pointer reports per second could produce nearly 120 complete
SIXEL frames per second, even when successive camera positions were only
one cell apart. For native graph viewports of at least 2,097,152 physical
pixels, schedule consecutive blank-board drag presentations at 60 Hz.
Process every input point (including out-and-back threshold crossings).
Anchor the next presentation to the previous frame's start, not the latest
pointer report, so a continuous stream cannot postpone drawing. The first
motion is immediate. Release and other input barriers flush pending geometry
without waiting for the timer; backend updates still request immediate
presentation. Lane dragging, small graphs and text-only rendering are unpaced
by this policy. Rendering resolution and the full release frame are unchanged.

Paired release binaries against the same private 24-card workspace, run in
old/new/new/old order. Counts include the synchronized release frame and any
graph redraw during settling. MB is decimal. Fast drags sent 162 moves at
120 Hz, then released immediately; the slow control sent 72 moves at 30 Hz.

| Viewport, zoom, pointer rate | Previous frames | Paced frames | Previous MB | Paced MB |
|---|---:|---:|---:|---:|
| 3834×2160, 100%, 120 Hz | 158–163 | 82 | 36.40–37.55 | 18.89 |
| 3834×2160, 112.5%, 120 Hz | 99–104 | 83–84 | 26.68–28.03 | 22.37–22.64 |
| 1917×1080, 100%, 120 Hz | 163 | 163 | 14.62 | 14.62 |
| 3834×2160, 100%, 30 Hz | 73 | 73 | 16.82 | 16.82 |

Final graph packets matched byte for byte in every case, as did nine
separate camera and view-transition checkpoints. The gain is less work
sent to the terminal, not a claim of faster per-frame rasterization or
measured display latency. The CPU-only PTY drained but did not display frames.
