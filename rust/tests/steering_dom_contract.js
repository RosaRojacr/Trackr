// CPU-only focused DOM contract: bun rust/tests/steering_dom_contract.js
// Executes production renderers without browser, package downloads, backend, or writes.
// Layout metrics are a deterministic document-flow surrogate, not visual proof.
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { runInNewContext } = require("node:vm");
const source = readFileSync(join(__dirname, "../static/app.js"), "utf8");
const markup = readFileSync(join(__dirname, "../static/index.html"), "utf8");
const rosterActionMarkup = markup.match(/<div id="roster-actions"[\s\S]*?<\/div>/)[0];
const rosterActionTags = [...rosterActionMarkup.matchAll(/<button\b([^>]*)>([\s\S]*?)<\/button>/g)];
const rosterActionIds = rosterActionTags.map(([, attributes]) => attributes.match(/\bid="([^"]+)"/)[1]);

const visibleText = node => node.hidden ? "" : (node.text || "") + node.children.map(visibleText).join("");
const measuredSteeringOrdinals = [];

class Element {
  constructor(tag) {
    this.tagName = tag.toUpperCase(); this.children = []; this.dataset = {}; this.attributes = {};
    this.nodeType = 1; this.value = "";
    this.style = { setProperty(name, value) { this[name] = value; }, removeProperty(name) { delete this[name]; } };
    this.className = ""; this.listeners = new Map(); this.scrollLeft = this.scrollTop = 0;
    this.classList = {
      contains: name => this.className.split(/\s+/).includes(name),
      add: (...names) => { this.className = [...new Set([...this.className.split(/\s+/).filter(Boolean), ...names])].join(" "); },
      remove: (...names) => { this.className = this.className.split(/\s+/).filter(entry => !names.includes(entry)).join(" "); },
      toggle: (name, force) => {
        const on = force ?? !this.classList.contains(name);
        this.className = this.className.split(/\s+/).filter(entry => entry && entry !== name).join(" ");
        if (on) this.classList.add(name);
        return on;
      },
    };
  }
  get firstChild() {
    if (this.text) return {
      nodeType: 3, textContent: this.text,
      replaceWith: node => { this.text = ""; this.prepend(node); },
    };
    return this.children[0] ?? null;
  }
  get options() { return this._options ?? this.children.filter(node => node.tagName === "OPTION"); }
  set options(value) { this._options = value; }
  get selectedOptions() { return this.options.filter(option => option.selected || option.value === this.value); }
  set textContent(value) { this.children = []; this.text = String(value); }
  get textContent() { return (this.text || "") + this.children.map(child => child.textContent).join(""); }
  set innerHTML(_value) { throw new Error("Unsafe HTML insertion in observed message renderer"); }
  append(...nodes) {
    for (const node of nodes) {
      if (node.nodeType === 11) { this.append(...[...node.children]); continue; }
      node.remove(); node.parentElement = this; this.children.push(node);
    }
  }
  before(node) {
    const parent = this.parentElement, index = parent.children.indexOf(this);
    node.remove(); node.parentElement = parent; parent.children.splice(index, 0, node);
  }
  prepend(...nodes) { for (const node of nodes.toReversed()) { node.remove(); node.parentElement = this; this.children.unshift(node); } }
  replaceChildren(...nodes) { for (const node of this.children) node.parentElement = null; this.children = []; this.text = ""; this.append(...nodes); }
  remove() { if (this.parentElement) this.parentElement.children = this.parentElement.children.filter(node => node !== this); this.parentElement = null; }
  cloneNode(deep) {
    const copy = new Element(this.tagName);
    Object.assign(copy, { className: this.className, text: this.text, hidden: this.hidden });
    Object.assign(copy.attributes, this.attributes); Object.assign(copy.style, this.style);
    if (deep) copy.append(...this.children.map(child => child.cloneNode(true)));
    return copy;
  }
  setPointerCapture(id) { this.capture = id; }
  hasPointerCapture(id) { return this.capture === id; }
  releasePointerCapture(id) { assert.equal(this.capture, id); this.capture = null; }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name === "class") this.className = String(value);
    if (name.startsWith("data-")) this.dataset[name.slice(5).replace(/-(\w)/g, (_, c) => c.toUpperCase())] = String(value);
  }
  getAttribute(name) { return this.attributes[name] ?? null; }
  hasAttribute(name) { return Object.hasOwn(this.attributes, name); }
  addEventListener(name, callback) {
    const previous = this.listeners.get(name);
    this.listeners.set(name, previous ? event => { previous(event); return callback(event); } : callback);
  }
  dispatchEvent(event) {
    event.target ||= this;
    event.currentTarget = this;
    event.stopPropagation = () => { event.cancelBubble = true; };
    event.preventDefault = () => { event.defaultPrevented = true; };
    this.listeners.get(event.type)?.(event);
    if (event.bubbles && !event.cancelBubble) this.parentElement?.dispatchEvent(event);
    return !event.defaultPrevented;
  }
  click() { if (!this.disabled) return this.listeners.get("click")?.({ target: this, preventDefault() {} }); }
  scrollIntoView() {}
  focus() {
    const previous = document.activeElement;
    if (previous === this) return;
    document.activeElement = this;
    previous?.dispatchEvent({ type: "focusout", bubbles: true, relatedTarget: this });
    this.dispatchEvent({ type: "focusin", bubbles: true, relatedTarget: previous });
  }
  contains(node) { return node === this || this.children.some(child => child.contains(node)); }
  matches(selector) {
    if (selector.includes(",")) return selector.split(/,\s*/).some(part => this.matches(part));
    if (selector === 'select[id$="-model"]') return this.tagName === "SELECT" && this.id?.endsWith("-model");
    if (selector === 'select[data-field="model"]') return this.tagName === "SELECT" && this.dataset.field === "model";
    const field = selector.match(/^\[data-field="([^"]+)"\]$/);
    if (selector === "[data-segment]") return this.dataset.segment !== undefined;
    if (selector === "[data-connection-id]") return this.dataset.connectionId !== undefined;
    if (field) return this.dataset.field === field[1];
    if (selector.startsWith(".")) return this.classList.contains(selector.slice(1));
    const typed = selector.match(/^input\[type='([^']+)'\]$/);
    if (typed) return this.tagName === "INPUT" && this.type === typed[1];
    const data = selector.match(/^(\w+)\[data-([\w-]+)\]$/);
    if (data) return this.tagName.toLowerCase() === data[1] && this.dataset[data[2]] !== undefined;
    return this.tagName.toLowerCase() === selector;
  }
  closest(selector) { for (let node = this; node; node = node.parentElement) if (node.matches(selector)) return node; return null; }
  querySelectorAll(selector) {
    const selectors = selector.split(/,\s*/);
    return this.children.flatMap(child => [...(selectors.some(part => child.matches(part)) ? [child] : []), ...child.querySelectorAll(selector)]);
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  get scrollWidth() { return this.hidden ? 0 : visibleText(this).length * 8 + 26; }
  get offsetHeight() {
    if (this.style.height) return parseFloat(this.style.height);
    if (this.dataset.nativeSteering) {
      const text = this.querySelector("strong").textContent;
      measuredSteeringOrdinals.push(this.querySelector(".graph-card-number").textContent);
      // Model wrapping and explicit newlines at the existing heading's available width.
      const columns = Math.max(1, Math.floor((parseFloat(this.style.width) - 110) / 9));
      return Math.max(56, 22 + text.split("\n").reduce((lines, line) => lines + Math.max(1, Math.ceil(line.length / columns)), 0) * 24);
    }
    return 0;
  }
}
const nodes = new Map();
const $ = id => { if (!nodes.has(id)) nodes.set(id, Object.assign(new Element("div"), { id })); return nodes.get(id); };
const panel = new Element("section"); panel.className = "board-panel"; panel.append($("board"));
const document = {
  createElement: tag => new Element(tag), createElementNS: (_ns, tag) => new Element(tag),
  createDocumentFragment: () => Object.assign(new Element("#document-fragment"), { nodeType: 11 }),
  createTextNode: text => Object.assign(new Element("#text"), { nodeType: 3, textContent: text }),
  body: new Element("body"), activeElement: null, querySelector: () => null,
  querySelectorAll: selector => $("board").querySelectorAll(selector),
};
const S = { scope: "", runId: "", view: "dag", inspectorHeight: 260, inspectorResize: null, selectedProjectId: "fixture", projectEpoch: 1, zoom: 1, selected: "", selectedEdge: "", checklistDisplay: new Map(), tasks: [], connections: [], queue: { playing: false } };
S.managedAgents = []; S.hierarchy = { workspaces: [], agents: [] }; S.agentFilter = ""; S.projectStates = new Map();
S.laneOrder = []; S.laneSelection = null;
S.projects = [{ id: "fixture", max_parallel_tasks: 1, max_agents: 16, workspace_binding: { status: "ready", workspace_id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation", durable_id: "fixture-durable" } }]; S.runs = []; S.generations = []; S.decisions = [];
const refKey = ref => `task:${ref.task_id}`;
const items = () => S.tasks.map(task => ({ ref: { kind: "task", task_id: task.id }, id: task.id, task, title: task.title, kind: task.task_kind, status: task.status, detail: "archived · non-executable" }));
const noop = () => {};
const context = {
  document, $, S, refKey, items, TextEncoder, innerHeight: 900, MAX_CONNECTIONS_PER_SIDE: 5,
  projectDrafts: { projects: {} },
  multilineDrag: null, suppressDragClick: false,
  Node: { TEXT_NODE: 3, ELEMENT_NODE: 1 },
  requestAnimationFrame: () => 1,
  kinds: { standard: "Default" }, selected: () => items().find(item => refKey(item.ref) === S.selected),
  todoState: () => null, visibleAfkGhosts: () => [], boardEdges: () => [], taskTodoProjection: () => null, checklistDisplay: () => null,
  boardHelp: () => "Fixture board help", captureProjectNavigation: noop, setTooltip: (node, text) => { node.dataset.tooltip = text; }, checklistResizeObserver: { disconnect: noop },
  drawEdges: () => { S.geometry.glows = new Element("g"); S.geometry.hits = new Element("g"); },
  positionChecklistDisclosures: noop, planGraphLanes: () => new Map(), preview: noop,
  visibleConnections: () => [], bindingSummary: () => "fixture workspace", renderInspectorAccent: noop,
  renderInspectorConnections: noop, renderTaskActivity: noop, renderSelectedTodo: noop,
  layoutInspector: noop,
  renderManual: noop, renderHuman: noop, renderHistory: noop, renderTodos: noop,
  displayJson: JSON.stringify, json: JSON.stringify, imageSummary: images => `${images.length} images`, attempt: callback => callback,
  projectBinding: () => ({ workspace_id: "fixture-workspace" }), restoreEditor: noop,
  humanBinding: () => null, currentHuman: () => null, message: noop,
  sameRef: (a, b) => a && b && refKey(a) === refKey(b), definition: () => null,
};
context.controls = noop;
context.syncRosterOwner = noop; context.ownerFocusPane = () => null; // The board-only fixture has no roster or Herdr transport.
// Extract declarations, not alternate copies of rendering logic. UI boot, polling,
// routing, and unrelated inspectors are excluded; their collaborators are above.
function declaration(name) {
  const start = source.indexOf(`\n  const ${name} = `) + 1;
  assert.notEqual(start, 0, `production declaration ${name} exists`);
  const lineEnd = source.indexOf("\n", start);
  const end = source.slice(start, lineEnd).endsWith(";") ? lineEnd
    : source.slice(start, lineEnd).includes("=> {") ? source.indexOf("\n  };", lineEnd) + 5
    : source.indexOf(";\n", lineEnd) + 1;
  return source.slice(start, end);
}
context.pointerPopups = new Map();
context.clearPointerPopup = runInNewContext(`${declaration("clearPointerPopup")}\nclearPointerPopup`, context);
const declarations = ["el", "svgEl", "isNativeTask", "isSteeringTask", "steeringCardTitle", "cardTitle", "failedNativeObservation", "nativeActivityLabel", "nativeReadOnlyMessage", "requireManagedTask", "loopCardProgress", "loopElapsed", "elapsedTimePie", "loopCardMetadata", "validManagedTaskOrder", "taskInsertionOrder", "finishTaskDrag", "graphHorizontal", "syncGraphZoom", "toggleGraphDirection", "graphLayoutKey", "graphTaskRight", "graphCompletion", "graphKindIcon", "graphCardHeading", "measureSteeringCard", "layoutGraphTask", "graphLoopLabel", "graphLoopGeometry", "zoomBoardGeometry", "renderBoard", "renderInspector"];
declarations.push("modelDisplayName", "agentDisplayLabel");
declarations.push("setMenuHint", "menuMoveHint", "MENU_ROOT_SELECTOR", "isMenuField", "menuLabel", "preparedMenuFields", "menuFieldLabel", "prepareMenuFieldLabel", "refreshMenuCounters");
declarations.push("taskAgentLane", "agentLaneColor", "arrangeAgentLanes", "projectManagedAgents", "agentPlaybackLabel", "taskAssignmentPayload", "taskAssignmentControls", "requireModel");
declarations.push("graphOwnersFor", "bindEdgeHover", "glowEdge");
declarations.push("projectBinding", "bindingReady", "projectLiveAgents", "projectDisplayOwner", "projectBoardAgents", "projectNativeAgents");
declarations.push("taskOwnerColor", "renderInspectorAccent");
declarations.push("taskSubagentProjection", "taskBoardProjection", "renderSelectedSubagents", "subagentGraphSection");
declarations.push("agentBotIcon", "positionAgentLabels", "extendGraphWorkspace", "centerAgentLane", "cycleAgentFilter", "setBoardZoom", "bindSegments", "run");
declarations.push("taskAgentKey", "selected", "reconcileBoardSelection", "agentFilterChoices", "renderAgentFilter", "setAgentFilter", "revealTaskResult", "followBoardRef", "selectCard", "boardNavigation", "captureProjectNavigation", "restoreProjectNavigation", "renderInspectorConnections", "titleFor");
declarations.push("taskDisplayOrdinals", "taskDisplayOrdinal");
declarations.push("agentFocus", "chooseAgentOwner", "applyBoardOwner");
declarations.push("prerequisiteIdentity", "renderInspectorPrerequisites");
declarations.push("selectedProject", "activeTaskIds", "projectParallelismLimit", "renderQueueActivity", "queueInputWait");
declarations.push("TASK_TRIGGER_MODES", "connectionOnly", "requiresConnectionEntry", "taskTriggerLabelText", "connectionOnlyHelp");
declarations.push("syncPick", "cancelPick");
declarations.push("isProvisionalProject", "cleanupDisabled", "cleanupButton", "cleanCompleted");
declarations.push("focusScope", "clearSelection", "laneInteractionBlocked", "sameLaneSelection", "currentGraphLanes", "selectLaneHeader", "modifiedGesture", "beginLaneDrag", "laneGestureCurrent", "moveLaneDrag", "finishLaneDrag", "deleteLaneHeader", "moveTaskDrag", "cancelTaskDrag");
const laneDeleteBinding = source.split("\n").find(line => line.includes('$("board").addEventListener("keydown", deleteLaneHeader)'));
assert.ok(laneDeleteBinding);
const api = runInNewContext(`${declarations.map(declaration).join("\n")}\n${laneDeleteBinding}\n({ modelDisplayName, agentDisplayLabel, moveTaskDrag, cancelTaskDrag, renderBoard, renderInspector, requireManagedTask, validManagedTaskOrder, taskInsertionOrder, finishTaskDrag, toggleGraphDirection, centerAgentLane, taskAssignmentPayload, taskAssignmentControls, selected, agentFilterChoices, setAgentFilter, revealTaskResult, followBoardRef, selectCard, captureProjectNavigation, restoreProjectNavigation, queueInputWait, taskAgentKey, reconcileBoardSelection, setBoardZoom, bindSegments, setMenuHint, menuMoveHint, menuLabel, menuFieldLabel, prepareMenuFieldLabel, refreshMenuCounters });`, context);
for (const name of ["modelDisplayName", "agentDisplayLabel", "setMenuHint", "menuMoveHint", "menuLabel", "menuFieldLabel", "prepareMenuFieldLabel", "refreshMenuCounters"]) context[name] = api[name];
const numberingApi = runInNewContext(`${["taskDisplayOrdinals", "taskDisplayOrdinal", "titleFor", "decisionOptions", "decisionDestination", "prerequisiteIdentity"].map(declaration).join("\n")}\n({ taskDisplayOrdinals, taskDisplayOrdinal, titleFor, decisionDestination, prerequisiteIdentity });`, { ...context, taskAgentKey: api.taskAgentKey, isNativeTask: task => Boolean(task?.native_source) });
context.taskDisplayOrdinal = numberingApi.taskDisplayOrdinal;
context.titleFor = numberingApi.titleFor;
context.render = () => { api.renderBoard(); api.renderInspector(); };
const body = '  Keep <script>alert("no")</script> & <img src=x onerror=alert(1)> as literal text.\n' + "Follow the existing implementation and preserve this complete steering message. ".repeat(7);
const observed = (id, description, steering, parent = null, images = []) => ({
  id, title: `${steering ? "OMP Steering" : "OMP Prompt"} - 2026-11-09 12:34`, description, images,
  task_kind: "standard", status: "todo", execution_state: "idle",
  native_source: { steering, parent_prompt_id: parent, prompt_id: `prompt-${id}`, activity: "archived", session_id: "fixture-session" },
});
S.tasks = [observed("ordinary", "Normal prompt body", false), observed("steering", body, true, "managed-prompt-entry"), observed("image", " \n", true, null, [{ mimeType: "image/png", data: "AA==" }]), observed("empty", "", true)];
delete S.tasks[0].native_source.steering;
delete S.tasks[0].native_source.parent_prompt_id;
const original = JSON.stringify(S.tasks);
$("graph-navigation").append($("graph-zoom"), $("graph-direction"));
const focusBoardClick = runInNewContext(`${declaration("focusClickedButton")}\nfocusClickedButton`, context);
for (const view of ["dag", "kanban"]) {
  S.view = view; S.boardKey = ""; api.renderBoard();
  const broom = view === "dag" ? $("graph-navigation").querySelector(".cleanup-control") : $("board").querySelector(".cleanup-control");
  if (view === "dag") assert.equal($("graph-navigation").children.indexOf(broom), $("graph-navigation").children.indexOf($("graph-direction")) + 1);
  else {
    assert.equal(broom.parentElement.dataset.status, "done");
    assert.equal(broom.parentElement.children[0], broom, "button floats on the leading edge before the lane caption");
    assert.ok(broom.classList.contains("standard-toolbar-button"));
    assert.equal(broom.querySelector(".control-label").parentElement, broom, "use toolbar text, not the compact Graph header value");
  }
  assert.equal(broom.getAttribute("aria-keyshortcuts"), "Shift+U");
  assert.ok(broom.querySelector("svg").querySelector("path"));
  const cards = $("board").querySelectorAll(".node-card");
  const card = id => cards.find(node => node.dataset.ref === `task:${id}`);
  assert.equal(card("ordinary").querySelector("strong").textContent, `${view === "kanban" ? "1. " : ""}${S.tasks[0].title}`, "ordinary prompt title retains owner-local numbering");
  assert.equal(card("steering").querySelector("strong").textContent, `${view === "kanban" ? "2. " : ""}Steering · ${body}`, `${view} contains the complete literal body`);
  assert.equal(card("steering").querySelectorAll("script, img").length, 0, "message content is never parsed as HTML");
  assert.equal(card("image").querySelector("strong").textContent, `${view === "kanban" ? "3. " : ""}Steering · Image attachment`);
  assert.equal(card("empty").querySelector("strong").textContent, `${view === "kanban" ? "4. " : ""}Steering · Empty message`);
  assert.equal(card("steering").dataset.nativeObserved, "true");
  assert.equal(card("steering").classList.contains("reorderable"), false);
  assert.equal(card("steering").querySelectorAll("button, input, textarea").length, 0, "observation has no nested execution/editor/send control");
  card("ordinary").focus();
  focusBoardClick({ detail: 1, target: card("steering").querySelector("strong") });
  card("steering").click();
  assert.equal(S.selected, "task:steering");
  assert.equal(document.activeElement, $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === S.selected), `${view} restores the clicked card, not the previously focused card, after replacing the canvas`);
  assert.equal($("selected-description").textContent, body, "inspector retains exact body including leading whitespace and newlines");
  const value = label => {
    const metadata = $("selected-metadata").children;
    return metadata[metadata.findIndex(node => node.tagName === "DT" && node.textContent === label) + 1].textContent;
  };
  assert.equal(value("Input kind"), "Steering");
  assert.equal(value("Parent prompt ID"), "managed-prompt-entry");
  assert.equal(value("Prompt ID"), "prompt-steering");
  assert.equal($("task-status-row").hidden, true, "observed status is read-only");
  assert.throws(() => api.requireManagedTask(S.tasks[1]), /non-executable/);
  if (view === "dag") {
    const p = S.geometry.positions.get("task:steering"), next = S.geometry.positions.get("task:image");
    assert.ok(p.height > 56, "wrapped body increases measured graph height");
    assert.ok(next.y >= p.y + p.height + 48, "next card clears the entire measured body");
    assert.equal(parseFloat(card("steering").style.height), p.height, "rendered box uses canonical measured bounds");
    assert.equal(S.geometry.positions.get("task:ordinary").height, 56, "ordinary graph sizing is unchanged");
  }
  card("image").click();
  assert.equal($("selected-description").textContent, " \n", "attachment fallback never replaces inspector body");
  assert.equal(value("Parent prompt ID"), "None");
  card("ordinary").click();
  assert.equal(value("Input kind"), "Prompt", "legacy observations default to ordinary prompts");
  assert.equal(value("Parent prompt ID"), "None");
}
assert.equal(JSON.stringify(S.tasks), original, "rendering and inspection never mutate observed tasks");
S.view = "dag"; S.boardKey = ""; api.renderBoard();
const focusedCard = $("board").querySelectorAll(".node-card").find(card => card.dataset.ref === "task:steering");
document.activeElement = focusedCard;
focusedCard.scrollTop = 17;
S.zoom = .75; api.renderBoard();
assert.ok($("board").querySelectorAll(".node-card").includes(document.activeElement), "zoom must not detach the focused task card");
assert.equal(document.activeElement.scrollTop, 17, "zoom retains the card's local reading position");
assert.equal(S.geometry.canvas.style.transform, "scale(0.75)");
S.tasks[1].description = "Same-count replacement steering message";
document.activeElement = null;
api.renderBoard();
assert.equal($("board").querySelectorAll(".node-card").find(card => card.dataset.ref === "task:steering").querySelector("strong").textContent, "Steering · Same-count replacement steering message", "retained zoom geometry must invalidate on same-count content edits");
S.tasks[1].description = body;
api.renderBoard();
assert.equal(JSON.stringify(S.tasks), original, "zoom and cache invalidation never mutate tasks");
// Execute the real local controls, not replacement zoom arithmetic.
const viewBinding = source.split("\n").find(line => line.startsWith('  bindSegments($("view-control")'));
const zoomBinding = source.split("\n").find(line => line.startsWith('  for (const [id, change] of [["zoom-out"'));
const wheelStart = source.indexOf('  $("board").addEventListener("wheel",');
const wheelEnd = source.indexOf("\n  document.addEventListener", wheelStart);
runInNewContext(`${viewBinding}\n${zoomBinding}\n${source.slice(wheelStart, wheelEnd)}`, {
  ...context, bindSegments: api.bindSegments, setBoardZoom: api.setBoardZoom, centerAgentLane: api.centerAgentLane,
});
const viewButtons = Object.fromEntries(["kanban", "dag"].map(view => {
  const button = new Element("button"); button.dataset.segment = view; $("view-control").append(button); return [view, button];
}));
const chooseView = view => viewButtons[view].dispatchEvent({ type: "click", bubbles: true });
const zoomBoard = $("board");
zoomBoard.clientWidth = 600; zoomBoard.clientHeight = 400; zoomBoard.clientLeft = zoomBoard.clientTop = 0;
zoomBoard.getBoundingClientRect = () => ({ left: 0, top: 0 });
for (const scope of ["", "workflow-fixture"]) {
  S.scope = scope;
  chooseView("kanban"); api.setBoardZoom(.1);
  assert.equal(S.geometry.canvas.style.transform, "scale(0.375)", "Kanban retains its 37.5% minimum");
  assert.ok(zoomBoard.classList.contains("compact-cleanup"), "keep the broom in the gutter at minimum zoom");
  assert.equal($("zoom-reset").textContent, "38%");
  chooseView("dag");
  if (scope) assert.ok($("board").querySelectorAll(".node-card").every(card => card.dataset.displayOrdinal === undefined), "workflow scope never acquires owner-local ordinary-task ordinals");
  assert.equal(S.geometry.canvas.style.transform, "scale(0.5)", "entering either Graph from lower-zoom Kanban enforces the 50% floor");
  assert.ok(!zoomBoard.classList.contains("compact-cleanup"), "Kanban sizing must not affect Graph");
  assert.equal($("graph-zoom-value").textContent, "50%");
  $("zoom-out").click();
  assert.equal(S.geometry.canvas.style.transform, "scale(0.5)", "zoom-out cannot cross the Graph floor");
  zoomBoard.dispatchEvent({ type: "wheel", deltaY: 200, deltaX: 0, deltaMode: 0, clientX: 100, clientY: 100 });
  assert.equal(S.geometry.canvas.style.transform, "scale(0.5)", "wheel zoom cannot cross the Graph floor");
  api.setBoardZoom(.1);
  assert.equal($("graph-zoom-value").textContent, "50%", "the actual setter enforces the Graph floor independently of its caller");
  $("zoom-in").click();
  assert.equal(S.geometry.canvas.style.transform, "scale(0.65)");
  $("zoom-reset").click();
  assert.equal(S.geometry.canvas.style.transform, "scale(1)", "Graph reset remains 100%");
  api.setBoardZoom(4);
  assert.equal(S.geometry.canvas.style.transform, "scale(1.6)", "the browser maximum remains 160%");
  S.projectStates.set("low-zoom-restore", { ...S.projectStates.get(S.selectedProjectId), view: "dag", scope, zoom: .375 });
  api.restoreProjectNavigation("low-zoom-restore"); api.renderBoard();
  assert.equal(S.geometry.canvas.style.transform, "scale(0.5)", "project-local Graph restoration clamps lower saved zoom");
  assert.equal($("graph-zoom-value").textContent, "50%");
  S.projectStates.set("low-zoom-restore", { view: "kanban", scope, zoom: .375 });
  api.restoreProjectNavigation("low-zoom-restore"); api.renderBoard();
  assert.equal(S.geometry.canvas.style.transform, "scale(0.375)", "restoring Kanban does not acquire the Graph floor");
}
S.projectStates.delete("low-zoom-restore");
S.scope = ""; S.view = "dag"; S.zoom = .75; api.renderBoard();
assert.equal(JSON.stringify(S.tasks), original, "zoom controls and local navigation never mutate task execution");
// A loop's live counter is independent of child dispatches; only metadata changes
// must invalidate the retained card without disturbing canonical graph geometry.
const loop = {
  id: "loop", title: "Bounded review", task_kind: "agentic_loop", status: "doing",
  execution_state: "running", native_source: null, subtasks: ["One specialist"],
  task_config: { type: "agentic_loop", end_condition: "review verified", max_iterations: 10, time_limit_minutes: 10 },
  loop_progress: { iteration: 7, elapsed_ms: 42000 },
};
for (const view of ["dag", "kanban"]) {
  S.tasks = [loop, observed("after-loop", "Later prompt", false)]; S.view = view; S.boardKey = ""; api.renderBoard();
  let loopCard = $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === "task:loop");
  assert.ok(loopCard.textContent.includes("Iterations 7/10"));
  assert.ok(loopCard.textContent.includes("Time 00:42 / 10m"));
  assert.ok(Math.abs(parseFloat(loopCard.querySelector(".quota-reset").style["--reset-progress"]) - 25.2) < .001, "timer wedge shows counted elapsed time, not the iteration fraction");
  assert.equal($("board").querySelectorAll(".loop-card-metadata").length, 1, "ordinary native cards have no invented loop limits");
  const geometry = S.geometry.positions.get("task:loop");
  assert.ok(geometry.height >= (view === "dag" ? 104 : 172), "metadata fits inside the measured card");
  if (view === "dag") assert.ok(S.geometry.positions.get("task:after-loop").y >= geometry.continuationY + 48, "successor clears loop metadata and condition");
  loop.loop_progress = { iteration: 8, elapsed_ms: 61000 }; api.renderBoard();
  loopCard = $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === "task:loop");
  assert.ok(loopCard.textContent.includes("Iterations 8/10"), "polling replaces a same-title progress counter");
  assert.ok(loopCard.textContent.includes("Time 01:01 / 10m"));
  loop.loop_progress = { iteration: 7, elapsed_ms: 42000 };
}
loop.loop_progress = null; loop.status = "todo"; loop.execution_state = "idle"; loop.subtasks = [];
S.tasks = [loop]; S.view = "dag"; api.renderBoard();
assert.ok($("board").querySelector(".loop-card-metadata").textContent.includes("Iterations 0/10"));
loop.execution_error = "Earlier attempt has no captured progress"; api.renderBoard();
assert.ok($("board").querySelector(".loop-card-metadata").textContent.includes("Iterations unknown/10"));
assert.ok($("board").querySelector(".loop-card-time").textContent.includes("Time unknown / 10m"));
// Exercise the production drag release, including its full-snapshot mutation payload.
const managed = id => ({ id, project_id: "fixture", title: id, description: "", images: [], status: "todo", task_kind: "standard", native_source: null });
const mixed = [observed("history", "Completed prompt", false), managed("first"), observed("middle", body, true), managed("second"), managed("third"), observed("tail", "Latest observation", false)];
const mixedOriginal = JSON.stringify(mixed);
context.message = noop;
for (const [sourceId, drop, expected] of [
  ["first", { kind: "card", targetTaskId: "third", placement: "after" }, ["history", "second", "middle", "third", "first", "tail"]],
  ["third", { kind: "card", targetTaskId: "first", placement: "before" }, ["history", "third", "middle", "first", "second", "tail"]],
  ["first", { kind: "fifo", sourceTaskId: "second", targetTaskId: "third", placement: "before" }, ["history", "second", "middle", "first", "third", "tail"]],
]) {
  S.tasks = mixed; S.view = "dag"; S.orderingVersion = 7;
  S.drag = { pointerId: 1, active: true, card: new Element("button"), taskId: sourceId, sourceStatus: "todo", projectId: S.selectedProjectId, projectEpoch: S.projectEpoch, view: S.view, version: 7, taskIds: mixed.map(task => task.id) };
  context.taskDropTarget = () => drop;
  const writes = [];
  context.mutate = async (path, method, payload) => {
    assert.equal(path, "/api/tasks/order");
    assert.equal(method, "PUT");
    writes.push(payload);
  };
  await api.finishTaskDrag({ pointerId: 1, button: 0 });
  assert.equal(writes.length, 1, "interleaved native tasks must not reject a managed drag");
  assert.equal(writes[0].expected_version, 7);
  assert.deepEqual(Array.from(writes[0].task_ids), expected, "drag shifts only managed slots, including before-FIFO insertion");
  assert.equal(api.validManagedTaskOrder(mixed, writes[0].task_ids), true, "mixed snapshot mutation is accepted");
  assert.equal(JSON.stringify(mixed), mixedOriginal, "drag retains the original task identities, statuses and snapshot until acknowledgement");
}
assert.equal(api.validManagedTaskOrder(mixed, ["history", "first", "second", "middle", "third", "tail"]), false, "a native observation cannot change its absolute position");
assert.equal(api.validManagedTaskOrder(mixed, ["history", "first", "middle", "first", "third", "tail"]), false, "a repeated ID cannot displace a managed task");
assert.equal(api.validManagedTaskOrder(mixed, ["history", "first", "middle", "unknown", "third", "tail"]), false, "a foreign ID cannot replace a managed task");
assert.equal(api.taskInsertionOrder(mixed, "middle", "first", "before"), null, "native observations cannot be drag sources");
assert.equal(api.taskInsertionOrder(mixed, "first", "middle", "after"), null, "native observations cannot be drop targets");
S.drag = null; S.scope = ""; S.view = "dag"; S.graphDirection = "top_to_bottom";
S.tasks = [managed("one"), managed("two")]; S.selected = "task:two"; S.zoom = .75;
$("board").clientWidth = 600; $("board").clientHeight = 400;
const beforeDirection = JSON.stringify(S.tasks);
for (let rotation = 0; rotation < 3; rotation++) {
  api.renderBoard();
  assert.equal(S.selected, "task:two");
  assert.equal(S.zoom, .75);
  assert.equal(JSON.stringify(S.tasks), beforeDirection, "rotation is local navigation, never a task mutation");
  api.toggleGraphDirection();
}
// Distinct actual agents, even with identical models and names, own distinct lanes.
S.projectLoaded = true; S.hierarchyAvailable = true;
S.hierarchy = {
  workspaces: [{ id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation" }],
  agents: [0, 1].map(i => ({ id: `lane-${i}`, pane_id: `lane-${i}`, tab_id: `tab-${i}`, workspace_id: "fixture-workspace", name: "Same role" })),
};
S.tasks = [managed("a"), managed("b"), { ...loop, project_id: "fixture", id: "c", title: "c", execution_error: null }, managed("unassigned")];
for (const [index, task] of S.tasks.entries()) if (index < 3) task.agent_binding = {
  agent_id: `lane-${index % 2}`, name: "Same role", model: "openai-codex/gpt-6-luna", tab_id: `tab-${index % 2}`,
};
const laneSnapshot = JSON.stringify(S.tasks);
const positionLaneHeaders = runInNewContext(`${declaration("positionAgentLabels")}\npositionAgentLabels`, {
  ...context,
  drawEdges: () => { throw new Error("Panning lane headers must retain connector paths"); },
  requestAnimationFrame: () => { throw new Error("Header projection must not schedule a DAG reroute"); },
});
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction; api.renderBoard();
  const panels = $("board").querySelectorAll(".agent-lane");
  assert.equal(panels.length, 3);
  const axis = direction === "top_to_bottom" ? "x" : "y";
  const a = S.geometry.positions.get("task:a"), b = S.geometry.positions.get("task:b"), c = S.geometry.positions.get("task:c");
  const crossDimension = axis === "x" ? "width" : "height";
  assert.equal(a[axis] + a[crossDimension] / 2, c[axis] + c[crossDimension] / 2, "unequal same-owner cards share a lane centerline");
  assert.notEqual(a[axis] + a[crossDimension] / 2, b[axis] + b[crossDimension] / 2, "different actual agents never merge by model/name");
  const progression = direction === "top_to_bottom" ? "y" : "x";
  assert.equal(a[progression], b[progression], "independent owners start together, without implicit global queue spacing");
  assert.ok(c[progression] > a[progression], "same-owner task order progresses within its own lane");
  const firstLane = S.geometry.agentLanes[0], nextLane = S.geometry.agentLanes[1];
  assert.equal(firstLane.start + firstLane.thickness, nextLane.start, "owner lanes are contiguous");
  if (S.geometry.horizontal) assert.notEqual(firstLane.thickness, nextLane.thickness, "loop bounds give owners unequal lane bands");
  assert.equal(panels.find(panel => panel.dataset.agentId === "lane-0").querySelector("small").textContent, "openai-codex/gpt-6-luna", "lane labels retain the exact model selector");
  assert.equal($("board").querySelectorAll(".agent-lane-heading").length, panels.length, "each owner has one header, not a second floating label");
  const board = $("board"), savedZoom = S.zoom, savedLeft = board.scrollLeft, savedTop = board.scrollTop;
  const crossOffset = S.geometry.horizontal ? "top" : "left", crossSize = S.geometry.horizontal ? "height" : "width";
  const crossScroll = S.geometry.horizontal ? "scrollTop" : "scrollLeft", flowScroll = S.geometry.horizontal ? "scrollLeft" : "scrollTop";
  const flowOffset = S.geometry.horizontal ? "left" : "top", extent = S.geometry.horizontal ? board.clientHeight : board.clientWidth;
  const lanes = S.geometry.agentLanes, finalLane = lanes[lanes.length - 1], positionsBeforePan = JSON.stringify([...S.geometry.positions]);
  const baselineIdentities = new Map();
  S.zoom = 1;
  for (const lane of lanes) {
    lane.modelLabel.hidden = false;
    const width = lane.label.scrollWidth;
    lane.modelLabel.hidden = true;
    const compactWidth = lane.label.scrollWidth;
    lane.modelLabel.hidden = false;
    baselineIdentities.set(lane.id, { width, compactWidth, bot: lane.label.querySelector(".agent-bot") });
  }
  assert.equal(baselineIdentities.get(firstLane.id).width, baselineIdentities.get(nextLane.id).width, "identical identities have the same regular width in unequal owner bands");
  const fullWidth = baselineIdentities.get(firstLane.id).width;
  const fullZoom = S.geometry.horizontal ? 1 : Math.max(1, (fullWidth / 2 + 8) / Math.min(firstLane.labelCenter - firstLane.start, firstLane.start + firstLane.thickness - firstLane.labelCenter));
  for (const zoom of [fullZoom, .5, fullZoom]) {
    S.zoom = zoom;
    board[crossScroll] = S.geometry.horizontal ? zoom === fullZoom ? 0 : nextLane.start * zoom - 200 : firstLane.start * zoom;
    positionLaneHeaders();
    const model = firstLane.heading.querySelector("small"), baseline = baselineIdentities.get(firstLane.id);
    assert.equal(model.hidden, zoom !== fullZoom, "zooming selects full, then compact, then restores the full identity");
    assert.equal(visibleText(firstLane.label), firstLane.name + " (Luna)" + (model.hidden ? "" : firstLane.model), "compact captions retain the automatic model family");
    assert.equal(firstLane.label.querySelector(".agent-bot"), baseline.bot, "the same bot survives compact selection and restoration");
    assert.equal(firstLane.label.scrollWidth, model.hidden ? baseline.compactWidth : baseline.width, "restoration never changes the normal text and icon dimensions");
    assert.equal(firstLane.heading.style.transform, `scale(${1 / zoom})`, "headers cancel only the camera zoom, not their normal typography");
  }
  // A narrow clipped side band keeps its caption centered at regular size.
  // Vertical labels retain their leading-bot clamp.
  board[crossScroll] = nextLane.start * S.zoom - 24;
  positionLaneHeaders();
  const narrowCenter = parseFloat(firstLane.label.style[crossOffset]);
  const narrowWidth = firstLane.label.scrollWidth;
  assert.equal(firstLane.heading.querySelector("small").hidden, true);
  assert.equal(visibleText(firstLane.label), firstLane.name + " (Luna)");
  if (S.geometry.horizontal) assert.equal(narrowCenter, 12, "even a narrow partial side band keeps its caption centered");
  else assert.ok(Math.abs(narrowCenter - narrowWidth / 2 - 4) < .001, "vertical compact labels retain their leading-bot clamp");
  for (const zoom of [.5, 1, 1.6]) {
    S.zoom = zoom;
    for (const scroll of [0, (nextLane.start - firstLane.thickness / 2) * zoom, nextLane.start * zoom, (finalLane.start + finalLane.thickness + 100) * zoom]) {
      board[crossScroll] = scroll;
      board[flowScroll] = 73;
      positionLaneHeaders();
      let covered = 0;
      for (const [index, lane] of lanes.entries()) {
        const expectedStart = index ? Math.max(0, lane.start * zoom - scroll) : 0;
        const expectedEnd = index === lanes.length - 1 ? extent : Math.min(extent, lanes[index + 1].start * zoom - scroll);
        assert.equal(lane.heading.hidden, expectedEnd <= expectedStart, "only intersecting lane headers are painted");
        if (lane.heading.hidden) continue;
        const start = (lane.start + parseFloat(lane.heading.style[crossOffset])) * zoom - scroll;
        const size = parseFloat(lane.heading.style[crossSize]);
        assert.ok(Math.abs(start - covered) < .001, "adjacent headers share a boundary without gaps or overlap");
        assert.ok(Math.abs(start - expectedStart) < .001 && Math.abs(start + size - expectedEnd) < .001, "only exterior lanes extend; all headers clip at viewport edges");
        const ownerTask = S.tasks.find(task => (task.agent_binding?.agent_id ?? null) === lane.id);
        const point = S.geometry.positions.get(`task:${ownerTask.id}`);
        const midline = point[axis] + point[crossSize] / 2;
        const labelCenter = parseFloat(lane.label.style[crossOffset]), baseline = baselineIdentities.get(lane.id);
        const graphCenter = S.geometry.horizontal ? size / 2 : midline * zoom - scroll - start;
        const compact = graphCenter - baseline.width / 2 < 4 || graphCenter + baseline.width / 2 > size - 4;
        assert.equal(lane.heading.querySelector("small").hidden, compact, "the model is visible only when the normal full identity fits at its caption center");
        assert.equal(visibleText(lane.label), lane.name + (lane.model ? " (Luna)" : "") + (compact ? "" : lane.model), "only secondary model metadata is omitted; the model family remains");
        assert.ok(lane.label.querySelector(".agent-bot"), "compact and full identities retain their bot");
        assert.ok(lane.panel.getAttribute("aria-label").includes(`${lane.name}${lane.model ? " (Luna)" : ""} · ${lane.model}`), "accessible identity retains the model family and exact selector");
        assert.equal(lane.heading.dataset.tooltip, lane.panel.getAttribute("aria-label"), "tooltip retains the complete accessible identity");
        if (S.geometry.horizontal) assert.ok(Math.abs(labelCenter - size / 2) < .001, "all horizontal identities stay centered in their own clipped visible band");
        if (!S.geometry.horizontal && !compact) assert.ok(Math.abs(start + labelCenter - (midline * zoom - scroll)) < .001, "vertical full identities retain their graph-midline placement");
        assert.ok(Math.abs(parseFloat(lane.heading.style[flowOffset]) * zoom - board[flowScroll]) < .001, "header stays flush with the progression edge");
        const identityWidth = lane.label.scrollWidth;
        assert.equal(identityWidth, compact ? baseline.compactWidth : baseline.width, "different lane thicknesses, zoom and clipping never resize an identity");
        assert.equal(lane.heading.style.transform, `scale(${1 / zoom})`, "every owner's regular text and icon dimensions remain screen-space");
        assert.equal(lane.label.querySelector(".agent-bot"), baseline.bot, "all projections retain the original bot");
        if (compact && identityWidth + 8 <= size) {
          assert.ok(labelCenter - identityWidth / 2 >= 4 - .001 && labelCenter + identityWidth / 2 <= size - 4 + .001, "compact bot and complete name fit within the visible band");
        } else if (compact && !S.geometry.horizontal) {
          const leadingInset = labelCenter - identityWidth / 2;
          assert.ok(Math.abs(leadingInset - 4) < .001, "overwide vertical compact captions clip the name's tail, not their leading bot");
        }
        covered += size;
      }
      assert.ok(Math.abs(covered - extent) < .001, "visible bands cover the entire viewport cross-axis");
      board[flowScroll] += 129;
      positionLaneHeaders();
      for (const lane of lanes) if (!lane.heading.hidden) assert.ok(Math.abs(parseFloat(lane.heading.style[flowOffset]) * zoom - board[flowScroll]) < .001, "progression panning keeps headers pinned without rerouting");
      assert.equal(JSON.stringify([...S.geometry.positions]), positionsBeforePan, "header pan and zoom do not alter task or loop geometry");
    }
  }
  S.zoom = savedZoom; board.scrollLeft = savedLeft; board.scrollTop = savedTop; positionLaneHeaders();
  const geometry = JSON.stringify([...S.geometry.positions]);
  S.tasks[0].status = "done"; api.renderBoard();
  assert.equal(JSON.stringify([...S.geometry.positions]), geometry, "status updates preserve lane geometry");
  S.tasks[0].status = "todo";
  assert.equal(JSON.stringify(S.tasks), laneSnapshot, "lane rendering never mutates task data");
  S.tasks[1].agent_binding = S.tasks[0].agent_binding; api.renderBoard();
  assert.equal(S.geometry.positions.get("task:b")[axis], S.geometry.positions.get("task:a")[axis], "assignment refresh invalidates retained geometry");
  S.tasks = JSON.parse(laneSnapshot);
}
// Display-order arrows stay within one owner; authored cross-owner connections survive.
const savedOwnerConnection = { id: "explicit-cross-owner", configuration: { source: { kind: "task", task_id: "a" }, options: [{ id: "cross-option", target: { kind: "task", task_id: "b" }, label: "Approved" }] } };
const ownerEdges = runInNewContext(`${["connectionOnly", "boardEdges"].map(declaration).join("\n")}\nboardEdges`, {
  taskAgentKey: api.taskAgentKey,
  ...context, isNativeTask: task => Boolean(task?.native_source), nativeRef: () => false, hue: () => "#cba6f7", visibleConnections: () => [savedOwnerConnection],
});
const ownerGraphEdges = ownerEdges();
assert.deepEqual(Array.from(ownerGraphEdges.filter(edge => edge.normal), edge => [edge.source.task_id, edge.target.task_id]), [["a", "c"]], "interleaved owners have no invented sequence dependency");
assert.equal(ownerGraphEdges.find(edge => edge.connection)?.connection, savedOwnerConnection, "explicit cross-owner routing is retained unchanged");
// A larger loop expands only its owner, not every lane in the project.
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction; api.renderBoard();
  const before = new Map(S.geometry.agentLanes.map(lane => [lane.key, lane.thickness]));
  S.tasks[1] = { ...S.tasks[1], task_kind: "agentic_loop", task_config: { type: "agentic_loop", end_condition: "Verified", max_iterations: 10, time_limit_minutes: 60 } };
  api.renderBoard();
  assert.ok(S.geometry.agentLanes.find(lane => lane.key === "native:lane-1").thickness > before.get("native:lane-1"));
  assert.equal(S.geometry.agentLanes.find(lane => lane.key === "native:lane-0").thickness, before.get("native:lane-0"), "a sibling keeps its own existing thickness");
  S.tasks = JSON.parse(laneSnapshot);
}
// Losing the hierarchy (temporarily or permanently) changes only the bands.
const previousBoardEdges = context.boardEdges;
context.boardEdges = ownerEdges;
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction; S.hierarchyAvailable = false; api.renderBoard();
  const neutral = S.geometry.agentLanes;
  assert.deepEqual(Array.from(neutral, lane => [lane.key, lane.name, lane.model]), [["unassigned", "Unassigned", ""]]);
  assert.deepEqual(Array.from(neutral[0].items, item => item.id), ["a", "b", "c", "unassigned"]);
  assert.ok(neutral[0].items.every((item, index) => S.geometry.positions.get(refKey(item.ref)).laneIndex === index));
  assert.equal(JSON.stringify(S.tasks), laneSnapshot);
  const retainedEdges = S.geometry.edges;
  assert.deepEqual(Array.from(retainedEdges.filter(edge => edge.normal), edge => [edge.source.task_id, edge.target.task_id]), [["a", "c"]]);
  assert.equal(retainedEdges.find(edge => edge.connection)?.connection, savedOwnerConnection);
  S.hierarchyAvailable = true; api.renderBoard();
  assert.equal(S.geometry.agentLanes.length, 3, "transient loss restores exact live lanes without losing history");
}
context.boardEdges = previousBoardEdges;
S.hierarchy.agents = [];
// Durable roster ownership takes precedence over a live runtime and survives
// runtime loss; identities with the same model and display name remain distinct.
const roster = [
  { id: "named-a", project_id: "fixture", name: "Review", model: "same-model", color: "#123456" },
  { id: "named-b", project_id: "fixture", name: "Review", model: "same-model", color: "#123456" },
];
S.managedAgents = roster; S.agentFilter = "";
S.tasks = roster.map((agent, index) => ({ ...managed(`named-task-${index}`), model: agent.model, agent_id: agent.id, assigned_agent: agent, agent_binding: { agent_id: "shared-runtime", name: "Old native name" } }));
S.selected = "task:named-task-1";
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction; api.renderBoard();
  const panels = $("board").querySelectorAll(".agent-lane");
  assert.equal(panels.length, 2, "same-model roster owners never merge through live bindings");
  for (const agent of roster) assert.equal(panels.find(panel => panel.dataset.agentId === agent.id).style["--agent-accent"], agent.color);
  const before = JSON.stringify([...S.geometry.positions]), selected = S.selected, zoom = S.zoom;
  for (const task of S.tasks) task.agent_binding = null;
  api.renderBoard();
  assert.equal(JSON.stringify([...S.geometry.positions]), before, "offline/restart runtime loss preserves durable lanes");
  const taskState = S.tasks.map(task => [task.id, task.status]);
  S.managedAgents = roster.map((agent, index) => index === 0 ? { ...agent, name: "Renamed review", color: "#654321" } : agent);
  api.renderBoard();
  const renamed = $("board").querySelectorAll(".agent-lane").find(panel => panel.dataset.agentId === roster[0].id);
  assert(renamed.textContent.includes("Renamed review"), "updated name remains visible alongside the identity");
  assert.equal(renamed.style["--agent-accent"], "#654321", "metadata changes invalidate cached geometry");
  assert.deepEqual(S.tasks.map(task => [task.id, task.status]), taskState);
  assert.equal(S.selected, selected); assert.equal(S.zoom, zoom);
  S.managedAgents = [roster[0]]; api.renderBoard();
  assert.deepEqual(Array.from(S.geometry.agentLanes, lane => [lane.key, lane.items[0].id]), [
    ["managed:named-a", "named-task-0"], ["unassigned", "named-task-1"],
  ], "deleted managed UUID is not restored from a retained assignment or adopted by its same-name peer");
  assert.equal(S.agentFilter, "unassigned", "inspecting a retired assignment cannot reselect its UUID");
  assert.deepEqual(Array.from(api.agentFilterChoices(), choice => choice.key), ["managed:named-a"]);
  api.renderInspector();
  assert.match($("selected-metadata").textContent, /Recorded ownerReview/);
  assert.equal(S.selected, selected); assert.deepEqual(S.tasks.map(task => [task.id, task.status]), taskState);
  S.managedAgents = roster;
}
// An idle owner remains selected without borrowing a sibling's task.
const assignedSnapshot = JSON.stringify(S.tasks);
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.tasks = JSON.parse(assignedSnapshot); S.graphDirection = direction; S.agentFilter = ""; S.selected = ""; api.renderBoard();
  assert.equal(S.geometry.agentLanes.length, 2, "owner selection does not invent an empty Unassigned lane");
  const assertOwnerCentered = key => {
    const lane = S.geometry.agentLanes.find(entry => entry.key === key);
    const scroll = S.geometry.horizontal ? $("board").scrollTop : $("board").scrollLeft;
    const viewport = S.geometry.horizontal ? $("board").clientHeight : $("board").clientWidth;
    assert.ok(Math.abs(scroll + viewport / 2 - (lane.start + lane.thickness / 2) * S.zoom) < .001, `${key} stays centered in ${S.graphDirection}`);
    assert.equal(S.agentFilter, key);
    assert.equal(S.selected, "", "empty owner never borrows a sibling task");
  };
  api.setAgentFilter("managed:named-b");
  assert.equal(S.geometry.agentLanes.length, 2);
  S.tasks = S.tasks.filter(task => task.agent_id !== "named-b"); api.renderBoard();
  assert.equal(S.selected, "", "refresh deleting an owner's last task does not select another owner's task");
  api.centerAgentLane(); assertOwnerCentered("managed:named-b");
  for (let turn = 0; turn < 2; turn++) { api.toggleGraphDirection(); assertOwnerCentered("managed:named-b"); }
  S.managedAgents = [roster[0]]; api.renderBoard();
  api.centerAgentLane();
  assert.equal(S.agentFilter, "managed:named-a", "deleted idle owner reconciles to the current roster");
  assert.equal(S.selected, "", "roster reconciliation does not select an unrelated task");
  api.toggleGraphDirection();
  assert.equal(S.agentFilter, "managed:named-a");
  assert.equal(api.agentFilterChoices().some(choice => choice.key === "managed:named-b"), false);
  S.managedAgents = roster;
}
// Press a clipped, pinned header at an off-center point, then release in the
// target band's interior (not its header). Coordinates are viewport CSS pixels.
const graphBoard = $("board");
const lanePointer = (type, x, y, extra = {}) => ({ type, bubbles: true, pointerId: 47, isPrimary: true, button: 0, buttons: type === "pointerup" ? 0 : 1,
  clientX: x, clientY: y, preventDefault() { this.defaultPrevented = true; }, ...extra });
const frameLane = key => {
  const lane = S.geometry.agentLanes.find(lane => lane.key === key), side = S.geometry.horizontal;
  graphBoard[side ? "scrollTop" : "scrollLeft"] = (lane.start + 9) * S.zoom;
  positionLaneHeaders(); assert.equal(lane.heading.hidden, false);
  const { left, top } = graphBoard.getBoundingClientRect();
  const rect = { left, top, width: side ? 36 : parseFloat(lane.heading.style.width), height: side ? parseFloat(lane.heading.style.height) : 36 };
  lane.heading.getBoundingClientRect = () => rect;
  return { lane, rect, x: left + 7, y: top + 19 };
};
const pressLane = (key, extra = {}) => {
  const press = frameLane(key);
  const event = lanePointer("pointerdown", press.x, press.y, extra);
  press.lane.label.dispatchEvent(event);
  assert.ok(event.cancelBubble, "no pointerdown bubbles to the task drag handler");
  return press;
};
const laneKeys = () => Array.from(S.geometry.agentLanes, lane => lane.key);
S.tasks = [...JSON.parse(assignedSnapshot), managed("unowned-gesture")];
const headerHistory = JSON.stringify([S.tasks, S.connections, S.queue]);
const headingDragApi = runInNewContext(`${declaration("taskDropTarget")}\ntaskDropTarget`, { ...context, nativeRef: () => false });
for (const [direction, zoom] of [["top_to_bottom", .75], ["left_to_right", 1.6]]) {
  S.graphDirection = direction; S.zoom = zoom; S.laneOrder = []; S.laneSelection = null;
  S.selected = "task:named-task-1"; api.renderBoard();
  const first = "managed:named-a", last = "unassigned", originalKeys = laneKeys();
  const originalPositions = JSON.stringify([...S.geometry.positions]);
  for (const extra of [{ button: 2, buttons: 2 }, { buttons: 3 }, { isPrimary: false }, { shiftKey: true }]) pressLane(first, extra);
  assert.equal(S.drag, null); assert.equal(S.selected, "task:named-task-1");
  const { x, y, rect } = pressLane(first);
  assert.equal(S.selected, ""); assert.equal(S.selectedEdge, "");
  assert.equal(S.laneSelection.key, first); assert.equal(S.drag.card.getAttribute("aria-pressed"), "true");
  assert.equal(document.activeElement, graphBoard);
  api.moveTaskDrag(lanePointer("pointermove", x + 91, y + 73, { pointerId: 48 }));
  api.moveTaskDrag(lanePointer("pointermove", x + 2, y + 1));
  assert.equal(S.drag.ghost, undefined, "a secondary pointer or slight click jitter cannot start a drag");
  api.moveTaskDrag(lanePointer("pointermove", x + 91, y + 73));
  const ghost = S.drag.ghost, copy = ghost.querySelector(".agent-lane-heading");
  assert.equal(ghost.parentElement, document.body); assert.equal(ghost.inert, true);
  assert.equal(ghost.classList.contains("horizontal-graph"), direction === "left_to_right");
  assert.equal(copy.style.width, `${rect.width}px`); assert.equal(copy.style.height, `${rect.height}px`);
  assert.equal(ghost.style.transform, `translate3d(${rect.left + 91}px, ${rect.top + 73}px, 0)`, "both screen coordinates retain the original grab offset, not a center or axis snap");
  assert.equal(JSON.stringify([...S.geometry.positions]), originalPositions, "no speculative graph layout during the drag");
  const target = frameLane(last);
  document.elementFromPoint = () => target.lane.label;
  assert.equal(headingDragApi({ clientX: x, clientY: y }, { view: "dag", taskId: "named-task-0" }), null, "header masks any underlying task and FIFO hit target");
  document.elementFromPoint = () => S.geometry.canvas;
  await api.finishTaskDrag(lanePointer("pointerup", x + 40, y + 80));
  assert.deepEqual(laneKeys(), [last, "managed:named-b", first], "swap, not insertion, including the Unassigned lane");
  assert.equal(S.drag, null); assert.equal(ghost.parentElement, null);
  assert.notEqual(JSON.stringify([...S.geometry.positions]), originalPositions);
  assert.equal(S.geometry.positions.get("task:named-task-0").laneKey, first);
  assert.equal(S.geometry.positions.get("task:unowned-gesture").laneKey, last);
  assert.equal(JSON.stringify([S.tasks, S.connections, S.queue]), headerHistory);
  api.captureProjectNavigation();
  S.selectedProjectId = "other-project"; S.projectEpoch++; S.laneOrder = []; api.renderBoard();
  assert.equal(S.laneSelection, null);
  S.selectedProjectId = "fixture"; S.projectEpoch++; api.restoreProjectNavigation("fixture"); api.renderBoard();
  assert.deepEqual(laneKeys(), [last, originalKeys[1], first], "returning to the project restores only its local swap");
  pressLane(last);
  api.moveTaskDrag(lanePointer("pointermove", x + 25, y + 30));
  document.elementFromPoint = () => $("graph-direction");
  await api.finishTaskDrag(lanePointer("pointerup", x + 40, y + 80));
  assert.deepEqual(laneKeys(), [last, originalKeys[1], first], "release on a navigation control is not a lane swap");
  pressLane(last); api.moveTaskDrag(lanePointer("pointermove", x + 26, y + 31));
  await api.finishTaskDrag(lanePointer("pointerup", x + 26, y + 31, { pointerId: 48 }));
  assert.ok(S.drag?.active); api.cancelTaskDrag();
  assert.equal(S.drag, null); assert.equal(S.laneSelection, null); assert.equal(document.body.querySelector(".lane-drag-ghost"), null);
  pressLane(first); S.view = "kanban"; api.renderBoard();
  assert.equal(S.drag, null); assert.equal(S.laneSelection, null, "changing views disarms header commands"); S.view = "dag";
}
delete document.elementFromPoint;
S.tasks = JSON.parse(assignedSnapshot); S.laneOrder = []; S.zoom = 1; api.renderBoard();
// Named selection inherits its exact owner's model; human payloads clear model
// and ownership without erasing the hidden assignment draft.
S.models = [{ selector: "same-model" }, { selector: "other-model" }];
S.taskDraft = { workflow: false, orchestrate: false };
S.busy = false;
context.modelOptions = (select, value) => { select.value = value; };
$("task-kind").value = "standard";
$("task-managed-agent").value = roster[1].id;
$("task-model").value = "other-model";
api.taskAssignmentControls();
assert.equal($("task-model").value, "same-model");
assert.equal($("task-model").disabled, true);
assert.equal(api.taskAssignmentPayload("standard").agent_id, roster[1].id);
$("task-managed-agent").value = roster[0].id;
assert.equal(api.taskAssignmentPayload("standard").agent_id, roster[0].id);
for (const kind of ["ask_user", "prompt_user_to_complete_task"]) {
  $("task-kind").value = kind; api.taskAssignmentControls();
  assert.equal($("task-managed-agent-field").hidden, true);
  const payload = api.taskAssignmentPayload(kind);
  assert.equal(payload.agent_id, null); assert.equal(payload.model, null);
  assert.equal($("task-managed-agent").value, roster[0].id, "hidden assignment draft is not erased");
}
$("task-kind").value = "agentic_loop"; api.taskAssignmentControls();
assert.equal(api.taskAssignmentPayload("agentic_loop").agent_id, roster[0].id);
$("task-managed-agent").value = ""; api.taskAssignmentControls();
assert.equal($("task-model").disabled, false);
// Agent Kanban is navigation over the canonical snapshot, not a second task queue.
S.managedAgents = [...roster, { ...roster[0], id: "idle-owner" }];
S.projectLoaded = true; S.hierarchyAvailable = true;
S.hierarchy.workspaces = [{ id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation" }];
S.hierarchy.agents = [{ id: "idle-native", name: "Review", workspace_id: "fixture-workspace" }, { id: "foreign-native", workspace_id: "other-workspace" }];
S.tasks = [
  { ...managed("other-first"), agent_id: roster[1].id, assigned_agent: roster[1] },
  { ...observed("observed-agent", body, true), project_id: "fixture", native_source: { endpoint: "http://fixture", workspace_durable_id: "fixture-durable", tab_id: "retired-tab", agent_id: "observed-native", agent_name: "Review", steering: true } },
  { ...managed("selected-owner"), agent_id: roster[0].id, assigned_agent: roster[0], agent_binding: { agent_id: "runtime-owner" } },
  { ...managed("same-owner-done"), status: "done", agent_id: roster[0].id, assigned_agent: roster[0] },
  managed("unowned"),
];
S.connections = [{ id: "cross-agent-route", revision: 1, configuration: { kind: "llm_judge", model: "same-model", source: { kind: "task", task_id: "selected-owner" }, options: [{ id: "route-option", condition: "The output contains APPROVED.", target: { kind: "task", task_id: "other-first" } }] } }];
context.visibleConnections = () => S.connections;
context.nativeRef = ref => Boolean(S.tasks.find(task => task.id === ref.task_id)?.native_source);
S.view = "kanban"; S.scope = ""; S.selected = "task:other-first"; S.selectedEdge = ""; S.busy = false;
const filterSnapshot = JSON.stringify([S.tasks, S.connections, S.queue]);
const writes = [];
context.send = context.request = context.mutate = async (...args) => { writes.push(args); throw new Error("Navigation must not write"); };
$("board").scrollLeft = $("board").scrollTop = 10000;
api.setAgentFilter("managed:named-a");
assert.equal(S.selected, "task:selected-owner", "owner navigation selects its first canonical task");
assert.equal(api.selected().id, "selected-owner");
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => card.dataset.ref), ["task:selected-owner", "task:same-owner-done"]);
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => Number(card.dataset.order)), [3, 4], "filtered rows retain absolute reorder positions");
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => Number(card.dataset.displayOrdinal)), [1, 2], "display numbering restarts within the selected owner across status columns");
assert.equal($("selected-number").textContent, "#1");
assert.equal($("board").querySelectorAll(".reorderable").length, 2, "only selected owner cards are exposed to Kanban reordering");
const ownerPoint = S.geometry.positions.get(S.selected);
assert.ok(ownerPoint.x * S.zoom >= $("board").scrollLeft && (ownerPoint.x + ownerPoint.width) * S.zoom <= $("board").scrollLeft + $("board").clientWidth);
assert.ok(ownerPoint.y * S.zoom >= $("board").scrollTop && (ownerPoint.y + ownerPoint.height) * S.zoom <= $("board").scrollTop + $("board").clientHeight);
const choices = api.agentFilterChoices();
assert.equal(choices.find(choice => choice.key === "managed:idle-owner").count, 0, "durable idle agents stay navigable");
assert.equal(choices.find(choice => choice.key === "native:idle-native").count, 0, "live idle native agents stay navigable without task evidence");
assert.equal(choices.some(choice => choice.key === "native:observed-native"), false);
assert.equal(choices.some(choice => choice.key === "native:foreign-native"), false);
assert.equal(choices.some(choice => choice.key === "native:runtime-owner"), false, "task ownership prefers the durable agent over its binding");
assert.equal(choices.find(choice => choice.key === "managed:named-a").count, 2);
assert.deepEqual(Array.from(choices, choice => choice.key), ["managed:named-a", "managed:named-b", "managed:idle-owner", "native:idle-native"], "only roster and live workspace identities are selectable");
assert.equal($("agent-filter-control").style["--agent-accent"], roster[0].color);
assert.equal($("board-task-counts").textContent, "To do 1 · Doing 0 · Done 1");
assert.equal($("board-completion").textContent, "50% complete");
assert.deepEqual($("board").querySelectorAll(".kanban-column").map(column => column.querySelector("h3").textContent).sort(), ["Doing · 0", "Done · 1", "To do · 1"]);
S.queue.active_task_ids = ["selected-owner", "same-owner-done", "other-first", "missing-snapshot-task"];
api.renderBoard();
assert.equal($("board-active-agents").textContent, "2 Active Agents", "active IDs count distinct known owners, not tasks, capacity, missing snapshots, or idle roster entries");
delete S.queue.active_task_ids;
api.renderBoard();
for (const card of $("board").querySelectorAll(".node-card")) assert.equal(card.style["--standard-accent"], roster[0].color);
api.selectCard(items().find(item => item.id === "unowned"));
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => card.dataset.ref), ["task:observed-agent", "task:unowned"], "the neutral group retains all work without a current owner");
assert.equal(api.agentFilterChoices().some(choice => choice.key === "unassigned"), false, "unowned tasks do not invent a roster identity");
api.selectCard(items().find(item => item.id === "observed-agent"));
assert.equal(S.agentFilter, "unassigned");
assert.equal(S.selected, "task:observed-agent");
api.renderInspector();
assert.match($("selected-metadata").textContent, /observed-native/);
api.selectCard(items()[0]);
assert.equal(S.selected, "task:other-first");
assert.equal(S.agentFilter, "managed:named-b", "selecting another owner's visible card follows that owner");
api.selectCard(items()[2]);
assert.equal($("inspector-outgoing").querySelectorAll(".inspector-connection-row").length, 1, "cross-agent saved connections remain inspectable");
assert.deepEqual(JSON.parse($("inspector-outgoing").querySelector("pre").textContent), S.connections[0]);
const revealButton = $("inspector-outgoing").querySelector(".inspector-connection-actions").querySelector("button");
revealButton.click();
assert.equal(S.agentFilter, "managed:named-b");
assert.equal(S.selected, "task:other-first", "following an endpoint selects its exact ID and owner");
assert.equal(document.activeElement.dataset.ref, "task:other-first");
api.setAgentFilter("managed:named-a");
S.selected = "task:same-owner-done";
S.tasks = S.tasks.map(task => ({ ...task }));
api.renderBoard();
assert.equal(S.selected, "task:same-owner-done", "refresh retains selected ID rather than a row offset");
const beforeRemovedSelection = S.tasks;
S.tasks = S.tasks.filter(task => task.id !== "same-owner-done"); api.renderBoard();
assert.equal(api.selected(), undefined, "a deleted task cannot silently retarget a same-owner sibling");
assert.equal(S.agentFilter, "managed:named-a");
S.tasks = beforeRemovedSelection; api.selectCard(items().find(item => item.id === "same-owner-done"));
api.captureProjectNavigation();
S.selectedProjectId = "other-project"; S.agentFilter = ""; api.captureProjectNavigation();
S.selectedProjectId = "fixture"; api.restoreProjectNavigation("fixture");
assert.equal(S.agentFilter, "managed:named-a", "project navigation restores the project-local owner");
S.view = "dag"; api.renderBoard();
assert.equal($("board").querySelectorAll(".node-card").length, 5);
assert.equal(S.agentFilter, "managed:named-a");
S.view = "kanban"; api.renderBoard();
assert.equal($("board").querySelectorAll(".node-card").length, 2);
api.setAgentFilter("managed:idle-owner");
assert.equal(api.selected(), undefined);
assert.equal(S.selected, "");
assert.equal($("board").querySelectorAll(".node-card").length, 0, "idle selected owner has an empty Kanban");
assert.equal($("board-completion").textContent, "0% complete");
S.managedAgents = roster; api.renderBoard();
assert.equal($("board").querySelectorAll(".node-card").length, 2);
assert.equal(S.agentFilter, "managed:named-a", "deleted idle selection reconciles to the current roster");
assert.equal(api.agentFilterChoices().some(choice => choice.key === "managed:idle-owner"), false);
api.setAgentFilter("managed:named-a");
assert.equal(api.revealTaskResult("other-first"), true);
assert.equal(S.agentFilter, "managed:named-b");
assert.equal(S.selected, "task:other-first");
assert.equal(JSON.stringify([S.tasks, S.connections, S.queue]), filterSnapshot);
assert.equal(writes.length, 0);
// Owner filtering must not strand a captured Connection source in another list.
api.setAgentFilter("managed:named-b");
S.pick = { source: null };
api.selectCard(items().find(item => item.id === "other-first"));
api.setAgentFilter("managed:named-a");
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => card.dataset.ref), ["task:selected-owner", "task:same-owner-done"], "connection picking can expose another owner's destinations");
assert.equal(S.pick.source.task_id, "other-first", "owner navigation retains the captured source while choosing a destination");
assert.equal($("agent-filter-prev").disabled, false);
assert.equal($("agent-filter-next").disabled, false);
assert.equal($("agent-filter").value, "managed:named-a");
assert.equal(writes.length, 0, "navigating Connection candidates never submits a mutation");
S.pick = null; S.hover = null; api.renderBoard();
// Every owner's deletion ghost retains its canonical removal position.
const ownerTask = id => ({ ...managed(id), agent_id: roster[0].id, assigned_agent: roster[0] });
const hiddenTask = id => ({ ...managed(id), agent_id: roster[1].id, assigned_agent: roster[1] });
S.tasks = [hiddenTask("hidden-first"), ownerTask("before-deletion"), hiddenTask("hidden-middle"), ownerTask("after-deletion")];
const visibleGhost = { key: "visible-deletion", task: ownerTask("deleted-owner"), status: "todo", position: 3, started: 0, priorPositions: {} };
const hiddenGhost = { key: "hidden-deletion", task: hiddenTask("deleted-hidden"), status: "todo", position: 0, started: 0, priorPositions: {} };
// Visible deletion was recorded first, hidden deletion second. Restore newest first.
context.visibleAfkGhosts = () => [visibleGhost, hiddenGhost];
context.performance = { now: () => 0 };
api.setAgentFilter("managed:named-a");
const ghostCard = $("board").querySelectorAll(".afk-deletion-ghost").find(card => card.dataset.ghostKey === visibleGhost.key);
assert.equal($("board").querySelectorAll(".afk-deletion-ghost").length, 1, "other-owner deletion ghosts remain hidden");
assert.ok(S.geometry.positions.get("task:before-deletion").y < parseFloat(ghostCard.style.top));
assert.ok(parseFloat(ghostCard.style.top) < S.geometry.positions.get("task:after-deletion").y, "canonical restoration keeps a ghost between its original neighbors");
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => Number(card.dataset.order)), [2, 4], "ghosts never enter live task numbering");
context.visibleAfkGhosts = () => [];
api.renderBoard();
S.tasks = [ownerTask("before-deletion"), hiddenTask("hidden-first"), hiddenTask("hidden-middle"), ownerTask("after-deletion")];
api.renderBoard();
assert.deepEqual($("board").querySelectorAll(".node-card").map(card => card.dataset.ref), ["task:before-deletion", "task:after-deletion"], "reorder retains the selected owner's canonical ordering");
assert.equal(writes.length, 0);
// The roster action executes production event binding, scoped HTTP serialization,
// mutation guards and rendering. Only transport and snapshot refresh are fixtures.
const rosterForm = $("roster-form");
for (const id of ["roster-playback", "roster-save", "roster-delete", "roster-cancel"]) { $(id).tagName = "BUTTON"; rosterForm.append($(id)); }
for (const id of ["roster-selection", "roster-model", "task-managed-agent"]) $(id).tagName = "SELECT";
for (const id of ["roster-name", "roster-color"]) { $(id).tagName = "INPUT"; rosterForm.append($(id)); }
const rosterNameLabel = new Element("label"), rosterDialogActions = new Element("div");
rosterNameLabel.textContent = "Name (Required): "; rosterNameLabel.append($("roster-name"));
rosterDialogActions.append($("roster-cancel"), $("roster-save")); rosterForm.append(rosterNameLabel, rosterDialogActions);
const rosterModelLabel = new Element("label"); rosterModelLabel.append($("roster-model"));
rosterForm.append($("roster-selection"), rosterModelLabel);
$("roster-dialog").tagName = "DIALOG"; $("roster-dialog").append(rosterForm);
for (const [, attributes, contents] of rosterActionTags) {
  const id = attributes.match(/\bid="([^"]+)"/)[1], button = $(id);
  button.tagName = "BUTTON";
  for (const [, name, value] of attributes.matchAll(/([\w-]+)="([^"]*)"/g)) button.setAttribute(name, value);
  const shortcut = contents.match(/<kbd class="menu-keycap">([^<]+)<\/kbd>/);
  if (shortcut) api.setMenuHint(button, [["text", `${button.getAttribute("aria-label")} `], ["key", shortcut[1]]]);
  else button.textContent = contents;
  $("roster-actions").append(button);
}
$("roster-dialog").append($("roster-actions"));
document.querySelectorAll = selector => selector.split(", ").flatMap(part => part.startsWith("#roster-form ") ? rosterForm.querySelectorAll(part.slice("#roster-form ".length)) : []);
Element.prototype.add = function (option) { this.append(option); };
const playbackRequests = [];
let playbackResolve, playbackReject, playbackRefreshes = 0, playbackBindingReady = true;
const playbackContext = {
  ...context,
  URLSearchParams, retainEditor: noop, discardEditor: () => { S.rosterDraft = null; },
  modelOptions: (select, value) => { select.value = value; }, showRosterOverview: noop,
  Option: function (text, value) { const option = new Element("option"); option.textContent = text; option.value = value; return option; },
  isProvisionalProject: () => false,
  bindingReady: () => playbackBindingReady,
  requireProjectBinding: () => { if (!playbackBindingReady) throw new Error("Workspace unavailable"); },
  requireManagedConnection: noop, renderProjects: noop,
  controls: () => playbackApi.rosterControls(),
  refresh: async () => { playbackRefreshes++; playbackApi.rosterOptions(); playbackApi.rosterControls(); return true; },
  fetch: (url, init) => {
    playbackRequests.push({ url, method: init.method, body: init.body === undefined ? undefined : JSON.parse(init.body) });
    return new Promise((resolve, reject) => {
      playbackResolve = agent => resolve({ ok: true, status: agent === null ? 204 : 200, text: async () => JSON.stringify(agent) });
      playbackReject = reject;
    });
  },
};
const playbackDeclarations = ["el", "svgEl", "agentBotIcon", "options", "message", "attempt", "upsert", "scopedPath", "request", "send", "mutate", "projectManagedAgents", "agentPlaybackLabel", "agentOwnedAttempts", "rosterActivityLabel", "rosterOptions", "renderRosterRows", "renderRosterDetails", "rosterControls", "controlRosterPlayback", "taskManagedAgentOptions", "acceptTaskList", "selectedProject", "projectAgentLimit", "agentLimitDrafts", "agentLimitDraft", "agentLimitControls", "projectPlaybackUnavailable", "queueInputWait", "activeTaskIds", "isNativeTask"];
playbackDeclarations.push("projectNativeAgents", "projectLiveAgents", "projectDisplayOwner", "taskAgentLane", "projectBinding", "nativeRosterStatus", "nativeRosterModel", "failedNativeObservation", "nativeActivityLabel", "nativeRosterHelp", "nativeRosterTarget", "nativeRosterEditReason", "nativeRosterDeleteReason");
playbackDeclarations.push("deleteRoster", "mutateNativeRoster", "editRoster", "selectNativeRoster", "openAgentEditor");
playbackDeclarations.push("agentFocus", "focusScope", "controlAgentPlayback");
playbackDeclarations.push("exactRenameName", "requireContextTarget", "saveRoster", "openLaneMenu", "projectBoardAgents", "agentLaneColor");
playbackDeclarations.push("menuActionIcon", "setMenuTitle");
const rosterBindings = source.split("\n").filter(line => ['$("roster-playback")', '$("roster-edit-selected")', '$("roster-delete-selected")', '$("roster-delete")'].some(button => line.includes(`${button}.addEventListener("click"`))).join("\n");
const rosterShortcuts = source.match(/  \$\("roster-dialog"\)\.addEventListener\("keydown"[\s\S]*?\n  \}\);/)[0];
const playbackApi = runInNewContext(`${playbackDeclarations.map(declaration).join("\n")}\n${rosterBindings}\n${rosterShortcuts}\n({ rosterOptions, rosterControls, taskManagedAgentOptions, acceptTaskList, editRoster, selectNativeRoster, openAgentEditor, deleteRoster, exactRenameName, requireContextTarget, saveRoster, openLaneMenu, focusScope });`, playbackContext);
// Display-only family captions refresh everywhere without becoming authoring data.
{
  const before = { ...S };
  const owner = { ...roster[0], name: "Architecture", model: "openai-codex/gpt-6-astra" };
  const native = { id: "label-native", pane_id: "label-native", tab_id: "label-tab", workspace_id: "fixture-workspace", name: "Engineering", occupancy_id: "label-occupancy", native_mutable: true };
  S.selectedProjectId = "fixture"; S.projectLoaded = true; S.hierarchyAvailable = true;
  S.managedAgents = [owner]; S.hierarchy = { workspaces: [{ id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation" }], agents: [native] };
  S.tasks = [
    { ...managed("label-owned"), agent_id: owner.id, assigned_agent: { ...owner } },
    { ...observed("label-observed", "Observed", false), project_id: "fixture", model: "openai-codex/gpt-6-sol", native_source: { agent_id: native.id, tab_id: native.tab_id, agent_name: native.name, endpoint: "http://fixture", workspace_durable_id: "fixture-durable" } },
  ];
  S.scope = ""; S.view = "dag"; S.selected = "task:label-owned"; S.selectedEdge = ""; S.agentFilter = `managed:${owner.id}`;
  S.busy = false; S.uncertain = false; S.pick = null; S.drag = null; S.rosterNativeId = ""; S.rosterDraft = null; S.taskDraft = null;
  S.connections = []; S.models = []; S.queue = {}; rosterForm.reset = noop;
  playbackApi.editRoster(owner.id);
  assert.equal($("roster-name").value, "Architecture", "the edit field contains only the saved raw role");
  assert.equal($("roster-model").value, owner.model, "model authoring retains the exact selector");
  for (const [model, label] of [
    ["openai-codex/gpt-6-astra", "Architecture (Astra)"],
    ["openai-codex/gpt-6-sol", "Architecture (Sol)"],
    ["openai-codex/gpt-6-luna", "Architecture (Luna)"],
    ["openai-codex/gpt-6-terra", "Architecture (Terra)"],
    ["provider/custom-model", "Architecture (provider/custom-model)"],
    ["other/gpt-6-astra", "Architecture (other/gpt-6-astra)"],
    ["", "Architecture"],
  ]) {
    owner.model = model;
    api.renderBoard(); api.renderInspector(); playbackApi.rosterOptions(); playbackApi.taskManagedAgentOptions(owner.id);
    const lane = S.geometry.agentLanes.find(entry => entry.key === `managed:${owner.id}`);
    assert.equal(lane.label.querySelector(".agent-lane-name").children[0].textContent, label);
    assert.equal(lane.modelLabel.textContent, model, "exact model metadata remains separate");
    assert.equal(lane.color, owner.color, "role color is preserved");
    assert.equal($("agent-filter").options.find(option => option.value === lane.key).textContent, label);
    assert.equal($("task-managed-agent").options.find(option => option.value === owner.id).textContent, `${label} · ${model}`);
    assert.equal($("roster-list").querySelector(".roster-entry-name").textContent, label);
    assert.ok($("roster-details-owner").textContent.startsWith(`${label} · `));
    assert.ok($("selected-metadata").textContent.includes(`Named owner${label}`));
    S.view = "kanban"; api.renderBoard();
    assert.equal($("agent-filter").options.find(option => option.value === lane.key).textContent, label, "Kanban uses the same current model");
    S.view = "dag";
    assert.equal(owner.name, "Architecture");
    assert.equal($("roster-name").value, "Architecture", "refresh cannot decorate the edit draft");
  }
  S.selected = "task:label-observed"; S.rosterNativeId = native.id;
  for (const [model, label] of [["openai-codex/gpt-6-sol", "Engineering (Sol)"], ["openai-codex/gpt-6-luna", "Engineering (Luna)"], ["provider/native", "Engineering (provider/native)"], ["", "Engineering"], [undefined, "Engineering"]]) {
    S.tasks[1].model = model;
    api.renderBoard(); playbackApi.selectNativeRoster(native.id);
    const lane = S.geometry.agentLanes.find(entry => entry.id === native.id);
    assert.equal(lane.label.querySelector(".agent-lane-name").children[0].textContent, label);
    assert.equal($("agent-filter").options.find(option => option.value === lane.key).textContent, label);
    const row = $("roster-list").querySelectorAll(".roster-entry").find(entry => entry.dataset.nativeAgent === "true");
    assert.equal(row.querySelector(".roster-entry-name").textContent, label);
    assert.ok($("roster-details-owner").textContent.startsWith(`${label} · `));
    assert.equal($("roster-name").value, "Engineering");
    assert.equal(S.rosterDraft.target.expected_name, "Engineering", "native guards never use decorated labels");
    assert.equal(native.name, "Engineering");
  }
  for (const key of Object.keys(S)) if (!Object.hasOwn(before, key)) delete S[key];
  Object.assign(S, before);
}
// Overview Edit uses the same guarded handler for a click and the E shortcut.
{
  const before = { ...S }, hidden = rosterForm.hidden, start = playbackRequests.length;
  Object.assign(S, { selectedProjectId: "fixture", projectLoaded: true, busy: false, uncertain: false, pick: null, drag: null,
    managedAgents: roster.map(agent => ({ ...agent, name: "Same name" })), rosterNativeId: "", rosterDraft: { id: roster[1].id }, models: [], tasks: [] });
  rosterForm.reset = noop; rosterForm.hidden = true; $("roster-details").open = false;
  playbackApi.rosterControls();
  assert.equal($("roster-edit-selected").parentElement, $("roster-actions"), "Edit is reachable while Details is collapsed");
  await $("roster-edit-selected").click();
  assert.equal(S.rosterDraft.id, roster[1].id, "click addresses the selected exact same-name owner");
  assert.equal(rosterForm.hidden, false); assert.equal(document.activeElement, $("roster-name"));
  rosterForm.hidden = true; S.rosterDraft = { id: roster[0].id }; playbackApi.rosterControls();
  $("roster-dialog").dispatchEvent({ type: "keydown", key: "e", target: $("roster-edit-selected") });
  assert.equal(S.rosterDraft.id, roster[0].id, "keyboard Edit uses the current owner, not the prior editor");
  assert.equal(rosterForm.hidden, false); assert.equal(document.activeElement, $("roster-name"));
  for (const guard of ["busy", "uncertain"]) {
    rosterForm.hidden = true; S[guard] = true; playbackApi.rosterControls();
    await $("roster-edit-selected").click();
    $("roster-dialog").dispatchEvent({ type: "keydown", key: "e", target: $("roster-edit-selected") });
    assert.equal(rosterForm.hidden, true, `${guard} blocks click and shortcut`);
    S[guard] = false;
  }
  S.rosterDraft = { id: "vanished-owner" }; playbackApi.rosterControls();
  await $("roster-edit-selected").click();
  assert.equal(rosterForm.hidden, true, "a vanished owner never falls back to a same-name neighbor");
  S.rosterDraft = { id: roster[1].id };
  for (const paused of [false, true, false]) {
    S.managedAgents[1].paused = paused; playbackApi.rosterControls();
    assert.equal($("roster-edit-selected").querySelector("kbd").textContent, "E", "control refresh preserves static action shortcuts");
  }
  const project = S.projects.find(project => project.id === "fixture"), limit = project.max_agents;
  project.max_agents = 7; S.managedAgents = [S.managedAgents[0]]; playbackApi.rosterControls();
  assert.equal($("roster-agent-count").textContent, "Managed agents: (1/7)");
  project.max_agents = limit;
  assert.equal(playbackRequests.length, start, "opening an editor or refreshing labels never mutates the backend");
  Object.assign(S, before); rosterForm.hidden = hidden; $("roster-actions").hidden = false;
}
S.selectedProjectId = "fixture"; S.projectEpoch = 10; S.scope = ""; S.agentFilter = ""; S.view = "dag";
S.busy = false; S.uncertain = false; S.pick = null; S.drag = null; S.taskDraft = null;
S.managedAgents = roster.map(agent => ({ ...agent, paused: false }));
S.tasks = S.managedAgents.map(agent => ({ ...managed(`playback-${agent.id}`), agent_id: agent.id, assigned_agent: agent }));
S.rosterDraft = { id: roster[1].id }; S.queue = { playing: true }; $("roster-dialog").open = true;
$("roster-name").value = "Unsaved name"; $("roster-color").value = "#abcdef";
const metadataDraft = S.rosterDraft, draftValues = () => [$("roster-name").value, $("roster-color").value];
playbackApi.rosterOptions(); playbackApi.rosterControls();
for (const entry of $("roster-list").querySelectorAll(".roster-entry").filter(entry => entry.dataset.nativeAgent !== "true")) {
  const agent = S.managedAgents.find(agent => agent.id === entry.dataset.agentId);
  assert.equal(entry.textContent.includes(agent.id), false, "roster identity is not a visible UUID subline");
  assert.equal(entry.getAttribute("aria-label").includes(agent.id), true, "accessible identity still distinguishes same-name agents");
  assert.equal(entry.dataset.tooltip.includes(agent.id), true);
}
const pauseAction = $("roster-playback").click();
assert.equal($("roster-playback").disabled, true, "a pending request cannot be repeated");
assert.equal($("roster-selection").disabled, true, "selection cannot change mid-request");
await $("roster-playback").click();
assert.equal(playbackRequests.length, 1);
assert.deepEqual(playbackRequests[0], { url: "/api/managed-agents/named-b/playback?project_id=fixture", method: "POST", body: { playing: false } }, "only the selected stable identity and playback intent are sent, never metadata drafts");
playbackResolve({ ...roster[1], paused: true }); await pauseAction;
assert.equal(S.managedAgents[0].paused, false); assert.equal(S.managedAgents[1].paused, true);
assert.equal(S.tasks[1].assigned_agent.paused, true);
assert.equal(S.queue.playing, true, "agent Pause preserves project Play");
assert.equal(S.rosterDraft, metadataDraft); assert.deepEqual(draftValues(), ["Unsaved name", "#abcdef"]);
assert.equal($("roster-selection").value, roster[1].id);
assert.equal($("roster-playback").disabled, false);
assert.ok($("board").querySelectorAll(".agent-lane").find(panel => panel.dataset.agentId === roster[1].id).getAttribute("aria-label").includes("Agent paused"));
assert.equal(playbackRefreshes, 1, "confirmed playback requests refresh persisted state");
// Polling changes playback labels without replacing editable drafts or selection.
playbackContext.performance = { now: () => 0 }; playbackContext.seenAfkDeletions = new Map();
playbackApi.acceptTaskList({ tasks: S.tasks, ordering_version: 1, afk_deletions: [], managed_agents: S.managedAgents.map(agent => ({ ...agent, paused: agent.id === roster[0].id })) });
assert.equal($("roster-selection").value, roster[1].id);
assert.deepEqual(draftValues(), ["Unsaved name", "#abcdef"]);
$("task-managed-agent").value = roster[0].id; playbackApi.taskManagedAgentOptions();
api.renderBoard();
assert.ok($("board").querySelectorAll(".agent-lane").find(panel => panel.dataset.agentId === roster[0].id).getAttribute("aria-label").includes("Agent paused"), "fresh roster playback overrides stale task ownership playback");
S.rosterDraft = { id: roster[0].id }; S.queue.playing = false;
playbackBindingReady = false; // Permission changes remain available offline; project admission is separate.
playbackApi.rosterOptions(); playbackApi.rosterControls();
const playAction = $("roster-playback").click();
assert.deepEqual(playbackRequests.at(-1).body, { playing: true });
playbackResolve({ ...roster[0], paused: false }); await playAction;
assert.equal(S.queue.playing, false, "agent Play never invents project Play");
playbackBindingReady = false; playbackApi.rosterControls();
assert.equal($("roster-playback").disabled, false, "Agent Pause remains available when the workspace is unavailable");
// A rejected write leaves drafts and persisted permission intact.
const rejectedAction = $("roster-playback").click();
playbackReject(Object.assign(new Error("Agent unavailable"), { rejected: true })); await rejectedAction;
assert.equal(S.managedAgents[0].paused, false);
playbackBindingReady = true;
assert.deepEqual(draftValues(), ["Unsaved name", "#abcdef"]);
assert.equal($("roster-message").classList.contains("failure"), true);
assert.equal(S.uncertain, false);
// Unknown outcomes are guarded, not optimistically toggled or automatically retried.
const unknownAction = $("roster-playback").click();
playbackReject(new Error("Connection lost")); await unknownAction;
assert.equal(S.uncertain, true); assert.equal($("roster-playback").disabled, true);
assert.deepEqual(draftValues(), ["Unsaved name", "#abcdef"]);
const requestCount = playbackRequests.length;
await $("roster-playback").click(); assert.equal(playbackRequests.length, requestCount);
S.uncertain = false; playbackApi.rosterControls();
// Even leaving and returning to the same project must invalidate an old response.
const staleAction = $("roster-playback").click(), refreshesBeforeSwitch = playbackRefreshes;
S.projectEpoch += 2; S.rosterDraft = { id: roster[1].id };
$("roster-message").textContent = "New project epoch";
playbackResolve({ ...roster[0], paused: true }); await staleAction;
assert.equal(S.managedAgents[0].paused, false);
assert.equal(S.rosterDraft.id, roster[1].id);
assert.equal($("roster-message").textContent, "New project epoch");
assert.equal(playbackRefreshes, refreshesBeforeSwitch);
const foreignAction = $("roster-playback").click();
S.selectedProjectId = "other-project"; S.projectEpoch++;
S.managedAgents = [{ ...roster[0], project_id: "other-project", paused: false }];
S.rosterDraft = { id: roster[0].id }; $("roster-message").textContent = "Other project";
playbackReject(Object.assign(new Error("Old project rejected"), { rejected: true })); await foreignAction;
assert.equal($("roster-message").textContent, "Other project", "late failures cannot overwrite another project's status");
assert.equal(S.managedAgents[0].paused, false);
assert.equal(playbackRefreshes, refreshesBeforeSwitch);
// Exercise both bound Delete buttons, with no window.confirm in this context.
// Same-name neighbors, edits unrelated to deletion, and native rename protection
// must not change which identity receives the request.
{
  const beforeDelete = { ...S }, beforeHidden = rosterForm.hidden;
  S.selectedProjectId = "fixture"; S.projectEpoch++; S.projectLoaded = true;
  S.managedAgents = roster.slice(); S.rosterDraft = { id: roster[1].id };
  S.rosterNativeId = ""; S.models = []; S.tasks = []; rosterForm.reset = noop;
  rosterForm.hidden = true; playbackBindingReady = false;
  playbackApi.rosterControls();
  const start = playbackRequests.length;
  const shortcut = (key, options = {}) => $("roster-dialog").dispatchEvent({ type: "keydown", key, ...options });
  shortcut("d", { repeat: true }); shortcut("Delete", { ctrlKey: true });
  shortcut("Delete", { shiftKey: true });
  shortcut("Delete", { target: $("roster-name") });
  assert.equal(playbackRequests.length, start, "only an intentional overview shortcut deletes");
  assert.equal($("roster-delete-selected").disabled, false, "named UUID deletion uses queue cleanup, not native rename authority or client binding readiness");
  const selectedDelete = $("roster-delete-selected");
  let shortcutCompletion;
  selectedDelete.click = () => (shortcutCompletion = Element.prototype.click.call(selectedDelete));
  shortcut("Delete");
  delete selectedDelete.click;
  assert.deepEqual(playbackRequests.slice(start), [{ url: "/api/managed-agents/named-b?project_id=fixture", method: "DELETE", body: undefined }]);
  await $("roster-delete").click(); shortcut("d");
  assert.equal(playbackRequests.length, start + 1, "no second request while pending");
  playbackResolve(null); await shortcutCompletion;
  assert.deepEqual(S.managedAgents, [roster[0]], "only the selected same-name managed owner was removed");
  assert.equal(selectedDelete.disabled, true, "completion never retargets a neighbor");

  playbackBindingReady = true; S.hierarchyAvailable = true;
  const binding = S.projects.find(project => project.id === "fixture").workspace_binding;
  const pane = "native /? &", other = "another-pane";
  const native = { id: pane, pane_id: pane, name: "Review", workspace_id: binding.workspace_id, tab_id: "tab /?", native_mutable: false, occupancy_id: "native-1" };
  S.hierarchy = { workspaces: [{ id: binding.workspace_id, endpoint: binding.endpoint, server_incarnation: binding.server_incarnation }], tabs: [], agents: [{ ...native, id: other, pane_id: other, occupancy_id: "native-2" }, native] };
  playbackApi.selectNativeRoster(pane);
  assert.equal($("roster-edit-selected").disabled, true, "protected native owner cannot be renamed");
  await $("roster-edit-selected").click(); shortcut("e");
  assert.equal(rosterForm.hidden, true, "protected native Edit stays unavailable through click and keyboard");
  const originalOccupancy = S.rosterDraft.target.expected_occupancy_id;
  native.native_mutable = true;
  playbackApi.rosterControls(); await $("roster-edit-selected").click();
  assert.equal(rosterForm.hidden, false, "a live editable native owner uses the same overview action");
  assert.equal(S.rosterNativeId, pane);
  assert.equal(S.rosterDraft.target.expected_occupancy_id, originalOccupancy, "native Edit retains the selected exact occupancy");
  assert.equal($("roster-name").value, native.name);
  rosterForm.hidden = true;
  native.occupancy_id = "replacement-1"; playbackApi.rosterControls();
  assert.equal($("roster-edit-selected").disabled, true, "Edit selected cannot refresh a stale occupancy");
  await $("roster-edit-selected").click(); shortcut("e");
  assert.equal(rosterForm.hidden, true, "stale occupancy cannot reopen Edit or acquire replacement authority");
  assert.throws(() => playbackApi.openAgentEditor(pane, true), /identity changed/i);
  assert.equal(S.rosterDraft.target.expected_occupancy_id, originalOccupancy);
  await $("roster-delete").click();
  assert.equal(playbackRequests.length, start + 1, "same pane, tab and name cannot transfer deletion authority to a replacement occupancy");
  const restore = playbackContext.restoreEditor;
  playbackContext.restoreEditor = (_kind, key) => key === `fixture:roster:native:${pane}`;
  playbackApi.selectNativeRoster(pane);
  playbackContext.restoreEditor = restore;
  const nativeDelete = $("roster-delete").click();
  const target = new URLSearchParams({ workspace_id: binding.workspace_id, tab_id: native.tab_id, expected_name: native.name, expected_occupancy_id: native.occupancy_id, project_id: "fixture" });
  assert.deepEqual(playbackRequests.slice(start + 1), [{ url: `/api/hierarchy/agents/${encodeURIComponent(pane)}?${target}`, method: "DELETE", body: undefined }]);
  playbackResolve({ ...S.hierarchy, agents: [S.hierarchy.agents[0]] }); await nativeDelete;
  assert.deepEqual(Array.from(S.hierarchy.agents, agent => agent.id), [other]);
  assert.deepEqual(S.managedAgents, [roster[0]]);
  playbackApi.selectNativeRoster(other);
  const selectedDraft = S.rosterDraft, selectedFilter = S.agentFilter, permissionStart = playbackRequests.length;
  const permissionChange = $("roster-list").querySelector(".roster-permission").click();
  assert.deepEqual(playbackRequests.slice(permissionStart), [{ url: `/api/managed-agents/${roster[0].id}/playback?project_id=fixture`, method: "POST", body: { playing: false } }]);
  playbackResolve({ ...roster[0], paused: true }); await permissionChange;
  assert.equal(S.rosterNativeId, other); assert.equal(S.rosterDraft, selectedDraft); assert.equal(S.agentFilter, selectedFilter);
  assert.equal(playbackRequests.length, permissionStart + 1, "row permission controls address their own UUID without changing the selected pane");
  // From a real rendered Graph header, use the same scoped request pipeline
  // as the roster. Neither a visual selection nor a failed guard writes.
  Object.assign(context, { editRoster: playbackApi.editRoster, selectNativeRoster: playbackApi.selectNativeRoster, deleteRoster: playbackApi.deleteRoster });
  $("roster-dialog").open = false;
  S.managedAgents = roster.slice(); S.tasks = [...JSON.parse(assignedSnapshot), observed("retained-history", body, true), managed("no-owner")];
  S.scope = ""; S.view = "dag"; S.selected = ""; S.selectedEdge = ""; S.laneOrder = [];
  const history = JSON.stringify([S.tasks, S.connections, S.queue]), requests = playbackRequests.length;
  const keyDelete = (extra = {}) => graphBoard.listeners.get("keydown")({ type: "keydown", key: "Delete", target: graphBoard, preventDefault() { this.defaultPrevented = true; }, ...extra });
  const arm = async key => {
    const press = pressLane(key);
    await api.finishTaskDrag(lanePointer("pointerup", press.x, press.y));
    assert.equal(S.laneSelection?.key, key);
  };
  api.renderBoard(); await arm("unassigned"); await keyDelete();
  assert.equal(playbackRequests.length, requests, "Unassigned has no deletion endpoint");
  await arm("managed:named-b");
  for (const extra of [{ repeat: true }, { shiftKey: true }, { ctrlKey: true }, { altKey: true }, { metaKey: true }, { isComposing: true }, { key: "Backspace" }, { target: $("roster-name") }]) await keyDelete(extra);
  $("roster-name").focus(); await keyDelete(); graphBoard.focus();
  for (const guard of ["busy", "uncertain", "projectOpen", "pick", "inspectorResize"]) { S[guard] = true; await keyDelete(); S[guard] = false; }
  const query = document.querySelector;
  document.querySelector = selector => selector === "dialog[open]" ? $("roster-dialog") : query(selector);
  await keyDelete(); document.querySelector = query;
  assert.equal(playbackRequests.length, requests, "only a fresh unmodified board-focused Delete is armed");
  S.managedAgents = [roster[0]]; await keyDelete();
  assert.equal(S.laneSelection, null); assert.equal(playbackRequests.length, requests, "a vanished owner never falls back to its same-name neighbor");
  S.managedAgents = roster.slice(); api.renderBoard(); await arm("managed:named-b");
  const managedDeletion = keyDelete(); await keyDelete();
  assert.deepEqual(playbackRequests.slice(requests), [{ url: "/api/managed-agents/named-b?project_id=fixture", method: "DELETE", body: undefined }]);
  playbackResolve(null); await managedDeletion;
  assert.deepEqual(S.managedAgents, [roster[0]]); assert.equal(S.laneSelection, null);
  assert.equal(JSON.stringify([S.tasks, S.connections, S.queue]), history);
  await arm(`native:${other}`);
  const survivor = S.hierarchy.agents[0]; survivor.occupancy_id = "replacement-2";
  await keyDelete(); assert.equal(S.laneSelection, null);
  assert.equal(playbackRequests.length, requests + 1, "same-label replacement invalidates the graph lane's selected occupancy");
  await arm(`native:${other}`); const exact = new URLSearchParams({ workspace_id: binding.workspace_id, tab_id: survivor.tab_id, expected_name: survivor.name, expected_occupancy_id: survivor.occupancy_id, project_id: "fixture" });
  const nativeDeletion = keyDelete();
  assert.deepEqual(playbackRequests.slice(requests + 1), [{ url: `/api/hierarchy/agents/${encodeURIComponent(other)}?${exact}`, method: "DELETE", body: undefined }]);
  playbackResolve({ ...S.hierarchy, agents: [] }); await nativeDeletion;
  assert.equal(S.hierarchy.agents.length, 0); assert.equal(S.laneSelection, null);
  assert.equal(JSON.stringify([S.tasks, S.connections, S.queue]), history, "real managed/native deletion preserves canonical task history, queue and connections");
  $("roster-dialog").open = true;
  Object.assign(S, beforeDelete); rosterForm.hidden = beforeHidden;
}
// Context rename submits only the selected identity's live non-name properties.
// All identities below are synthetic; no user hierarchy or runtime is contacted.
{
  const before = { ...S }, beforeName = $("roster-name").value;
  S.selectedProjectId = "fixture"; S.projectEpoch++; S.projectLoaded = true;
  S.busy = S.uncertain = false; S.pick = S.drag = null; S.rosterNativeId = "";
  S.managedAgents = roster.map(agent => ({ ...agent, name: "Quality", paused: true }));
  S.hierarchy = { workspaces: [], tabs: [], agents: [] }; S.hierarchyAvailable = true;
  S.tasks = []; S.scope = ""; S.view = "dag"; playbackBindingReady = true;
  let menuTarget;
  playbackContext.showContextMenu = (_event, target) => { menuTarget = target; };
  context.openLaneMenu = playbackApi.openLaneMenu;
  api.renderBoard();
  const lane = S.geometry.agentLanes.find(entry => entry.key === "managed:named-b");
  lane.heading.dispatchEvent({ type: "contextmenu" });
  assert.equal(menuTarget.id, "named-b", "the rendered lane's exact UUID, not its same-name neighbor, owns the menu");
  assert.equal(menuTarget.kind, "managed");
  S.tasks = [managed("context-unassigned")];
  for (const direction of ["top_to_bottom", "left_to_right"]) {
    S.graphDirection = direction; S.boardKey = ""; api.renderBoard();
    $("board").scrollLeft = 60; $("board").scrollTop = 45; positionLaneHeaders();
    const header = S.geometry.agentLanes.find(entry => entry.key === "managed:named-b").heading;
    for (const hit of [header, header.querySelector(".agent-lane-label")]) {
      menuTarget = null;
      hit.dispatchEvent({ type: "contextmenu", bubbles: true, clientX: 0, clientY: 34 });
      assert.equal(menuTarget.id, "named-b", "header background and caption retain exact ownership after rotation and scroll");
    }
    const control = new Element("button"); header.append(control); menuTarget = null;
    control.dispatchEvent({ type: "contextmenu", bubbles: true });
    assert.equal(menuTarget, null, "embedded controls cannot open the lane menu");
    control.remove();
    header.dispatchEvent({ type: "contextmenu" });
    menuTarget = null;
    S.geometry.agentLanes.find(entry => entry.key === "unassigned").heading.dispatchEvent({ type: "contextmenu" });
    assert.equal(menuTarget, null, "Unassigned has no editable owner");
    header.dispatchEvent({ type: "contextmenu" });
  }
  S.tasks = []; S.boardKey = ""; api.renderBoard();
  const graphChildren = [...$("board").children], requestsBeforeCancel = playbackRequests.length;
  const dialog = $("roster-dialog");
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; };
  $("owner-context-menu").close = noop; $("roster-name").select = noop;
  const popupIds = ["owner-context-menu", "workspace-rename-dialog", "owner-delete-dialog"];
  for (const id of popupIds) {
    const popup = $(id); popup.tagName = "DIALOG"; popup.style.height = id === "owner-context-menu" ? "80px" : "180px";
    popup.offsetWidth = id === "owner-context-menu" ? 150 : 420;
    popup.showModal = () => { popup.open = true; }; popup.close = () => { popup.open = false; };
  }
  dialog.style.height = "180px"; dialog.offsetWidth = 420;
  $("workspace-rename-name").select = noop;
  const renameContext = { ...playbackContext, contextTarget: menuTarget, contextOrigin: { x: 30, y: 40 }, contextDeleteTarget: null,
    innerWidth: 1313, innerHeight: 408, requireContextTarget: playbackApi.requireContextTarget, focusScope: playbackApi.focusScope,
    openAgentEditor: playbackApi.openAgentEditor, rosterControls: playbackApi.rosterControls,
    editRoster: playbackApi.editRoster, selectNativeRoster: playbackApi.selectNativeRoster, deleteRoster: playbackApi.deleteRoster };
  const popupDeclarations = ["el", "svgEl", "menuActionIcon", "setMenuTitle", "popupOrigin", "positionPointerPopup", "clearPointerPopup", "showPointerPopup", "resizePointerPopups", "showContextMenu", "openWorkspaceMenu", "renameContextOwner", "projectDeletePrompt", "deleteProject", "selectedProject", "scopedPath", "request", "send", "deleteContextOwner", "confirmContextDelete", "closeDialog"];
  const renameDialogApi = runInNewContext(`${popupDeclarations.map(declaration).join("\n")}\n({ showContextMenu, openWorkspaceMenu, renameContextOwner, deleteContextOwner, confirmContextDelete, closeDialog, resizePointerPopups });`, renameContext);
  const pointerEvent = (x, y, detail = 1) => ({ type: "click", clientX: x, clientY: y, detail, preventDefault: noop, stopPropagation: noop, currentTarget: lane.heading });
  const menuEvent = (x, y) => ({ ...pointerEvent(x, y), type: "contextmenu" });
  renameDialogApi.showContextMenu(menuEvent(0, 0), menuTarget);
  assert.deepEqual([$("owner-context-menu").style.left, $("owner-context-menu").style.top], ["0px", "0px"], "zero is a cursor coordinate, not a missing origin");
  renameDialogApi.renameContextOwner(pointerEvent(1200, 380));
  assert.deepEqual([dialog.style.left, dialog.style.top], ["893px", "228px"], "follow-on mouse rename clamps only against viewport edges");
  renameContext.innerWidth = 500; renameContext.innerHeight = 240; renameDialogApi.resizePointerPopups();
  assert.deepEqual([dialog.style.left, dialog.style.top], ["80px", "60px"]);
  renameContext.innerWidth = 1600; renameContext.innerHeight = 900; renameDialogApi.resizePointerPopups();
  assert.deepEqual([dialog.style.left, dialog.style.top], ["1180px", "380px"], "resize recomputes from original click, never from clamped position");
  renameDialogApi.closeDialog("roster-dialog");
  renameContext.innerWidth = 1313; renameContext.innerHeight = 408;
  renameDialogApi.showContextMenu(menuEvent(30, 40), menuTarget);
  api.prepareMenuFieldLabel($("roster-name"));
  renameDialogApi.renameContextOwner(pointerEvent(0, 0, 0));
  assert.deepEqual([dialog.style.left, dialog.style.top], ["30px", "40px"], "keyboard context action retains its menu's pointer origin");
  assert.equal(dialog.open, true);
  assert.equal(dialog.classList.contains("rename-only"), true);
  assert.equal($("roster-heading").textContent, "Rename Agent");
  assert.equal(document.activeElement, $("roster-name"), "compact rename focuses its name field");
  assert.equal(rosterNameLabel.firstChild.textContent, "Name:");
  assert.equal($("roster-save").textContent, "Save");
  assert.deepEqual(rosterDialogActions.children.map(button => button.id), ["roster-save", "roster-cancel"]);
  assert.equal(rosterModelLabel.hidden, true);
  assert.equal($("roster-model").disabled, true);
  assert.equal($("roster-color-row").hidden, true);
  assert.equal($("roster-delete").hidden, true);
  assert.equal($("roster-playback").hidden, true);
  $("roster-name").value = "Canceled name"; $("roster-name").dispatchEvent({ type: "input" });
  assert.equal(rosterNameLabel.firstChild.textContent, "Name:", "typing cannot restore Required or the counter in compact mode");
  assert.deepEqual($("board").children, graphChildren, "opening and editing a compact rename leaves the backing graph mounted");
  renameDialogApi.closeDialog("roster-dialog");
  assert.equal(dialog.open, false);
  assert.equal(dialog.classList.contains("rename-only"), false);
  assert.equal(S.rosterDraft.renameTarget, undefined);
  assert.equal(playbackRequests.length, requestsBeforeCancel, "canceling rename never writes");
  playbackApi.openAgentEditor(menuTarget.id);
  assert.equal($("roster-heading").textContent, "Edit Agent");
  assert.equal(dialog.classList.contains("pointer-popup"), false, "ordinary full editor does not inherit context placement");
  assert.equal(dialog.style.left, undefined); assert.equal(dialog.style.top, undefined);
  assert.equal(rosterModelLabel.hidden, false);
  assert.equal($("roster-model").disabled, false);
  assert.equal($("roster-color-row").hidden, false);
  assert.equal($("roster-delete").hidden, false);
  assert.equal($("roster-playback").hidden, false);
  assert.equal(rosterNameLabel.firstChild.textContent, "Name (Required): 7/100", "the full editor restores its required label and counter");
  assert.deepEqual(rosterDialogActions.children.map(button => button.id), ["roster-cancel", "roster-save"], "full editor button order is unchanged");
  playbackApi.openAgentEditor();
  assert.equal($("roster-heading").textContent, "New Agent");
  assert.equal($("roster-save").textContent, "Add");
  assert.equal(rosterModelLabel.hidden, false);
  assert.equal($("roster-model").disabled, false);
  assert.equal(rosterNameLabel.firstChild.textContent, "Name (Required): 0/100");
  const workspaceDialog = new Element("dialog"), workspaceLabel = new Element("label"), workspaceName = new Element("input");
  workspaceDialog.classList.add("compact-rename"); workspaceDialog.append(workspaceLabel);
  workspaceLabel.textContent = "Name: "; workspaceLabel.append(workspaceName);
  workspaceName.required = true; workspaceName.setAttribute("maxlength", "200"); workspaceName.dataset.menuLabelLimit = "100";
  api.prepareMenuFieldLabel(workspaceName);
  workspaceName.value = "Workspace draft"; workspaceName.dispatchEvent({ type: "input" });
  assert.equal(workspaceLabel.firstChild.textContent, "Name:", "workspace rename shares the plain inline label while typing");
  assert.equal(workspaceName.required, true, "compact labels do not remove required-field validation");
  S.rosterDraft = { id: menuTarget.id, renameTarget: menuTarget };
  $("roster-name").value = "\u{10348}".repeat(100);
  $("roster-model").value = "stale-model"; $("roster-color").value = "#000000";
  S.managedAgents[1].model = "provider/current-exact-selector";
  S.managedAgents[1].color = "#abcdef";
  const start = playbackRequests.length, renamed = playbackApi.saveRoster();
  assert.deepEqual(playbackRequests.slice(start), [{
    url: "/api/managed-agents/named-b?project_id=fixture", method: "PUT",
    body: { name: "\u{10348}".repeat(100), color: "#abcdef", model: "provider/current-exact-selector" },
  }]);
  playbackResolve({ ...S.managedAgents[1], name: $("roster-name").value }); await renamed;
  assert.equal(S.managedAgents[0].name, "Quality");
  assert.equal(S.managedAgents[1].paused, true, "rename never changes playback permission");
  assert.equal(playbackApi.exactRenameName("\u{10348}".repeat(512), 512), "\u{10348}".repeat(512));
  for (const name of ["\u{10348}".repeat(101), " padded", "padded ", "\u0085name", "bad\nname", "\ud800"]) {
    assert.throws(() => playbackApi.exactRenameName(name, 100), /Name must contain/);
  }
  S.rosterDraft = { id: menuTarget.id, renameTarget: menuTarget };
  S.projectEpoch++;
  await assert.rejects(playbackApi.saveRoster(), /Workspace identity changed/);
  assert.equal(playbackRequests.length, start + 1, "old project epochs cannot retarget a rename");
  const binding = S.projects.find(project => project.id === "fixture").workspace_binding;
  const native = { id: "context-native", pane_id: "context-native", workspace_id: binding.workspace_id, tab_id: "context-tab", name: "Quality", native_mutable: true, occupancy_id: "original" };
  S.hierarchy = { workspaces: [{ id: binding.workspace_id, endpoint: binding.endpoint, server_incarnation: binding.server_incarnation }], tabs: [], agents: [native] };
  api.renderBoard();
  const nativeLane = S.geometry.agentLanes.find(entry => entry.key === "native:context-native");
  nativeLane.heading.dispatchEvent({ type: "contextmenu" });
  assert.equal(menuTarget.target.expected_occupancy_id, "original");
  native.occupancy_id = "replacement";
  assert.throws(() => playbackApi.requireContextTarget(menuTarget, "rename"), /identity changed/i);
  assert.throws(() => playbackApi.requireContextTarget(menuTarget, "delete"), /identity changed/i);
  renameContext.contextTarget = menuTarget;
  const requestsBeforeDelete = playbackRequests.length;
  await assert.rejects(renameDialogApi.deleteContextOwner(), /identity changed/i);
  native.occupancy_id = "original";
  await renameDialogApi.deleteContextOwner(pointerEvent(0, 50));
  const confirmation = $("owner-delete-dialog");
  assert.equal(confirmation.open, true);
  assert.deepEqual([confirmation.style.left, confirmation.style.top], ["0px", "50px"]);
  assert.equal(document.activeElement, $("owner-delete-cancel"), "destructive confirmation initially focuses Cancel");
  assert.ok($("owner-delete-copy").textContent.includes('Delete "Quality"?'));
  renameDialogApi.closeDialog("owner-delete-dialog");
  assert.equal(confirmation.open, false);
  await assert.rejects(renameDialogApi.confirmContextDelete(), /Workspace identity changed/i);
  assert.equal(playbackRequests.length, requestsBeforeDelete, "cancel clears deletion ownership and sends nothing");
  await renameDialogApi.deleteContextOwner(pointerEvent(0, 0, 0));
  assert.deepEqual([confirmation.style.left, confirmation.style.top], ["30px", "40px"], "keyboard delete retains the context origin");
  native.occupancy_id = "replacement";
  await assert.rejects(renameDialogApi.confirmContextDelete(), /identity changed/i);
  native.occupancy_id = "original";
  S.busy = true;
  await assert.rejects(renameDialogApi.confirmContextDelete(), /Finish the current operation/);
  S.busy = false; S.uncertain = true;
  await assert.rejects(renameDialogApi.confirmContextDelete(), /Finish the current operation/);
  S.uncertain = false;
  assert.equal(playbackRequests.length, requestsBeforeDelete, "stale occupancy, busy and uncertain guards send nothing");
  renameDialogApi.closeDialog("owner-delete-dialog");
  playbackApi.selectNativeRoster(native.id);
  S.rosterDraft.renameTarget = menuTarget;
  $("roster-name").value = "\u{10348}".repeat(512);
  const nativeRename = playbackApi.saveRoster();
  assert.deepEqual(playbackRequests.slice(start + 1), [{
    url: "/api/hierarchy/agents/context-native?project_id=fixture", method: "PUT",
    body: { workspace_id: native.workspace_id, tab_id: native.tab_id, expected_name: "Quality", expected_occupancy_id: "original", name: "\u{10348}".repeat(512) },
  }]);
  playbackResolve({ ...S.hierarchy, agents: [{ ...native, name: $("roster-name").value }] }); await nativeRename;
  assert.equal(S.hierarchy.agents[0].id, native.id);
  assert.equal(S.managedAgents.length, 2, "native rename never creates a managed owner");
  api.renderBoard();
  S.geometry.agentLanes.find(entry => entry.key === "native:context-native").heading.dispatchEvent({ type: "contextmenu" });
  renameContext.contextTarget = menuTarget;
  await renameDialogApi.deleteContextOwner(pointerEvent(1250, 390));
  const exactDeleteStart = playbackRequests.length, nativeDelete = renameDialogApi.confirmContextDelete();
  const nativeQuery = new URLSearchParams({ workspace_id: native.workspace_id, tab_id: native.tab_id, expected_name: S.hierarchy.agents[0].name, expected_occupancy_id: "original", project_id: "fixture" });
  assert.deepEqual(playbackRequests.slice(exactDeleteStart), [{ url: `/api/hierarchy/agents/context-native?${nativeQuery}`, method: "DELETE", body: undefined }]);
  playbackResolve({ ...S.hierarchy, agents: [] }); await nativeDelete;
  assert.equal(confirmation.open, false);
  api.renderBoard();
  S.geometry.agentLanes.find(entry => entry.key === "managed:named-a").heading.dispatchEvent({ type: "contextmenu" });
  renameContext.contextTarget = menuTarget;
  await renameDialogApi.deleteContextOwner(pointerEvent(60, 70));
  const managedDeleteStart = playbackRequests.length, managedDelete = renameDialogApi.confirmContextDelete();
  assert.deepEqual(playbackRequests.slice(managedDeleteStart), [{ url: "/api/managed-agents/named-a?project_id=fixture", method: "DELETE", body: undefined }]);
  playbackResolve(null); await managedDelete;
  assert.equal(S.managedAgents.some(agent => agent.id === "named-b"), true, "same-name neighbor survives exact context deletion");
  const workspace = S.projects.find(project => project.id === "fixture"), pending = { pending: null };
  playbackContext.projectDraft = () => pending;
  playbackContext.projectStorageError = "";
  playbackContext.projectDrafts.create = {};
  const workspaceTarget = { kind: "workspace", id: workspace.id, name: workspace.name, scope: playbackApi.focusScope() };
  assert.equal(playbackApi.requireContextTarget(workspaceTarget, "rename"), workspace);
  pending.pending = { body: { operation_id: "retained-fixture-request" } };
  assert.throws(() => playbackApi.requireContextTarget(workspaceTarget, "rename"), /unresolved operation/);
  pending.pending = null;
  renameContext.projectDraft = () => pending; renameContext.projectStorageError = "";
  renameContext.selectProject = id => { assert.equal(id, workspace.id); };
  renameContext.confirm = () => { throw new Error("Context deletion must not invoke an unpositionable OS confirmation"); };
  renameDialogApi.openWorkspaceMenu(menuEvent(0, 100), workspace.id);
  renameDialogApi.renameContextOwner(pointerEvent(80, 90));
  assert.deepEqual([$("workspace-rename-dialog").style.left, $("workspace-rename-dialog").style.top], ["80px", "90px"]);
  renameDialogApi.closeDialog("workspace-rename-dialog");
  renameDialogApi.openWorkspaceMenu(menuEvent(100, 120), workspace.id);
  await renameDialogApi.deleteContextOwner(pointerEvent(0, 0));
  assert.deepEqual([confirmation.style.left, confirmation.style.top], ["0px", "0px"]);
  assert.equal($("owner-delete-copy").textContent, `Delete "${workspace.name}"? This will permanently remove the workspace from both Herdr and Trackr.`);
  const workspaceDeleteStart = playbackRequests.length;
  renameDialogApi.closeDialog("owner-delete-dialog");
  assert.equal(playbackRequests.length, workspaceDeleteStart);
  await renameDialogApi.deleteContextOwner(pointerEvent(0, 0, 0));
  pending.pending = { body: { operation_id: "retained-fixture-request" } };
  await assert.rejects(renameDialogApi.confirmContextDelete(), /unresolved operation/);
  assert.equal(playbackRequests.length, workspaceDeleteStart);
  pending.pending = null;
  renameContext.beginProjectMembershipChange = () => noop;
  renameContext.persistProjectDrafts = noop;
  renameContext.acceptProjectListing = listing => { S.projects = listing.projects; S.selectedProjectId = ""; };
  const workspaceDelete = renameDialogApi.confirmContextDelete();
  assert.deepEqual(playbackRequests.slice(workspaceDeleteStart), [{ url: "/api/projects/fixture", method: "DELETE", body: undefined }]);
  playbackResolve({ projects: [] }); await workspaceDelete;
  assert.equal(confirmation.open, false);
  S.projects = before.projects; S.selectedProjectId = "fixture";
  S.projectEpoch++;
  assert.throws(() => playbackApi.requireContextTarget(workspaceTarget, "delete"), /Workspace identity changed/);
  Object.assign(S, before); $("roster-name").value = beforeName;
}
// Prerequisites use the production editor, change handlers, snapshot acceptance,
// task payload and save operation. Only unrelated controls and transport are fixtures.
const prerequisiteRequests = [];
const prerequisiteContext = {
  ...context, saved: () => null, retainEditor: noop, restoreEditor: () => false,
  taskAgentKey: api.taskAgentKey, reconcileBoardSelection: api.reconcileBoardSelection, centerAgentLane: api.centerAgentLane,
  taskManagedAgentOptions: playbackApi.taskManagedAgentOptions, hierarchyOptions: noop, todoDefinitionCounts: noop,
  prepareMenuFieldLabel: noop, prepareMultiline: noop,
  // These prerequisite scenarios are image-free; image editing has its own smoke fixture.
  taskImageComposer: { initialize: noop, render: noop, payload: () => ({ description: $("task-description").value || null, images: S.taskDraft.images }) },
  requireProjectBinding: noop, controls: noop,
  crypto: require("node:crypto").webcrypto, TextEncoder,
  taskTriggerSelect: $("task-trigger-mode"),
  taskPrerequisiteLabel: $("task-prerequisite-label"),
  requireManagedTask: api.requireManagedTask,
  taskAssignmentPayload: api.taskAssignmentPayload, taskAssignmentControls: api.taskAssignmentControls,
  modelOptions: (select, value) => { select.value = value; },
  performance: { now: () => 0 }, seenAfkDeletions: new Map(),
  taskFields: () => prerequisiteApi.renderTaskPrerequisites(),
  mutate: async (path, method, payload) => { prerequisiteRequests.push({ path, method, payload: JSON.parse(JSON.stringify(payload)) }); },
};
const prerequisiteDeclarations = ["el", "svgEl", "agentBotIcon", "menuActionIcon", "setMenuTitle", "isNativeTask", "projectManagedAgents", "prerequisiteIdentity", "taskPrerequisiteControls", "renderTaskPrerequisites", "taskPrerequisitePayload", "openTask", "taskPayload", "saveTask", "acceptTaskList", "definitionFromText"];
prerequisiteDeclarations.push("TASK_TRIGGER_MODES", "canonical", "taskContentSha256");
prerequisiteDeclarations.push("validatedSubagentPlan", "standardPlanPayload", "subagentDefinitionControls", "subagentDefinitionRow", "todoOriginalText", "todoDefinitionValue", "field", "todoDefinitionRows", "todoDefinitionPayload", "todoEncoder", "TODO_LIMITS");
const planBindings = source.slice(source.indexOf('  $("standard-plan-mode").addEventListener("change",'), source.indexOf('  $("node-operation").addEventListener("change",'));
const prerequisiteApi = runInNewContext(`${prerequisiteDeclarations.map(declaration).join("\n")}\n${planBindings}\n({ openTask, renderTaskPrerequisites, taskPrerequisiteControls, taskPayload, saveTask, acceptTaskList, definitionFromText });`, prerequisiteContext);
$("task-form").reset = noop; $("task-dialog").showModal = noop; $("task-dialog").close = noop;
S.selectedProjectId = "fixture"; S.projectEpoch = 50; S.projectLoaded = true; S.scope = ""; S.agentFilter = ""; S.busy = false; S.uncertain = false; S.pick = null; S.drag = null;
S.managedAgents = roster; S.models = [{ selector: "same-model" }]; S.defaultModel = "same-model";
$("task-managed-agent").value = ""; $("roster-dialog").open = false;
const prerequisiteId = "00000000-0000-4000-8000-000000000001", dependentId = "00000000-0000-4000-8000-000000000002", missingId = "00000000-0000-4000-8000-000000000003";
const prerequisiteTask = { ...hiddenTask(prerequisiteId), title: "Compile <literal> prerequisite", execution_state: "idle" };
const dependentTask = { ...ownerTask(dependentId), title: "Verify dependent", execution_state: "idle", prerequisite_ids: [prerequisiteId], blocked_by: [prerequisiteId] };
dependentTask.trigger_mode = "connection_only";
const prerequisiteSnapshot = tasks => ({ tasks, ordering_version: 3, afk_deletions: [] });
S.tasks = [observed("read-only-native", "Observed", false), prerequisiteTask, dependentTask];
const prerequisiteInputs = () => $("task-prerequisite-choices").querySelectorAll("input");
S.agentFilter = `managed:${roster[0].id}`;
const choosePrerequisite = (id, checked) => {
  const input = prerequisiteInputs().find(input => input.value === id);
  assert.ok(input, `prerequisite control exists for ${id}`);
  assert.equal(input.disabled, false, "eligible selection is interactive");
  input.focus(); input.checked = checked; input.listeners.get("change")({ target: input });
};
prerequisiteApi.openTask();
assert.equal($("task-managed-agent").value, roster[0].id, "New Task seeds the selected global owner");
assert.deepEqual(Array.from(prerequisiteApi.taskPayload().prerequisite_ids), [], "new ordinary tasks explicitly submit []");
assert.equal(prerequisiteApi.taskPayload().trigger_mode, "fifo", "new tasks visibly submit intentional FIFO admission");
$("task-trigger-mode").value = "connection_only";
assert.deepEqual(prerequisiteInputs().map(input => input.value), [prerequisiteId, dependentId], "native observations are never choices");
assert.ok($("task-prerequisite-choices").textContent.includes(`#1 · Compile <literal> prerequisite · ${prerequisiteId}`), "choices show owner-local ordinal, literal title and exact UUID");
choosePrerequisite(prerequisiteId, true);
await prerequisiteApi.saveTask();
assert.equal(prerequisiteRequests.length, 1, "create carries selection atomically, without a follow-up update");
assert.deepEqual(prerequisiteRequests[0].payload.prerequisite_ids, [prerequisiteId]);
assert.equal(prerequisiteRequests[0].payload.trigger_mode, "connection_only", "create carries explicit detached admission atomically");
assert.equal(prerequisiteRequests[0].method, "POST"); assert.equal(prerequisiteRequests[0].path, "/api/tasks");
assert.equal(Object.hasOwn(prerequisiteRequests[0].payload, "blocked_by"), false, "read-only blockers never become authored authority");
prerequisiteApi.openTask(items().find(item => item.id === dependentId));
assert.equal(S.agentFilter, `managed:${roster[0].id}`, "editing an existing task follows its owner globally");
assert.equal($("task-managed-agent").value, roster[0].id, "edit retains saved ownership");
assert.equal(prerequisiteInputs().some(input => input.value === dependentId), false, "editing excludes self");
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, true, "edit opens with saved prerequisite IDs");
assert.equal($("task-trigger-mode").value, "connection_only", "editing retains saved admission mode");
$("task-title").value = "Unsaved title"; $("task-description").value = "Unsaved description";
choosePrerequisite(prerequisiteId, false);
prerequisiteApi.acceptTaskList(prerequisiteSnapshot(S.tasks.map(task => ({ ...task }))));
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, false, "polling never replaces draft selection with saved IDs");
assert.equal($("task-title").value, "Unsaved title"); assert.equal($("task-description").value, "Unsaved description");
assert.equal(Object.hasOwn(prerequisiteApi.taskPayload(), "trigger_mode"), false, "dependency-only changes do not overwrite a newer admission mode");
await prerequisiteApi.saveTask();
assert.equal(prerequisiteRequests.length, 2);
assert.equal(prerequisiteRequests[1].method, "PATCH"); assert.equal(prerequisiteRequests[1].path, `/api/tasks/${dependentId}`);
assert.deepEqual(prerequisiteRequests[1].payload.prerequisite_ids, [], "explicit deselection clears all prerequisites atomically");
choosePrerequisite(prerequisiteId, true);
prerequisiteApi.acceptTaskList(prerequisiteSnapshot([S.tasks[0], dependentTask]));
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, true, "a disappearing selection is retained");
assert.ok($("task-prerequisite-choices").textContent.includes(`Unavailable selection · ${prerequisiteId}`));
assert.deepEqual(Array.from(prerequisiteApi.taskPayload().prerequisite_ids), [prerequisiteId], "unavailable IDs are not silently dropped or replaced");
prerequisiteApi.acceptTaskList(prerequisiteSnapshot([S.tasks[0], { ...prerequisiteTask, title: "Renamed dependency" }, dependentTask]));
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, true);
assert.ok($("task-prerequisite-choices").textContent.includes("Renamed dependency"), "refresh updates identity labels without resetting checked state");
const staleInput = prerequisiteInputs()[0], retainedPrerequisiteDraft = S.taskDraft;
S.selectedProjectId = "another-project"; S.projectEpoch++;
staleInput.checked = false; staleInput.listeners.get("change")({ target: staleInput });
assert.deepEqual(Array.from(retainedPrerequisiteDraft.prerequisiteIds), [prerequisiteId]);
await assert.rejects(prerequisiteApi.saveTask(), /another project/);
assert.equal(prerequisiteRequests.length, 2, "a foreign-project draft cannot send a request");
S.selectedProjectId = "fixture"; S.projectEpoch++; prerequisiteApi.renderTaskPrerequisites();
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, true);
// A competing writer detached the originally selected prerequisite. Saving just
// the title from the earlier editor must not restore that stale UUID.
const priorTaskSnapshot = S.tasks;
prerequisiteApi.openTask(items().find(item => item.id === dependentId));
$("task-title").value = "Title changed without touching dependencies";
const peerPlan = { type: "subagents", agents: [{ name: "Inspect", agent: "reviewer", task: "Inspect exact project" }] };
prerequisiteApi.acceptTaskList(prerequisiteSnapshot([{ ...dependentTask, agent_id: roster[1].id,
  model: roster[1].model, trigger_mode: "connection_only_entry_fifo_exit", task_config: peerPlan, prerequisite_ids: [], blocked_by: [] }]));
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).checked, true, "polling does not rewrite visible draft selection");
await prerequisiteApi.saveTask();
assert.equal(prerequisiteRequests.length, 3);
assert.equal(Object.hasOwn(prerequisiteRequests[2].payload, "prerequisite_ids"), false, "title-only Save omits stale prerequisite IDs");
assert.equal(Object.hasOwn(prerequisiteRequests[2].payload, "images"), false, "unchanged images are not a replacement");
assert.match(prerequisiteRequests[2].payload.expected_content_sha256, /^[a-f0-9]{64}$/);
for (const field of ["model", "agent_id", "trigger_mode", "task_kind", "task_config"]) {
  assert.equal(Object.hasOwn(prerequisiteRequests[2].payload, field), false, `title-only Save leaves the competing edit's ${field} untouched`);
}
$("task-managed-agent").value = roster[1].id;
$("task-trigger-mode").value = "fifo_entry_connection_only_exit";
$("standard-plan-mode").value = "subagents"; $("standard-plan-mode").dispatchEvent({ type: "change" });
const editChild = $("subagent-definition-rows").children[0];
for (const [field, value] of Object.entries({ name: "Verify", agent: "reviewer", task: "Verify explicit edit" })) editChild.querySelector(`[data-field="${field}"]`).value = value;
await prerequisiteApi.saveTask();
assert.equal(prerequisiteRequests[3].payload.agent_id, roster[1].id);
assert.equal(prerequisiteRequests[3].payload.trigger_mode, "fifo_entry_connection_only_exit");
assert.equal(prerequisiteRequests[3].payload.task_config.agents[0].name, "Verify");
$("standard-plan-mode").value = "none";
S.tasks = priorTaskSnapshot;
S.taskDraft = retainedPrerequisiteDraft;
// Bounds disable only additions; an unavailable checked ID remains removable.
S.taskDraft.prerequisiteIds = Array.from({ length: 64 }, (_, i) => `10000000-0000-4000-8000-${String(i).padStart(12, "0")}`);
prerequisiteApi.renderTaskPrerequisites();
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).disabled, true);
const removableId = S.taskDraft.prerequisiteIds[0]; choosePrerequisite(removableId, false);
assert.equal(prerequisiteInputs().find(input => input.value === prerequisiteId).disabled, false);
const invalidDraftIds = S.taskDraft.prerequisiteIds;
S.taskDraft.prerequisiteIds = null; assert.throws(() => prerequisiteApi.taskPayload(), /unique prerequisite/);
S.taskDraft.prerequisiteIds = invalidDraftIds;
prerequisiteApi.openTask(null, false, true);
assert.equal($("task-prerequisites").hidden, true);
assert.equal(Object.hasOwn(prerequisiteApi.taskPayload(), "prerequisite_ids"), false, "workflow task definitions never receive ordinary selection IDs");
assert.equal(prerequisiteApi.taskPayload().trigger_mode, "fifo", "workflow task authoring explicitly uses FIFO");
$("task-trigger-mode").value = "connection_only";
assert.throws(() => prerequisiteApi.taskPayload(), /Workflow tasks require fifo/);
$("task-trigger-mode").value = "fifo";
prerequisiteContext.parse = () => ({ nodes: [{ id: "node", operation: { type: "task", task: { prerequisite_ids: [prerequisiteId] } } }], edges: [], loops: [] });
assert.throws(() => prerequisiteApi.definitionFromText(), /workflow edges/, "advanced JSON cannot bypass ordinary/workflow separation");
prerequisiteContext.parse = () => ({ nodes: [{ id: "node", operation: { type: "task", task: { trigger_mode: "connection_only" } } }], edges: [], loops: [] });
assert.throws(() => prerequisiteApi.definitionFromText(), /trigger_mode fifo/, "advanced JSON cannot smuggle detached admission into workflow tasks");

// Use the real child controls and payload for ordinary tasks and workflow nodes.
{
  const mode = $("standard-plan-mode"), rows = $("subagent-definition-rows"), add = $("subagent-add");
  const choose = value => { mode.value = value; mode.dispatchEvent({ type: "change" }); };
  const payload = () => JSON.parse(JSON.stringify(prerequisiteApi.taskPayload().task_config));
  const child = (name, agent, task) => ({ name, agent, task });
  const config = agents => ({ type: "subagents", agents });
  const setRow = (row, values) => { for (const [key, value] of Object.entries(values)) row.querySelector(`[data-field="${key}"]`).value = value; };
  prerequisiteApi.openTask(); choose("subagents");
  assert.equal(rows.children.length, 1); assert.equal(rows.children[0].querySelector('[data-field="agent"]').value, "");
  const a = child("Scout1", "security-reviewer", "Inspect <source>"), b = child("scout1", "Custom_ROLE", "Review changes");
  setRow(rows.children[0], { ...a, task: ` \n${a.task}\t` }); add.click(); setRow(rows.children[1], b);
  assert.deepEqual(payload(), config([a, b]), "roles are exact and differently cased names are distinct");
  const originalMutation = prerequisiteContext.mutate, writes = [];
  prerequisiteContext.mutate = async (path, method, body) => writes.push([path, method, JSON.parse(JSON.stringify(body))]);
  await prerequisiteApi.saveTask();
  assert.deepEqual(writes[0].slice(0, 2), ["/api/tasks", "POST"]);
  assert.deepEqual(writes[0][2].task_config, config([a, b]));
  assert.equal(Object.hasOwn(writes[0][2], "subagents"), false);
  choose("todo_list"); assert.deepEqual(payload(), { type: "todo_list", phases: [] }, "empty checklist is not ordinary work");
  choose("none"); assert.equal(payload(), null); choose("subagents"); assert.deepEqual(payload(), config([a, b]), "switching modes retains both complete drafts until saved");
  const scalar = "\u{10400}"; // one Unicode scalar, two UTF-16 code units
  for (const [key, value, error] of [["name", a.name, /duplicate/], ["name", "3invalid", /ASCII name/], ["name", "A".repeat(33), /ASCII name/], ["agent", " role", /exact native/], ["agent", "a".repeat(65), /exact native/], ["agent", "", /exact native/], ["task", " \u0085 ", /instructions/], ["task", scalar.repeat(5001), /instructions/]]) {
    setRow(rows.children[1], { [key]: value }); assert.throws(payload, error); assert.equal(rows.children[1].querySelector(`[data-field="${key}"]`).value, value); setRow(rows.children[1], b);
  }
  setRow(rows.children[1], { task: scalar.repeat(5000) }); assert.equal([...payload().agents[1].task].length, 5000);
  for (let i = 2; i < 16; i++) add.click();
  assert.equal(add.disabled, true); add.click(); assert.equal(rows.children.length, 16);
  for (const row of [...rows.children]) row.querySelector("button").click();
  assert.equal(add.disabled, false); assert.throws(payload, /1–16/); choose("none"); assert.equal(payload(), null);
  const existing = { ...dependentTask, task_config: config([a, b]), subagents: [{ id: "runtime", agent: a.agent, task: a.task, status: "unknown", result: null }] };
  prerequisiteApi.openTask({ id: existing.id, task: existing }); choose("none"); await prerequisiteApi.saveTask();
  assert.equal(writes.length, 2, "opening and changing plans never dispatches work");
  assert.deepEqual(writes[1].slice(0, 2), [`/api/tasks/${existing.id}`, "PATCH"]);
  assert.equal(writes[1][2].task_config, null, "remove the whole plan explicitly, not by sending an invalid empty list");
  assert.equal(Object.hasOwn(writes[1][2], "subagents"), false, "a request never echoes observed child state");
  prerequisiteContext.mutate = originalMutation;
  const template = { id: "configured", title: "Saved workflow task", operation: { type: "task", task: { title: "Work", task_kind: "standard", model: "same-model", task_config: config([a, b]) } } };
  prerequisiteApi.openTask(template, false, true); assert.deepEqual(payload(), config([a, b]));
  rows.children[0].querySelector("button").click(); assert.deepEqual(payload(), config([b]));
  assert.deepEqual(template.operation.task.task_config, config([a, b]), "editing a pinned definition never mutates its original plan");
  const rawNode = values => () => ({ nodes: [{ ...template, operation: { type: "task", task: values } }], edges: [], loops: [] });
  prerequisiteContext.parse = rawNode({ task_config: config([{ ...a, task: ` ${a.task} ` }]) });
  assert.deepEqual(JSON.parse(JSON.stringify(prerequisiteApi.definitionFromText().nodes[0].operation.task.task_config)), config([a]));
  for (const [values, error] of [[{ subagents: [] }, /read-only/], [{ task_kind: "ask_user", task_config: config([a]) }, /Standard/], [{ task_config: config(Array(17).fill(a)) }, /1–16/], [{ task_config: config([a, a]) }, /duplicate/]]) {
    prerequisiteContext.parse = rawNode(values); assert.throws(prerequisiteApi.definitionFromText, error);
  }
  assert.throws(() => prerequisiteApi.openTask({ ...template, operation: { type: "task", task: { ...template.operation.task, task_config: { type: "future" } } } }, false, true), /not replaced/);
}
// Creation, roster refresh and deletion share the current owner without rewriting drafts.
api.setAgentFilter("managed:named-b");
prerequisiteApi.openTask();
assert.equal(prerequisiteApi.taskPayload().agent_id, roster[1].id, "New Task follows an explicit owner switch");
$("task-title").value = "Retained owner draft";
S.managedAgents = roster.map(agent => agent.id === roster[1].id ? { ...agent, name: "Updated owner", color: "#a6e3a1" } : agent);
prerequisiteApi.acceptTaskList({ ...prerequisiteSnapshot(S.tasks), managed_agents: S.managedAgents });
api.renderBoard();
assert.equal($("agent-filter-control").style["--agent-accent"], "#a6e3a1");
assert.ok($("task-managed-agent").textContent.includes("Updated owner"));
assert.equal($("task-title").value, "Retained owner draft");
prerequisiteApi.acceptTaskList({ ...prerequisiteSnapshot(S.tasks), managed_agents: [roster[0]] });
assert.equal($("task-managed-agent").value, roster[1].id, "deleted draft ownership is retained, never reassigned");
S.managedAgents = roster;
api.selectCard(items().find(item => item.id === "read-only-native"));
prerequisiteApi.openTask();
assert.equal($("task-managed-agent").value, "", "observed or unowned navigation does not invent managed ownership");
S.tasks = []; S.managedAgents = []; S.selected = ""; S.agentFilter = "";
prerequisiteApi.openTask();
S.managedAgents = roster;
// Full-snapshot blocker inspection stays accurate through owner navigation and refresh.
S.taskDraft = null; S.view = "kanban"; S.scope = ""; S.connections = []; S.tasks = [observed("read-only-native", "Observed", false), prerequisiteTask, { ...dependentTask, prerequisite_ids: [prerequisiteId, missingId], blocked_by: [prerequisiteId, missingId] }];
api.setAgentFilter("managed:named-a");
const blockedCard = () => $("board").querySelectorAll(".node-card").find(card => card.dataset.ref === `task:${dependentId}`);
assert.equal(blockedCard().dataset.order, 3, "blocked cards retain absolute reorder positions");
assert.equal(blockedCard().dataset.displayOrdinal, 1, "connection-only work consumes an ordinary owner-local ordinal");
assert.equal(blockedCard().dataset.blocked, "true");
assert.ok(blockedCard().textContent.includes("Blocked by 2"));
assert.equal(blockedCard().classList.contains("failure"), false, "an admission barrier is not relabeled as a failure");
assert.ok($("selected-prerequisite-list").textContent.includes(`#1 · ${prerequisiteTask.title} · ${prerequisiteId} · todo / idle`), "hidden-owner prerequisite remains identifiable with owner-local ordinal, exact UUID and status");
assert.ok($("selected-prerequisite-list").textContent.includes(`Unavailable prerequisite · ${missingId}`));
const revealPrerequisite = $("selected-prerequisite-list").querySelector("button");
const beforeReveal = JSON.stringify(S.tasks);
revealPrerequisite.click();
assert.equal(S.agentFilter, "managed:named-b"); assert.equal(S.selected, `task:${prerequisiteId}`);
assert.equal(document.activeElement.dataset.ref, `task:${prerequisiteId}`);
assert.equal(JSON.stringify(S.tasks), beforeReveal, "revealing a prerequisite never mutates tasks or bypasses its barrier");
api.setAgentFilter("managed:named-a");
const staleReveal = $("selected-prerequisite-list").querySelector("button");
S.projectEpoch++; staleReveal.click();
assert.equal(S.agentFilter, "managed:named-a", "stale reveal handlers cannot navigate another project epoch");
for (const view of ["kanban", "dag"]) {
  S.view = view; prerequisiteApi.acceptTaskList(prerequisiteSnapshot([S.tasks[0], prerequisiteTask, dependentTask])); api.renderBoard(); api.renderInspector();
  assert.equal(blockedCard().dataset.blocked, "true");
  prerequisiteApi.acceptTaskList(prerequisiteSnapshot([S.tasks[0], { ...prerequisiteTask, status: "done" }, { ...dependentTask, blocked_by: [] }])); api.renderBoard(); api.renderInspector();
  assert.equal(blockedCard().dataset.blocked, undefined, "Done refresh removes the blocker badge without changing task count or title");
  assert.ok($("selected-prerequisite-list").textContent.includes("Satisfied · Done"));
}
assert.equal(prerequisiteRequests.length, 4, "inspection, polling and cross-agent reveal make no further task mutations");
// Activity remains project-wide even while Kanban hides other owners.
S.selectedProjectId = "fixture"; S.projectEpoch = 80; S.projects = [{ id: "fixture", name: "Fixture", max_parallel_tasks: 4, max_agents: 16 }, { id: "other-project", name: "Other", max_parallel_tasks: 2, max_agents: 16 }];
S.scope = ""; S.view = "kanban"; S.agentFilter = "managed:named-a"; S.connections = []; S.selectedEdge = "";
S.tasks = [{ ...ownerTask("active-a"), status: "doing", execution_state: "running" }, { ...hiddenTask("active-b"), status: "doing", execution_state: "running" }, { ...managed("ask"), task_kind: "ask_user" }];
S.queue = { playing: true, active_task_ids: ["active-b", "active-a"], ask_user_status: "Exclusive Ask User connection progress", ask_user_prompt: { questions: [{ question: "Private prompt" }] } };
S.selected = "task:active-a";
api.renderBoard(); api.renderInspector();
assert.deepEqual($("queue-active-tasks").querySelectorAll("li").map(row => row.dataset.taskId), ["active-b", "active-a"], "active identities follow admission order, not selection, board order or filter");
assert.match($("execution-summary").textContent, /active 2: active-b, active-a/);
assert.equal($("dialogue-admission-status").hidden, true, "singular Ask User progress is not ordinary task activity");
assert.equal(api.queueInputWait(), "", "stale singular prompts cannot block ordinary active work");
S.agentFilter = ""; api.renderBoard();
assert.equal($("board").querySelectorAll(".node-card").filter(card => card.dataset.status === "doing").length, 1);
assert.equal($("board-active-agents").textContent, "2 Active Agents");
S.queue.playing = false; api.renderInspector();
assert.match($("execution-summary").textContent, /PAUSED.*active 2:/, "project Pause does not erase active owners");
S.queue.active_task_ids = ["active-b", "unavailable-active"]; api.renderInspector();
assert.deepEqual($("queue-active-tasks").querySelectorAll("li").map(row => row.dataset.taskId), ["active-b", "unavailable-active"], "a missing task snapshot never silently loses active ownership");
assert.match($("queue-active-tasks").textContent, /unavailable-active.*unavailable/);
S.queue.active_task_ids = ["ask"]; S.selected = "task:active-a"; api.renderInspector();
assert.equal($("dialogue-admission-status").hidden, true);
S.selected = "task:ask"; api.renderInspector();
assert.equal($("dialogue-admission-status").textContent, S.queue.ask_user_status);
assert.match(api.queueInputWait(), /Ask User/);
S.queue.active_task_ids = []; api.renderInspector();
assert.equal($("dialogue-admission-status").hidden, true, "finished Ask User cards do not inherit a later interaction's status");
assert.equal($("queue-active-tasks").querySelectorAll("li").length, 0);
assert.equal(api.queueInputWait(), "");
const humanQuestions = new Map([
  ["older", { id: "older", project_id: "fixture", source: { kind: "prompt_user_to_complete_task", task_id: "older-task", attempt_id: "older-attempt" } }],
  ["current", { id: "current", project_id: "fixture", source: { kind: "prompt_user_to_complete_task", task_id: "current-task", attempt_id: "current-attempt" } }],
]);
const humanApi = runInNewContext(`${["activeTaskIds", "sourceQuestion", "humanBinding"].map(declaration).join("\n")}\n({ humanBinding });`, { ...context, interventions: { questions: humanQuestions } });
S.queue.active_task_ids = ["current-task"];
assert.equal(humanApi.humanBinding().questionId, "current", "human binding uses exact membership, not first pending question");
assert.equal(humanApi.humanBinding().attemptId, "current-attempt");
S.queue.active_task_ids = ["unrelated"]; assert.equal(humanApi.humanBinding(), null);
// Execute the actual project-limit form, transport, mutation fences and renderers.
// Only network delivery and read-only refresh are fixtures.
const parallelismRequests = [];
let parallelismRespond, parallelismReject, parallelismRefreshes = 0, parallelismRefreshResult = true;
const parallelismContext = {
  ...playbackContext,
  beginProjectMembershipChange: () => noop,
  controls: () => parallelismApi.parallelismControls(),
  refresh: async explicit => {
    parallelismRefreshes++;
    if (explicit && parallelismRefreshResult) S.uncertain = false;
    parallelismApi.parallelismControls(); return parallelismRefreshResult;
  },
  fetch: (url, init) => {
    parallelismRequests.push({ url, method: init.method, body: JSON.parse(init.body) });
    return new Promise((resolve, reject) => {
      parallelismRespond = (body, status = 200) => resolve({ ok: status >= 200 && status < 300, status, text: async () => JSON.stringify(body) });
      parallelismReject = reject;
    });
  },
};
const parallelismDeclarations = ["isNativeTask", "selectedProject", "activeTaskIds", "projectParallelismLimit", "message", "attempt", "upsert", "scopedPath", "request", "send", "mutate", "parallelismDrafts", "parallelismDraft", "parallelismUnavailable", "parallelismControls", "editParallelism", "saveParallelism", "refreshParallelism", "stepLimit", "bindMenuSelector", "adjustMenuSelector"];
const parallelismBindings = source.split("\n").filter(line => /^\s*\$\("parallelism-(?:limit|form|refresh|less|more)"\)\.addEventListener/.test(line)).join("\n");
const parallelismApi = runInNewContext(`${parallelismDeclarations.map(declaration).join("\n")}\n${parallelismBindings}\n({ parallelismControls, bindMenuSelector, adjustMenuSelector });`, parallelismContext);
const editLimit = value => { $("parallelism-limit").value = value; $("parallelism-limit").listeners.get("input")({ target: $("parallelism-limit") }); };
const submitLimit = () => $("parallelism-form").listeners.get("submit")({ preventDefault() {} });
S.projects[0].max_parallel_tasks = 1; S.projectLoaded = true; S.busy = false; S.uncertain = false; S.pick = null; S.drag = null;
S.tasks = [ownerTask("ready")]; S.selected = "task:ready"; S.runs = []; S.generations = []; S.decisions = []; S.queue = { playing: true, active_task_ids: [] };
parallelismApi.parallelismControls();
assert.equal($("parallelism-limit").value, "1", "the initial draft reflects the persisted serial default");
assert.equal($("parallelism-save").disabled, false, "already playing but idle can change policy");
assert.equal($("parallelism-save").hidden, true, "a clean policy has no typed change to save");
await $("parallelism-less").click();
assert.equal(parallelismRequests.length, 0, "decreasing the serial lower bound never sends a no-op write");
delete S.projects[0].max_parallel_tasks; parallelismApi.parallelismControls();
assert.equal($("parallelism-save").disabled, true, "an invalid project response is not silently defaulted to 1");
S.projects[0].max_parallel_tasks = 1; parallelismApi.parallelismControls();
for (const invalid of ["", "0", "17", "-1", "1.5", "1e1", " 2", "2 ", "2\n", "+2", "0x10", "01"]) {
  editLimit(invalid);
  assert.equal($("parallelism-save").hidden, false, "typing exposes the explicit Save action before validation");
  assert.equal($("parallelism-less").disabled, true, "arrows cannot replace an invalid typed draft");
  assert.equal($("parallelism-more").disabled, true);
  await $("parallelism-more").listeners.get("click")({ preventDefault() {} });
  assert.equal($("parallelism-limit").value, invalid, "even forced arrow activation cannot coerce a draft into the valid range");
  await submitLimit();
  assert.equal(parallelismRequests.length, 0, `invalid limit ${JSON.stringify(invalid)} sends no request`);
  assert.equal($("parallelism-limit").value, invalid);
  assert.equal($("parallelism-message").classList.contains("failure"), true);
  assert.equal($("parallelism-save").hidden, false, "validation retains the typed Save action");
}
editLimit("4");
$("roster-name").value = "Unsaved roster metadata"; $("roster-color").value = "#abcdef";
const limitAction = submitLimit();
assert.deepEqual(parallelismRequests[0], { url: "/api/projects/fixture/parallelism", method: "PUT", body: { max_parallel_tasks: 4 } }, "project identity is in the path only; the strict integer body contains no roster or playback fields");
assert.equal($("parallelism-limit").disabled, true); assert.equal($("parallelism-save").disabled, true);
assert.equal($("parallelism-less").disabled, true); assert.equal($("parallelism-more").disabled, true);
assert.equal($("parallelism-stepper").tabIndex, 0, "a disabled pending control group remains keyboard reachable for its explanation");
assert.equal($("parallelism-save").hidden, false, "a pending dirty save remains visible while guarded");
await submitLimit(); assert.equal(parallelismRequests.length, 1, "a pending form cannot submit twice");
assert.equal(S.projects[0].max_parallel_tasks, 1, "saving does not optimistically change the cap");
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 4 }); await limitAction;
assert.equal(S.projects[0].max_parallel_tasks, 4); assert.equal(S.queue.playing, true);
assert.equal($("parallelism-limit").value, "4");
assert.equal($("parallelism-less").disabled, false); assert.equal($("parallelism-more").disabled, false);
assert.equal($("parallelism-stepper").tabIndex, -1, "enabled controls return to their own keyboard targets");
assert.equal($("parallelism-save").hidden, true, "confirmation clears the typed change");
assert.equal($("roster-name").value, "Unsaved roster metadata"); assert.equal($("roster-color").value, "#abcdef");
assert.equal(parallelismRefreshes, 1);
// The keyboard path uses the same strict scoped mutation and confirmation fence.
const numericGroup = $("parallelism-stepper"), numericInput = $("parallelism-limit");
numericInput.tagName = "INPUT"; numericInput.type = "text";
numericGroup.append($("parallelism-less"), numericInput, $("parallelism-more"), $("parallelism-save"));
parallelismApi.bindMenuSelector(numericGroup, $("parallelism-less"), numericInput, $("parallelism-more"), true);
const numericKey = (key, flags = {}) => {
  const event = { key, target: numericInput, preventDefault() { this.defaultPrevented = true; }, stopImmediatePropagation() { this.stopped = true; }, ...flags };
  parallelismApi.adjustMenuSelector(event, numericInput); return event;
};
numericInput.focus();
const beforeKeyboardRequest = parallelismRequests.length;
assert.equal(numericKey("ArrowLeft", { shiftKey: true }).defaultPrevented, true);
assert.deepEqual(parallelismRequests.at(-1), { url: "/api/projects/fixture/parallelism", method: "PUT", body: { max_parallel_tasks: 3 } }, "Shift+Left on 4 requests exactly 3 through the scoped save path");
assert.equal(parallelismRequests.length, beforeKeyboardRequest + 1);
assert.equal(S.projects[0].max_parallel_tasks, 4, "keyboard changes wait for backend confirmation");
numericKey(">");
assert.equal(parallelismRequests.length, beforeKeyboardRequest + 1, "pending keyboard adjustments cannot submit twice");
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 3 });
await new Promise(resolve => setImmediate(resolve));
assert.equal(S.projects[0].max_parallel_tasks, 3);
assert.equal(document.activeElement, numericInput, "a value adjustment does not select the adjacent arrow");
assert.equal(S.queue.playing, true);
assert.equal($("roster-name").value, "Unsaved roster metadata"); assert.equal($("roster-color").value, "#abcdef");
numericKey(">");
assert.equal(parallelismRequests.at(-1).body.max_parallel_tasks, 4, "literal > uses the same step/save path");
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 4 });
await new Promise(resolve => setImmediate(resolve));
assert.equal(S.projects[0].max_parallel_tasks, 4);
// Live snapshots may update the current limit without replacing an edited draft.
editLimit("7"); S.projects[0].max_parallel_tasks = 5; parallelismApi.parallelismControls();
assert.equal($("parallelism-limit").value, "7");
const rejectedLimit = submitLimit();
parallelismRespond({ error: "Project write rejected" }, 409); await rejectedLimit;
assert.equal(S.projects[0].max_parallel_tasks, 5); assert.equal(S.uncertain, false);
assert.equal($("parallelism-limit").value, "7");
assert.equal($("parallelism-message").classList.contains("failure"), true);
const rejectionMessage = $("parallelism-message").textContent;
parallelismApi.parallelismControls();
assert.equal($("parallelism-message").textContent, rejectionMessage, "polling retains a rejection rather than inventing success");
assert.equal($("parallelism-save").hidden, false, "polling cannot hide Save for a rejected dirty draft");
S.selectedProjectId = "other-project"; S.projectEpoch++; parallelismApi.parallelismControls();
assert.equal($("parallelism-limit").value, "2"); editLimit("3");
S.selectedProjectId = "fixture"; S.projectEpoch++; parallelismApi.parallelismControls();
assert.equal($("parallelism-limit").value, "7"); assert.equal($("parallelism-message").textContent, rejectionMessage, "project navigation retains each project's draft and error");
for (const [field, value] of [
  ["queue", { playing: true, active_task_ids: ["active-owner"] }],
  ["tasks", [{ ...ownerTask("persisted-running"), execution_state: "running" }]],
  ["runs", [{ id: "owned-workflow", status: "waiting", paused: true }]],
  ["generations", [{ id: "owned-generator", status: "running" }]],
  ["decisions", [{ id: "unresolved-route", status: "interrupted" }]],
]) {
  const previous = S[field], count = parallelismRequests.length, playing = S.queue.playing;
  S[field] = value; parallelismApi.parallelismControls();
  assert.equal($("parallelism-save").disabled, false, `${field} ownership does not block live cap edits`);
  assert.equal($("parallelism-less").disabled, false); assert.equal($("parallelism-more").disabled, false);
  const action = submitLimit();
  assert.equal(parallelismRequests.length, count + 1);
  assert.deepEqual(parallelismRequests.at(-1).body, { max_parallel_tasks: 7 });
  parallelismRespond({ ...S.projects[0], max_parallel_tasks: 7 }); await action;
  assert.equal(S.projects[0].max_parallel_tasks, 7);
  assert.equal(S.queue.playing, field === "queue" ? value.playing : playing, "live cap edits never press Play or Pause");
  S[field] = previous; S.projects[0].max_parallel_tasks = 5; editLimit("7");
}
parallelismApi.parallelismControls();
const unknownLimit = submitLimit(), refreshesBeforeUnknown = parallelismRefreshes;
parallelismReject(new Error("Connection lost")); await unknownLimit;
assert.equal(S.uncertain, true); assert.equal(S.projects[0].max_parallel_tasks, 5);
assert.equal($("parallelism-save").disabled, true); assert.equal($("parallelism-limit").value, "7");
assert.equal($("parallelism-stepper").tabIndex, 0, "an unknown outcome retains access to its restriction explanation");
assert.match($("parallelism-message").textContent, /Outcome unknown/);
assert.equal($("parallelism-save").hidden, false, "unknown outcomes retain the visible guarded draft action");
const requestsBeforeUnknown = parallelismRequests.length;
await submitLimit(); assert.equal(parallelismRequests.length, requestsBeforeUnknown);
numericKey("<"); assert.equal(parallelismRequests.length, requestsBeforeUnknown, "unknown outcomes fence keyboard adjustments too");
assert.equal(parallelismRefreshes, refreshesBeforeUnknown, "unknown writes are never retried or silently reconciled");
await $("parallelism-refresh").click();
assert.equal(S.uncertain, false); assert.equal($("parallelism-limit").value, "7");
for (const malformed of [{ id: "wrong-project", max_parallel_tasks: 7 }, { id: "fixture", max_parallel_tasks: "7" }, { id: "fixture", max_parallel_tasks: 6 }]) {
  const action = submitLimit(); parallelismRespond(malformed); await action;
  assert.equal(S.projects[0].max_parallel_tasks, 5, "a 200 response must confirm this exact project's integer limit");
  assert.equal(S.uncertain, true); assert.equal($("parallelism-limit").value, "7");
  await $("parallelism-refresh").click();
}
// Both accepted bounds use the same route; restoring serial never presses Pause.
for (const limit of [16, 1]) {
  editLimit(String(limit)); const action = submitLimit();
  assert.deepEqual(parallelismRequests.at(-1).body, { max_parallel_tasks: limit });
  parallelismRespond({ ...S.projects[0], max_parallel_tasks: limit }); await action;
  assert.equal(S.projects[0].max_parallel_tasks, limit); assert.equal(S.queue.playing, true);
}
const pausedCapQueue = { playing: false, active_task_ids: ["still-running-a", "still-running-b"] };
S.queue = pausedCapQueue; S.projects[0].max_parallel_tasks = 7; editLimit("1");
const lowerLiveCap = submitLimit();
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 1 }); await lowerLiveCap;
assert.equal(S.queue, pausedCapQueue, "lowering below the active count neither replaces the queue nor cancels its members");
assert.equal(S.queue.playing, false, "a cap update never turns a paused project into Play");
S.queue = { playing: true, active_task_ids: [] };
editLimit("6"); const staleLimit = submitLimit(), beforeStaleRefresh = parallelismRefreshes;
S.selectedProjectId = "other-project"; S.projectEpoch++; parallelismApi.parallelismControls();
const otherMessage = $("parallelism-message").textContent;
parallelismRespond({ id: "fixture", name: "Fixture", max_parallel_tasks: 6, max_agents: 16 }); await staleLimit;
assert.equal(S.projects[0].max_parallel_tasks, 1, "late success cannot accept state from a previous project epoch");
assert.equal($("parallelism-limit").value, "3"); assert.equal($("parallelism-message").textContent, otherMessage);
assert.equal(parallelismRefreshes, beforeStaleRefresh);
S.selectedProjectId = "fixture"; S.projectEpoch++; parallelismApi.parallelismControls();
const sameProjectStale = submitLimit(), beforeStaleMessage = $("parallelism-message").textContent;
S.projectEpoch += 2; parallelismApi.parallelismControls();
parallelismRespond({ error: "Old epoch rejected" }, 409); await sameProjectStale;
assert.equal($("parallelism-message").textContent, beforeStaleMessage, "leave-and-return also fences late errors");
assert.equal($("parallelism-limit").value, "6");
// A confirmed write plus failed refresh remains a confirmed write, never a retry.
parallelismRefreshResult = false;
const savedRefreshFailure = submitLimit();
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 6 }); await savedRefreshFailure;
assert.equal(S.projects[0].max_parallel_tasks, 6);
assert.equal(S.uncertain, false);
assert.equal($("parallelism-message").classList.contains("failure"), true);
assert.equal($("roster-name").value, "Unsaved roster metadata");
// Immediate arrow saves do not depend on the clean draft's hidden typed Save.
parallelismRefreshResult = true;
assert.equal($("parallelism-save").hidden, true);
const arrowLimit = $("parallelism-more").click();
assert.deepEqual(parallelismRequests.at(-1).body, { max_parallel_tasks: 7 });
assert.equal($("parallelism-save").hidden, false);
parallelismRespond({ ...S.projects[0], max_parallel_tasks: 7 }); await arrowLimit;
assert.equal(S.projects[0].max_parallel_tasks, 7);
assert.equal($("parallelism-save").hidden, true);
// Capacity is independent of task admission and protects the actual roster count.
const capacityRequests = [];
let capacityRespond, capacityReject;
const capacityContext = {
  ...playbackContext,
  beginProjectMembershipChange: () => noop,
  controls: () => capacityApi.agentLimitControls(),
  rosterControls: noop,
  fetch: (url, init) => {
    capacityRequests.push({ url, method: init.method, body: JSON.parse(init.body) });
    return new Promise((resolve, reject) => {
      capacityRespond = (body, status = 200) => resolve({ ok: status < 300, status, text: async () => JSON.stringify(body) });
      capacityReject = reject;
    });
  },
};
const capacityDeclarations = ["el", "selectedProject", "projectManagedAgents", "isNativeTask", "message", "attempt", "upsert", "scopedPath", "request", "send", "mutate", "projectAgentLimit", "agentLimitDrafts", "agentLimitDraft", "agentLimitControls", "editAgentLimit", "saveAgentLimit", "stepLimit", "projectPlaybackUnavailable", "queueInputWait", "activeTaskIds"];
const capacityBindings = source.split("\n").filter(line => /^\s*\$\("agent-limit(?:-(?:form|less|more))?"\)\.addEventListener/.test(line)).join("\n");
const capacityApi = runInNewContext(`${capacityDeclarations.map(declaration).join("\n")}\n${capacityBindings}\n({ agentLimitControls });`, capacityContext);
S.selectedProjectId = "fixture"; S.projectEpoch++; S.projects[0].max_agents = 2;
S.managedAgents = [...roster]; S.busy = false; S.uncertain = false; S.projectLoaded = true;
S.queue = { playing: true, active_task_ids: ["active-owner"] };
capacityApi.agentLimitControls();
assert.equal($("roster-new").disabled, true, "New Agent is disabled at persisted roster capacity");
assert.equal($("agent-limit-save").disabled, false, "active work does not turn capacity into a concurrency limit");
assert.equal($("agent-limit-save").hidden, true);
const editCapacity = value => { $("agent-limit").value = value; $("agent-limit").listeners.get("input")(); };
const submitCapacity = () => $("agent-limit-form").listeners.get("submit")({ preventDefault() {} });
for (const invalid of ["1", "0", "65536", "2.5", "2e1", "+3", "03", " 3", "3 "]) {
  editCapacity(invalid);
  assert.equal($("agent-limit-save").hidden, false, "typed capacity exposes Save even before validation");
  await $("agent-limit-more").listeners.get("click")({ preventDefault() {} });
  assert.equal($("agent-limit").value, invalid, "capacity arrows do not repair invalid or below-roster drafts");
  await submitCapacity();
  assert.equal(capacityRequests.length, 0, "invalid capacity or a reduction below the roster sends nothing");
  assert.equal($("agent-limit-save").hidden, false, "invalid capacity retains its explicit Save action");
}
editCapacity("16");
const capacityAction = submitCapacity(), concurrency = S.projects[0].max_parallel_tasks;
assert.deepEqual(capacityRequests[0], { url: "/api/projects/fixture/agent-limit", method: "PUT", body: { max_agents: 16 } });
assert.equal($("agent-limit-save").hidden, false, "pending capacity retains the visible guarded draft action");
await submitCapacity(); assert.equal(capacityRequests.length, 1, "pending capacity cannot be submitted twice");
assert.equal(S.projects[0].max_agents, 2, "capacity is not changed optimistically");
capacityRespond({ ...S.projects[0], max_agents: 16 }); await capacityAction;
assert.equal(S.projects[0].max_agents, 16); assert.equal(S.projects[0].max_parallel_tasks, concurrency); assert.equal(S.queue.playing, true);
assert.equal($("roster-new").disabled, false);
assert.equal($("agent-limit-save").hidden, true);
const arrowCapacity = $("agent-limit-more").click();
assert.deepEqual(capacityRequests.at(-1).body, { max_agents: 17 });
capacityRespond({ ...S.projects[0], max_agents: 17 }); await arrowCapacity;
assert.equal(S.projects[0].max_agents, 17, "capacity arrows still save without a separate typed Save click");
assert.equal($("agent-limit-save").hidden, true);
editCapacity("17"); S.projects[0].max_agents = 18; capacityApi.agentLimitControls();
assert.equal($("agent-limit").value, "17", "snapshots preserve edited capacity");
assert.equal($("agent-limit-save").hidden, false, "snapshot refresh cannot hide Save for an edited capacity");
const rejectedCapacity = submitCapacity(); capacityRespond({ error: "Roster grew" }, 409); await rejectedCapacity;
assert.equal(S.projects[0].max_agents, 18); assert.equal(S.uncertain, false);
const unknownCapacity = submitCapacity(); capacityReject(new Error("Connection lost")); await unknownCapacity;
assert.equal(S.uncertain, true); assert.equal($("roster-new").disabled, true);
assert.equal($("agent-limit-save").hidden, false, "unknown capacity retains its guarded draft action");
S.uncertain = false; capacityApi.agentLimitControls();
const staleCapacity = submitCapacity(); S.projectEpoch += 2; capacityRespond({ ...S.projects[0], max_agents: 17 }); await staleCapacity;
assert.equal(S.projects[0].max_agents, 18, "leave-and-return fences late capacity responses");
// New task ownership follows navigation, but never silently replaces a missing owner.
S.scope = ""; S.agentFilter = "managed:named-a"; S.selectedProjectId = "fixture"; S.managedAgents = [...roster];
prerequisiteApi.openTask();
assert.equal(prerequisiteApi.taskPayload().agent_id, "named-a", "New Task defaults to the selected named owner");
const retainedTaskDraft = S.taskDraft;
S.agentFilter = "managed:deleted-owner";
assert.throws(() => prerequisiteApi.openTask(), /unavailable/i);
assert.equal(S.taskDraft, retainedTaskDraft, "unavailable default ownership leaves the existing draft intact");
for (const lane of ["unassigned", "native:read-only-pane", ""]) {
  S.agentFilter = lane; prerequisiteApi.openTask();
  assert.equal($("task-managed-agent").value, "", "native or ownerless New Task does not pick a named owner");
  await assert.rejects(prerequisiteApi.saveTask(), /Select a named agent/);
}
S.agentFilter = "unassigned"; S.managedAgents = []; prerequisiteApi.openTask();
await assert.rejects(prerequisiteApi.saveTask(), /Select a named agent/);
S.managedAgents = [...roster, { ...roster[0], id: "named-c", name: "Third" }];
S.agentFilter = "managed:named-b"; prerequisiteApi.openTask();
const selectableTaskOwners = () => $("task-managed-agent").children.filter(option => !option.disabled).map(option => option.value);
assert.deepEqual(selectableTaskOwners(), ["named-b", "named-a", "named-c"]);
$("task-managed-agent").value = "named-a"; api.taskAssignmentControls();
playbackApi.taskManagedAgentOptions();
assert.deepEqual(selectableTaskOwners(), ["named-b", "named-a", "named-c"], "polling cannot move the initial selected-first anchor");
assert.equal(prerequisiteApi.taskPayload().agent_id, "named-a");
const legacyTask = { ...managed("legacy-edit"), model: "same-model", agent_id: null };
prerequisiteApi.openTask({ id: legacyTask.id, task: legacyTask });
assert.equal(Object.hasOwn(prerequisiteApi.taskPayload(), "agent_id"), false, "editing legacy Shared ownership omits assignment");
assert.ok($("task-managed-agent").children.find(option => option.value === "").disabled);
$("task-managed-agent").value = "named-c"; api.taskAssignmentControls(); playbackApi.taskManagedAgentOptions();
assert.equal(prerequisiteApi.taskPayload().agent_id, "named-c");
assert.ok(!$("task-managed-agent").children.some(option => option.value === ""), "named assignment cannot toggle back into Shared");
S.managedAgents = roster; playbackApi.taskManagedAgentOptions();
assert.deepEqual(selectableTaskOwners(), ["named-a", "named-b"]);
assert.throws(() => prerequisiteApi.taskPayload(), /no longer available/, "a stale draft cannot submit the retired owner");
S.agentFilter = ""; S.managedAgents = []; prerequisiteApi.openTask();
assert.deepEqual(selectableTaskOwners(), []);
S.managedAgents = roster; playbackApi.taskManagedAgentOptions(); api.taskAssignmentControls();
assert.equal($("task-managed-agent").value, "", "roster arrival does not silently assign an empty draft");
$("task-managed-agent").value = roster[0].id; api.taskAssignmentControls();
assert.equal(prerequisiteApi.taskPayload().agent_id, roster[0].id, "explicit selection recovers the empty-roster draft");
// Consumer-visible routing: detached targets lose only their incoming FIFO edge.
const routingApi = runInNewContext(`${["connectionOnly", "isNativeTask", "boardEdges", "taskDropTarget", "compactRoute", "routeSegmentClear", "orthogonalRoute", "graphRouteObstacles", "planGraphLanes", "graphLoopGeometry", "edgeIdentity"].map(declaration).join("\n")}\n({ boardEdges, taskDropTarget, orthogonalRoute, planGraphLanes, graphRouteObstacles });`, {
  ...context, taskAgentKey: task => task.agent_id || "shared", visibleConnections: () => [], nativeRef: () => false,
});
S.scope = ""; S.view = "dag"; S.tasks = [managed("fifo-before"), { ...managed("detached"), trigger_mode: "connection_only" }, managed("fifo-after")];
const continuation = routingApi.boardEdges();
assert.deepEqual(Array.from(continuation, edge => [edge.source.task_id, edge.target.task_id]), [["detached", "fifo-after"]], "detachment removes the incoming arrow, not outgoing continuation");
// Rendered owner-order arrows, not adjacency in the mixed list, authorize drops.
S.tasks = ["a1", "b1", "a2", "b2", "moving"].map((id) => ({ ...managed(id), agent_id: id.startsWith("a") ? "A" : id.startsWith("b") ? "B" : "C" }));
S.view = "kanban";
assert.deepEqual(Array.from(routingApi.boardEdges(), edge => [edge.source.task_id, edge.target.task_id]), [["a1", "a2"], ["b1", "b2"]], "Kanban ordering never links an owner through hidden sibling tasks");
S.view = "dag";
S.geometry = { edges: routingApi.boardEdges() };
const fifoHit = new Element("path"); fifoHit.className = "fifo-drop-hit";
fifoHit.dataset.sourceTaskId = "a1"; fifoHit.dataset.targetTaskId = "a2";
$("board").append(fifoHit); document.elementFromPoint = () => fifoHit;
const interleavedDrag = { view: "dag", taskId: "moving", taskIds: S.tasks.map(task => task.id) };
assert.equal(routingApi.taskDropTarget({ clientX: 0, clientY: 0 }, interleavedDrag)?.kind, "fifo", "visible within-owner arrow accepts a drop despite interleaved other owners");
S.tasks[2].trigger_mode = "connection_only"; S.geometry.edges = routingApi.boardEdges();
assert.equal(routingApi.taskDropTarget({ clientX: 0, clientY: 0 }, interleavedDrag), null, "a removed FIFO arrow never remains a stale insertion target");
fifoHit.remove();
const clearRoute = routingApi.orthogonalRoute([100, 100], [500, 100], [{ left: 1000, top: 0, right: 1100, bottom: 1000 }]);
assert.deepEqual(JSON.parse(JSON.stringify(clearRoute)), [[100, 100], [500, 100]], "unrelated lanes never force a world-sized detour");
const obstacles = [{ left: 180, top: 50, right: 260, bottom: 150 }, { left: 300, top: 110, right: 350, bottom: 400 }];
const routed = routingApi.orthogonalRoute([100, 100], [500, 200], obstacles);
assert.ok(routed, "obstructed cross-lane route remains connected");
const avoids = (a, b, r) => a[0] === b[0]
  ? !(a[0] > r.left && a[0] < r.right && Math.max(a[1], b[1]) > r.top && Math.min(a[1], b[1]) < r.bottom)
  : !(a[1] > r.top && a[1] < r.bottom && Math.max(a[0], b[0]) > r.left && Math.min(a[0], b[0]) < r.right);
for (let i = 1; i < routed.length; i++) {
  assert.ok(routed[i][0] === routed[i - 1][0] || routed[i][1] === routed[i - 1][1], "all route segments are orthogonal");
  for (const obstacle of obstacles) assert.ok(avoids(routed[i - 1], routed[i], obstacle), "route clears intervening content");
}
const routePositions = new Map([["task:source", { x: 100, y: 100, width: 336, height: 80, continuationY: 900, checklist: { y: 208, width: 370, height: 600 } }], ["task:target", { x: 700, y: 120, width: 336, height: 80, continuationY: 700, loop: { y: 224, width: 320, height: 160, continuationY: 448 } }]]);
const routeGeometry = { positions: routePositions, horizontal: false };
const authored = { id: "cross-lane", source: { kind: "task", task_id: "source" }, target: { kind: "task", task_id: "target" } };
const plan = routingApi.planGraphLanes([authored], routeGeometry).get(authored);
assert.ok(plan.points, "checklist and loop obstacles still permit an authored route");
const cardObstacles = routingApi.graphRouteObstacles(routeGeometry);
for (let i = 2; i < plan.points.length - 1; i++) for (const obstacle of cardObstacles) assert.ok(avoids(plan.points[i - 1], plan.points[i], obstacle), "interior route clears cards, complete checklists and loop geometry");
// Mixed card heights must keep the ordinary FIFO entry on one horizontal axis.
S.scope = ""; S.view = "dag"; S.graphDirection = "left_to_right"; S.agentFilter = "";
S.selected = ""; S.managedAgents = []; S.pick = null; S.drag = null; S.boardKey = "";
S.geometry = null;
S.tasks = [managed("before-loop"), {
  ...managed("loop-owner"), task_kind: "agentic_loop",
  task_config: { type: "agentic_loop", end_condition: "verified", time_limit_minutes: 60 },
}];
api.renderBoard();
const beforeLoop = S.geometry.positions.get("task:before-loop"), loopOwner = S.geometry.positions.get("task:loop-owner");
assert.equal(beforeLoop.y + beforeLoop.height / 2, loopOwner.y + loopOwner.height / 2, "FIFO enters the taller loop card without a vertical kink");
// Exercise production SVG paths, not just layout: the False tail belongs to a
// real FIFO edge, never to the loop's internal True/False structure.
const loopRoutes = runInNewContext(`${["el", "svgEl", "roundedRoute", "orderedTodoRoutes", "graphTaskRight", "graphLoopGeometry", "planLanes", "planGraphLanes", "graphRouteObstacles", "compactRoute", "routeSegmentClear", "orthogonalRoute", "edgeIdentity", "bindEdgeHover", "glowEdge", "drawEdges", "drawEdge"].map(declaration).join("\n")}\n({ drawEdges, graphLoopGeometry });`, {
  ...context, nativeRef: () => false, document: { ...document, querySelectorAll: selector => S.geometry.canvas.querySelectorAll(selector) },
});
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction;
  for (const mode of ["absent", "connection_only", "fifo"]) {
    S.tasks = [S.tasks.find(task => task.id === "loop-owner")];
    if (mode !== "absent") S.tasks.push({ ...managed("successor"), trigger_mode: mode });
    S.boardKey = ""; api.renderBoard();
    const geometry = S.geometry;
    geometry.edges = routingApi.boardEdges();
    geometry.canvas.getBoundingClientRect = () => ({ left: 0, top: 0 });
    loopRoutes.drawEdges();
    const p = geometry.positions.get("task:loop-owner"), shape = loopRoutes.graphLoopGeometry(p);
    const start = `M ${shape.cx} ${shape.falseBadge.top + shape.falseBadge.height}`;
    const leavingFalse = geometry.sequential.children.filter(node => node.attributes.d?.startsWith(start) && /(?:task-loop-route|edge-path)/.test(node.attributes.class));
    assert.equal(leavingFalse.length, mode === "fifo" ? 1 : 0, `${direction}: False leaves only for an actual FIFO successor (${mode})`);
    if (mode === "fifo") assert.equal(leavingFalse[0].attributes["data-target-ref"], "task:successor", "False connects to the real successor instead of a detached stub");
  }
}
// A saved connection crossing an unrelated owner's lane has only two local
// stubs. Both portal buttons identify the opposite owner, even after rotation.
S.managedAgents = [{ ...roster[0], name: "Blue" }, { ...roster[1], name: "Middle" },
  { ...roster[1], id: "named-c", name: "Green", color: "#a6e3a1" }];
S.tasks = S.managedAgents.map((a, i) => ({ ...managed(`portal-${i}`), agent_id: a.id, assigned_agent: a }));
// The DOM surrogate has no CSS engine: check the rendered buttons' centering
// transform and actual world-space dimensions separately from the SVG points.
const graphStyles = readFileSync(join(__dirname, "../static/style.css"), "utf8");
const portalStyle = graphStyles.match(/^\.owner-portal \{([^}]+)\}/m)[1];
assert.match(portalStyle, /transform:\s*translate\(-50%,\s*-50%\)/);
assert.match(portalStyle, /width:\s*14px/);
assert.match(portalStyle, /height:\s*38px/);
assert.match(graphStyles, /\.owner-portal:is\(\[data-side="top"\], \[data-side="bottom"\]\) \{[^}]*width:\s*38px;[^}]*height:\s*14px/);
assert.match(graphStyles, /\.shared-tooltip \{[^}]*border-radius:\s*4px;[^}]*clip-path:\s*border-box;/);
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.graphDirection = direction; S.boardKey = ""; api.renderBoard();
  const g = S.geometry;
  const cross = g.horizontal ? 1 : 0;
  g.canvas.getBoundingClientRect = () => ({ left: 0, top: 0 });
  for (const [from, to] of [[0, 2], [2, 0], [0, 1], [1, 0]]) {
    const source = { kind: "task", task_id: `portal-${from}` }, target = { kind: "task", task_id: `portal-${to}` };
    g.edges = [{ ...authored, connection: { id: "saved" }, source, target }];
    loopRoutes.drawEdges();
    const portals = g.canvas.querySelectorAll(".owner-portal"), centers = portals.map(p => [parseFloat(p.style.left), parseFloat(p.style.top)]);
    if (Math.abs(to - from) === 1) {
      assert.equal(portals.length, 0, "neighbors connect without portals");
      assert.equal(g.authored.children.length, 1);
      const path = g.authored.children[0];
      assert.equal(path.attributes["data-target-ref"], refKey(target));
      assert.equal(g.hits.children.length, 1);
      assert.ok(g.hits.children[0].attributes.d.startsWith(path.attributes.d));
      continue;
    }
    assert.equal(portals.length, 2);
    assert.equal(g.authored.children.length, 2, "only the two within-owner shafts are painted");
    assert.equal(g.hits.children.length, 2);
    for (const [i, ref, otherRef] of [[0, source, target], [1, target, source]]) {
      const card = g.positions.get(refKey(ref)), other = g.positions.get(refKey(otherRef));
      const lane = g.agentLanes.find(l => l.key === card.laneKey), otherLane = g.agentLanes.find(l => l.key === other.laneKey);
      const far = otherLane.start > lane.start, portal = portals[i], center = centers[i];
      const start = parseFloat(g.horizontal ? lane.panel.style.top : lane.panel.style.left);
      const size = parseFloat(g.horizontal ? lane.panel.style.height : lane.panel.style.width);
      const border = start + (far ? size : 0);
      assert.ok(Math.abs(center[cross] - border) < 1e-9, "portal center lies on the facing lane border");
      assert.equal(portal.dataset.side, g.horizontal ? far ? "bottom" : "top" : far ? "right" : "left");
      assert.equal(portal.style["--edge"], other.laneColor);
      assert.equal(portal.dataset.tooltip, `${i ? "Origin" : "Destination"}: ${other.laneName} · ${other.taskLabel}`);
      assert.match(portal.dataset.tooltip, / · #1 /, "portals label the opposite owner's first task, not its project-global position");
      const path = g.authored.children[i], shaft = path.attributes.d.match(/-?\d+(?:\.\d+)?/g).map(Number);
      assert.deepEqual(i ? shaft.slice(0, 2) : shaft.slice(-2), center, "shaft joins the mouth center");
      assert.ok(g.hits.children[i].attributes.d.startsWith(path.attributes.d), "hit follows the visible shaft");
      assert.ok(shaft.every((v, j) => j % 2 !== cross || (v >= start - 1e-9 && v <= start + size + 1e-9)), "shaft stays within its owner");
      portal.dispatchEvent({ type: "pointerenter" });
      assert.ok([...portals, ...g.authored.children].every(n => n.classList.contains("hovered")));
      portal.dispatchEvent({ type: "pointerleave" });
      assert.ok([...portals, ...g.authored.children].every(n => !n.classList.contains("hovered")));
    }
  }
}
// Independent condition drafts serialize every enabled section, with one shared
// destination identity and an explicitly selected destination-set operator.
const conditionFields = new Map(), conditionRows = [];
const conditionNode = id => {
  if (!conditionFields.has(id)) conditionFields.set(id, { value: "", children: [] });
  return conditionFields.get(id);
};
const conditionKinds = ["human", "linked_code", "pre_coded", "llm_judge"];
const conditionSections = [...conditionKinds, "unconditional"];
const conditionSource = { kind: "task", task_id: "source" };
const conditionTargets = [{ kind: "task", task_id: "first" }, { kind: "task", task_id: "second" }];
const conditionIds = ["00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002"];
const conditionState = { busy: false, uncertain: false, scope: "", connections: [],
  connectionDraft: { source: conditionSource, enabled: ["human"], combination: "and", conditions: {}, draftId: "draft" } };
for (const kind of conditionSections) {
  conditionState.connectionDraft.conditions[kind] = { normalReturns: [], linkedDirectory: null, defaultFile: "" };
  conditionNode(`connection-${kind}-language`).value = kind === "linked_code" ? "javascript" : "python";
  conditionNode(`connection-${kind}-report-mode`).value = "written";
  conditionNode(`connection-${kind}-model`).value = `provider/${kind}`;
  if (["linked_code", "pre_coded", "llm_judge"].includes(kind)) {
    conditionNode(`connection-${kind}-options`).children = conditionIds.map((id, index) => {
      const fields = { condition: { value: `${kind} criterion ${index + 1}` }, "return-value": { value: String(index + 1) } };
      return { dataset: { optionId: id }, querySelector: selector => fields[selector.match(/data-field="([^"]+)"/)[1]] };
    });
  }
}
for (const [index, id] of conditionIds.entries()) conditionRows.push({
  dataset: { optionId: id },
  querySelector: selector => selector === "select" ? { value: refKey(conditionTargets[index]) } : { value: `Authored label ${index + 1}` },
});
conditionNode("connection-normal-label").value = "Keep working";
conditionNode("connection-human-description").value = "Explain choices to the human";
conditionNode("connection-human-report-mode").value = "generated";
conditionNode("connection-llm_judge-description").value = "Judge against the evidence";
const conditionContext = {
  S: conditionState, $: id => id === "connection-options" ? { children: conditionRows } : conditionNode(id),
  CONNECTION_KINDS: conditionKinds, CONNECTION_SECTIONS: conditionSections, TextEncoder, MAX_CONNECTIONS_PER_SIDE: 5,
  refKey, sameRef: context.sameRef, requireModel: value => value, requireProjectBinding: noop,
  connectionItems: () => [conditionSource, ...conditionTargets].map((ref, index) => ({ ref, title: `Task ${index}` })),
  saved: () => null, scopeRef: () => true, connectionDegrees: noop, assertDegrees: noop,
  invalidateGeneration: noop, connectionControls: noop, message: noop,
  request: async () => ({ code_directory: "/managed", max_traversals: 300, timeout_seconds: 1000 }),
};
const conditionApi = runInNewContext(`${["conditionField", "switchConnectionKind", "codeExtension", "updateDefaultFile", "loadConnectionDefaults", "scalarKey", "linkedReturn", "labelEncoder", "connectionLabel", "connectionConfig", "connectionProjection"].map(declaration).join("\n")}\n({ switchConnectionKind, loadConnectionDefaults, updateDefaultFile, connectionConfig, connectionProjection });`, conditionContext);
conditionApi.switchConnectionKind("llm_judge");
await conditionApi.loadConnectionDefaults(conditionState.connectionDraft);
let composed = JSON.parse(JSON.stringify(conditionApi.connectionConfig()));
assert.equal(composed.kind, "composite");
assert.equal(composed.composition.operator, "and");
assert.deepEqual(composed.composition.conditions.map(condition => condition.kind), ["human", "llm_judge"]);
assert.equal(composed.composition.conditions[0].description, "Explain choices to the human");
assert.equal(composed.composition.conditions[0].human_message_mode, "generated");
assert.equal(composed.composition.conditions[1].description, "Judge against the evidence");
assert.equal(composed.composition.conditions[1].criteria[conditionIds[1]], "llm_judge criterion 2");
assert.equal(composed.normal_label, "Keep working");
assert.deepEqual(composed.options.map(option => option.label), ["Authored label 1", "Authored label 2"]);
assert.ok(composed.options.every(option => option.condition === undefined));
conditionApi.switchConnectionKind("human");
assert.equal(conditionApi.connectionConfig().kind, "llm_judge");
conditionApi.switchConnectionKind("human");
conditionApi.switchConnectionKind("linked_code");
assert.equal(conditionNode("connection-linked_code-file-path").value, "/managed/draft/connection.js", "late defaults initialize each code condition using its own language");
conditionNode("connection-linked_code-language").value = "typescript";
conditionApi.updateDefaultFile("linked_code");
assert.equal(conditionNode("connection-linked_code-file-path").value, "/managed/draft/connection.ts");
conditionNode("connection-linked_code-file-path").value = "/authored/rule.ts";
conditionNode("connection-linked_code-language").value = "javascript";
conditionApi.updateDefaultFile("linked_code");
assert.equal(conditionNode("connection-linked_code-file-path").value, "/authored/rule.ts", "language changes never replace authored paths");
conditionApi.switchConnectionKind("pre_coded");
conditionState.connectionDraft.combination = "or";
composed = JSON.parse(JSON.stringify(conditionApi.connectionConfig()));
assert.equal(composed.composition.operator, "or");
assert.deepEqual(composed.composition.conditions.map(condition => condition.kind), conditionKinds);
const projection = JSON.parse(JSON.stringify(conditionApi.connectionProjection(composed, "pre_coded")));
assert.equal(projection.kind, "pre_coded");
assert.equal(projection.composition, undefined, "generation receives only its single-condition projection");
assert.equal(projection.options[0].condition, "pre_coded criterion 1");
assert.deepEqual(projection.code.mappings, [
  { value: 0, choice: "normal" }, { value: 1, choice: conditionIds[0] }, { value: 2, choice: conditionIds[1] },
]);
for (const kind of conditionKinds) conditionApi.switchConnectionKind(kind);
const unconditional = conditionApi.connectionConfig();
assert.equal(unconditional.kind, "unconditional");
assert.equal(unconditional.model, null);
assert.equal(unconditional.code, null);
assert.equal(unconditional.composition, undefined);
conditionApi.switchConnectionKind("llm_judge");
assert.equal(conditionApi.connectionConfig().description, "Judge against the evidence", "disabling all conditions retains their authored drafts");
conditionNode("connection-llm_judge-options").children[1].querySelector('[data-field="condition"]').value = "";
assert.throws(() => conditionApi.connectionConfig(), /routing condition/, "every enabled Judge destination needs its own criterion");

// Re-selecting the current operator must not discard an approved generation.
const operatorGroup = new Element("div");
const operatorState = { busy: false, uncertain: false, connectionDraft: { combination: "and", generation: { id: "approved", status: "succeeded" } } };
const operatorSetup = source.slice(source.indexOf("const editorKindButtons ="), source.indexOf("const taskKinds ="));
const operatorBinding = source.slice(source.indexOf('editorKindButtons($("connection-combination")'), source.indexOf('for (const eventName of ["input", "change"]) $("connection-form")'));
runInNewContext(`${declaration("el")}\n${operatorSetup}\n${operatorBinding}`, {
  S: operatorState, document, $: () => operatorGroup,
  invalidateGeneration: () => { operatorState.connectionDraft.generation = null; },
});
operatorGroup.children[0].click();
assert.equal(operatorState.connectionDraft.generation.id, "approved", "reselecting AND retains the approved generated result");
operatorGroup.children[1].click();
assert.equal(operatorState.connectionDraft.combination, "or");
assert.equal(operatorState.connectionDraft.generation, null, "changing the operator invalidates its old generated approval");
operatorState.uncertain = true;
operatorGroup.children[0].click();
assert.equal(operatorState.connectionDraft.combination, "or", "uncertain save keeps the reconciliable operator unchanged");

// Exercise the shared capture handler with real DOM ordering and deterministic
// geometry, including a scroll body extending below its fixed footer.
class MenuControl extends Element {
  constructor(tag, x = 0, y = 0, width = 90, height = 30) {
    super(tag); this.rect = { left: x, top: y, width, height }; this.value = "";
    this.selectionStart = this.selectionEnd = 0; this.activations = 0;
  }
  matches(selector) {
    if (selector.startsWith(":disabled,")) return Boolean(this.disabled || this.hidden || this.type === "hidden" || (this.tabIndex === -1 && !["BUTTON", "INPUT", "SELECT", "TEXTAREA"].includes(this.tagName)));
    return selector.split(/,\s*/).some(part => {
      if (part === "[tabindex]") return this.tabIndex !== undefined;
      if (part === "[contenteditable='true']") return Boolean(this.isContentEditable);
      const typed = part.match(/^input\[type='([^']+)'\]$/);
      if (typed) return this.tagName === "INPUT" && this.type === typed[1];
      return super.matches(part);
    });
  }
  getBoundingClientRect() { return this.rect; }
  getClientRects() { for (let node = this; node; node = node.parentElement) if (node.hidden) return []; return [this.rect]; }
  focus() { menuDocument.activeElement = this; }
  scrollIntoView() { this.revealed = true; }
  click() { if (!this.disabled) { this.activations++; return super.click(); } }
}
const menuDocument = { body: new MenuControl("body"), activeElement: null, createElement: tag => new MenuControl(tag) };
const menuState = { drag: null, projectOpen: false };
const menuApi = runInNewContext(`${["menuTextKeepsArrow", "menuControlRows", "bindMenuSelector", "adjustMenuSelector", "navigateMenu", "el", "menuSelector", "cycleRosterColor"].map(declaration).join("\n")}\n({ navigateMenu, bindMenuSelector, menuSelector });`, {
  S: menuState, document: menuDocument, Element: MenuControl,
  $,
  Event: class { constructor(type, options = {}) { this.type = type; Object.assign(this, options); } },
  MutationObserver: class { constructor(callback) { this.callback = callback; } observe() {} },
});
const menu = new MenuControl("dialog"), menuButtons = [];
menuDocument.body.append(menu);
const addMenuControl = (tag, x, y, width = 90, height = 30) => {
  const control = new MenuControl(tag, x, y, width, height); menu.append(control);
  if (tag === "button") menuButtons.push(control);
  return control;
};
const menuClose = addMenuControl("button", 300, 0);
const menuLess = addMenuControl("button", 0, 40, 30), menuNumber = addMenuControl("input", 40, 40, 60), menuMore = addMenuControl("button", 110, 40, 30);
menuNumber.value = "2"; menuNumber.type = "text"; menuNumber.selectionStart = menuNumber.selectionEnd = 1;
const menuTypes = [addMenuControl("button", 0, 80), addMenuControl("button", 100, 80)];
const menuSelectorPrevious = addMenuControl("button", 0, 120, 30), menuSelector = addMenuControl("select", 40, 120), menuSelectorNext = addMenuControl("button", 140, 120, 30);
const menuText = addMenuControl("textarea", 0, 160, 300, 90); menuText.value = "first\nsecond";
const menuAgentA = addMenuControl("button", 0, 900, 200), menuPermissionA = addMenuControl("button", 220, 900);
const menuAgentB = addMenuControl("button", 0, 970, 200), menuPermissionB = addMenuControl("button", 220, 970);
const menuFooter = rosterActionIds.map((id, index) => {
  const button = addMenuControl("button", index * 160, 350, 150); button.id = id; return button;
});
const menuHidden = addMenuControl("button", 0, 400); menuHidden.hidden = true;
const menuDisabled = addMenuControl("button", 100, 400); menuDisabled.disabled = true;
const menuKey = (key, flags = {}) => {
  const event = { key, target: menuDocument.activeElement, preventDefault() { this.defaultPrevented = true; }, stopImmediatePropagation() { this.stopped = true; }, ...flags };
  menuApi.navigateMenu(event); return event;
};
menuLess.focus(); menuKey("ArrowRight");
assert.equal(menuDocument.activeElement, menuNumber);
menuKey("ArrowRight", { repeat: true }); assert.equal(menuDocument.activeElement, menuMore);
assert.equal(menuNumber.value, "2", "directional number navigation never adjusts or saves its draft");
menuTypes[0].focus(); menuKey("ArrowRight"); assert.equal(menuDocument.activeElement, menuTypes[1]);
menuSelectorPrevious.focus(); menuKey("ArrowRight"); assert.equal(menuDocument.activeElement, menuSelector);
menuKey("ArrowRight"); assert.equal(menuDocument.activeElement, menuSelectorNext, "selector values and both arrow buttons are directional targets");
menuAgentA.focus(); menuKey("ArrowDown", { repeat: true }); assert.equal(menuDocument.activeElement, menuAgentB);
menuKey("ArrowDown", { repeat: true }); assert.equal(menuDocument.activeElement, menuFooter[0], "Down leaves the last agent and reaches the footer");
menuKey("ArrowRight"); menuKey("ArrowRight"); assert.equal(menuDocument.activeElement, menuFooter[2]);
assert.equal(menuFooter[2].revealed, true, "focused targets reveal themselves without activating");
assert.equal(menuDocument.activeElement.id, "roster-edit-selected", "directional navigation reaches Edit between Details and Delete");
assert.equal(menuKey("Enter").defaultPrevented, undefined, "Edit keeps native keyboard activation");
menuKey("ArrowRight"); assert.equal(menuDocument.activeElement.id, "roster-delete-selected");
menuKey("ArrowRight"); assert.equal(menuDocument.activeElement.id, "roster-close-footer");
menuKey("ArrowLeft"); menuKey("ArrowLeft");
menuKey("ArrowDown"); assert.equal(menuDocument.activeElement, menuFooter[2], "disabled and hidden controls are skipped");
menuKey("ArrowUp"); assert.equal(menuDocument.activeElement, menuPermissionB, "vertical movement follows the adjacent row and nearest column");
assert.equal(menuButtons.reduce((sum, button) => sum + button.activations, 0), 0, "movement never activates menu buttons or selects roster agents");
menuNumber.focus(); menuNumber.selectionStart = menuNumber.selectionEnd = 0;
assert.equal(menuKey("ArrowRight").defaultPrevented, undefined, "number text retains ordinary caret motion inside its value");
menuText.focus(); menuText.selectionStart = menuText.selectionEnd = 6;
assert.equal(menuKey("ArrowUp").defaultPrevented, undefined, "multiline cursor motion is preserved");
assert.equal(menuKey("Enter").defaultPrevented, undefined, "multiline Enter remains a newline");
menuText.selectionStart = menuText.selectionEnd = menuText.value.length;
menuKey("ArrowDown"); assert.equal(menuDocument.activeElement, menuAgentA, "the text boundary reaches the next control");
for (const flag of ["shiftKey", "ctrlKey", "altKey", "metaKey", "isComposing"]) {
  menuText.focus(); assert.equal(menuKey("ArrowDown", { [flag]: true }).defaultPrevented, undefined);
  assert.equal(menuDocument.activeElement, menuText);
}
const menuCheckbox = addMenuControl("input", 0, 430); menuCheckbox.type = "checkbox"; menuCheckbox.focus();
menuKey("Enter"); menuKey("Enter", { repeat: true });
assert.equal(menuCheckbox.activations, 1, "Enter activates an option once, without held-key resubmission");
menuAgentA.focus(); assert.equal(menuKey("Enter").defaultPrevented, undefined, "buttons retain their native Enter activation");
// Exercise actual production selector arrows and change events, not a parallel
// cycling implementation. Disabled choices, focus ownership and editable text
// are observable contracts shared by every menuSelector caller.
const choiceLabel = new MenuControl("label"), choice = new MenuControl("select");
choiceLabel.append(choice); menu.append(choiceLabel);
choice.options = ["first", "blocked", "last"].map(value => ({ value, disabled: value === "blocked", get selected() { return choice.value === value; } }));
choice.value = "first";
let changedChoice = "";
choice.addEventListener("change", () => { changedChoice = choice.value; });
menuApi.menuSelector(choice);
const choiceGroup = choice.parentElement, choicePrevious = choiceGroup.children[0], choiceNext = choiceGroup.children[2];
choicePrevious.rect = { left: 0, top: 500, width: 30, height: 30 };
choiceNext.rect = { left: 140, top: 500, width: 30, height: 30 };
choicePrevious.focus = choiceNext.focus = function () { menuDocument.activeElement = this; };
choiceNext.focus(); menuKey("ArrowRight", { shiftKey: true });
assert.equal(choice.value, "last", "Shift adjusts the owning selector rather than the focused arrow's direction");
assert.equal(changedChoice, "last", "cycling reaches the existing authored change listener");
assert.equal(menuDocument.activeElement, choiceNext, "cycling preserves per-button Enter focus");
menuKey(">");
assert.equal(choice.value, "first", "literal adjustment wraps enabled choices");
choice.focus(); menuKey("<");
assert.equal(choice.value, "last");
for (const flag of ["ctrlKey", "altKey", "metaKey", "isComposing"]) {
  assert.equal(menuKey("ArrowLeft", { shiftKey: true, [flag]: true }).defaultPrevented, undefined);
  assert.equal(choice.value, "last", `${flag} editing never cycles`);
}
const numberLabel = new MenuControl("label"), spinner = new MenuControl("input");
spinner.type = "number"; spinner.min = "1"; spinner.max = "10"; spinner.value = "4";
Object.defineProperty(spinner, "valueAsNumber", { get() { return Number(this.value); } });
spinner.stepUp = direction => { spinner.value = String(Math.max(1, Math.min(10, Number(spinner.value) + direction))); };
numberLabel.append(spinner); menu.append(numberLabel); menuApi.menuSelector(spinner);
spinner.focus();
assert.equal(menuKey("ArrowLeft", { shiftKey: true }).defaultPrevented, true, "adjustment suppresses native number defaults");
assert.equal(spinner.value, "3", "number selectors step exactly once");
assert.equal(menuDocument.activeElement, spinner);
const colorGroup = new MenuControl("div"), colorPrevious = new MenuControl("button"), colorText = new MenuControl("input"), colorNext = new MenuControl("button");
colorText.type = "text"; colorText.value = "#89b4fa"; colorText.selectionStart = colorText.selectionEnd = 3;
colorGroup.append(colorPrevious, colorText, colorNext); menu.append(colorGroup);
menuApi.bindMenuSelector(colorGroup, colorPrevious, colorText, colorNext);
colorText.focus();
assert.equal(menuKey("ArrowLeft", { shiftKey: true }).defaultPrevented, undefined, "editable hex keeps native Shift text selection");
assert.equal(menuKey("<").defaultPrevented, undefined, "editable hex keeps literal text input");
assert.equal(menuDocument.activeElement, colorText);
const focusGroup = new Element("div"), focusPieces = [new Element("button"), new Element("select"), new Element("button")], outside = new Element("button");
focusGroup.append(...focusPieces, outside);
menuApi.bindMenuSelector(focusGroup, ...focusPieces);
for (const piece of focusPieces) {
  piece.focus();
  assert.equal(focusGroup.classList.contains("selector-selected"), true, "each internal focus selects the entire triplet");
  assert.equal(document.activeElement, piece, "group selection does not replace internal activation focus");
}
outside.focus();
assert.equal(focusGroup.classList.contains("selector-selected"), false, "Save/adjacent buttons do not select the triplet");
focusGroup.dispatchEvent({ type: "pointerover", target: focusPieces[0] });
assert.equal(focusGroup.classList.contains("selector-selected"), false, "hover alone never becomes selection");

// Start with no implicit UA click focus. Dispatch through the registered
// production capture listener, then through the actual choice/render bindings.
{
  const html = readFileSync(join(__dirname, "../static/index.html"), "utf8");
  const controls = new Map(), node = id => {
    if (!controls.has(id)) controls.set(id, Object.assign(new MenuControl("div"), { id }));
    return controls.get(id);
  };
  const dialog = new MenuControl("dialog"), group = node("task-kinds"), select = node("task-kind");
  dialog.append(group);
  for (const field of [select, node("task-model")]) new MenuControl("label").append(field);
  select.options = [...html.match(/<select id="task-kind">([\s\S]*?)<\/select>/)[1]
    .matchAll(/<option value="([^"]+)">([^<]+)<\/option>/g)].map(([, value, textContent]) => ({ value, textContent }));
  assert.deepEqual(select.options.map(option => option.value), ["standard", "agentic_loop", "prompt_user_to_complete_task", "ask_user"]);
  const deletion = html.match(/<button\b[^>]*\bid="delete-task"[^>]*>[^<]*<\/button>/)[0];
  assert.match(deletion, />Delete<\/button>/);
  assert.doesNotMatch(deletion, /\b(?:title|data-tooltip)=/);
  assert.doesNotMatch(source, /setTooltip\(\$\("delete-task"\)/);

  const focusBindings = new Map(), host = {
    ...menuDocument, get activeElement() { return menuDocument.activeElement; },
    addEventListener(type, handler, capture) { assert.equal(capture, true); focusBindings.set(type, handler); },
    querySelector: () => null,
  };
  const state = { taskDraft: {}, userPresence: { mode: "active" } };
  let resolveWrite;
  const presence = node("presence-control"), modes = ["afk", "active"].map(mode => {
    const button = new MenuControl("button"); button.dataset.segment = mode; presence.append(button); return button;
  });
  const ctx = {
    document: host, $: node, taskKinds: group, S: state, taskImages: node("task-images"), taskTriggerFields: node("trigger-fields"),
    taskTriggerSelect: node("trigger-mode"), taskAgentHelp: node("agent-help"), taskImageComposer: { render: noop },
    taskMenuLabels: noop, taskAssignmentControls: noop, renderTaskPrerequisites: noop, updateTriggerPreview: noop, activeTaskIds: () => [],
    tooltipOwner: null, interventions: { readEpoch: 0 },
    mutate: async (path, method, body, accept) => {
      assert.equal(path, "/api/presence"); assert.equal(method, "PUT");
      modes.forEach(button => { button.disabled = true; }); host.body.focus();
      await new Promise(resolve => { resolveWrite = resolve; }); accept(body);
      modes.forEach(button => { button.disabled = false; });
    },
  };
  const lines = source.split("\n");
  const bindings = lines.filter(line => line.startsWith("  editorKindButtons(taskKinds,")
    || line.startsWith('  document.addEventListener("click", focusClickedButton,') || line.startsWith('  setTooltip($("presence-'));
  const presenceStart = source.indexOf('  bindSegments($("presence-control")');
  const presenceBinding = source.slice(presenceStart, source.indexOf('  $("scope").addEventListener("change"', presenceStart));
  const renderFields = runInNewContext(`${["el", "editorKindButtons", "focusClickedButton", "taskFields", "bindSegments", "renderSegments", "acceptPresence", "setTooltip"].map(declaration).join("\n")}\n${bindings.join("\n")}\n${presenceBinding}\ntaskFields`, ctx);
  const click = (target, detail = 1) => {
    const event = { type: "click", target, bubbles: true, detail };
    focusBindings.get("click")(event); target.dispatchEvent(event);
  };
  const buttons = group.children;
  select.value = "standard"; renderFields();
  for (const [index, button] of buttons.entries()) {
    button.rect.left = 100 * index;
    click(button.children[0]); // wrapped label, not just the outer button
    assert.equal(host.activeElement, button);
    assert.equal(select.value, button.dataset.taskKind);
    assert.equal(node("task-dialog").dataset.taskKind, select.value);
    assert.deepEqual(buttons.map(b => b.getAttribute("aria-pressed")), buttons.map(b => String(b === button)));
  }
  menuKey("ArrowLeft"); renderFields();
  assert.equal(host.activeElement, buttons[2]); assert.equal(select.value, "ask_user");
  assert.equal(buttons[3].getAttribute("aria-pressed"), "true", "rerender keeps the active kind separate from the arrow target");
  buttons[2].click(); assert.equal(select.value, "prompt_user_to_complete_task", "activate the arrow target, not the old kind");
  buttons[1].disabled = true; click(buttons[1].children[0]);
  assert.equal(host.activeElement, buttons[2]); assert.equal(select.value, "prompt_user_to_complete_task");
  buttons[0].dispatchEvent({ type: "pointerover", bubbles: true });
  assert.equal(host.activeElement, buttons[2]); assert.equal(select.value, "prompt_user_to_complete_task");
  focusBindings.get("click")({ target: choicePrevious, detail: 0 });
  assert.equal(host.activeElement, buttons[2], "forwarded selector adjustments do not take pointer focus");

  for (const [mode, description] of [["afk", "Deletes Ask User and Prompt User to Complete Task tasks when they reach execution."], ["active", "Allows Ask prompts and task-completion requests."]]) {
    assert.equal(node(`presence-${mode}`).dataset.tooltip, description);
    assert.equal(node(`presence-${mode}`).getAttribute("aria-description"), description);
  }
  click(modes[0]); assert.equal(host.activeElement, host.body);
  resolveWrite(); await new Promise(resolve => setImmediate(resolve));
  assert.equal(host.activeElement, modes[0]); assert.equal(modes[0].getAttribute("aria-pressed"), "true");
  click(modes[1]); buttons[0].focus();
  resolveWrite(); await new Promise(resolve => setImmediate(resolve));
  assert.equal(host.activeElement, buttons[0], "a later presence reply must not steal focus");
  assert.equal(modes[1].getAttribute("aria-pressed"), "true");
}

// A complete edit is accepted only after the exact runtime-backed response.
const modelState = {
  selectedProjectId: "fixture", projectEpoch: 1, scope: "", busy: false, uncertain: false,
  tasks: [{ ...managed("model-task"), agent_id: roster[0].id, assigned_agent: roster[0] }],
  managedAgents: [{ ...roster[0], paused: true }], queue: { playing: false }, projectStates: new Map(),
  rosterDraft: { id: roster[0].id }, models: [{ selector: "provider/new-model" }],
};
const modelRequests = [];
let modelRespond, modelDiscarded = false;
const modelContext = {
  ...playbackContext, S: modelState, controls: noop, render: noop, refresh: async () => true,
  requireProjectBinding: noop, discardEditor: () => { modelDiscarded = true; },
  editRoster: noop, showRosterOverview: noop,
  fetch: (url, init) => {
    modelRequests.push({ url, method: init.method, body: JSON.parse(init.body) });
    return new Promise(resolve => { modelRespond = (agent, status = 200) => resolve({ ok: status === 200, status, text: async () => JSON.stringify(agent) }); });
  },
};
const modelApi = runInNewContext(`${["projectManagedAgents", "requireModel", "saveRoster", "mutate", "request", "send", "scopedPath", "upsert", "message"].map(declaration).join("\n")}\n({ saveRoster });`, modelContext);
$("roster-name").value = "Edited owner"; $("roster-color").value = "#abcdef"; $("roster-model").value = "provider/new-model";
const modelBefore = modelState.managedAgents[0], modelDraft = modelState.rosterDraft;
const editedOwner = { ...modelBefore, name: "Edited owner", color: "#abcdef", model: "provider/new-model" };
const modelSave = modelApi.saveRoster();
assert.deepEqual(modelRequests[0], { url: "/api/managed-agents/named-a?project_id=fixture", method: "PUT", body: { name: "Edited owner", color: "#abcdef", model: "provider/new-model" } });
assert.equal(modelState.managedAgents[0], modelBefore); assert.equal(modelDiscarded, false);
modelRespond(editedOwner); await modelSave;
assert.equal(modelState.managedAgents[0].id, modelBefore.id);
assert.equal(modelState.managedAgents[0].model, "provider/new-model");
assert.equal(modelState.tasks[0].assigned_agent.model, "provider/new-model");
assert.equal(modelState.managedAgents[0].paused, true); assert.equal(modelState.queue.playing, false);
assert.equal(modelDiscarded, true);
modelDiscarded = false;
$("roster-model").value = "provider/unavailable";
await assert.rejects(modelApi.saveRoster(), /credential/i);
assert.equal(modelRequests.length, 1); assert.equal(modelDiscarded, false);
$("roster-model").value = "provider/new-model";
const modelRejected = assert.rejects(modelApi.saveRoster(), /active/i);
modelRespond({ error: "Agent has active assigned work" }, 409); await modelRejected;
assert.equal(modelState.uncertain, false); assert.equal(modelState.rosterDraft, modelDraft); assert.equal(modelDiscarded, false);
const modelUnconfirmed = assert.rejects(modelApi.saveRoster(), /confirm/i);
modelRespond({ ...editedOwner, model: "provider/old-model" }); await modelUnconfirmed;
assert.equal(modelState.uncertain, true); assert.equal(modelDiscarded, false);
assert.equal(modelState.managedAgents[0].model, "provider/new-model", "an unconfirmed response cannot overwrite the last confirmed model");

// Live workspace identity, not task evidence, owns idle board lanes.
const cycleLiveOwner = runInNewContext(`${declaration("cycleAgentFilter")}\ncycleAgentFilter`, { ...context, agentFilterChoices: api.agentFilterChoices, setAgentFilter: api.setAgentFilter });
for (const direction of ["top_to_bottom", "left_to_right"]) {
  S.selectedProjectId = "fixture"; S.projectEpoch++; S.projectLoaded = true; S.hierarchyAvailable = true;
  S.projects = [{ id: "fixture", workspace_binding: { status: "ready", workspace_id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation", durable_id: "fixture-durable" } }];
  S.managedAgents = [roster[0], { ...roster[1], project_id: "foreign-project" }];
  S.hierarchy = {
    workspaces: [{ id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation" }],
    agents: [
      { id: "native-idle", pane_id: "native-idle", workspace_id: "fixture-workspace", tab_id: "idle-tab", name: "Idle native", managed_agent_id: null },
      { id: "managed-runtime", pane_id: "managed-runtime", workspace_id: "fixture-workspace", tab_id: "owned-tab", name: "Runtime name", managed_agent_id: roster[0].id },
      { id: "foreign-live", pane_id: "foreign-live", workspace_id: "foreign-workspace", name: "Foreign native", managed_agent_id: null },
    ],
  };
  S.tasks = []; S.connections = []; S.queue = {}; S.selected = ""; S.selectedEdge = ""; S.agentFilter = "";
  S.view = "dag"; S.scope = ""; S.graphDirection = direction; S.busy = false; S.uncertain = false; S.pick = null; S.drag = null;
  $("roster-dialog").open = false;
  api.renderBoard();
  assert.deepEqual(Array.from(S.geometry.agentLanes, lane => lane.key), ["managed:named-a", "native:native-idle"]);
  assert.equal(S.geometry.positions.size, 0, "zero-task graph renders real lanes without placeholder tasks");
  cycleLiveOwner(1);
  assert.equal(S.agentFilter, "native:native-idle", "header cycling reaches hierarchy-only owners");
  assert.equal(S.selected, "");
  const nativeColor = $("agent-filter-control").style["--agent-accent"];
  const task = { ...observed("native-last", "Prompt", false), project_id: "fixture", native_source: { agent_id: "native-idle", tab_id: "idle-tab", agent_name: "Old native name", endpoint: "http://fixture", workspace_durable_id: "fixture-durable" } };
  S.tasks = [task]; api.renderBoard();
  assert.equal(S.geometry.agentLanes.length, 2, "live and observed identity share one lane");
  S.tasks = []; api.renderBoard();
  assert.equal(S.agentFilter, "native:native-idle", "deleting the last task retains its live owner selection");
  assert.equal($("agent-filter-control").style["--agent-accent"], nativeColor);
  S.hierarchy.agents[0].name = "Renamed idle";
  api.renderBoard();
  assert.equal(S.geometry.agentLanes.find(lane => lane.key === "native:native-idle").name, "Renamed idle", "hierarchy metadata invalidates retained geometry");
  S.tasks = [task]; S.hierarchy.agents.shift(); api.renderBoard();
  assert.equal(S.agentFilter, "managed:named-a", "a vanished idle selection falls back to the roster even when its task remains");
  assert.deepEqual(Array.from(S.geometry.agentLanes, lane => lane.key), ["managed:named-a", "unassigned"], "a vanished native owner cannot retain a named Graph lane");
  assert.equal(S.geometry.positions.has("task:native-last"), true);
  S.tasks = []; api.renderBoard();
  assert.equal(S.agentFilter, "managed:named-a", "absent idle owners are removed once no task remains");
  const observation = { ...task, id: "typed-in-managed", native_source: { ...task.native_source, agent_id: "managed-runtime", tab_id: "owned-tab", agent_name: "Runtime name" } };
  S.tasks = [observation]; S.selected = "task:typed-in-managed"; api.renderBoard();
  assert.equal(api.taskAgentKey(observation), "managed:named-a", "live managed counterparts use their roster identity");
  assert.equal(S.geometry.agentLanes.length, 1, "ordinary read-only observations do not duplicate managed runtime lanes");
  assert.equal(S.agentFilter, "managed:named-a");
  assert.throws(() => api.requireManagedTask(observation), /non-executable/, "lane identity never changes native execution authority");
  S.tasks = []; S.selected = ""; S.hierarchy.workspaces[0].server_incarnation = "replacement";
  S.managedAgents = []; api.renderBoard();
  assert.equal(api.agentFilterChoices().length, 0, "recycled workspace IDs cannot expose another incarnation's agents");
  assert.equal(S.geometry.agentLanes.length, 0);
}

// Older backends may omit managed_agent_id. A retained completed managed task
// corroborates display ownership only while its exact runtime is still live.
const identityApi = runInNewContext(`${["projectManagedAgents", "projectBinding", "selectedProject", "bindingReady", "projectLiveAgents", "projectDisplayOwner", "projectBoardAgents", "projectNativeAgents", "taskAgentLane", "taskAgentKey", "agentPlaybackLabel", "agentLaneColor"].map(declaration).join("\n")}\n({ projectNativeAgents, taskAgentLane });`, context);
const ownerFixture = () => {
  S.selectedProjectId = "fixture"; S.projectEpoch++; S.projectLoaded = true; S.hierarchyAvailable = true;
  S.projects = [{ id: "fixture", workspace_binding: { status: "ready", workspace_id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation", durable_id: "fixture-durable" } }];
  const owner = { ...roster[0], project_id: "fixture", name: "Trackr Dev Orchestrator", color: "#f0a070" };
  const live = { id: "owner-pane", pane_id: "owner-pane", workspace_id: "fixture-workspace", tab_id: "owner-tab", name: "Trackr Dev.Trackr Dev Orchestrator 1", managed_agent_id: null };
  const completed = { ...managed("completed-managed"), project_id: "fixture", agent_id: owner.id, assigned_agent: owner, status: "done", agent_binding: { agent_id: live.id, tab_id: live.tab_id, name: live.name, model: owner.model } };
  const prompt = (id, steering) => ({ ...observed(id, "Subsequent native work", steering), project_id: "fixture", native_source: { ...observed(id, "", steering).native_source, agent_id: live.id, tab_id: live.tab_id, agent_name: live.name, endpoint: "http://fixture", workspace_durable_id: "fixture-durable" } });
  const ordinary = prompt("subsequent-ordinary", false), steering = prompt("subsequent-steering", true);
  S.managedAgents = [owner]; S.hierarchy = { workspaces: [{ id: "fixture-workspace", endpoint: "http://fixture", server_incarnation: "fixture-incarnation" }], agents: [live] };
  S.tasks = [completed, ordinary, steering]; S.connections = []; S.queue = {}; S.scope = ""; S.view = "dag"; S.selected = ""; S.agentFilter = ""; S.selectedEdge = ""; S.pick = null; S.drag = null; S.busy = false; S.uncertain = false;
  return { owner, live, completed, ordinary, steering };
};
for (const view of ["dag", "kanban"]) {
  const fixture = ownerFixture(), snapshot = JSON.stringify(S.tasks);
  S.view = view; api.renderBoard();
  assert.deepEqual(Array.from(api.agentFilterChoices(), choice => [choice.key, choice.name, choice.count]), [["managed:named-a", "Trackr Dev Orchestrator", 3]], "completed managed work and later observations expose one canonical owner filter");
  if (view === "dag") assert.deepEqual(Array.from(S.geometry.agentLanes, lane => [lane.key, lane.name]), [["managed:named-a", "Trackr Dev Orchestrator"]]);
  assert.equal(identityApi.projectNativeAgents().length, 0, "corroborated runtime does not produce a second native roster identity");
  playbackApi.rosterOptions();
  assert.deepEqual($("roster-list").querySelectorAll(".roster-entry").map(row => row.dataset.agentId), ["named-a"]);
  assert.equal($("roster-list").textContent.includes(fixture.live.name), false, "generated runtime name is not a roster identity");
  assert.equal($("board").querySelectorAll(".node-card").length, 3);
  api.selectCard(items().find(item => item.id === fixture.steering.id)); api.renderInspector();
  assert.equal($("selected-metadata").textContent.includes("Named ownerTrackr Dev Orchestrator"), true);
  assert.equal($("selected-metadata").textContent.includes(fixture.live.name), true, "exact runtime name remains available as provenance");
  for (const task of [fixture.ordinary, fixture.steering]) assert.throws(() => api.requireManagedTask(task), /non-executable/);
  assert.equal(JSON.stringify(S.tasks), snapshot, "display resolution never assigns or adopts read-only observations");
}
for (const [boundary, change] of [
  ["endpoint", fixture => { fixture.ordinary.native_source.endpoint = "http://foreign"; }],
  ["durable workspace", fixture => { fixture.ordinary.native_source.workspace_durable_id = "foreign-durable"; }],
  ["observation tab", fixture => { fixture.ordinary.native_source.tab_id = "reused-tab"; }],
  ["binding pane", fixture => { fixture.completed.agent_binding.agent_id = "other-pane"; }],
  ["binding tab", fixture => { fixture.completed.agent_binding.tab_id = "other-tab"; }],
  ["live pane", fixture => { fixture.live.pane_id = "different-pane"; }],
  ["live workspace", fixture => { fixture.live.workspace_id = "foreign-workspace"; }],
  ["live endpoint", () => { S.hierarchy.workspaces[0].endpoint = "http://foreign"; }],
  ["live incarnation", () => { S.hierarchy.workspaces[0].server_incarnation = "replacement"; }],
  ["binding project", fixture => { fixture.completed.project_id = "foreign-project"; }],
  ["roster project", fixture => { fixture.owner.project_id = "foreign-project"; }],
  ["historical-only runtime", () => { S.hierarchy.agents = []; }],
  ["ambiguous owners", fixture => {
    const other = { ...roster[1], project_id: "fixture" };
    S.managedAgents.push(other); S.tasks.push({ ...fixture.completed, id: "conflicting-owner-task", agent_id: other.id, assigned_agent: other });
  }],
]) {
  const fixture = ownerFixture(); change(fixture);
  const nativeStillMatches = ["binding pane", "binding tab", "binding project", "roster project", "ambiguous owners"].includes(boundary);
  assert.equal(api.taskAgentKey(fixture.ordinary), nativeStillMatches ? "native:owner-pane" : "unassigned", `${boundary} cannot infer a managed owner`);
}
{
  const fixture = ownerFixture(), other = { ...roster[1], project_id: "fixture" };
  S.managedAgents.push(other); fixture.live.managed_agent_id = other.id;
  api.renderBoard();
  assert.equal(api.taskAgentKey(fixture.ordinary), `managed:${other.id}`, "explicit live owner wins over conflicting retained task binding");
  assert.equal(identityApi.taskAgentLane(fixture.ordinary).name, other.name);
  assert.deepEqual(Array.from(S.geometry.agentLanes, lane => lane.key), ["managed:named-a", "managed:named-b"], "conflicting explicit live ownership remains a separate named-owner lane");
  fixture.live.managed_agent_id = "unavailable-explicit-owner";
  assert.equal(api.taskAgentKey(fixture.ordinary), "unassigned", "a stale hierarchy annotation cannot restore its missing owner");
  assert.equal(api.agentFilterChoices().some(choice => choice.key === "managed:unavailable-explicit-owner"), false);
  assert.equal(identityApi.taskAgentLane(fixture.ordinary), null);
  fixture.live.managed_agent_id = null; S.hierarchy.agents = [];
  assert.equal(identityApi.projectNativeAgents().length, 0, "historical bindings cannot synthesize current roster membership");
}
{
  const { owner, live, completed, ordinary } = ownerFixture();
  S.agentFilter = `managed:${owner.id}`; S.selected = `task:${completed.id}`;
  S.managedAgents = []; // Reconciled retirement; the exact pane now belongs to an external OMP.
  live.name = owner.name;
  const history = JSON.stringify(S.tasks);
  api.renderBoard(); playbackApi.rosterOptions(); playbackApi.taskManagedAgentOptions(owner.id);
  assert.deepEqual(Array.from(api.agentFilterChoices(), choice => choice.key), [`native:${live.id}`]);
  assert.deepEqual($("roster-list").querySelectorAll(".roster-entry").map(row => row.dataset.agentId), [live.id]);
  assert.equal($("task-managed-agent").children.some(option => !option.disabled), false);
  assert.equal(S.agentFilter, "unassigned"); assert.equal(S.selected, `task:${completed.id}`);
  assert.equal(S.geometry.positions.get(S.selected).laneKey, "unassigned");
  assert.equal(S.geometry.positions.get(`task:${ordinary.id}`).laneKey, `native:${live.id}`);
  assert.equal(JSON.stringify(S.tasks), history);
}
{
  const fixture = ownerFixture();
  const current = { ...fixture.live, id: "restored-pane", pane_id: "restored-pane", tab_id: "restored-tab", managed_agent_id: fixture.owner.id, name: fixture.owner.name };
  const independent = { ...current, id: "native-peer", pane_id: "native-peer", tab_id: "peer-tab", managed_agent_id: null };
  S.hierarchy.agents = [current, independent];
  const history = JSON.stringify(S.tasks);
  playbackApi.rosterOptions();
  assert.deepEqual($("roster-list").querySelectorAll(".roster-entry").map(row => row.dataset.agentId), [fixture.owner.id, independent.id], "restored managed runtime deduplicates exactly; same-name live native remains independent; old runtime does not become a ghost");
  api.renderBoard();
  assert.equal($("board").querySelectorAll(".node-card").length, 3, "old runtime tasks remain on the board");
  assert.deepEqual(Array.from(S.geometry.agentLanes, lane => lane.key), [`managed:${fixture.owner.id}`, `native:${independent.id}`, "unassigned"]);
  assert.deepEqual(Array.from(S.geometry.agentLanes[2].items, item => item.id), [fixture.ordinary.id, fixture.steering.id]);
  S.hierarchy.agents = [independent];
  playbackApi.rosterOptions();
  assert.deepEqual($("roster-list").querySelectorAll(".roster-entry").map(row => row.dataset.agentId), [fixture.owner.id, independent.id], "missing managed runtime must not hide its durable owner");
  assert.equal(JSON.stringify(S.tasks), history, "roster projection does not erase history or write deletion markers");
}
for (const [boundary, change] of [
  ["matching source", () => {}],
  ["foreign project", task => { task.project_id = "foreign"; }],
  ["foreign endpoint", task => { task.native_source.endpoint = "foreign"; }],
  ["foreign durable workspace", task => { task.native_source.workspace_durable_id = "foreign"; }],
  ["reused tab", task => { task.native_source.tab_id = "old-tab"; }],
  ["deleted source", task => { task.native_source.agent_deleted = true; }],
]) {
  const fixture = ownerFixture();
  S.managedAgents = []; S.tasks = [fixture.ordinary, { ...fixture.steering, native_source: { ...fixture.steering.native_source }, model: "provider/latest" }];
  const latest = S.tasks[1]; change(latest);
  const rows = identityApi.projectNativeAgents();
  assert.deepEqual(Array.from(rows, row => row.id), [fixture.live.id]);
  assert.equal(rows[0].name, fixture.live.name, "history cannot rename live inventory");
  assert.equal(rows[0].observation.id, boundary === "matching source" ? latest.id : fixture.ordinary.id, `${boundary} enrichment requires exact scoped identity`);
  api.renderBoard();
  assert.equal(S.geometry.positions.get(`task:${latest.id}`).laneKey,
    boundary === "matching source" ? `native:${fixture.live.id}` : "unassigned",
    `${boundary}: history is not the authority for placement in a current agent's lane`);
}

// Execute the production projection and nested checklist renderers with an orange
// owner, then refresh the roster color without changing any checklist generation.
const checklistDeclarations = ["todoListFreshRead", "taskTodoProjection", "hasChecklistPhases", "checklistDisplay", "checklistRegionId", "checklistDisclosure", "ROMAN_NUMERALS", "romanNumeral", "todoPhaseTitle", "todoStatusLabel", "todoGraphGroup"];
const checklistContext = { ...context, checklistResizeObserver: { disconnect: noop, observe: noop }, inspectTaskTodo: noop };
const checklistApi = runInNewContext(`${[...declarations, ...checklistDeclarations].map(declaration).join("\n")}\n({ renderBoard });`, checklistContext);
const checklistFixture = ownerFixture();
checklistFixture.completed.task_config = { type: "todo_list", phases: [{ id: "authored-phase", title: "Authored phase", items: [{ id: "authored-child", content: "Authored child" }] }] };
checklistFixture.completed.status = "todo";
checklistFixture.ordinary.native_source.todo = { generation_id: "observed-generation", phases: [{ name: "Observed phase", tasks: [{ content: "Completed native child", status: "completed" }, { content: "Blocked native child", status: "blocked", blocker: "Waiting for input" }] }] };
const checklistSnapshot = JSON.stringify(S.tasks);
for (const color of ["#f0a070", "#cba6f7"]) {
  checklistFixture.owner.color = color;
  for (const view of ["dag", "kanban"]) {
    S.view = view; checklistApi.renderBoard();
    const groups = $("board").querySelectorAll(".todo-graph-group");
    assert.equal(groups.length, 2, "authored and observed checklists both render their nested phase groups");
    for (const group of groups) {
      assert.equal(group.style["--kind"], color, "nested data text/outlines receive the refreshed owner accent rather than a kind default");
      assert.ok(group.querySelector(".todo-graph-phase-title"));
      assert.ok(group.querySelector(".todo-graph-item").querySelector("strong"));
      const card = $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === group.dataset.ownerRef);
      assert.equal(card.style["--kind"], color, "Todo root title uses the same owner data accent");
    }
    const nativeGroup = groups.find(group => group.dataset.ownerRef === "task:subsequent-ordinary");
    const completedChild = nativeGroup.querySelectorAll(".todo-graph-item").find(node => node.dataset.status === "completed");
    assert.equal(completedChild.querySelector(".todo-graph-status").textContent, "Completed · history");
    assert.ok(completedChild.querySelector(".graph-completion").querySelector("svg"), "completed checklist retains its semantic check icon");
    const blockedChild = nativeGroup.querySelectorAll(".todo-graph-item").find(node => node.dataset.status === "blocked");
    assert.equal(blockedChild.querySelector("small").textContent, "Blocked: Waiting for input");
    blockedChild.focus(); S.selected = nativeGroup.dataset.ownerRef; checklistApi.renderBoard();
    assert.equal(document.activeElement.dataset.todoItem, blockedChild.dataset.todoItem, "recolor/selection refresh retains focused checklist child");
    assert.equal(document.activeElement.getAttribute("aria-pressed"), "true");
    assert.equal(document.activeElement.closest(".todo-graph-group").style["--kind"], color, "selection is independent of the owner data accent");
  }
}
checklistFixture.owner.color = "#f0a070";
assert.equal(JSON.stringify(S.tasks), checklistSnapshot, "checklist color and selection refresh never mutate authored/native task evidence");

// Completion collapses the shared disclosure once, not on every frame/poll.
// Nested prompt ownership and terminal leaf evidence use the same projection.
for (const evidence of ["observed", "native"]) {
  const fixture = ownerFixture(), task = fixture.ordinary;
  task.status = "doing";
  task.native_source.parent_prompt_id = fixture.completed.id;
  task.subagents = [{ id: "child-receipt", agent: "reviewer", task: "Review output", status: "running", result: null }];
  task.native_source.todo = { generation_id: "completion-generation", source_entry_id: "before",
    phases: [{ name: "Nested checklist", tasks: [{ content: "Nested child", status: "in_progress" }] }] };
  const native = { id: "native-list", source_instance_id: "source", branch_id: "branch", generation_id: "completion-generation",
    current: true, present: true, synchronization: "live",
    phases: [{ id: "phase", title: "Nested checklist", items: [{ id: "child", content: "Nested child", status: "in_progress" }] }] };
  checklistContext.todoState = () => evidence === "native"
    ? { listReadAt: Date.now(), latestTaskLists: new Map([[task.id, native]]) } : null;
  const child = evidence === "native" ? native.phases[0].items[0] : task.native_source.todo.phases[0].tasks[0];
  const group = () => $("board").querySelectorAll(".todo-graph-group").find(node => node.dataset.ownerRef === `task:${task.id}`);
  const disclosure = () => $("board").querySelectorAll(".checklist-disclosure").find(node => node.dataset.ownerRef === `task:${task.id}`);
  for (const view of ["dag", "kanban"]) {
    S.view = view; task.status = "doing"; child.status = "in_progress";
    checklistApi.renderBoard();
    assert.ok(group(), `${evidence} ${view}: unfinished nested checklist starts expanded`);
    for (const activity of ["idle", "offline", "blocked", "archived"]) {
      task.native_source.activity = activity; task.execution_state = "failed"; S.queue.playing = false;
      checklistApi.renderBoard();
      assert.ok(group(), `${activity} and paused/error execution cannot complete a checklist`);
    }
    task.status = "done"; task.native_source.activity = "offline"; task.execution_error = "aborted";
    checklistApi.renderBoard();
    const owner = $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === `task:${task.id}`);
    assert.equal(owner.dataset.status, "done");
    assert.match(owner.querySelector("strong").textContent, view === "kanban" ? /^\d+\. Failed · / : /^Failed · /);
    assert.equal(owner.querySelector(".graph-completion"), null, "failed owner has no success checkmark");
    assert.equal(group().querySelector(".todo-graph-item").dataset.status, "in_progress", "Done/Failed does not complete the checklist");
    assert.match(group().querySelector(".subagent-group").textContent, /running/);
    S.selected = owner.dataset.ref; api.renderInspector();
    assert.match($("selected-status").textContent, /Done · Failed/);
    assert.match($("selected-execution").textContent, /failed · offline\./);
    assert.match($("selected-metadata").textContent, /Execution erroraborted/);
    task.status = "doing";
    child.status = "abandoned"; checklistApi.renderBoard();
    assert.ok(group(), "abandonment is not authoritative completion");
    child.status = "completed";
    const snapshot = JSON.stringify([S.tasks, native]);
    checklistApi.renderBoard();
    assert.equal(group(), undefined, `${evidence} ${view}: authoritative completion retracts nested content`);
    assert.equal(disclosure().getAttribute("aria-expanded"), "false");
    disclosure().dispatchEvent({ type: "click", bubbles: true });
    assert.ok(group(), `${evidence} ${view}: completed nested content can be manually reopened`);
    assert.match(group().querySelector(".subagent-group").textContent, /Review output/, "the same disclosure reopens attached child evidence");
    assert.equal(disclosure().getAttribute("aria-expanded"), "true");
    assert.equal(JSON.stringify([S.tasks, native]), snapshot, "disclosure does not mutate task metadata or todo evidence");
    task.status = "done"; task.native_source.activity = "idle";
    task.native_source.todo.source_entry_id = "later-completed-poll"; native.native_revision = "later-completed-poll";
    for (const nextView of [view, view === "dag" ? "kanban" : "dag", view]) {
      S.view = nextView; checklistApi.renderBoard();
      assert.ok(group(), "manual reopening survives late task Done, polling and view switches");
    }
    disclosure().dispatchEvent({ type: "click", bubbles: true }); checklistApi.renderBoard();
    assert.equal(group(), undefined, "manual retraction remains available after completion");
    child.status = "in_progress"; task.status = "doing"; task.execution_state = "running"; checklistApi.renderBoard();
    assert.ok(group(), "a new unfinished attempt expands again");
    task.execution_state = "succeeded"; task.execution_error = null; checklistApi.renderBoard();
    assert.equal(group(), undefined, "confirmed successful execution retracts even before the board column catches up");
    task.status = "done"; checklistApi.renderBoard();
    if (view === "dag") {
      const owner = $("board").querySelectorAll(".node-card").find(node => node.dataset.ref === `task:${task.id}`);
      assert.ok(owner.querySelector(".graph-completion").querySelector("svg"), "successful native owner retains its checkmark");
    }
    task.execution_state = "idle";
  }
}
checklistContext.todoState = () => null;
{
  const fixture = ownerFixture(), task = fixture.completed;
  task.status = "doing"; task.task_config = checklistFixture.completed.task_config;
  for (const view of ["dag", "kanban"]) {
    S.view = view; task.status = "doing"; checklistApi.renderBoard();
    assert.ok($("board").querySelector(".todo-graph-group"), "authored preview stays open before completion");
    task.status = "done"; checklistApi.renderBoard();
    assert.equal($("board").querySelector(".todo-graph-group"), null, "task Done also collapses an authored checklist");
    $("board").querySelector(".checklist-disclosure").dispatchEvent({ type: "click", bubbles: true }); checklistApi.renderBoard();
    assert.ok($("board").querySelector(".todo-graph-group"), "Done preview remains manually inspectable");
  }
}

// Native and managed child rows are evidence attached to a task, never extra
// owners, task cards, editable targets, or a receipt inferred from a plan/name.
{
  const fixture = ownerFixture(), managed = fixture.completed, native = fixture.ordinary;
  const observed = ["running", "completed", "failed", "aborted", "unknown"].map((status, i) => ({
    id: `session/child-${i}`, agent: `explicit-${i}`, task: `Observed task ${i}`, status, result: i === 0 ? null : `Literal <result-${i}>`,
  }));
  managed.status = "doing"; managed.task_config = { type: "subagents", agents: [{ name: "PlanOnly", agent: "Planner", task: "Authored instructions" }] };
  native.status = "doing"; native.subagents = observed; native.subtasks = ["not-a-receipt"];
  native.native_source.todo = { generation_id: "with-children", phases: [{ name: "Checklist", tasks: [{ content: "Still visible", status: "in_progress" }] }] };
  const snapshot = JSON.stringify(S.tasks);
  for (const view of ["dag", "kanban"]) {
    S.view = view; checklistApi.renderBoard();
    const group = task => $("board").querySelectorAll(".todo-graph-group").find(node => node.dataset.ownerRef === `task:${task.id}`);
    const preview = group(managed).querySelector(".subagent-group");
    assert.equal(preview.querySelector(".todo-graph-item").dataset.status, "preview");
    assert.match(preview.textContent, /1 planned · no child evidence/);
    assert.match(group(native).textContent, /Still visible/, "children coexist with Todo evidence on the same task");
    const children = group(native).querySelector(".subagent-group").querySelectorAll(".todo-graph-item");
    assert.deepEqual(children.map(node => node.dataset.status), observed.map(row => row.status));
    assert.equal($("board").querySelectorAll(".node-card").length, 3, "children never become queue or routing nodes");
    assert.deepEqual(Array.from(api.agentFilterChoices(), row => row.key), ["managed:named-a"]);
    S.selected = `task:${native.id}`; api.renderInspector();
    const rows = $("selected-subagent-list").querySelectorAll("article");
    assert.equal(rows.length, 5); assert.match(rows[0].textContent, /No result recorded/);
    assert.match(rows[2].textContent, /session\/child-2 · explicit-2 · failedObserved task 2Result: Literal <result-2>/);
    assert.equal(rows.some(row => row.querySelector("button")), false);
  }
  assert.equal(JSON.stringify(S.tasks), snapshot);
  managed.subagents = [observed[1]]; S.selected = `task:${managed.id}`; api.renderInspector();
  assert.match($("selected-subagent-list").textContent, /Observed OMP children/);
  assert.match($("selected-subagent-list").textContent, /Authored assignments · not execution evidence/);
  delete native.subagents; S.selected = `task:${native.id}`; api.renderInspector();
  assert.match($("selected-subagent-list").textContent, /Legacy child names only \(no status or result\): not-a-receipt/);
  assert.equal($("selected-subagent-list").querySelectorAll("article").length, 0);
}

// Selected owner deletion remains available without granting rename/adoption.
{
  const lifecycleApi = runInNewContext(`${["selectedProject", "projectBinding", "bindingReady", "projectManagedAgents", "projectLiveAgents", "projectDisplayOwner", "projectNativeAgents", "taskAgentLane", "agentPlaybackLabel", "nativeRosterHelp", "nativeRosterTarget", "nativeRosterEditReason", "nativeRosterDeleteReason"].map(declaration).join("\n")}\n({ projectNativeAgents, nativeRosterTarget, nativeRosterEditReason, nativeRosterDeleteReason });`, context);
  const binding = { status: "ready", workspace_id: "workspace", durable_id: "durable", endpoint: "endpoint", server_incarnation: "incarnation" };
  S.selectedProjectId = "fixture"; S.projects = [{ id: "fixture", workspace_binding: binding }];
  S.projectLoaded = true; S.hierarchyAvailable = true; S.managedAgents = [];
  const live = { id: "pane", pane_id: "pane", tab_id: "tab", workspace_id: "workspace", name: "Shared owner", native_mutable: false, occupancy_id: "native-live" };
  S.hierarchy = { workspaces: [{ id: "workspace", endpoint: "endpoint", server_incarnation: "incarnation" }], agents: [live], panes: [], tabs: [] };
  S.tasks = [];
  let target = lifecycleApi.projectNativeAgents()[0];
  assert.equal(lifecycleApi.nativeRosterDeleteReason(target), "", "owned native deletion is queue-resolved, not disabled by rename protection");
  assert.notEqual(lifecycleApi.nativeRosterEditReason(target), "", "force deletion does not grant rename authority");
  const draft = { target: lifecycleApi.nativeRosterTarget(target), endpoint: binding.endpoint, incarnation: binding.server_incarnation };
  assert.notEqual(lifecycleApi.nativeRosterDeleteReason(target, { ...draft, incarnation: "replacement" }), "", "stale native incarnation still fences deletion");
  S.hierarchyAvailable = false;
  assert.notEqual(lifecycleApi.nativeRosterDeleteReason(target), "", "unreachable hierarchy is not confirmed absence");
  S.hierarchyAvailable = true;
  S.hierarchy.agents = [];
  S.tasks = [{ id: "history", project_id: "fixture", native_source: { endpoint: "endpoint", workspace_durable_id: "durable", agent_id: "pane", tab_id: "tab", agent_name: "Shared owner", session_file: "/saved/session.jsonl", agent_deleted: false } }];
  assert.equal(lifecycleApi.projectNativeAgents().length, 0, "closed native history is not current roster membership");
  target = lifecycleApi.projectNativeAgents()[0];
  assert.notEqual(lifecycleApi.nativeRosterDeleteReason(target), "", "disappeared selection cannot synthesize a deletion target");
  assert.notEqual(lifecycleApi.nativeRosterEditReason(target), "", "historical provenance never grants rename");
  S.hierarchyAvailable = true; S.tasks[0].native_source.agent_deleted = true;
  assert.equal(lifecycleApi.projectNativeAgents().length, 0, "deleted history does not resurrect a roster owner");
  assert.equal(S.tasks.length, 1, "roster removal retains the historical task");
}

// Run the actual Delete handler with two identically named definitions, then
// explicitly align selection and editor. Only the displayed UUID may be deleted.
{
  const editor = { scope: "other-id", definitionBase: { id: "displayed-id", revision: 1 },
    workflows: [{ id: "displayed-id", name: "Same name" }, { id: "other-id", name: "Same name" }] };
  const action = $("definition-delete"), confirmations = [], writes = [];
  const binding = source.slice(source.indexOf('  $("definition-delete").addEventListener('), source.indexOf("  const generationSelect"));
  runInNewContext(`${declaration("definitionDeleteTarget")}\n${binding}`, {
    S: editor, $, saved: () => editor.workflows.find(w => w.id === editor.scope),
    attempt: fn => fn, confirm: prompt => (confirmations.push(prompt), true),
    mutate: async (path, method, body, apply) => { writes.push({ path, method }); apply(); },
    setDefinitionDraft: () => { editor.definitionBase = null; }, clearSelection: noop,
  });
  await assert.rejects(action.click(), /displayed/);
  assert.deepEqual(writes, []);
  assert.deepEqual(confirmations, []);
  editor.scope = "displayed-id";
  await action.click();
  assert.deepEqual(writes, [{ path: "/api/workflows/displayed-id", method: "DELETE" }]);
  assert.match(confirmations[0], /displayed-id/);
  assert.deepEqual(Array.from(editor.workflows, w => w.id), ["other-id"]);
}

// The inspector separator owns capture, continuous geometry and local preference;
// release paths must not mutate tasks, retarget selection or replace a live draft.
{
  const resizeNodes = new Map();
  const resizeNode = id => {
    if (!resizeNodes.has(id)) {
      const node = new Element("div"); node.id = id;
      node.style.getPropertyValue = name => node.style[name] || "";
      node.removeAttribute = name => { delete node.attributes[name]; };
      node.classList.remove = name => { node.className = node.className.split(/\s+/).filter(value => value !== name).join(" "); };
      resizeNodes.set(id, node);
    }
    return resizeNodes.get(id);
  };
  const workspace = resizeNode("workspace"), inspector = resizeNode("inspector"), grip = resizeNode("inspector-resize");
  const resizeBoard = resizeNode("board"), resizePanel = resizeNode("board-panel"), editor = new Element("textarea");
  resizePanel.className = "board-panel";
  workspace.append(resizePanel, inspector); resizePanel.append(resizeBoard); inspector.append(grip, editor);
  editor.value = "Unsaved exact draft\n"; editor.scrollTop = 17; inspector.scrollTop = 9;
  resizeBoard.scrollLeft = 111; resizeBoard.scrollTop = 222;
  grip.focus = noop;
  let captured = null, modal = false;
  grip.setPointerCapture = id => { captured = id; };
  grip.hasPointerCapture = id => captured === id;
  grip.releasePointerCapture = () => { captured = null; };
  workspace.getBoundingClientRect = () => ({ top: 200 });
  Object.defineProperty(resizeBoard, "offsetHeight", { get: () => parseFloat(workspace.style["--workspace-height"] || 600) - parseFloat(inspector.style["--inspector-height"] || 260) - 90 });
  Object.defineProperty(resizePanel, "offsetHeight", { get: () => resizeBoard.offsetHeight + 80 });
  for (const [id, height] of [["tabs", 40], ["heading", 40], ["main-footer", 90]]) Object.defineProperty(resizeNode(id), "offsetHeight", { value: height });
  const resizeDocument = new Element("document");
  resizeDocument.body = resizeNode("body");
  resizeDocument.querySelector = selector => selector === "dialog[open]" ? modal ? {} : null : selector === ".inspector-tabs" ? resizeNode("tabs") : resizeNode("heading");
  const resizeWindow = new Element("window");
  resizeWindow.scrollY = 0; resizeWindow.visualViewport = { height: 900, addEventListener: noop };
  const resizeState = { inspectorHeight: 260, inspectorResize: null, selected: "task:retained", selectedEdge: "", agentFilter: "managed:retained", selectedProjectId: "fixture", zoom: .75, taskDraft: { description: editor.value }, tasks: [{ id: "retained", status: "todo" }] };
  const bindings = source.slice(source.indexOf('  $("inspector-resize").addEventListener("pointerdown"'), source.indexOf("  const inspectorLayoutObserver ="));
  const resizeNames = ["inspectorResizeBlocked", "inspectorHeightBounds", "layoutInspector", "finishInspectorResize", "beginInspectorResize", "moveInspectorResize", "resizeInspectorKey"];
  const resizeApi = runInNewContext(`let suppressDragClick = false;\n${resizeNames.map(declaration).join("\n")}\n${bindings}\n({ layoutInspector, resizeInspectorKey });`, {
    S: resizeState, $: resizeNode, document: resizeDocument, window: resizeWindow, innerHeight: 900,
    getComputedStyle: node => node === workspace ? { rowGap: "10px" } : node === resizeDocument.body ? { paddingBottom: "10px" } : { marginTop: "0px" },
  });
  const pointer = (target, type, y, extra = {}) => target.dispatchEvent({ type, target: grip, pointerId: 7, isPrimary: true, button: 0, buttons: 1, clientY: y, ...extra });
  const snapshot = JSON.stringify(resizeState);
  resizeApi.layoutInspector();
  pointer(grip, "pointerdown", 300); assert.equal(captured, 7);
  pointer(resizeDocument, "pointermove", 286); assert.equal(inspector.style["--inspector-height"], "274px", "Up grows immediately, not at a preset threshold");
  pointer(resizeDocument, "pointermove", 315); assert.equal(inspector.style["--inspector-height"], "245px", "Down shrinks at every move");
  pointer(resizeDocument, "pointermove", -900); assert.equal(inspector.style["--inspector-height"], "382px", "maximum reserves board viewport and footer");
  pointer(resizeDocument, "pointerup", -900); assert.equal(captured, null); assert.equal(resizeState.inspectorResize, null);
  resizeState.inspectorHeight = 350;
  resizeWindow.visualViewport.height = 600; resizeWindow.dispatchEvent({ type: "resize" });
  assert.equal(inspector.style["--inspector-height"], "154px", "temporary short windows retain all header controls and content space");
  assert.equal(resizeState.inspectorHeight, 350);
  resizeState.selectedProjectId = "another-project"; resizeState.view = "kanban";
  resizeWindow.visualViewport.height = 900; resizeWindow.dispatchEvent({ type: "resize" });
  assert.equal(inspector.style["--inspector-height"], "350px", "preferred height survives project, view and viewport changes");
  for (const type of ["pointercancel", "lostpointercapture"]) {
    pointer(grip, "pointerdown", 300);
    pointer(type === "lostpointercapture" ? grip : resizeDocument, type, 300);
    assert.equal(captured, null); assert.equal(resizeState.inspectorResize, null);
  }
  for (const owner of ["pick", "drag", "busy"]) {
    resizeState[owner] = true; pointer(grip, "pointerdown", 300);
    assert.equal(captured, null, `${owner} owns input before resize`); resizeState[owner] = null;
  }
  modal = true; pointer(grip, "pointerdown", 300); assert.equal(captured, null); modal = false;
  const key = (target, altKey, key) => resizeApi.resizeInspectorKey({ target, altKey, key, preventDefault() {}, stopImmediatePropagation() {} });
  resizeState.inspectorHeight = 260; key(grip, false, "ArrowUp"); assert.equal(resizeState.inspectorHeight, 284);
  key(editor, true, "ArrowDown"); assert.equal(resizeState.inspectorHeight, 260, "Alt resizing uses the same 24-pixel unit");
  key(editor, false, "ArrowUp"); assert.equal(resizeState.inspectorHeight, 260, "ordinary editor arrows never resize");
  const before = JSON.parse(snapshot);
  for (const field of ["selected", "selectedEdge", "agentFilter", "zoom", "tasks", "taskDraft"]) assert.deepEqual(resizeState[field], before[field]);
  assert.equal(inspector.children[1], editor); assert.equal(editor.value, before.taskDraft.description);
  assert.equal(editor.scrollTop, 17); assert.equal(inspector.scrollTop, 9);
  assert.equal(resizeBoard.scrollLeft, 111); assert.equal(resizeBoard.scrollTop, 222);
}

// Real header/roster events, hierarchy reads and scoped focus POSTs. Only
// transport and unrelated project data loading are fixtures; replies are ordered explicitly.
{
  const project = (id, workspace_id) => ({ id, name: id, max_agents: 16, workspace_binding: {
    status: "ready", workspace_id, endpoint: "socket", server_incarnation: "server-1", durable_id: `${id}-durable`, revision: 1,
  } });
  const home = project("fixture", "workspace-1"), away = project("other", "workspace-2");
  const pane = (id, project, owner = null) => ({ id, pane_id: id, tab_id: `tab:${id}`, workspace_id: project.workspace_binding.workspace_id,
    name: "Same display name", managed_agent_id: owner, native_mutable: !owner, occupancy_id: `${id}-occupancy` });
  const a = pane("pane/a ?", home), b = pane("pane:b", home, roster[0].id), c = pane("pane:c", home), d = pane("pane:d", away);
  const inventory = [a, b, c, d];
  const hierarchy = focused => ({ focused_agent_id: focused?.id ?? null, agents: inventory.slice(),
    workspaces: [home, away].map(({ workspace_binding: w }) => ({ id: w.workspace_id, endpoint: w.endpoint, server_incarnation: w.server_incarnation })),
    tabs: inventory.map(p => ({ id: p.tab_id, workspace_id: p.workspace_id })), panes: inventory.map(p => ({ ...p })) });
  const retained = { ...managed("retained"), project_id: home.id, native_source: { agent_id: "retired", tab_id: "old", agent_name: a.name, activity: "archived" } };
  Object.assign(S, { selectedProjectId: home.id, projectEpoch: 1, projects: [home, away], projectLoaded: true, hierarchyAvailable: false,
    projectOpen: false, reading: false, busy: false, uncertain: false, pick: null, drag: null, scope: "", geometry: null,
    agentFilter: "", selected: "", selectedEdge: "", managedAgents: [roster[0]], tasks: [retained], rosterNativeId: "", rosterDraft: null, queue: {}, models: [] });
  const before = JSON.stringify(retained), dialog = $("roster-dialog"), list = $("roster-list"), writes = [], projectSelections = [];
  dialog.append(list); dialog.open = false; $("roster-overview").hidden = false; rosterForm.hidden = true;
  dialog.showModal = () => { dialog.open = true; }; rosterForm.reset = noop;
  let latest = hierarchy(a), heldRead = null, hold = false;
  const reply = body => ({ ok: true, status: 200, text: async () => JSON.stringify(body) });
  const tick = () => new Promise(resolve => setImmediate(resolve));
  const query = document.querySelector;
  document.querySelector = selector => selector === "dialog[open]" ? dialog.open ? dialog : null : query(selector);
  const focusContext = { ...playbackContext, document, Element, projectSelection: {}, render: () => focusApi.renderAgentFilter(),
    controls: noop, centerAgentLane: noop, captureProjectNavigation: noop, refreshProjectActivity: noop,
    persistProjectSelection: () => projectSelections.push(S.selectedProjectId),
    activateProject: project => {
      S.selectedProjectId = project.id; ++S.projectEpoch; S.projectLoaded = false; dialog.open = false;
      S.managedAgents = []; S.tasks = []; S.selected = ""; S.agentFilter = ""; S.rosterDraft = null; S.rosterNativeId = "";
    },
    refresh: async () => {
      S.managedAgents = S.selectedProjectId === home.id ? [roster[0]] : [];
      S.tasks = S.selectedProjectId === home.id ? [retained] : []; S.projectLoaded = true;
      return focusApi.refreshRosterHierarchy();
    },
    menuControlRows: () => [[{ control: $("roster-new"), x: 0 }], ...list.querySelectorAll(".roster-entry").map(control => [{ control, x: 0 }])],
    showRosterOverview: () => { $("roster-overview").hidden = false; rosterForm.hidden = true; focusApi.rosterOptions(); },
    fetch: (url, init) => {
      if (url === "/api/hierarchy") {
        if (!hold) return Promise.resolve(reply(latest));
        hold = false; return new Promise(resolve => { heldRead = body => resolve(reply(body)); });
      }
      assert.equal(init.method, "POST");
      return new Promise(resolve => writes.push({ url, target: JSON.parse(init.body), respond: body => resolve(reply(body)) }));
    },
  };
  const names = [...new Set([...playbackDeclarations, "hierarchyOptions", "bindingReady", "focusedPane", "focusProject", "focusStamp", "liveOwnerKey", "ownerFocusPane",
    "focusSelectedRosterRow", "syncRosterOwner", "followHierarchyFocus", "drainAgentFocus", "chooseAgentOwner", "refreshRosterHierarchy", "applyBoardOwner",
    "setAgentFilter", "cycleAgentFilter", "taskAgentKey", "agentLaneColor", "projectBoardAgents", "agentFilterChoices", "renderAgentFilter", "openRoster",
    "selectProject", "menuTextKeepsArrow", "adjustMenuSelector", "navigateMenu"])];
  const events = source.split("\n").filter(line => ["agent-filter", "agent-filter-next", "agent-filter-prev", "roster-selection", "agents"].some(id => line.includes(`$("${id}").addEventListener(`))).join("\n");
  const focusApi = runInNewContext(`${names.map(declaration).join("\n")}\n${events}\n({refreshRosterHierarchy, renderAgentFilter, rosterOptions, navigateMenu, selectProject});`, focusContext);
  const poll = async target => { latest = hierarchy(target); await focusApi.refreshRosterHierarchy(); await tick(); };
  const chooseHeader = key => { $("agent-filter").value = key; $("agent-filter").dispatchEvent({ type: "change" }); };
  const selectedOwner = (key, rosterId) => {
    assert.equal(S.agentFilter, key); assert.equal($("agent-filter").value, key); assert.equal($("roster-selection").value, rosterId);
    assert.equal(list.querySelectorAll(".roster-entry").filter(row => row.getAttribute("aria-pressed") === "true").length, 1);
  };
  const row = id => list.querySelectorAll(".roster-entry").find(row => row.dataset.agentId === id);
  const arrow = (target, key) => focusApi.navigateMenu({ target, key, preventDefault: noop, stopImmediatePropagation: noop });
  const checkWrite = (index, p) => {
    assert.equal(writes[index]?.url, `/api/hierarchy/agents/${encodeURIComponent(p.id)}/focus?project_id=${home.id}`);
    assert.deepEqual(writes[index].target, { workspace_id: p.workspace_id, tab_id: p.tab_id, expected_name: p.name });
  };
  await poll(a); selectedOwner(`native:${a.id}`, `native:${a.id}`);
  await $("agents").click(); assert.equal(document.activeElement.dataset.agentId, a.id);
  row(c.id).dispatchEvent({ type: "pointerenter" }); $("roster-new").focus();
  await poll(b); selectedOwner(`managed:${roster[0].id}`, roster[0].id);
  assert.equal(document.activeElement, $("roster-new"), "external movement preserves a focused control");
  await poll(null); await poll({ id: "shell-or-trace-helper" });
  selectedOwner(`managed:${roster[0].id}`, roster[0].id); assert.equal(writes.length, 0, "no echo from polls, hover, controls or non-agent panes");
  hold = true; const oldPoll = focusApi.refreshRosterHierarchy();
  row(a.id).click(); checkWrite(0, a);
  row(roster[0].id).click(); row(c.id).click();
  assert.equal(writes.length, 1, "rapid choices never race Herdr focus calls");
  selectedOwner(`native:${c.id}`, `native:${c.id}`);
  heldRead(hierarchy(b)); assert.equal(await oldPoll, false);
  writes[0].respond(hierarchy(a)); await tick(); checkWrite(1, c);
  writes[1].respond(hierarchy(c)); await tick(); selectedOwner(`native:${c.id}`, `native:${c.id}`);
  arrow(row(c.id), "ArrowUp"); checkWrite(2, a); writes[2].respond(hierarchy(a)); await tick();
  arrow(row(roster[0].id), "ArrowUp"); assert.equal(document.activeElement, $("roster-new"));
  assert.equal(writes.length, 3, "moving to a control never sends focus");
  dialog.open = false;
  chooseHeader(`managed:${roster[0].id}`); checkWrite(3, b); writes[3].respond(hierarchy(b)); await tick();
  $("agent-filter-next").click(); checkWrite(4, a); writes[4].respond(hierarchy(a)); await tick();
  chooseHeader("native:retired"); await poll(a);
  assert.equal(S.agentFilter, `native:${a.id}`, "historical work cannot be selected as a focus target");
  assert.equal(writes.length, 5); assert.equal(JSON.stringify(retained), before);
  await poll(null);
  inventory.push(pane("pane:another-owner-runtime", home, roster[0].id));
  await poll(null); chooseHeader(`managed:${roster[0].id}`); assert.equal(writes.length, 5, "don't guess between multiple exact managed runtimes");
  inventory.pop();
  await $("agents").click(); $("roster-overview").hidden = true; rosterForm.hidden = false;
  await poll(d); assert.equal(S.selectedProjectId, home.id, "a poll cannot retarget an editor");
  $("roster-overview").hidden = false; rosterForm.hidden = true; await poll(d);
  assert.equal(S.selectedProjectId, away.id); assert.deepEqual(projectSelections, [away.id]);
  selectedOwner(`native:${d.id}`, `native:${d.id}`); assert.equal(dialog.open, true, "open Agents overview follows to the bound workspace");
  assert.equal(writes.length, 5, "cross-project focus never echoes");
  const detached = row(d.id); dialog.open = false;
  await focusApi.selectProject(home.id); await poll(d);
  assert.equal(S.selectedProjectId, home.id, "unchanged external focus does not undo manual project browsing");
  detached.click(); assert.equal(writes.length, 5);
  await poll(a); chooseHeader(`native:${c.id}`); checkWrite(5, c);
  home.workspace_binding.server_incarnation = "replacement"; S.rosterNativeId = ""; S.rosterDraft = null; S.agentFilter = "";
  writes[5].respond({ ...hierarchy(c), workspaces: [{ id: c.workspace_id, endpoint: "socket", server_incarnation: "server-1" }] });
  await tick(); assert.equal(S.agentFilter, "", "a reply from an old incarnation cannot select or install its hierarchy");
  assert.equal(S.hierarchy.focused_agent_id, a.id); assert.equal(writes.length, 6);
  document.querySelector = query;
}

// Both rendered controls use the real request serializer and mutation/epoch fences.
{
  const project = "00000000-0000-0000-0000-000000000001", retained = { id: "a", status: "doing" };
  const completed = [{ id: "b", status: "done", agent_id: "hidden-owner" }, { id: "c", status: "done", native_source: {} }];
  const state = { view: "dag", scope: "", selectedProjectId: project, projectEpoch: 1, projectLoaded: true, projectStates: new Map(),
    tasks: [retained, ...completed], agentFilter: "other-owner", selected: "task:c", queue: { playing: true } };
  const calls = [], notices = [];
  let reply;
  const cleanupContext = {
    document, S: state, setTooltip: noop, render: noop, controls: noop, renderProjects: noop,
    acceptTaskList: value => { state.tasks = value.tasks; }, message: text => notices.push(text),
    fetch: (url, init) => {
      calls.push([url, init.method || "GET", init.body]);
      const response = (body, status = 200) => ({ ok: status === 200, status, text: async () => JSON.stringify(body) });
      if (init.method === "DELETE") return new Promise(resolve => { reply = (body, status) => resolve(response(body, status)); });
      if (url.startsWith("/api/connections?")) return Promise.resolve(response({ connections: [] }));
      return Promise.resolve(response({ tasks: [retained], afk_deletions: [] }));
    },
  };
  const names = ["el", "svgEl", "isNativeTask", "refKey", "clearSelection", "requireManagedConnection", "isProvisionalProject",
    "scopedPath", "request", "send", "mutate", "cleanupDisabled", "cleanupButton", "cleanCompleted"];
  const make = runInNewContext(`${names.map(declaration).join("\n")}\ncleanupButton`, cleanupContext);
  for (const view of ["dag", "kanban"]) {
    state.view = view; state.tasks = [retained, ...completed]; state.selected = "task:c";
    const button = make(view), start = calls.length, operation = button.click();
    await button.click();
    assert.deepEqual(calls.slice(start), [[`/api/tasks/completed?project_id=${project}`, "DELETE", undefined]]);
    reply({ deleted_ids: ["b", "c"] }); await operation;
    assert.deepEqual(calls.slice(start + 1), ["/api/tasks", "/api/connections"].map(path => [`${path}?project_id=${project}`, "GET", undefined]));
    assert.deepEqual(Array.from(state.tasks, task => task.id), [retained.id]); assert.equal(state.selected, "");
    assert.equal(state.queue.playing, true); assert.match(notices.at(-1), /removed 2 Done tasks/);
  }
  const button = make("kanban"), stale = button.click(), count = calls.length, messages = notices.length;
  state.projectEpoch++; state.tasks = [retained, ...completed];
  reply({ deleted_ids: ["b", "c"] }); await stale; await button.click();
  assert.equal(calls.length, count); assert.equal(notices.length, messages); assert.equal(state.tasks.length, 3);
  const failure = make("kanban").click(); reply({ detail: "Project is under maintenance." }, 409); await failure;
  assert.match(notices.at(-1), /maintenance/); assert.equal(state.tasks.length, 3);
  const guarded = make("kanban"), before = calls.length;
  state.scope = "workflow"; await guarded.click(); state.scope = ""; state.selectedProjectId = ""; await guarded.click();
  assert.equal(calls.length, before, "no workflow or unscoped cleanup, even for a retained button");
}

{
  // A definite conflict must not be retried with the retained fingerprint.
  Object.assign(S, { scope: "", selectedProjectId: "fixture", projectLoaded: true, busy: false, uncertain: false });
  const original = { ...dependentTask, task_kind: "prompt_user_to_complete_task", description: "Before image", images: [] };
  const image = { type: "image", mimeType: "image/png", data: "aW1hZ2U=" };
  const current = { ...original, description: "Peer image\n[Image #1]", images: [image] };
  S.tasks = [original];
  prerequisiteApi.openTask({ id: original.id, task: original });
  const stale = S.taskDraft;
  let writes = 0;
  prerequisiteContext.mutate = async () => {
    writes++;
    throw Object.assign(new Error("Task description or attachments changed"), { code: "task_content_conflict" });
  };
  await assert.rejects(prerequisiteApi.saveTask(), /attachments changed/);
  await assert.rejects(prerequisiteApi.saveTask(), /Close, refresh/);
  assert.equal(writes, 1);
  S.tasks = [current];
  prerequisiteContext.restoreEditor = () => { S.taskDraft = stale; return true; };
  prerequisiteContext.confirm = () => false;
  prerequisiteApi.openTask({ id: current.id, task: current });
  assert.equal(S.taskDraft, stale, "declining reload preserves the unsaved draft");
  prerequisiteContext.editorKeys = { task: "fixture" };
  prerequisiteContext.discardEditor = () => { S.taskDraft = null; };
  prerequisiteContext.confirm = () => true;
  prerequisiteApi.openTask({ id: current.id, task: current });
  assert.equal(S.taskDraft.original, current);
  assert.equal($("task-description").value, current.description);
  assert.equal(S.taskDraft.images[0], image);
}

{
  class KeyControl extends MenuControl {
    matches(selector) {
      return selector.split(/,\s*/).some(part => {
        if (part === "[data-inspector-tab]") return Boolean(this.dataset.inspectorTab);
        if (part === "input:not([type='radio']):not([type='checkbox'])")
          return this.tagName === "INPUT" && !["radio", "checkbox"].includes(this.type);
        if (part.includes(" ")) {
          const split = part.lastIndexOf(" ");
          return this.matches(part.slice(split + 1)) && Boolean(this.parentElement?.closest(part.slice(0, split)));
        }
        if (part.startsWith("#")) return this.id === part.slice(1);
        return super.matches(part);
      });
    }
  }
  const local = new Map(), body = new KeyControl("body");
  const add = (parent, tag, id, x = 0, y = 0) => {
    const control = new KeyControl(tag, x, y);
    control.id = id;
    parent.append(control);
    local.set(id, control);
    return control;
  };
  const capture = [];
  const host = {
    body,
    get activeElement() { return menuDocument.activeElement; },
    addEventListener(type, callback, capturePhase) {
      assert.equal(type, "keydown");
      assert.equal(capturePhase, true);
      capture.push(callback);
    },
    querySelectorAll: selector => body.querySelectorAll(selector),
  };
  const inspector = add(body, "aside", "inspector");
  const tabs = ["details", "connections", "activity"].map((name, index) => {
    const button = add(inspector, "button", `tab-${name}`, index * 100, 0);
    button.setAttribute("data-inspector-tab", name);
    button.setAttribute("aria-controls", `panel-${name}`);
    add(inspector, "section", `panel-${name}`, 0, 50);
    return button;
  });
  add(inspector, "button", "inspector-edit");
  add(inspector, "label", "activity-filter-label");
  const dialog = add(body, "dialog", "intervention-dialog");
  const questions = add(dialog, "div", "intervention-questions");
  const options = [0, 1].map(i => {
    const card = add(questions, "label", `card-${i}`, 0, 35 * i);
    card.className = "intervention-choice-card";
    const option = add(card, "input", `choice-${i}`, 0, 35 * i);
    option.type = "radio";
    option.checked = i === 0;
    return option;
  });
  const composer = add(dialog, "div", "intervention-composer");
  const editor = add(composer, "textarea", "intervention-response", 0, 90);
  const footer = add(dialog, "div", "actions");
  footer.className = "intervention-actions";
  const later = add(footer, "button", "intervention-later", 0, 220);
  const submit = add(footer, "button", "intervention-submit", 100, 220);
  const names = ["menuTextKeepsArrow", "menuControlRows", "adjustMenuSelector", "navigateMenu",
    "selectInspectorTab", "interventionOptionSelector", "interventionEditable", "interventionOptions",
    "revealInterventionOption", "navigateInterventionOptions", "focusInterventionEditor", "focusInterventionFooter"];
  const block = (from, to, start = 0) => {
    const at = source.indexOf(from, start), end = source.indexOf(to, at + from.length);
    assert.ok(at >= 0 && end > at);
    return source.slice(at, end);
  };
  const resizeCapture = block('  document.addEventListener("keydown", (event) => {', "  const moveMultilineResize");
  const menuCapture = block('  document.addEventListener("keydown", navigateMenu', "\n");
  const interventionBubble = block('  $("intervention-dialog").addEventListener("keydown"', '  $("intervention-dialog").addEventListener("wheel"');
  const tabTarget = block('  for (const tab of document.querySelectorAll("[data-inspector-tab]"))', '  $("open-todos")', source.indexOf(interventionBubble));
  let transport = 0, resized = 90;
  const api = runInNewContext(`${names.map(declaration).join("\n")}\n${resizeCapture}\n${menuCapture}\n${interventionBubble}\n${tabTarget}\n({selectInspectorTab});`, {
    document: host, Element: KeyControl, $: id => local.get(id),
    S: {}, interventions: { selected: { kind: "omp", key: "one" }, drafts: new Map([["one", { footerChoice: later.id }]]) },
    multilineAvailable: input => input === editor, multilineDrag: null, prepareMultiline: noop,
    multilineHeight: () => ({ row: 24, rendered: resized }),
    resizeMultiline: (input, height) => { assert.equal(input, editor); resized = height; },
    renderTodos: noop, refreshTodos: () => transport++, fetch: () => transport++,
  });
  function press(key, flags = {}) {
    const target = host.activeElement;
    const event = { key, target, preventDefault() { this.defaultPrevented = true; }, stopImmediatePropagation() { this.stopped = true; }, ...flags };
    for (const handler of capture) { if (event.stopped) break; handler(event); }
    for (let node = target; node && !event.stopped; node = node.parentElement)
      node.listeners.get("keydown")?.(event);
    return event;
  }
  api.selectInspectorTab("details", true);
  press("ArrowRight");
  assert.equal(host.activeElement, tabs[1]);
  assert.equal(tabs[1].getAttribute("aria-selected"), "true");
  assert.equal(tabs[1].tabIndex, 0);
  assert.equal(local.get("panel-connections").hidden, false);
  assert.equal(local.get("panel-details").hidden, true);
  press("ArrowLeft"); press("ArrowLeft");
  assert.equal(host.activeElement, tabs[2], "Left wraps from the first tab");
  press("ArrowRight");
  assert.equal(host.activeElement, tabs[0], "Right wraps from the last tab");
  options[1].focus();
  press("ArrowDown");
  assert.equal(host.activeElement, editor);
  press("ArrowUp");
  assert.equal(host.activeElement, options[1]);
  press("ArrowDown"); editor.value = "First\nSecond";
  editor.selectionStart = editor.selectionEnd = 6;
  assert.equal(press("ArrowUp").defaultPrevented, undefined, "ordinary multiline caret motion stays native");
  assert.equal(press("Enter").defaultPrevented, undefined, "Enter in an editor stays a newline");
  editor.selectionStart = editor.selectionEnd = editor.value.length;
  press("ArrowDown");
  assert.equal(host.activeElement, later);
  press("ArrowRight");
  assert.equal(host.activeElement, submit);
  press("ArrowUp");
  assert.equal(host.activeElement, editor);
  press("ArrowDown", { altKey: true });
  assert.equal(resized, 114);
  press("ArrowUp", { altKey: true });
  assert.equal(resized, 90);
  assert.equal(host.activeElement, editor);
  assert.deepEqual(options.map(input => input.checked), [true, false]);
  assert.equal([...options, later, submit].reduce((sum, control) => sum + control.activations, 0), 0);
  assert.equal(transport, 0);
}

const screenshotContract = () => {
  const elements = new Map();
  const $ = id => {
    if (!elements.has(id)) elements.set(id, new Element(id.endsWith("status") ? "span" : "button"));
    return elements.get(id);
  };
  const status = $("screenshots-status"), prompt = $("screenshot-prompt");
  const start = source.indexOf("  let screenshotSnapshot");
  const end = source.indexOf("  const graphLayoutKey", start);
  assert(start >= 0 && end > start);
  const fetches = [];
  const state = { projectLoaded: true, selectedProjectId: "disposable", agentFilter: "managed:disposable" };
  const api = runInNewContext(`${source.slice(start, end)}
${["message", "requireManagedConnection", "scopedPath", "request", "send", "mutate"].map(declaration).join("\n")}
({refreshScreenshots, screenshotAction, screenshotControls});`, {
    $, S: state,
    bindingReady: () => true,
    projectManagedAgents: () => [{ id: "disposable" }],
    controls: () => api.screenshotControls(),
    render: () => {}, renderProjects: () => {},
    fetch: (path, options) => new Promise(resolve => {
      fetches.push({ path, method: options.method ?? "GET", body: options.body, resolve });
    }),
  });
  const deliver = async (index, code, body) => {
    fetches[index].resolve({ ok: code === 200, status: code, text: async () => JSON.stringify(body) });
  };
  return {
    read: api.refreshScreenshots, action: api.screenshotAction, deliver, fetches,
    boardRefreshed: () => { state.uncertain = false; api.screenshotControls(); },
    view: () => ({ text: status.textContent, failure: status.classList.contains("failure"), disabled: prompt.disabled }),
  };
};

const screenshotsClean = { armed: ["synthetic.png"], archived_count: 0, pending_prompt: null, directory: "/disposable" };
const screenshotsPending = { ...screenshotsClean, pending_prompt: "514964da-fc68-453e-a681-e76cd5a1ba62" };
for (const [code, stale] of [[200, screenshotsClean], [503, { detail: "Old read failed" }]]) {
  const { read, deliver, fetches, view } = screenshotContract();
  const older = read(), newer = read();
  await deliver(1, 200, screenshotsPending); await newer;
  const pending = view();
  assert.match(pending.text, new RegExp(`${screenshotsPending.pending_prompt} unconfirmed; do not resend`));
  assert.equal(pending.disabled, true);
  await deliver(0, code, stale); await older;
  assert.deepEqual(view(), pending, "an older success or error must not publish");

  const failed = read();
  await deliver(2, 503, { detail: "Current read failed" }); await failed;
  assert.deepEqual(view(), {
    text: `Prompt ${screenshotsPending.pending_prompt} unconfirmed; do not resend. Screenshots: Current read failed`,
    failure: true, disabled: true,
  });
  const recovered = read();
  await deliver(3, 200, screenshotsClean); await recovered;
  assert.deepEqual(view(), { text: "1 Armed · 0 Archived · /disposable", failure: false, disabled: false });
  assert.deepEqual(fetches.map(({ method, path }) => [method, path]), Array(4).fill(["GET", "/api/screenshots"]));
}

{
  const { read, deliver, view } = screenshotContract();
  const older = read(), newer = read();
  await deliver(1, 200, screenshotsClean); await newer;
  const cleared = view();
  await deliver(0, 200, screenshotsPending); await older;
  assert.deepEqual(view(), cleared, "an older pending receipt must not restore a cleared warning");
}

{
  const { read, action, deliver, fetches, view } = screenshotContract();
  const oldRead = read(), clear = action("clear"), middleRead = read();
  const archived = { ...screenshotsClean, armed: [], archived_count: 1 };
  await deliver(1, 200, archived); await clear;
  const cleared = { text: "0 Armed · 1 Archived · /disposable", failure: false, disabled: true };
  assert.deepEqual(view(), cleared);
  await deliver(2, 503, { detail: "Pre-acknowledgement read failed" }); await middleRead;
  await deliver(0, 200, screenshotsPending); await oldRead;
  assert.deepEqual(view(), cleared, "an acknowledged action fences all pre-acknowledgement reads");
  const fresh = read();
  await deliver(3, 200, { ...screenshotsClean, archived_count: 1 }); await fresh;
  assert.deepEqual(view(), { text: "1 Armed · 1 Archived · /disposable", failure: false, disabled: false });
  assert.deepEqual(fetches.map(({ method, path, body }) => [method, path, body]), [
    ["GET", "/api/screenshots", undefined], ["POST", "/api/screenshots/clear", "{}"],
    ["GET", "/api/screenshots", undefined], ["GET", "/api/screenshots", undefined],
  ]);
}

{
  const { read, action, deliver, fetches, view } = screenshotContract();
  const latest = read();
  const rejected = assert.rejects(action("clear"), /Clear refused/);
  await deliver(1, 409, { detail: "Clear refused" }); await rejected;
  await deliver(0, 200, screenshotsPending); await latest;
  assert.match(view().text, /unconfirmed; do not resend/);
  assert.equal(view().disabled, true);
  assert.deepEqual(fetches.map(({ method }) => method), ["GET", "POST"], "a refusal cannot hide the current read or retry the action");
}

{
  const { read, action, deliver, fetches, view, boardRefreshed } = screenshotContract();
  const initial = read();
  await deliver(0, 200, screenshotsClean); await initial;
  assert.equal(view().disabled, false);
  const beforeAck = read();
  const rejected = assert.rejects(action("prompt"), /Invalid Screenshots state/);
  await deliver(2, 200, { ...screenshotsClean, pending_prompt: false }); await rejected;
  boardRefreshed();
  assert.equal(view().disabled, true, "board readback cannot reconcile the screenshot mutation");
  await deliver(1, 200, screenshotsClean); await beforeAck;
  assert.match(view().text, /Screenshot action outcome unconfirmed/);
  await assert.rejects(action("prompt"), /do not resend/);
  const failed = read();
  await deliver(3, 503, { detail: "Screenshot verification failed" }); await failed;
  assert.match(view().text, /Screenshot action outcome unconfirmed.*Screenshot verification failed/);
  assert.equal(view().disabled, true);
  const latest = read();
  await deliver(4, 200, screenshotsPending); await latest;
  assert.match(view().text, new RegExp(screenshotsPending.pending_prompt));
  assert.doesNotMatch(view().text, /Screenshot action outcome unconfirmed/);
  assert.equal(view().disabled, true);
  const later = read();
  await deliver(5, 200, screenshotsClean); await later;
  assert.equal(view().disabled, false);
  assert.deepEqual(fetches.filter(r => r.method === "POST").map(r => [r.path, JSON.parse(r.body)]), [
    ["/api/screenshots/prompt", { project_id: "disposable", owner: { kind: "managed", id: "disposable" } }],
  ]);
}

// Owner-local labels are a display projection, never task identity or queue order.
{
  const fixture = ownerFixture(), other = { ...roster[1], project_id: "fixture" };
  S.managedAgents.push(other);
  const owned = (id, owner, status = "todo") => ({ ...managed(id), project_id: "fixture", agent_id: owner.id, assigned_agent: owner, status });
  const b1 = owned("number-b1", other), b2 = owned("number-b2", other, "doing"), b3 = owned("number-b3", other, "done");
  const a4 = { ...owned("number-a4", fixture.owner), trigger_mode: "connection_only" };
  fixture.ordinary.status = "doing";
  const unassigned = [managed("number-unassigned1"), managed("number-unassigned2")];
  const live = { ...fixture.live, id: "number-native", pane_id: "number-native", tab_id: "number-tab" };
  S.hierarchy.agents.push(live);
  const native = { ...fixture.ordinary, id: "number-native-task", native_source: { ...fixture.ordinary.native_source, agent_id: live.id, tab_id: live.tab_id } };
  S.tasks = [fixture.completed, b1, fixture.ordinary, b2, fixture.steering, b3, a4, ...unassigned, native];
  S.orderingVersion = 777; S.laneOrder = []; S.geometry = null;
  S.graphDirection = "top_to_bottom"; S.zoom = 1; S.boardKey = "";
  const expected = new Map(S.tasks.map((task, i) => [task.id, [1, 1, 2, 2, 3, 3, 4, 1, 2, 1][i]]));
  const snapshot = JSON.stringify(S.tasks);
  const checkCards = (view, owner = "") => {
    const selectedTask = view === "kanban" ? S.tasks.find(task => api.taskAgentKey(task) === owner) : null;
    S.view = view; S.agentFilter = owner; S.selected = selectedTask ? `task:${selectedTask.id}` : ""; S.boardKey = "";
    api.renderBoard();
    const cards = $("board").querySelectorAll(".node-card");
    const tasks = S.tasks.filter(task => view === "dag" || api.taskAgentKey(task) === owner);
    assert.equal(cards.length, tasks.length);
    for (const task of tasks) {
      const card = cards.find(card => card.dataset.ref === `task:${task.id}`), ordinal = expected.get(task.id);
      assert.ok(card);
      assert.equal(Number(card.dataset.displayOrdinal), ordinal);
      assert.equal(Number(card.dataset.order), S.tasks.indexOf(task) + 1, "absolute index remains distinct from display ordinal");
      assert.ok(card.getAttribute("aria-label").startsWith(`Task ${ordinal}: `), "managed and native accessible labels use the same ordinal");
      if (view === "dag") {
        assert.equal(card.querySelector(".graph-card-number").textContent, `${ordinal}.`);
        assert.equal(S.geometry.positions.get(card.dataset.ref).taskLabel, `#${ordinal} ${task.title}`);
      } else assert.ok(card.querySelector("strong").textContent.startsWith(`${ordinal}. `));
      S.selected = card.dataset.ref; api.renderInspector();
      assert.equal($("selected-number").textContent, `#${ordinal}`);
      assert.equal(numberingApi.titleFor({ kind: "task", task_id: task.id }), `#${ordinal} ${task.title}`);
    }
    assert.equal(S.orderingVersion, 777, "display never changes the ordering concurrency token");
  };
  measuredSteeringOrdinals.length = 0;
  checkCards("dag");
  assert.deepEqual(measuredSteeringOrdinals, ["3."], "steering measurement uses its owner-local heading, not layout row");
  for (const owner of ["managed:named-a", "managed:named-b", "unassigned", "native:number-native"]) checkCards("kanban", owner);
  assert.equal(JSON.stringify(S.tasks), snapshot, "all displays retain the exact mixed task snapshot");
  assert.equal(numberingApi.taskDisplayOrdinal(fixture.ordinary), numberingApi.taskDisplayOrdinal(b2), "concurrent owners can both execute task 2");
  assert.ok(numberingApi.prerequisiteIdentity(b2.id).startsWith(`#2 · ${b2.title} · ${b2.id}`));
  const decision = { source: { kind: "task", task_id: a4.id }, context: { options: [{ id: "choose-b2", target: { kind: "task", task_id: b2.id } }] } };
  assert.equal(numberingApi.decisionDestination(decision, "choose-b2"), `Task 2 · ${b2.title}`);
  assert.equal(numberingApi.decisionDestination(decision, "normal"), `Continue to Task 1 · ${b1.title}`);
  S.laneOrder = ["native:number-native", "managed:named-b", "unassigned", "managed:named-a"];
  S.graphDirection = "left_to_right";
  checkCards("dag");
  assert.equal(JSON.stringify(S.tasks), snapshot, "lane order and graph direction never reorder task labels");

  // Drag guidance names owner-local endpoints, while insertion still uses exact IDs.
  let drop;
  const dragApi = runInNewContext(`${declaration("moveTaskDrag")}\nmoveTaskDrag`, { ...context, taskDropTarget: () => drop, cancelTaskDrag: noop });
  const target = $("board").querySelectorAll(".node-card").find(card => card.dataset.taskId === b2.id);
  S.drag = { active: true, pointerId: 51, ghost: new Element("div"), grabX: 0, grabY: 0, scale: 1, view: "dag", taskIds: S.tasks.map(task => task.id) };
  drop = { kind: "card", card: target, placement: "before" };
  dragApi({ pointerId: 51, buttons: 1, clientX: 0, clientY: 0, preventDefault: noop });
  assert.ok($("board-help").textContent.startsWith(`Release to move before #2 ${b2.title};`));
  drop = { kind: "fifo", sourceTaskId: b1.id, targetTaskId: b2.id };
  dragApi({ pointerId: 51, buttons: 1, clientX: 0, clientY: 0, preventDefault: noop });
  assert.ok($("board-help").textContent.startsWith(`Release to insert between #1 ${b1.title} and #2 ${b2.title}.`));
  S.drag = null;

  S.tasks = [b3, ...S.tasks.filter(task => task !== b3)];
  expected.set(b3.id, 1); expected.set(b1.id, 2); expected.set(b2.id, 3);
  checkCards("dag");
  a4.agent_id = other.id; a4.assigned_agent = other;
  expected.set(a4.id, 4);
  checkCards("kanban", "managed:named-b");
  assert.equal(numberingApi.taskDisplayOrdinals().get(fixture.steering.id), 3, "reassignment recomputes both owners without changing native coalescing");
  S.tasks = S.tasks.filter(task => task !== b1);
  expected.set(b2.id, 2); expected.set(a4.id, 3);
  checkCards("dag");
}
// CSS is asserted separately: the CPU DOM has no browser layout engine.
{
  const bounds = graphStyles.match(/^\.kanban-column \{([^}]+)\}/m)[1];
  assert.match(bounds, /top:\s*10px/); assert.match(bounds, /bottom:\s*12px/);
  assert.doesNotMatch(graphStyles, /\.kanban-column\[data-status="done"\]\s*\{[^}]*(?:top|bottom|height):/, "Done cannot override the shared column bounds");
  const cleanup = graphStyles.match(/^#done-cleanup \{([^}]+)\}/m)[1];
  assert.match(cleanup, /top:\s*0;/);
  assert.doesNotMatch(cleanup, /transform:|zoom:/, "Clean-up stays inside the same scaled header rather than shifting Done");
  for (const zoom of [.25, .5, 1, 2]) {
    S.zoom = zoom; S.view = "kanban"; S.selected = ""; S.agentFilter = "managed:named-b"; S.boardKey = "";
    api.renderBoard();
    const columns = $("board").querySelectorAll(".kanban-column");
    assert.equal(columns.length, 3);
    assert.deepEqual(columns.map(column => [column.style.top, column.style.bottom, column.style.height]), [[undefined, undefined, undefined], [undefined, undefined, undefined], [undefined, undefined, undefined]], "every status uses identical shared CSS vertical bounds");
    const done = columns.find(column => column.dataset.status === "done");
    assert.equal(done.querySelector(".cleanup-control").parentElement, done);
    assert.ok(done.querySelector("h3").textContent.startsWith("Done"));
  }
}

console.log("steering CPU DOM contract passed: observed bodies, geometry, canonical ordering, owner navigation, scoped playback, atomic prerequisites, retained drafts, multi-active ownership, fenced project parallelism and screenshot reply ordering");
