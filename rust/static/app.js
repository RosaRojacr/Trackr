(() => {
  "use strict";
  const $ = (id) => document.getElementById(id);
  const json = (value) => JSON.stringify(value, null, 2);
  const displayJson = (value) => JSON.stringify(value, (_key, item) => item?.type === "image" && typeof item.data === "string" && typeof item.mimeType === "string" ? { type: "image", mimeType: item.mimeType, data: `[${imageBytes(item)} decoded bytes; attachment retained]` } : item, 2);
  const imageBytes = (image) => image.data.length / 4 * 3 - (image.data.endsWith("==") ? 2 : image.data.endsWith("=") ? 1 : 0);
  const imageSummary = (images = []) => `${images.length} image${images.length === 1 ? "" : "s"}${images.length ? ` · ${images.map((image) => image.mimeType).join(", ")}` : ""}`;
  const clone = (value) => structuredClone(value);
  const el = (tag, text, className) => { const node = document.createElement(tag); if (text !== undefined) node.textContent = text; if (className) node.className = className; return node; };
  const setMenuHint = (targetOrId, parts) => {
    const target = typeof targetOrId === "string" ? $(targetOrId) : targetOrId;
    if (!target) return;
    const fragment = document.createDocumentFragment();
    for (const [kind, value] of parts) {
      if (kind === "key") {
        const key = el("kbd", value, "menu-keycap");
        key.setAttribute("aria-label", value);
        fragment.append(key);
      } else fragment.append(document.createTextNode(value));
    }
    target.replaceChildren(fragment);
  };
  const menuMoveHint = [
    ["key", "↑↓←→"], ["text", " Focus nearest control · "],
    ["key", "Enter"], ["text", " Activate · "], ["key", "Shift"],
    ["text", "+"], ["key", "←"], ["text", "/"], ["key", "→"],
    ["text", " or "], ["key", "<"], ["text", "/"], ["key", ">"], ["text", " Adjust"],
  ];
  const MENU_ROOT_SELECTOR = "dialog, .project-switcher";
  const isMenuField = (input) => input.closest(MENU_ROOT_SELECTOR) !== null;
  const svgEl = (tag, attributes) => { const node = document.createElementNS("http://www.w3.org/2000/svg", tag); for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value); return node; };
  const menuLabel = (title, requirement = null, counter = null) => `${title}${requirement ? ` (${requirement})` : ""}:${counter ? ` ${counter[0]}/${counter[1]}${counter[2] ? ` ${counter[2]}` : ""}` : ""}`;
  const preparedMenuFields = new WeakSet();
  // Only label presentation changes; required flags, limits and serialized values remain native.
  const menuFieldLabel = (input, title, requirement = null, counter = undefined) => {
    const label = input.closest("label");
    if (!isMenuField(input) || !label || input.matches("input[type='checkbox'], input[type='radio']")) return;
    let prefix = label.firstChild;
    if (!prefix || prefix === input || prefix.classList?.contains("menu-selector")) return;
    if (prefix.nodeType === Node.TEXT_NODE) { const row = el("span", prefix.textContent, "menu-label-row"); prefix.replaceWith(row); prefix = row; }
    const limit = input.dataset.menuLabelLimit ?? input.getAttribute("maxlength");
    const length = input.id === "task-description" && input.dataset.imageComposerLength !== undefined ? Number(input.dataset.imageComposerLength) : [...input.value].length;
    const count = counter === undefined && limit !== null ? [length, Number(limit)] : counter;
    label.classList.add("menu-field-label");
    if (prefix.nodeType === Node.ELEMENT_NODE) prefix.classList.add("menu-label-row");
    const compact = Boolean(input.closest(".compact-rename, .rename-only"));
    const text = menuLabel(title, compact ? null : requirement, compact ? null : count);
    input.dataset.menuLabelTitle = title; input.dataset.menuLabelRequirement = requirement || "";
    if (prefix.textContent !== text) prefix.textContent = text;
  };
  const prepareMenuFieldLabel = (input) => {
    const label = input.closest("label");
    if (preparedMenuFields.has(input)) return;
    if (!isMenuField(input) || !label || input.matches("input[type='checkbox'], input[type='radio']")) return;
    const prefix = label.firstChild;
    if (!prefix || prefix === input || prefix.classList?.contains("menu-selector")) return;
    const original = prefix.textContent.trim(), optional = /\(optional\)/i.test(original);
    const title = input.matches('select[id$="-model"], select[data-field="model"]') ? "Model Selection"
      : original.replace(/\s*\((?:required|optional)\)/ig, "").replace(/:\s*$/, "").trim();
    const required = input.required || /\(required\)/i.test(original) || ["loop-end", "loop-command"].includes(input.id);
    const requirement = required ? "Required" : optional ? "Optional" : null;
    const update = () => menuFieldLabel(input, input.dataset.menuLabelTitle || title, input.dataset.menuLabelRequirement || requirement);
    input.addEventListener("input", update); input.addEventListener("change", update); update();
    preparedMenuFields.add(input);
  };
  const refreshMenuCounters = () => {
    for (const root of document.querySelectorAll(MENU_ROOT_SELECTOR)) {
      for (const input of root.querySelectorAll("[maxlength][data-menu-label-title]")) {
        menuFieldLabel(input, input.dataset.menuLabelTitle, input.dataset.menuLabelRequirement || null);
      }
    }
  };
  const interventionNoteLabel = () => {
    const input = $("intervention-response"), label = $("intervention-response-label");
    label.textContent = menuLabel(label.dataset.title || "Add a note", label.dataset.requirement || "Optional", input.hasAttribute("maxlength") ? [[...input.value].length, input.maxLength] : null);
  };
  const multilineEditors = new WeakMap();
  let multilineId = 0, multilineDrag = null;
  const multilineLabel = (input) => {
    const labelled = input.getAttribute("aria-labelledby")?.split(/\s+/).map((id) => $(id)?.textContent || "").join(" ");
    return (labelled || input.closest("label")?.firstChild?.textContent || "Multiline editor").trim();
  };
  const multilineBounds = (input) => {
    const style = getComputedStyle(input), row = parseFloat(style.lineHeight) || (parseFloat(style.fontSize) || 16) * 1.5;
    const chrome = ["paddingTop", "paddingBottom", "borderTopWidth", "borderBottomWidth"].reduce((total, key) => total + (parseFloat(style[key]) || 0), 0);
    const body = input.closest('.editor-body, .intervention-body, [role="tabpanel"]'), dialog = input.closest("dialog");
    const viewport = window.visualViewport?.height || innerHeight;
    // The question dialog grows with its contents. Measure against its cap,
    // not its current height, leaving three rows for the prompt and choices.
    const reply = input.id === "intervention-response";
    let available = reply ? parseFloat(getComputedStyle(dialog).maxHeight) - 3 * row
      : body?.clientHeight || Math.min(viewport * .65, dialog?.clientHeight || viewport);
    if (!body && dialog) {
      for (const fixed of dialog.querySelectorAll(".menu-header, #intervention-workspace-goals, .intervention-content-heading, .dialog-actions, .editor-keyboard-help")) available -= fixed.offsetHeight;
    }
    // In short windows the question and editor scroll together above actions.
    const maximum = reply ? Math.max(6 * row + chrome, available - 80) : Math.max(1, Math.min(viewport - 80, available - 80));
    return { row, minimum: Math.min(maximum, row * 3 + chrome), maximum };
  };
  const multilineOwner = (input) => [
    input.parentElement, input.closest("dialog"), ...document.querySelectorAll("dialog[open]"),
    S.selectedProjectId, S.selected, S.selectedEdge,
    S.taskDraft, S.connectionDraft, S.rosterDraft,
    interventions.selected?.key, input.dataset.askEntry, input.dataset.askQuestion, input.dataset.askMode,
  ];
  const multilineAvailable = (input) => {
    if (input.hasAttribute("data-multiline-fill")) return false;
    const dialog = input.closest("dialog"), modal = [...document.querySelectorAll("dialog[open]")].at(-1);
    return input.isConnected && !input.matches(":disabled") && !input.closest("[hidden], [inert]") && (!dialog || dialog.open)
      && (!modal || modal === dialog) && !S.drag && !S.pick && !S.inspectorResize;
  };
  const finishMultilineResize = (event) => {
    const drag = multilineDrag;
    if (!drag || (event?.pointerId !== undefined && event.pointerId !== drag.pointerId)) return;
    multilineDrag = null;
    suppressDragClick = true;
    drag.grip.removeAttribute("data-resizing");
    document.body.classList.remove("multiline-resizing");
    if (drag.grip.hasPointerCapture(drag.pointerId)) drag.grip.releasePointerCapture(drag.pointerId);
  };
  const multilineDragValid = () => {
    if (!multilineDrag) return false;
    const { input, owner } = multilineDrag, current = multilineOwner(input);
    return multilineAvailable(input) && document.activeElement === multilineDrag.grip
      && owner.length === current.length && owner.every((value, index) => value === current[index]);
  };
  const multilineHeight = (input) => {
    const state = multilineEditors.get(input);
    if (!state || !input.getClientRects().length) return;
    const bounds = multilineBounds(input), expanded = input.dataset.multilineExpanded === "true";
    state.defaultHeight ??= input.getBoundingClientRect().height || bounds.minimum;
    const preferred = expanded ? bounds.maximum : state.preferredHeight ?? state.defaultHeight;
    const height = Math.max(bounds.minimum, Math.min(bounds.maximum, preferred));
    const value = `${height}px`;
    if (input.style.getPropertyValue("--multiline-height") !== value) input.style.setProperty("--multiline-height", value);
    if (input.dataset.multilineSized !== "true") input.dataset.multilineSized = "true";
    const gap = parseFloat(getComputedStyle(input.parentElement).rowGap) || 0;
    state.tools.style.setProperty("--multiline-gap", `${gap}px`);
    state.grip.setAttribute("aria-valuemin", String(Math.round(bounds.minimum)));
    state.grip.setAttribute("aria-valuemax", String(Math.round(bounds.maximum)));
    state.grip.setAttribute("aria-valuenow", String(Math.round(height)));
    state.grip.setAttribute("aria-valuetext", `${Math.round(height)} pixels high; Up shrinks, Down grows`);
    return { ...bounds, rendered: height };
  };
  const syncMultiline = (input) => {
    const state = multilineEditors.get(input);
    if (!state) return;
    const hidden = input.hidden || Boolean(input.closest("[hidden]"));
    if (state.tools.hidden !== hidden) state.tools.hidden = hidden;
    const disabled = input.matches(":disabled");
    for (const control of [state.button, state.grip]) if (control.disabled !== disabled) control.disabled = disabled;
    const expanded = input.dataset.multilineExpanded === "true", action = expanded ? "Retract" : "Expand";
    if (state.button.getAttribute("aria-expanded") !== String(expanded)) {
      state.button.setAttribute("aria-expanded", String(expanded));
      setMenuHint(state.button, [["text", `${expanded ? "⌄" : "⌃"} ${action} `], ["key", "Ctrl+E"]]);
    }
    state.button.setAttribute("aria-label", `${action} ${multilineLabel(input)} (Ctrl+E)`);
    state.grip.setAttribute("aria-label", `Resize ${multilineLabel(input)}; Alt+Up shrinks, Alt+Down grows`);
    multilineHeight(input);
  };
  const presentMultiline = (input, change, focus = false) => {
    const state = multilineEditors.get(input), ancestors = [];
    for (let node = input.parentElement; node; node = node.parentElement) ancestors.push([node, node.scrollLeft, node.scrollTop]);
    const scroll = [input.scrollLeft, input.scrollTop];
    if (!state.presentedScroll || scroll.some((value, index) => value !== state.presentedScroll[index])) state.scroll = scroll;
    const revision = ++state.revision;
    state.restoring = true;
    change();
    syncMultiline(input);
    // Presentation never resets the value, selection, validation, or DOM node.
    if (focus) input.focus({ preventScroll: true });
    const restoreScroll = () => {
      if (state.revision !== revision) return;
      [input.scrollLeft, input.scrollTop] = state.scroll;
      state.presentedScroll = [input.scrollLeft, input.scrollTop];
      for (const [node, left, top] of ancestors) { node.scrollLeft = left; node.scrollTop = top; }
    };
    restoreScroll();
    requestAnimationFrame(() => {
      restoreScroll();
      requestAnimationFrame(() => { if (state.revision === revision) state.restoring = false; });
    });
  };
  const toggleMultiline = (input) => {
    if (!input.matches("textarea") || !multilineAvailable(input)) return;
    prepareMultiline(input);
    finishMultilineResize();
    presentMultiline(input, () => { input.dataset.multilineExpanded = String(input.dataset.multilineExpanded !== "true"); }, true);
  };
  const resizeMultiline = (input, height) => {
    const state = multilineEditors.get(input), bounds = multilineBounds(input);
    presentMultiline(input, () => {
      // Preference survives a temporarily smaller body; only rendering clamps it.
      state.preferredHeight = Math.max(bounds.minimum, height);
      input.dataset.multilineExpanded = "false";
    });
  };
  const prepareMultiline = (input) => {
    if (!input.matches("textarea") || input.hasAttribute("data-multiline-fill")) return;
    if (multilineEditors.has(input)) {
      const state = multilineEditors.get(input);
      if (input.nextElementSibling !== state.tools) input.after(state.tools);
      multilineLayoutObserver.observe(input);
      syncMultiline(input); return;
    }
    if (!input.id) input.id = `multiline-editor-${++multilineId}`;
    const tools = el("div", undefined, "multiline-tools"), button = el("button"), grip = el("button", undefined, "multiline-grip");
    button.type = grip.type = "button"; button.className = "multiline-toggle";
    button.setAttribute("aria-controls", input.id); button.setAttribute("aria-keyshortcuts", "Control+E");
    grip.setAttribute("role", "separator"); grip.setAttribute("aria-orientation", "horizontal");
    grip.setAttribute("aria-controls", input.id); grip.setAttribute("aria-keyshortcuts", "Alt+ArrowUp Alt+ArrowDown Control+E");
    grip.append(el("span"));
    tools.append(grip, button); input.after(tools);
    multilineEditors.set(input, { tools, button, grip, defaultHeight: null, preferredHeight: null, scroll: [input.scrollLeft, input.scrollTop], presentedScroll: null, restoring: false, revision: 0 });
    input.dataset.multilineExpanded = "false";
    input.setAttribute("aria-keyshortcuts", "Control+E Alt+ArrowUp Alt+ArrowDown");
    button.addEventListener("click", (event) => { event.preventDefault(); event.stopPropagation(); toggleMultiline(input); });
    grip.addEventListener("click", (event) => { event.preventDefault(); event.stopImmediatePropagation(); });
    grip.addEventListener("pointerdown", (event) => {
      event.preventDefault(); event.stopImmediatePropagation();
      if (event.button !== 0 || !event.isPrimary || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || !multilineAvailable(input)) return;
      finishMultilineResize();
      const bounds = multilineHeight(input);
      if (!bounds) return;
      grip.focus({ preventScroll: true });
      grip.setPointerCapture(event.pointerId);
      multilineDrag = { input, grip, pointerId: event.pointerId, y: event.clientY, height: bounds.rendered, owner: multilineOwner(input) };
      grip.dataset.resizing = "true"; document.body.classList.add("multiline-resizing");
    });
    grip.addEventListener("lostpointercapture", finishMultilineResize);
    input.addEventListener("scroll", () => {
      const state = multilineEditors.get(input);
      if (!state.restoring) state.presentedScroll = state.scroll = [input.scrollLeft, input.scrollTop];
    });
    multilineLayoutObserver.observe(input);
    for (const owner of [input.closest('.editor-body, .intervention-body, [role="tabpanel"]'), input.closest("dialog")]) if (owner) multilineLayoutObserver.observe(owner);
    syncMultiline(input);
  };
  // Static, readonly and subsequently authored multiline controls share one
  // presentation path. Single-line inputs and read-text/menu surfaces do not.
  const prepareMultilineTree = (root) => {
    if (!(root instanceof Element)) return;
    if (root.matches("textarea")) prepareMultiline(root);
    for (const input of root.querySelectorAll("textarea")) prepareMultiline(input);
  };
  const refreshMultilineLayout = () => {
    for (const input of document.querySelectorAll("textarea")) if (multilineEditors.has(input)) multilineHeight(input);
  };
  const multilineLayoutObserver = new ResizeObserver(refreshMultilineLayout);
  const multilineObserver = new MutationObserver((changes) => {
    if (multilineDrag && !multilineDragValid()) finishMultilineResize();
    for (const change of changes) {
      if (change.type === "attributes") prepareMultilineTree(change.target);
      else {
        for (const removed of change.removedNodes) {
          if (!(removed instanceof Element)) continue;
          const inputs = removed.matches("textarea") ? [removed] : removed.querySelectorAll("textarea");
          for (const input of inputs) if (!input.isConnected) multilineLayoutObserver.unobserve(input);
        }
        for (const added of change.addedNodes) prepareMultilineTree(added);
      }
    }
  });
  document.addEventListener("focusin", (event) => { if (event.target.matches("textarea")) prepareMultiline(event.target); });
  document.addEventListener("focusout", (event) => { if (event.target === multilineDrag?.grip) finishMultilineResize(); }, true);
  document.addEventListener("keydown", (event) => {
    if (multilineDrag) {
      if (event.key === "Escape") finishMultilineResize();
      event.preventDefault(); event.stopImmediatePropagation(); return;
    }
    if (event.defaultPrevented || event.isComposing || event.metaKey || event.shiftKey) return;
    const target = event.target, grip = target.closest(".multiline-grip");
    const input = target.matches("textarea") ? target : grip ? $(grip.getAttribute("aria-controls")) : null;
    if (!input || !multilineAvailable(input)) return;
    if (!event.ctrlKey && event.altKey && ["ArrowUp", "ArrowDown"].includes(event.key)) {
      event.preventDefault(); event.stopImmediatePropagation(); prepareMultiline(input);
      const bounds = multilineHeight(input);
      if (bounds) resizeMultiline(input, bounds.rendered + (event.key === "ArrowDown" ? bounds.row : -bounds.row));
    } else if (event.ctrlKey && !event.altKey && event.key.toLowerCase() === "e") {
      event.preventDefault(); event.stopImmediatePropagation();
      if (!event.repeat) toggleMultiline(input);
    }
  }, true);
  const moveMultilineResize = (event) => {
    const drag = multilineDrag;
    if (!drag || event.pointerId !== drag.pointerId) return;
    event.preventDefault(); event.stopImmediatePropagation();
    if (!multilineDragValid() || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || (event.type !== "pointerup" && !(event.buttons & 1))) { finishMultilineResize(event); return; }
    if (event.clientY !== drag.y) drag.moved = true;
    if (drag.moved) resizeMultiline(drag.input, drag.height + event.clientY - drag.y);
    if (event.type === "pointerup") finishMultilineResize(event);
  };
  document.addEventListener("pointermove", moveMultilineResize, { capture: true, passive: false });
  document.addEventListener("pointerup", moveMultilineResize, true);
  document.addEventListener("pointercancel", (event) => {
    if (!multilineDrag || event.pointerId !== multilineDrag.pointerId) return;
    event.preventDefault(); event.stopImmediatePropagation(); finishMultilineResize(event);
  }, true);
  const resizeMultilineViewport = () => { finishMultilineResize(); refreshMultilineLayout(); };
  window.addEventListener("resize", resizeMultilineViewport);
  window.visualViewport?.addEventListener("resize", resizeMultilineViewport);
  window.addEventListener("blur", () => finishMultilineResize());
  document.addEventListener("visibilitychange", () => { if (document.hidden) finishMultilineResize(); });
  // Quota details and every other hover message share this accessible surface.
  const tooltip = el("div", undefined, "shared-tooltip");
  tooltip.id = "shared-tooltip"; tooltip.setAttribute("role", "tooltip"); tooltip.setAttribute("popover", "manual");
  document.body.append(tooltip);
  let tooltipOwner = null, tooltipTimer;
  const hideTooltip = () => { clearTimeout(tooltipTimer); tooltipOwner = null; if (tooltip.matches(":popover-open")) tooltip.hidePopover(); };
  const setTooltip = (node, text) => {
    node.dataset.tooltip = text || "";
    if (text) node.setAttribute("aria-description", text); else node.removeAttribute("aria-description");
    if (tooltipOwner === node) { if (text) tooltip.textContent = text; else hideTooltip(); }
  };
  const showTooltip = (node, pointer = null) => {
    clearTimeout(tooltipTimer);
    if (!node?.dataset.tooltip) { hideTooltip(); return; }
    tooltipOwner = node; tooltip.textContent = node.dataset.tooltip;
    if (!tooltip.matches(":popover-open")) tooltip.showPopover();
    const box = tooltip.getBoundingClientRect(), rect = pointer ? null : node.getBoundingClientRect();
    const right = pointer ? pointer.clientX + 4 : rect.left;
    const below = pointer ? pointer.clientY + 16 : rect.bottom + 6;
    const left = right + box.width <= innerWidth - 4 ? right
      : pointer ? pointer.clientX - box.width - 4 : innerWidth - box.width - 4;
    const top = below + box.height <= innerHeight - 4 ? below
      : (pointer ? pointer.clientY - 4 : rect.top - 6) - box.height;
    tooltip.style.left = `${Math.max(4, Math.min(left, innerWidth - box.width - 4))}px`;
    tooltip.style.top = `${Math.max(4, Math.min(top, innerHeight - box.height - 4))}px`;
  };
  document.addEventListener("pointerover", (event) => {
    if (tooltip.contains(event.target)) { clearTimeout(tooltipTimer); return; }
    const node = event.target.closest("[data-tooltip]");
    if (node === tooltipOwner && node) { clearTimeout(tooltipTimer); return; }
    showTooltip(node, event);
  });
  document.addEventListener("pointerout", (event) => {
    if (event.relatedTarget && (tooltip.contains(event.relatedTarget) || tooltipOwner?.contains(event.relatedTarget))) return;
    tooltipTimer = setTimeout(hideTooltip, 150);
  });
  document.addEventListener("focusin", (event) => {
    const node = event.target.closest("[data-tooltip]");
    if (node !== tooltipOwner) showTooltip(node);
  });
  document.addEventListener("focusout", hideTooltip);
  document.addEventListener("keydown", (event) => { if (event.key === "Escape") hideTooltip(); });
  document.addEventListener("scroll", (event) => { if (!tooltip.contains(event.target)) hideTooltip(); }, true);
  window.addEventListener("resize", hideTooltip);
  for (const node of document.querySelectorAll("[title]")) { setTooltip(node, node.getAttribute("title")); node.removeAttribute("title"); }
  const renderSegments = (container, selected) => {
    for (const button of container.querySelectorAll("[data-segment]")) button.setAttribute("aria-pressed", String(button.dataset.segment === selected));
  };
  const bindSegments = (container, activate) => {
    container.addEventListener("click", (event) => {
      const button = event.target.closest("button[data-segment]");
      if (button && !button.disabled) activate(button.dataset.segment, button);
    });
    container.addEventListener("keydown", (event) => {
      if (!["Home", "End"].includes(event.key)) return;
      const buttons = [...container.querySelectorAll("[data-segment]:not(:disabled)")];
      const next = event.key === "Home" ? 0 : buttons.length - 1;
      if (buttons[next]) { event.preventDefault(); buttons[next].focus(); }
    });
  };
  // Wrap only text, leaving icons, inputs and specialized task/action palettes intact.
  const neutralControlSelector = "button:not(.node-card, .todo-graph-item, .checklist-disclosure, .loop-condition, .loop-branch-label, .portal, .edge-chip, .agent-lane-heading, .danger, .magic, [data-task-kind], [data-connection-kind])";
  const headerInkSelector = ".standard-toolbar-button, header button, #project-tabs button, .workspace-toolbar button, .board-panel > .section-heading button, #graph-zoom, #graph-direction, .cleanup-control";
  const wrapControlText = (node) => {
    for (const child of [...node.childNodes]) {
      if (child.nodeType === Node.TEXT_NODE && child.textContent.trim()) {
        const label = el("span", undefined, "control-label");
        child.replaceWith(label); label.append(child);
      } else if (child.nodeType === Node.ELEMENT_NODE && !child.matches(".control-label, .project-state, .menu-keycap, svg, input, textarea, select")) wrapControlText(child);
    }
  };
  const prepareControlText = (root) => {
    if (!(root instanceof Element)) return;
    const control = root.closest(`${neutralControlSelector}, ${headerInkSelector}`);
    if (control) wrapControlText(control);
    else for (const child of root.querySelectorAll(`${neutralControlSelector}, ${headerInkSelector}`)) wrapControlText(child);
  };
  const controlTextObserver = new MutationObserver((changes) => {
    const roots = new Set(changes.map((change) => change.target.nodeType === Node.ELEMENT_NODE ? change.target : change.target.parentElement));
    for (const root of roots) prepareControlText(root);
    scheduleHeaderInk();
  });
  // Move only the painted contents, never the button/grid/tab layout boxes.
  // DOM ranges locate shaped text; raster alpha gives its physical-pixel ink edges.
  const headerInkContext = document.createElement("canvas").getContext("2d", { willReadFrequently: true });
  const headerInkCache = new Map();
  const headerInkOffsets = new WeakMap(), headerInkButtons = new Set();
  let headerInkFrame = 0;
  const headerTextInk = (node, include) => {
    const style = getComputedStyle(node.parentElement), range = document.createRange();
    if (style.visibility !== "visible") return;
    const fontProperties = ["font", "direction", "fontKerning", "fontStretch", "fontVariantCaps", "letterSpacing", "wordSpacing", "textRendering"];
    const measure = (start, end) => {
      range.setStart(node, start); range.setEnd(node, end);
      const rect = range.getBoundingClientRect(), text = range.toString().replace(/\s+/g, " ");
      if (!rect.width || !text.trim()) return;
      const scale = devicePixelRatio, origin = Math.floor(rect.left * scale), phase = rect.left * scale - origin;
      const key = JSON.stringify([text, scale, phase, ...fontProperties.map((property) => style[property])]);
      let ink = headerInkCache.get(key);
      if (!ink) {
        for (const property of fontProperties) headerInkContext[property] = style[property];
        headerInkContext.textAlign = "left";
        const metrics = headerInkContext.measureText(text), padding = Math.ceil(parseFloat(style.fontSize) * scale);
        const canvas = headerInkContext.canvas;
        canvas.width = Math.ceil(Math.max(rect.width, metrics.width, metrics.actualBoundingBoxRight) * scale) + padding * 2;
        canvas.height = Math.ceil((metrics.actualBoundingBoxAscent + metrics.actualBoundingBoxDescent) * scale) + padding * 2;
        for (const property of fontProperties) headerInkContext[property] = style[property];
        headerInkContext.textAlign = "left";
        headerInkContext.scale(scale, scale);
        headerInkContext.fillText(text, (padding + phase) / scale, padding / scale + metrics.actualBoundingBoxAscent);
        const pixels = headerInkContext.getImageData(0, 0, canvas.width, canvas.height).data;
        let first = canvas.width, last = -1;
        for (let y = 0; y < canvas.height; y++) for (let x = 0; x < canvas.width; x++) {
          if (pixels[(y * canvas.width + x) * 4 + 3]) { first = Math.min(first, x); last = Math.max(last, x); }
        }
        ink = [first - padding, last + 1 - padding];
        if (headerInkCache.size >= 256) headerInkCache.clear();
        headerInkCache.set(key, ink);
      }
      include((origin + ink[0]) / scale, (origin + ink[1]) / scale);
    };
    range.selectNodeContents(node);
    if (range.getClientRects().length <= 1) measure(0, node.length);
    else {
      // Preserve shaping within each line if a toolbar label wraps on a narrow viewport.
      let start = 0, top;
      for (let end = 1; end <= node.length; end++) {
        range.setStart(node, end - 1); range.setEnd(node, end);
        const rect = range.getBoundingClientRect();
        if (top !== undefined && rect.top !== top) { measure(start, end - 1); start = end - 1; }
        top = rect.top;
      }
      measure(start, node.length);
    }
  };
  const alignHeaderInk = () => {
    headerInkFrame = 0;
    for (const button of headerInkButtons) {
      if (!button.isConnected) { headerInkResizeObserver.unobserve(button); headerInkButtons.delete(button); continue; }
      if (button.closest("#graph-navigation")) continue;
      const box = button.getBoundingClientRect();
      if (!box.width || !box.height) continue;
      let left = Infinity, right = -Infinity;
      const include = (start, end) => { left = Math.min(left, start); right = Math.max(right, end); };
      const walker = document.createTreeWalker(button, NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) {
        if (!walker.currentNode.parentElement.closest("svg, .sr-only, [hidden]")) headerTextInk(walker.currentNode, include);
      }
      for (const shape of button.querySelectorAll("svg path, svg rect, svg circle, svg ellipse, svg line, svg polyline, svg polygon")) {
        const style = getComputedStyle(shape), matrix = shape.getScreenCTM();
        if (!matrix || style.visibility !== "visible" || style.display === "none" || Number(style.opacity) === 0) continue;
        const fill = style.fill !== "none", stroke = style.stroke !== "none" && Number(style.strokeOpacity) !== 0 ? parseFloat(style.strokeWidth) : 0;
        if (!fill && !stroke) continue;
        const bounds = shape.getBBox();
        // Header outline icons use round caps/joins: their painted extent is the
        // geometric bounds plus half the stroke, transformed into screen space.
        const padding = stroke * (style.vectorEffect === "non-scaling-stroke" ? 1 : Math.hypot(matrix.a, matrix.c)) / 2;
        const corners = [matrix.a * bounds.x + matrix.c * bounds.y, matrix.a * (bounds.x + bounds.width) + matrix.c * bounds.y, matrix.a * bounds.x + matrix.c * (bounds.y + bounds.height), matrix.a * (bounds.x + bounds.width) + matrix.c * (bounds.y + bounds.height)];
        include(Math.floor((matrix.e + Math.min(...corners) - padding) * devicePixelRatio) / devicePixelRatio, Math.ceil((matrix.e + Math.max(...corners) + padding) * devicePixelRatio) / devicePixelRatio);
      }
      if (!Number.isFinite(left)) continue;
      // Whole physical-pixel moves retain glyph raster phase and leave at most
      // one pixel of unavoidable left/right parity difference.
      const offset = (headerInkOffsets.get(button) || 0) + Math.round((box.left + box.right - left - right) * devicePixelRatio / 2) / devicePixelRatio;
      // Relative positioning is layout-neutral, so this cannot resize its observer target.
      if (Math.abs(offset - (headerInkOffsets.get(button) || 0)) > .001) {
        button.style.setProperty("--header-ink-offset", `${offset}px`);
        headerInkOffsets.set(button, offset);
      }
    }
  };
  const scheduleHeaderInk = () => {
    for (const button of document.querySelectorAll(headerInkSelector)) {
      if (!headerInkButtons.has(button)) { headerInkButtons.add(button); headerInkResizeObserver.observe(button); }
    }
    if (!headerInkFrame) headerInkFrame = requestAnimationFrame(alignHeaderInk);
  };
  const headerInkResizeObserver = new ResizeObserver(scheduleHeaderInk);
  const headerInkStyleObserver = new MutationObserver(scheduleHeaderInk);
  window.addEventListener("resize", scheduleHeaderInk);
  document.fonts.addEventListener("loadingdone", () => { headerInkCache.clear(); scheduleHeaderInk(); });
  document.addEventListener("visibilitychange", () => { if (!document.hidden) scheduleHeaderInk(); });
  const CONNECTION_KINDS = ["human", "linked_code", "pre_coded", "llm_judge"];
  const CONNECTION_SECTIONS = [...CONNECTION_KINDS, "unconditional"];
  const conditionField = (kind, name) => $(`connection-${kind}-${name}`);
  for (const kind of CONNECTION_SECTIONS) {
    const section = $("connection-condition-template").content.firstElementChild.cloneNode(true);
    section.id = `connection-condition-${kind}`; section.dataset.conditionKind = kind;
    section.querySelector("legend").textContent = document.querySelector(`[data-connection-kind="${kind}"]`)?.textContent || "Unconditional connection";
    for (const node of section.querySelectorAll("[data-condition-field]")) node.id = `connection-${kind}-${node.dataset.conditionField}`;
    $("connection-condition-sections").append(section);
    if (kind === "human") conditionField(kind, "report-mode").setAttribute("aria-describedby", `connection-${kind}-report-help`);
  }
  const agentsAction = el("button", "Agents"); agentsAction.id = "agents"; agentsAction.type = "button"; agentsAction.setAttribute("aria-haspopup", "dialog"); agentsAction.setAttribute("aria-controls", "roster-dialog"); $("orchestrate").before(agentsAction);
  const taskManagedAgentLabel = el("label", "Agent (Required):"), taskManagedAgentSelect = el("select");
  taskManagedAgentLabel.id = "task-managed-agent-field"; taskManagedAgentSelect.id = "task-managed-agent"; taskManagedAgentSelect.setAttribute("aria-describedby", "task-agent-help");
  taskManagedAgentLabel.append(taskManagedAgentSelect); $("task-model").closest(".field-grid").before(taskManagedAgentLabel);
  const taskAgentHelp = el("p", "", "muted");
  taskAgentHelp.id = "task-agent-help";
  taskManagedAgentLabel.after(taskAgentHelp);
  const taskDescription = $("task-description");
  const taskImages = el("section"); taskImages.id = "task-images"; taskImages.setAttribute("aria-label", "Description image attachments");
  const taskImageBand = el("div"); taskImageBand.id = "task-image-band"; taskImageBand.setAttribute("role", "group"); taskImageBand.setAttribute("aria-label", "Inline images, in attachment order");
  const taskImageStatus = el("p"); taskImageStatus.id = "task-image-status"; taskImageStatus.setAttribute("role", "status");
  const taskImageNotice = el("p", "", "warning"); taskImageNotice.id = "task-image-notice"; taskImageNotice.setAttribute("role", "status");
  const taskImageHelp = el("p", "", "muted"); taskImageHelp.id = "task-image-help";
  taskImages.append(taskImageBand, taskImageStatus, taskImageNotice, taskImageHelp);
  taskDescription.setAttribute("aria-describedby", "task-image-help task-image-status task-image-notice");
  taskDescription.closest("label").after(taskImages);
  const taskImageComposer = window.TrackrImageComposer.create({
    input: taskDescription, band: taskImageBand, status: taskImageStatus, notice: taskImageNotice, help: taskImageHelp,
    getContext: () => ({ draft: S.taskDraft, projectId: S.selectedProjectId, projectEpoch: S.projectEpoch, open: $("task-dialog").open, busy: S.busy, uncertain: S.uncertain,
      native: isNativeTask(S.taskDraft?.original) || isNativeTask(S.tasks.find((task) => task.id === S.taskDraft?.original?.id)),
      supported: Boolean(S.taskDraft && !S.taskDraft.orchestrate) }),
    importPaths: (paths) => send("/api/task-images/import", "POST", { paths }),
    onChange: () => { refreshMenuCounters(); controls(); },
    onError: (error) => message(error.message, true, "task-message"),
  });
  const taskPrerequisites = el("fieldset"); taskPrerequisites.id = "task-prerequisites";
  const taskPrerequisiteLabel = el("legend", "Explicit prerequisites (Optional): 0/64"); taskPrerequisiteLabel.id = "task-prerequisite-label";
  const taskPrerequisiteChoices = el("div"); taskPrerequisiteChoices.id = "task-prerequisite-choices"; taskPrerequisiteChoices.setAttribute("aria-labelledby", taskPrerequisiteLabel.id);
  taskPrerequisites.append(taskPrerequisiteLabel, taskPrerequisiteChoices);
  taskImages.after(taskPrerequisites);
  const taskTriggerFields = el("fieldset"); taskTriggerFields.id = "task-trigger-fields";
  const TASK_TRIGGER_MODES = [
    { value: "fifo", label: "FIFO", entry: true, exit: true, lane: 1 },
    { value: "fifo_entry_connection_only_exit", label: "FIFO Entry — Connection-only Exit", entry: true, exit: false, lane: 0 },
    { value: "connection_only_entry_fifo_exit", label: "Connection-only Entry — FIFO Exit", entry: false, exit: true, lane: 1 },
    { value: "connection_only", label: "Connection-only", entry: false, exit: false, lane: 2 },
  ];
  const taskTriggerLabel = el("label", "Trigger Mode:"), taskTriggerSelect = el("select"); taskTriggerSelect.id = "task-trigger-mode";
  for (const mode of TASK_TRIGGER_MODES) taskTriggerSelect.add(new Option(mode.label, mode.value));
  taskTriggerSelect.setAttribute("aria-describedby", "task-trigger-help task-trigger-preview");
  const taskTriggerPreview = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  taskTriggerPreview.id = "task-trigger-preview";
  taskTriggerPreview.setAttribute("class", "trigger-lanes");
  taskTriggerPreview.setAttribute("viewBox", "0 0 240 84");
  taskTriggerPreview.setAttribute("role", "img");
  const taskTriggerHelp = el("p", "Solid: FIFO · Dashed: Connection · Prerequisites and pause still apply.", "muted"); taskTriggerHelp.id = "task-trigger-help";
  const updateTriggerPreview = () => {
    const mode = TASK_TRIGGER_MODES.find((mode) => mode.value === taskTriggerSelect.value);
    if (!mode) return;
    taskTriggerPreview.replaceChildren();
    taskTriggerPreview.setAttribute("aria-label", `${mode.label}; visual sublane ${mode.lane + 1} of 3`);
    const shape = (tag, attributes) => {
      const element = document.createElementNS("http://www.w3.org/2000/svg", tag);
      for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, value);
      taskTriggerPreview.append(element);
    };
    const y = 14 + mode.lane * 28;
    for (let lane = 0; lane < 3; lane++) {
      if (lane !== mode.lane) shape("path", { d: `M 0 ${14 + lane * 28} H 240`, stroke: "var(--menu-divider)", fill: "none" });
    }
    shape("path", { d: `M 0 ${y} H 96`, stroke: "currentColor", fill: "none", "stroke-dasharray": mode.entry ? "none" : "4 4" });
    shape("path", { d: `M 140 ${y} H 236`, stroke: "currentColor", fill: "none", "stroke-dasharray": mode.exit ? "none" : "4 4" });
    shape("rect", { x: 100, y: y - 10, width: 40, height: 20, rx: 4, stroke: "currentColor", fill: "none" });
    for (const x of [96, 236]) shape("path", { d: `M ${x - 5} ${y - 3} L ${x} ${y} L ${x - 5} ${y + 3}`, stroke: "currentColor", fill: "none" });
  };
  taskTriggerSelect.addEventListener("change", updateTriggerPreview);
  taskTriggerLabel.append(taskTriggerSelect); taskTriggerFields.append(taskTriggerLabel, taskTriggerHelp, taskTriggerPreview);
  taskImages.after(taskTriggerFields);
  // Keep every editor field and its native form behavior; only the body scrolls.
  for (const id of ["task", "connection"]) {
    const form = $(`${id}-form`), header = form.querySelector(".section-heading"), footer = form.querySelector(".dialog-actions");
    const body = el("div", undefined, "editor-body");
    for (const child of [...form.children]) if (child !== header && child !== footer) body.append(child);
    const keyboardHelp = el("p", undefined, "editor-keyboard-help muted");
    setMenuHint(keyboardHelp, [
      ["key", "↑↓←→"], ["text", " Focus nearest control · "], ["key", "Enter"], ["text", " Activate / edit · "],
      ["key", "Shift"], ["key", "←"], ["text", "/"], ["key", "→"], ["text", " or "],
      ["key", "<"], ["text", "/"], ["key", ">"], ["text", " Adjust · "],
      ["key", "Ctrl+E"], ["text", " Expand/retract editor · "],
      ["key", "Alt+↑/↓"], ["text", " Resize field · "],
      ["key", "Ctrl/Cmd+S"], ["text", " Save · "], ["key", "Esc"], ["text", " Cancel"],
    ]);
    form.replaceChildren(header, body, footer, keyboardHelp);
  }
  for (const id of ["task", "connection", "workspace-goals"]) {
    const form = $(`${id}-form`);
    form.addEventListener("keydown", (event) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.isComposing || event.key.toLowerCase() !== "s") return;
      event.preventDefault();
      const save = $(`${id}-save`);
      if (!event.repeat && !save.disabled && !S.busy && !S.uncertain) form.requestSubmit(save);
    });
  }
  for (const close of document.querySelectorAll(".section-heading [data-close]")) {
    const icon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    icon.setAttribute("viewBox", "0 0 100 100"); icon.setAttribute("class", "outline-icon"); icon.setAttribute("aria-hidden", "true");
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", "M23 23L77 77M77 23L23 77"); icon.append(path);
    close.replaceChildren(icon); close.classList.add("editor-close"); close.setAttribute("aria-label", "Close editor");
  }
  const bindMenuSelector = (group, previous, value, next) => {
    group.classList.add("selector-group");
    const pieces = [previous, value, next];
    for (const piece of pieces) piece.classList.add("selector-piece");
    previous.classList.add("selector-previous"); next.classList.add("selector-next");
    previous.tabIndex = next.tabIndex = -1;
    value.classList.add("selector-value");
    if (value.tagName === "OUTPUT") value.tabIndex = 0;
    const keys = value.getAttribute("aria-keyshortcuts");
    value.setAttribute("aria-keyshortcuts", [...new Set((keys ? keys.split(/\s+/) : []).concat("Shift+ArrowLeft", "Shift+ArrowRight"))].join(" "));
    group.addEventListener("focusin", (event) => group.classList.toggle("selector-selected", pieces.includes(event.target)));
    group.addEventListener("focusout", (event) => group.classList.toggle("selector-selected", pieces.includes(event.relatedTarget)));
  };
  const enabledMenuOptions = select => [...select.options].filter(option => !option.disabled && !option.parentElement?.disabled);
  const stepMenuOption = (select, direction) => {
    const options = enabledMenuOptions(select);
    if (!options.length) return;
    const index = options.findIndex(option => option.selected);
    const next = index < 0 ? (direction < 0 ? options.length - 1 : 0) : (index + direction + options.length) % options.length;
    if (next === index) return;
    select.value = options[next].value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  };
  // The native value owns keyboard focus; both pointer arrows retain their actions.
  const menuSelector = (select) => {
    const wrapper = el("span", undefined, "menu-selector"), label = select.closest("label");
    const numeric = select.matches("input[type='number']");
    if (label && select.id) label.htmlFor = select.id;
    select.before(wrapper);
    const arrows = [-1, 1].map((direction) => {
      const button = el("button", direction < 0 ? "‹" : "›", "menu-arrow");
      button.type = "button";
      button.setAttribute("aria-label", `${direction < 0 ? "Previous" : "Next"} ${label?.firstChild?.textContent.trim() || "option"}`);
      button.addEventListener("click", () => {
        if (select.disabled) return;
        if (numeric) {
          select.stepUp(direction);
          select.dispatchEvent(new Event("input", { bubbles: true }));
          select.dispatchEvent(new Event("change", { bubbles: true }));
          return;
        }
        stepMenuOption(select, direction);
      });
      return button;
    });
    wrapper.append(arrows[0], select, arrows[1]);
    bindMenuSelector(wrapper, arrows[0], select, arrows[1]);
    const sync = () => {
      const options = numeric ? [] : enabledMenuOptions(select);
      arrows.forEach((button, index) => {
        button.disabled = select.disabled || (numeric
          ? Number.isFinite(select.valueAsNumber) && (index ? select.max !== "" && select.valueAsNumber >= Number(select.max) : select.min !== "" && select.valueAsNumber <= Number(select.min))
          : !options.length || (options.length === 1 && options[0].selected));
      });
    };
    select.addEventListener("change", sync);
    if (numeric) select.addEventListener("input", sync);
    new MutationObserver(sync).observe(select, { attributes: true, attributeFilter: ["disabled", "min", "max"], childList: true, subtree: true });
    sync();
  };
  for (const select of document.querySelectorAll("#task-dialog select, #connection-dialog select, #roster-model, dialog input[type='number']")) menuSelector(select);
  bindMenuSelector($("parallelism-stepper"), $("parallelism-less"), $("parallelism-limit"), $("parallelism-more"));
  bindMenuSelector($("agent-limit-stepper"), $("agent-limit-less"), $("agent-limit"), $("agent-limit-more"));
  bindMenuSelector($("agent-filter-control"), $("agent-filter-prev"), $("agent-filter"), $("agent-filter-next"));
  bindMenuSelector($("context-find-nav"), $("context-find-prev"), $("context-find-count"), $("context-find-next"));
  bindMenuSelector($("zoom-reset").parentElement, $("zoom-out"), $("zoom-reset"), $("zoom-in"));
  for (const kind of CONNECTION_SECTIONS) for (const [value, label] of [["python", "Python"], ["javascript", "JavaScript"], ["typescript", "TypeScript"], ["rust", "Rust"], ["c", "C"], ["cpp", "C++"], ["go", "Go"], ["ruby", "Ruby"], ["php", "PHP"], ["perl", "Perl"], ["shell", "Shell"], ["lua", "Lua"], ["r", "R"]]) conditionField(kind, "language").add(new Option(label, value));
  const kinds = { standard: "Default", agentic_loop: "Agentic Loop", prompt_user_to_complete_task: "Prompt User to Complete Task", ask_user: "Ask User" };
  const MAX_CONNECTIONS_PER_SIDE = 5;
  const isNativeTask = (task) => task?.native_source != null;
  const connectionOnly = (task) => task?.trigger_mode === "connection_only";
  const requiresConnectionEntry = (task) => ["connection_only", "connection_only_entry_fifo_exit"].includes(task?.trigger_mode);
  const taskTriggerLabelText = (task) => task?.trigger_mode === "connection_only" ? "connection_only · Connection only" : !task?.trigger_mode || task.trigger_mode === "fifo" ? "fifo · Queue admission" : TASK_TRIGGER_MODES.find((mode) => mode.value === task.trigger_mode)?.label || task.trigger_mode;
  const connectionOnlyHelp = "Only a resolved Connection that selects this task can start it. FIFO and manual Doing can’t start it, and goal recovery won’t create a new selection.";
  const isSteeringTask = (task) => isNativeTask(task) && task.native_source.steering === true;
  const steeringCardTitle = (task) => `Steering · ${task.description?.trim() ? task.description : task.images?.length ? "Image attachment" : "Empty message"}`;
  const failedTerminalTask = (task) => task?.status === "done" && task.execution_state === "failed";
  const cardTitle = (item, projection = null) => {
    const title = isSteeringTask(item.task) ? steeringCardTitle(item.task) : projection ? `${projection.childrenOnly ? "Subagents" : "TODO"} · ${item.title}` : item.title;
    return failedTerminalTask(item.task) ? `Failed · ${title}` : title;
  };
  const nativeActivityLabel = (task) => {
    const activity = task.native_source.activity;
    return activity === "offline" && !failedTerminalTask(task) ? "offline · outcome unknown" : activity === "archived" ? "archived · non-executable" : activity;
  };
  const nativeReadOnlyMessage = "Observed in Herdr · non-executable in Trackr. You can’t edit or run the original session here. Duplicate creates a managed Standard To-do from the saved prompt. Connect creates managed copies for replay. Delete removes only this observation from Trackr. Herdr work and history stay intact, and this prompt won’t reappear after a sync or restart.";
  const requireManagedTask = (task) => { if (isNativeTask(task)) throw new Error(nativeReadOnlyMessage); };
  const loopCardProgress = (item) => {
    const task = item.task, config = task?.task_config;
    if (!task || isNativeTask(task) || task.task_kind !== "agentic_loop" || config?.type !== "agentic_loop") return null;
    const fresh = task.status === "todo" && task.execution_state === "idle" && !task.execution_error && !task.execution_output && !task.subtasks?.length;
    const progress = task.loop_progress;
    return { iteration: progress?.iteration ?? (fresh ? 0 : null), elapsed: progress?.elapsed_ms ?? (fresh ? 0 : null), max: config.max_iterations, minutes: config.time_limit_minutes };
  };
  const loopElapsed = (milliseconds) => {
    if (milliseconds == null) return "unknown";
    const seconds = Math.floor(milliseconds / 1000), minutes = Math.floor(seconds / 60);
    return minutes < 60 ? `${String(minutes).padStart(2, "0")}:${String(seconds % 60).padStart(2, "0")}` : `${Math.floor(minutes / 60)}:${String(minutes % 60).padStart(2, "0")}:${String(seconds % 60).padStart(2, "0")}`;
  };
  const elapsedTimePie = (fraction) => {
    const pie = el("span", undefined, "quota-reset");
    pie.classList.toggle("quota-reset-unknown", fraction == null);
    if (fraction != null) pie.style.setProperty("--reset-progress", `${Math.max(0, Math.min(1, fraction)) * 360}deg`);
    pie.setAttribute("aria-hidden", "true");
    return pie;
  };
  const loopCardMetadata = (progress) => {
    const metadata = el("div", undefined, "loop-card-metadata"), time = el("div", undefined, "loop-card-time");
    metadata.append(el("span", `Iterations ${progress.iteration ?? "unknown"}/${progress.max}`));
    time.append(elapsedTimePie(progress.elapsed == null ? null : progress.elapsed / (progress.minutes * 60000)), el("span", `Time ${loopElapsed(progress.elapsed)} / ${progress.minutes}m`));
    metadata.append(time);
    return metadata;
  };
  const validManagedTaskOrder = (tasks, ids) => {
    if (!Array.isArray(ids) || ids.length !== tasks.length || new Set(ids).size !== ids.length) return false;
    const managed = new Set(tasks.filter((task) => !isNativeTask(task)).map((task) => task.id));
    return ids.every((id, index) => isNativeTask(tasks[index]) ? id === tasks[index].id : managed.has(id));
  };
  const taskInsertionOrder = (tasks, source, target, placement, allowUnchanged = false) => {
    const managed = tasks.filter((task) => !isNativeTask(task)).map((task) => task.id);
    const from = managed.indexOf(source), to = managed.indexOf(target);
    if (from < 0 || to < 0 || from === to) return null;
    managed.splice(from, 1);
    managed.splice(managed.indexOf(target) + (placement === "after" ? 1 : 0), 0, source);
    let index = 0;
    const ids = tasks.map((task) => isNativeTask(task) ? task.id : managed[index++]);
    return !allowUnchanged && ids.every((id, index) => id === tasks[index].id) ? null : ids;
  };
  const TODO_LIMITS = { phases: 256, items: 4096, titleBytes: 4096, contentBytes: 32768, instructions: 5000, configBytes: 1048576 };
  const todoEncoder = new TextEncoder();
  const todoOriginalText = new WeakMap();
  const todoDefinitionValue = (input) => { const original = todoOriginalText.get(input); return original && input.value === original.rendered ? original.value : input.value; };
  const S = { tasks: [], connections: [], decisions: [], generations: [], queue: { maintenance: { operation_id: null } }, hierarchy: { workspaces: [], tabs: [], panes: [], agents: [] }, models: [], discoveryError: "", projects: [], selectedProjectId: "", projectActivity: new Map(), projectStates: new Map(), projectEpoch: 0, projectOpen: false, view: "kanban", selected: "", selectedEdge: "", busy: false, uncertain: false, reading: false, readEpoch: 0, pick: null, hover: null, zoom: 1, boardKey: "", geometry: null, humanDraft: null, decisionDraft: null, taskDraft: null, connectionDraft: null, generationTimer: null };
  S.orderingVersion = null;
  S.inspectorHeight = 260;
  S.inspectorResize = null;
  S.defaultModel = null;
  S.projectLoaded = false;
  S.managedAgents = [];
  S.rosterDraft = null;
  S.rosterNativeId = "";
  S.hierarchyAvailable = false;
  S.drag = null;
  S.userPresence = null;
  S.checklistDisplay = new Map();
  S.graphDirection = "top_to_bottom";
  S.laneOrder = [];
  S.laneSelection = null;
  S.agentFilter = "";
  const graphHorizontal = () => S.view === "dag" && S.graphDirection === "left_to_right";
  let screenshotSnapshot = null;
  let screenshotReadEpoch = 0;
  let screenshotReadRequired = false;
  const screenshotTarget = () => {
    if (!S.projectLoaded || !bindingReady()) return null;
    if (S.agentFilter.startsWith("managed:")) {
      const id = S.agentFilter.slice("managed:".length);
      return projectManagedAgents().some((agent) => agent.id === id) ? { project_id: S.selectedProjectId, owner: { kind: "managed", id } } : null;
    }
    if (S.agentFilter.startsWith("native:")) {
      const agent = projectLiveAgents().find((agent) => agent.pane_id === S.agentFilter.slice("native:".length));
      if (agent) return { project_id: S.selectedProjectId, owner: { kind: "native", pane_id: agent.pane_id, workspace_id: agent.workspace_id, tab_id: agent.tab_id, expected_name: agent.name } };
    }
    return null;
  };
  const screenshotControls = () => {
    const locked = S.busy || S.uncertain || Boolean(S.pick || S.drag);
    $("screenshot-take").disabled = locked;
    $("screenshot-clear").disabled = locked;
    $("screenshot-prompt").disabled = locked || screenshotReadRequired || !screenshotTarget() || !screenshotSnapshot?.armed.length || Boolean(screenshotSnapshot?.pending_prompt);
  };
  const screenshotReadWarning = "Screenshot action outcome unconfirmed. Use Refresh to check Screenshots before sending a prompt; do not resend.";
  const screenshotWarning = (state) => [
    state?.pending_prompt ? `Prompt ${state.pending_prompt} unconfirmed; do not resend.` : "",
    screenshotReadRequired ? screenshotReadWarning : "",
  ].filter(Boolean).join(" ");
  const acceptScreenshots = (value, fromRead) => {
    if (!value || !Array.isArray(value.armed) || !Number.isSafeInteger(value.archived_count) || value.archived_count < 0
        || typeof value.directory !== "string" || !(value.pending_prompt === null || (typeof value.pending_prompt === "string" && value.pending_prompt))) throw new Error("Invalid Screenshots state.");
    screenshotSnapshot = value;
    if (fromRead) screenshotReadRequired = false;
    const warning = screenshotWarning(value);
    message(`${value.armed.length} Armed · ${value.archived_count} Archived${warning ? ` · ${warning}` : ""} · ${value.directory}`, screenshotReadRequired, "screenshots-status");
    screenshotControls();
  };
  const refreshScreenshots = async () => {
    const epoch = ++screenshotReadEpoch;
    try {
      const value = await request("/api/screenshots");
      if (epoch === screenshotReadEpoch) acceptScreenshots(value, true);
    } catch (error) {
      if (epoch !== screenshotReadEpoch) return;
      const warning = screenshotWarning(screenshotSnapshot);
      message(`${warning ? `${warning} ` : ""}Screenshots: ${error.message}`, true, "screenshots-status");
    }
  };
  const screenshotAction = async (action) => {
    if (action === "prompt" && screenshotReadRequired) throw new Error(screenshotReadWarning);
    const target = action === "prompt" ? screenshotTarget() : {};
    if (!target) throw new Error("Select a live agent in the main header. Your screenshots are still Armed.");
    await mutate(`/api/screenshots/${action}`, "POST", target, (value) => {
      acceptScreenshots(value, false);
      // An acknowledged action supersedes every screenshot read started before its reply.
      ++screenshotReadEpoch;
    }, "message", () => {
      ++screenshotReadEpoch;
      screenshotReadRequired = true;
      message(screenshotWarning(screenshotSnapshot), true, "screenshots-status");
    });
    message(action === "take" ? "Captured the full screen at native resolution. The screenshot is Armed." : action === "prompt" ? "Pasted the screenshots as an image-only native prompt for the agent selected in the header. This batch is now Archived." : "Moved Armed screenshots to Archived. No images were deleted or sent.");
  };
  const graphLayoutKey = () => S.view === "dag" ? `${S.view}:${S.graphDirection}` : S.view;
  setTooltip($("presence-afk"), "Deletes tasks of type Ask User or Prompt User to Complete Task when they’re ready to run.");
  setTooltip($("presence-active"), "Allows Ask User prompts and task completion requests.");
  const acceptPresence = (presence) => {
    if (!presence || !["active", "afk"].includes(presence.mode)) throw new Error("Invalid user presence response.");
    const changed = presence.mode !== S.userPresence?.mode;
    S.userPresence = presence;
    renderSegments($("presence-control"), presence.mode);
    if (changed && presence.mode === "afk" && $("intervention-dialog").open) {
      saveInterventionDraft(); ++interventions.epoch; $("intervention-dialog").close();
    }
  };
  const projectFiles = { epoch: 0, listing: false, loading: false, filename: "", saves: [] };
  const interventions = { snapshots: new Map(), questions: new Map(), drafts: new Map(), seen: new Set(), dismissed: new Set(), uncertain: new Set(), pending: [], selected: null, opening: false, scheduled: false, epoch: 0, activityEpoch: 0, readEpoch: 0, reading: false, available: false, error: "" };
  let projectHistoryEpoch = 0, projectHistoryReading = false;
  const projectChanges = { revision: null, epoch: 0, writes: 0, running: false, stopped: false, controller: null, wake: null, refresh: null, resolveRefresh: null };
  const projectSelection = { pending: null, running: false, controller: null };
  let nativeSourceInfo = null, nativeSourceError = "", nativeSourceRead = 0;
  const isProvisionalProject = (id) => typeof id === "string" && id.startsWith("pending:");
  const selectedProject = () => S.projects.find((project) => project.id === S.selectedProjectId);
  const projectBinding = () => selectedProject()?.workspace_binding;
  const bindingReady = () => projectBinding()?.status === "ready" && !projectDrafts.projects[S.selectedProjectId]?.pending;
  const requireProjectBinding = () => {
    const binding = projectBinding();
    if (!bindingReady() || !binding.workspace_id || !binding.cwd) throw new Error(`Project workspace is ${projectDrafts.projects[S.selectedProjectId]?.pending ? "awaiting an operation result" : binding?.status || "unavailable"}. Refresh project status or retry the original request before submitting work.`);
    return binding;
  };
  const bindingSummary = (project = selectedProject()) => {
    if (project && isProvisionalProject(project.id) && projectCreationPending()) return "Creating workspace… Waiting for Herdr to confirm the workspace ID.";
    const binding = project?.workspace_binding;
    return project ? `${project.name} · workspace ${binding?.status || "unavailable"} · ${binding?.workspace_id || "ID pending"}${binding?.cwd ? ` · ${binding.cwd}` : " · working directory unavailable"}${binding?.error ? ` · ${binding.error}` : ""}. You need separate permission to run tasks.` : "Select or create a project to see its tasks and connections. You need separate permission to run tasks.";
  };
  let suppressDragClick = false;
  const checklistHelp = "Expanding or collapsing a checklist changes only your view. Unfinished lists start open, even if a phase is empty. Lists close when all items finish, the task succeeds or it moves to Done. Failed Herdr tasks in Done still show unfinished items. Reopen a list to see its items and child agents. Scroll for more text. Trackr remembers your choice until the completion status changes or the checklist is replaced. Finish dragging or choosing a connection before opening or closing a list.";
  const boardHelp = () => `Press B for the next owner or Shift+B for the previous one. Selecting a live agent on the board or in Agents focuses its Herdr pane. Selecting the pane in Herdr updates Trackr. ${S.view === "dag" ? "Scroll to zoom (50–160%). Shift+scroll to pan. Press G to rotate lanes. Drag a task or its checklist to move both. Drop an inactive task in another named lane to assign that agent and model at the indicated queue position." : "Drag Trackr tasks within a column to reorder them or across columns to change their status."} Tasks observed in Herdr are read-only. ${checklistHelp}`;
  const afkGhosts = new Map(), seenAfkDeletions = new Map();
  const visibleAfkGhosts = () => [...afkGhosts.values()].filter((ghost) => ghost.projectId === S.selectedProjectId);
  const acceptTaskList = (snapshot) => {
    const now = performance.now();
    for (const [key, observed] of seenAfkDeletions) if (now - observed > 60000) seenAfkDeletions.delete(key);
    for (const event of snapshot.afk_deletions) {
      const key = `${S.selectedProjectId}:${event.task.id}`;
      if (seenAfkDeletions.has(key)) continue;
      seenAfkDeletions.set(key, now);
      const priorPosition = S.geometry?.view === S.view ? S.geometry.positions.get(`task:${event.task.id}`) : null;
      const ghost = { key, task: event.task, projectId: S.selectedProjectId, status: event.task.status, position: event.position, started: now, priorPositions: priorPosition ? { [graphLayoutKey()]: priorPosition } : {} };
      afkGhosts.set(key, ghost);
      setTimeout(() => {
        afkGhosts.delete(key);
        for (const card of $("board").querySelectorAll(".afk-deletion-ghost")) if (card.dataset.ghostKey === key) card.remove();
        if (S.selectedProjectId === ghost.projectId) { S.boardKey = ""; renderBoard(); }
      }, 1600);
    }
    S.tasks = snapshot.tasks; S.orderingVersion = snapshot.ordering_version;
    S.defaultModel = snapshot.default_model ?? null;
    if (Object.hasOwn(snapshot, "managed_agents")) {
      S.managedAgents = snapshot.managed_agents;
      if (S.taskDraft) { taskManagedAgentOptions(); taskAssignmentControls(); }
    }
    if ($("roster-dialog").open) { rosterOptions(); rosterControls(); }
    if (S.taskDraft) renderTaskPrerequisites();
  };
  const refKey = (ref) => `task:${ref.task_id}`;
  const sameRef = (a, b) => a && b && refKey(a) === refKey(b);
  const items = () => S.tasks.map((task) => ({ ref: { kind: "task", task_id: task.id }, id: task.id, title: task.title, kind: task.task_kind, status: task.status, detail: isNativeTask(task) ? nativeActivityLabel(task) : `${task.status} · ${task.execution_state}`, task }));
  const selected = () => items().find((item) => refKey(item.ref) === S.selected);
  const clearSelection = () => { S.selected = ""; S.selectedEdge = ""; S.laneSelection = null; };
  const titleFor = (ref) => {
    const task = S.tasks.find((task) => task.id === ref.task_id);
    return task ? `#${taskDisplayOrdinal(task)} ${task.title}` : ref.task_id;
  };
  const nativeRef = (ref) => Boolean(ref) && isNativeTask(S.tasks.find((task) => task.id === ref.task_id));
  const requireManagedRef = (ref) => { if (nativeRef(ref)) throw new Error(nativeReadOnlyMessage); };
  const requireManagedConnection = (configuration) => {
    if (!configuration) return;
    requireManagedRef(configuration.source);
    for (const option of configuration.options || []) requireManagedRef(option.target);
  };
  const message = (text, failure = false, id = "message") => { $(id).textContent = text; $(id).classList.toggle("failure", failure); };
  const options = (select, entries, selectedValue, empty = "Select…") => { select.replaceChildren(new Option(empty, ""), ...entries.map(([value, label]) => new Option(label, value))); select.value = selectedValue || ""; };
  const parse = (id, label) => { try { return JSON.parse($(id).value); } catch (error) { throw new Error(`${label}: ${error.message}`); } };
  const number = (id, min, max) => { const value = Number($(id).value); if (!Number.isSafeInteger(value) || value < min || value > max) throw new Error(`${$(id).closest("label")?.textContent.trim() || id} must be an integer from ${min} to ${max}.`); return value; };
  const scopedPath = (path, projectId = S.selectedProjectId) => {
    const bare = path.split("?")[0];
    if (bare === "/api/tasks/completed" && !projectId) throw new Error("Select a project before using Clean-up.");
    const scoped = bare === "/api/queue" || bare === "/api/tasks" || bare === "/api/task-lists" || bare.startsWith("/api/tasks/")
      || bare === "/api/managed-agents" || bare.startsWith("/api/managed-agents/")
      || bare === "/api/hierarchy" || bare === "/api/models" || bare === "/api/spaces"
      || bare === "/api/hierarchy/tabs" || bare === "/api/hierarchy/agents" || bare.startsWith("/api/hierarchy/agents/")
      || bare === "/api/project-native-source"
      || bare === "/api/connections" || bare.startsWith("/api/connections/")
      || bare === "/api/connection-decisions" || bare.startsWith("/api/connection-decisions/")
      || bare === "/api/connection-generations" || bare.startsWith("/api/connection-generations/")
      || bare === "/api/project-saves" || bare === "/api/project-history";
    if ((scoped && isProvisionalProject(projectId)) || (bare.startsWith("/api/projects/") && isProvisionalProject(decodeURIComponent(bare.split("/")[3])))) throw new Error("Wait for workspace creation to be confirmed, or select an existing workspace before submitting work.");
    return scoped && projectId ? `${path}${path.includes("?") ? "&" : "?"}project_id=${encodeURIComponent(projectId)}` : path;
  };
  const request = async (path, init = {}, projectId = S.selectedProjectId) => {
    const response = await fetch(scopedPath(path, projectId), init);
    const text = response.status === 204 ? "" : await response.text();
    let body; try { body = text ? JSON.parse(text) : null; } catch { throw new Error(`Server returned unreadable data (HTTP ${response.status}).`); }
    if (!response.ok) { const detail = body?.detail ?? body?.error ?? body; const error = new Error(typeof detail === "string" ? detail : detail?.message || JSON.stringify(detail) || `HTTP ${response.status}`); error.rejected = response.status >= 400 && response.status < 500; error.code = detail?.code; throw error; }
    return body;
  };
  const authoredConfiguration = (configuration) => {
    const { space_id, space_name, ...authored } = configuration;
    return authored;
  };
  const send = (path, method, body, projectId = S.selectedProjectId) => {
    if (body?.configuration && ["POST", "PUT"].includes(method) && ["/api/connections", "/api/connection-generations"].some((root) => path === root || path.startsWith(root + "/"))) body = { ...body, configuration: authoredConfiguration(body.configuration) };
    return request(path, { method, headers: { "Content-Type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) }, projectId);
  };
  const boardNavigation = () => ({ view: S.view, graphDirection: S.graphDirection, laneOrder: S.laneOrder, agentFilter: S.agentFilter, selected: S.selected, selectedEdge: S.selectedEdge, zoom: S.zoom, scrollLeft: $("board").scrollLeft, scrollTop: $("board").scrollTop });
  const editorDrafts = new Map(), editorKeys = { task: "", connection: "", roster: "" };
  const editorContainers = { task: ["todo-definition-phases", "subagent-definition-rows"], connection: ["connection-options", ...CONNECTION_SECTIONS.map((kind) => `connection-${kind}-options`)], roster: [] };
  const retainEditor = (kind) => {
    const draft = S[`${kind}Draft`], key = editorKeys[kind]; if (!draft || !key) return;
    if (kind === "task") { taskImageComposer.retain(); taskImageComposer.invalidate(); }
    const dialog = $(kind === "roster" ? "roster-form" : `${kind}-dialog`);
    editorDrafts.set(key, {
      draft,
      children: editorContainers[kind].map((id) => [id, [...$(id).childNodes]]),
      fields: [...dialog.querySelectorAll("input:not([type=file]), select, textarea")].map((node) => ({ node, value: node.value, checked: node.checked, options: node.tagName === "SELECT" ? [...node.options].map((option) => option.cloneNode(true)) : null })),
      text: [...dialog.querySelectorAll('[role="status"], h2, #task-save, #connection-source')].map((node) => [node, node.textContent, node.className, node.dataset.menuTitleIcon]),
      details: [...dialog.querySelectorAll("details")].map((node) => [node, node.open]),
    });
  };
  const restoreEditor = (kind, key) => {
    const retained = editorDrafts.get(key); editorKeys[kind] = key;
    if (!retained) return false;
    S[`${kind}Draft`] = retained.draft;
    for (const [id, children] of retained.children) $(id).replaceChildren(...children);
    for (const { node, value, checked, options } of retained.fields) { if (options) node.replaceChildren(...options.map((option) => option.cloneNode(true))); node.value = value; if (checked !== undefined) node.checked = checked; }
    for (const [node, text, className, titleIcon] of retained.text) {
      node.className = className;
      if (node.classList.contains("menu-title")) setMenuTitle(node, titleIcon || null, text);
      else node.textContent = text;
    }
    for (const [node, open] of retained.details) node.open = open;
    return true;
  };
  const discardEditor = (kind) => { editorDrafts.delete(editorKeys[kind]); editorKeys[kind] = ""; S[`${kind}Draft`] = null; };
  const closeProjectEditors = () => {
    saveInterventionDraft();
    for (const kind of ["task", "connection", "roster"]) retainEditor(kind);
    cancelTaskDrag();
    clearTimeout(S.generationTimer); S.generationTimer = null;
    for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
    S.pick = null; S.hover = null; S.geometry = null; S.boardKey = ""; S.humanDraft = null; S.decisionDraft = null; S.taskDraft = null; S.connectionDraft = null;
    S.rosterDraft = null;
    S.rosterNativeId = "";
    $("human-response").value = ""; $("decision-evidence").value = "";
  };
  const captureProjectNavigation = () => {
    if (!S.selectedProjectId) return;
    const state = { ...boardNavigation(), uncertain: S.uncertain }, previous = S.projectStates.get(S.selectedProjectId);
    if (!S.projectLoaded && previous) { state.scrollLeft = previous.scrollLeft; state.scrollTop = previous.scrollTop; }
    S.projectStates.set(S.selectedProjectId, state);
  };
  const resetProjectBoard = () => {
    closeProjectEditors();
    S.checklistDisplay.clear();
    S.goalsReview = null; S.goalsReviewRead = null; S.goalsReviewError = "";
    S.tasks = []; S.orderingVersion = null; S.connections = []; S.decisions = []; S.generations = []; S.queue = { maintenance: S.queue.maintenance };
    S.managedAgents = [];
    S.defaultModel = null;
    S.models = []; S.discoveryError = ""; S.hierarchyAvailable = false;
    S.hierarchy = { workspaces: [], tabs: [], panes: [], agents: [] };
    nativeSourceInfo = null; nativeSourceError = "";
    S.projectLoaded = false;
    S.view = "kanban"; S.graphDirection = "top_to_bottom"; S.selected = ""; S.selectedEdge = ""; S.zoom = 1;
    S.laneOrder = []; S.laneSelection = null;
    S.agentFilter = "";
    ++projectHistoryEpoch; projectHistoryReading = false;
    S.uncertain = false;
    $("project-history").replaceChildren(); $("project-history").removeAttribute("aria-busy");
    message("Open or refresh to inspect this project’s imported history.", false, "project-history-message");
  };
  const restoreProjectNavigation = (id) => {
    const state = S.projectStates.get(id); if (!state) return;
    Object.assign(S, state);
    if (S.view === "dag") S.zoom = Math.max(.5, S.zoom);
  };
  const restoreProjectScroll = (id, epoch) => {
    const state = S.projectStates.get(id);
    if (state) requestAnimationFrame(() => { if (S.selectedProjectId === id && S.projectEpoch === epoch) { $("board").scrollLeft = state.scrollLeft; $("board").scrollTop = state.scrollTop; } });
  };
  const projectActivity = ({ queue = {}, generations = {}, decisions = {} }) => {
    const routing = (generations.generations || []).some((generation) => generation.status === "running") || (decisions.decisions || []).some((decision) => decision.status === "evaluating");
    return queue.playing || routing ? queue.usage?.paused ? "held" : "running" : "paused";
  };
  let projectTabsSelection = "", projectTabsFrame = 0, projectTabsReveal = false;
  let projectTabsMotion = null, projectTabsMotionFrame = 0;
  const projectTabsReducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
  const updateProjectTabFades = () => {
    const strip = $("project-tabs");
    strip.classList.toggle("clipped-left", strip.scrollLeft > .5);
  };
  const stopProjectTabMotion = (settle = false) => {
    cancelAnimationFrame(projectTabsMotionFrame);
    projectTabsMotionFrame = 0;
    if (settle && projectTabsMotion) $("project-tabs").scrollLeft = projectTabsMotion.target;
    projectTabsMotion = null;
    updateProjectTabFades();
  };
  const animateProjectTabs = (delta) => {
    const strip = $("project-tabs"), previousTarget = projectTabsMotion?.target ?? strip.scrollLeft;
    const target = Math.max(0, Math.min(strip.scrollWidth - strip.clientWidth, previousTarget + delta));
    if (target === previousTarget) return;
    if (projectTabsReducedMotion.matches) {
      stopProjectTabMotion(); strip.scrollLeft = target; updateProjectTabFades(); return;
    }
    projectTabsMotion = { from: strip.scrollLeft, target, started: performance.now(), width: strip.clientWidth, extent: strip.scrollWidth };
    cancelAnimationFrame(projectTabsMotionFrame);
    const step = (now) => {
      const motion = projectTabsMotion;
      if (!motion) return;
      const progress = Math.min(1, Math.max(0, (now - motion.started) / 140));
      strip.scrollLeft = motion.from + (motion.target - motion.from) * (1 - (1 - progress) ** 3);
      updateProjectTabFades();
      if (progress < 1) projectTabsMotionFrame = requestAnimationFrame(step);
      else { projectTabsMotion = null; projectTabsMotionFrame = 0; }
    };
    projectTabsMotionFrame = requestAnimationFrame(step);
  };
  projectTabsReducedMotion.addEventListener("change", () => {
    if (projectTabsReducedMotion.matches) stopProjectTabMotion(true);
  });
  const fitProjectTabs = (revealSelection = false) => {
    projectTabsReveal ||= revealSelection;
    cancelAnimationFrame(projectTabsFrame);
    projectTabsFrame = requestAnimationFrame(() => {
      const strip = $("project-tabs"), tabs = [...strip.children];
      if (!tabs.length || !strip.clientWidth) { updateProjectTabFades(); return; }
      const minimum = parseFloat(getComputedStyle(strip).fontSize) * .602;
      const occupied = tabs.reduce((width, tab) => {
        const style = getComputedStyle(tab);
        return width + tab.getBoundingClientRect().width - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
      }, 0) + Math.max(0, tabs.length - 1) * parseFloat(getComputedStyle(strip).columnGap);
      strip.style.setProperty("--project-tab-padding", `${Math.max(minimum, Math.min(minimum * 3, (strip.clientWidth - occupied) / (tabs.length * 2)))}px`);
      if (projectTabsMotion && (projectTabsReveal || strip.clientWidth !== projectTabsMotion.width || strip.scrollWidth !== projectTabsMotion.extent)) stopProjectTabMotion();
      if (projectTabsReveal) { strip.querySelector('[aria-current="true"]')?.scrollIntoView({ block: "nearest", inline: "nearest" }); projectTabsReveal = false; }
      updateProjectTabFades();
    });
  };
  const renderProjects = () => {
    $("project-tab").setAttribute("aria-expanded", String(S.projectOpen));
    $("project-switcher").setAttribute("aria-hidden", String(!S.projectOpen)); $("project-switcher").inert = !S.projectOpen;
    document.body.classList.toggle("projects-open", S.projectOpen);
    const list = $("project-list");
    const strip = $("project-tabs"), existingTabs = new Map([...strip.children].map((tab) => [tab.dataset.projectId, tab]));
    const existing = new Map([...list.querySelectorAll(".project-list-item")].map((item) => [item.dataset.projectId, item]));
    const displayed = new Set();
    for (const project of S.projects) {
      displayed.add(project.id);
      const activity = S.projectActivity.get(project.id) || "paused", active = project.id === S.selectedProjectId;
      let item = existing.get(project.id);
      if (!item) {
        item = el("div", undefined, "project-list-item"); item.setAttribute("role", "listitem"); item.dataset.projectId = project.id;
        const entry = el("button", undefined, "project-entry"); entry.type = "button"; entry.dataset.projectId = project.id;
        entry.addEventListener("click", attempt(() => selectProject(project.id), "project-message")); item.append(entry);
        for (const type of ["contextmenu", "keydown"]) entry.addEventListener(type, (event) => openWorkspaceMenu(event, project.id));
      }
      const entry = item.querySelector(".project-entry");
      entry.className = `project-entry ${activity}`; entry.disabled = S.busy || Boolean(S.pick) || Boolean(S.drag);
      const activityLabel = activity === "held" ? "usage held; root and child agents pause at model/tool boundaries; armed for automatic resume" : activity;
      const bindingLabel = isProvisionalProject(project.id) && projectCreationPending() ? "creating" : project.workspace_binding.status;
      entry.setAttribute("aria-current", String(active)); entry.setAttribute("aria-label", `${project.name}, ${activityLabel}, workspace ${bindingLabel}`); setTooltip(entry, `${bindingSummary(project)} · ${activityLabel}`);
      entry.replaceChildren(el("span", activity === "running" ? "▶" : activity === "held" ? "◇" : "Ⅱ", "project-state"), el("span", `${project.name} · ${bindingLabel}${activity === "held" ? " · usage held" : ""}`));
      if (item.parentElement !== list) list.append(item);
      let tab = existingTabs.get(project.id);
      if (!tab) {
        tab = el("button", undefined, "project-entry project-strip-tab"); tab.type = "button"; tab.dataset.projectId = project.id;
        tab.addEventListener("click", attempt(() => selectProject(project.id), "project-message")); strip.append(tab);
        for (const type of ["contextmenu", "keydown"]) tab.addEventListener(type, (event) => openWorkspaceMenu(event, project.id));
      }
      tab.className = `project-entry project-strip-tab ${activity}`; tab.disabled = entry.disabled;
      tab.setAttribute("aria-current", String(active)); tab.setAttribute("aria-label", entry.getAttribute("aria-label")); setTooltip(tab, `${bindingSummary(project)} · ${activityLabel}`);
      const title = `${project.name}${bindingLabel === "ready" ? "" : ` · ${bindingLabel}`}${activity === "held" ? " · usage held" : ""}`;
      if (tab.dataset.title !== title || tab.dataset.activity !== activity) {
        tab.replaceChildren(el("span", activity === "running" ? "▶" : activity === "held" ? "◇" : "Ⅱ", "project-state"), el("span", title));
        tab.dataset.title = title; tab.dataset.activity = activity;
      }
    }
    for (const [id, item] of existing) if (!displayed.has(id)) item.remove();
    for (const [id, tab] of existingTabs) if (!displayed.has(id)) tab.remove();
    const changedSelection = projectTabsSelection !== S.selectedProjectId;
    projectTabsSelection = S.selectedProjectId;
    fitProjectTabs(changedSelection);
    renderProjectControls();
  };
  const setProjectOpen = (open, focus = false) => {
    S.projectOpen = open; renderProjects();
    if (focus) requestAnimationFrame(() => (open ? $("project-list").querySelector('[aria-current="true"]') || $("project-create") : $("project-tab")).focus());
  };
  const refreshProjectActivity = async (projects = S.projects, epoch = S.projectEpoch) => {
    const activityEpoch = ++interventions.activityEpoch;
    const result = await Promise.allSettled(projects.filter((project) => project.id !== S.selectedProjectId && !isProvisionalProject(project.id)).map(async (project) => {
      const [queue, generations, decisions, tasks] = await Promise.all([request("/api/queue", {}, project.id), request("/api/connection-generations", {}, project.id), request("/api/connection-decisions", {}, project.id), request("/api/tasks", {}, project.id)]);
      return { id: project.id, activity: projectActivity({ queue, generations, decisions }), snapshot: { queue, decisions: decisions.decisions, tasks: tasks.tasks } };
    }));
    if (epoch !== S.projectEpoch || activityEpoch !== interventions.activityEpoch) return;
    for (const entry of result) if (entry.status === "fulfilled" && S.projects.some((project) => project.id === entry.value.id)) {
      S.projectActivity.set(entry.value.id, entry.value.activity); interventions.snapshots.set(entry.value.id, entry.value.snapshot);
    }
    const failures = result.filter((entry) => entry.status === "rejected");
    if (failures.length) message(`Couldn’t refresh alerts for some projects: ${failures.map((entry) => entry.reason.message).join("; ")}. Showing the last known status.`, true, "project-message");
    renderProjects(); renderInterventions(); controls();
  };
  const refreshNativeSource = async () => {
    const projectId = S.selectedProjectId, epoch = S.projectEpoch, read = ++nativeSourceRead;
    if (!projectId || isProvisionalProject(projectId)) return;
    let info = null, diagnostic = "";
    try {
      const result = await request("/api/project-native-source", {}, projectId);
      if (!["legacy", "private_editor", "single"].includes(result?.source)
        || !["not_instrumented", "requires_live_attestation"].includes(result.editor)
        || typeof result.private_creation_enabled !== "boolean") throw new Error("Unrecognized source capability.");
      info = result;
    } catch (error) { diagnostic = `Native source unavailable: ${error.message}`; }
    if (read !== nativeSourceRead || projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
    const hierarchyScopeChanged = (nativeSourceInfo?.source === "single") !== (info?.source === "single");
    nativeSourceInfo = info; nativeSourceError = diagnostic;
    if (hierarchyScopeChanged) {
      S.hierarchyAvailable = false; agentFocus.readScope = "";
      void refreshRosterHierarchy().catch(() => {});
    }
    renderProjectControls();
  };
  const activateProject = (project) => {
    captureProjectNavigation(); resetProjectBoard();
    if (project) upsert(S.projects, project);
    S.selectedProjectId = project?.id ?? null;
    ++S.projectEpoch; ++S.readEpoch; S.reading = false;
    if (project) restoreProjectNavigation(project.id);
    render(); renderProjects();
    if (project && !isProvisionalProject(project.id)) { void refreshNativeSource(); void discover(); }
    if (project && !isProvisionalProject(project.id) && $("project-archives").open) void refreshProjectHistory();
  };
  const acceptProjectListing = (listing, authoritative = true) => {
    // An unavailable source is never evidence of removal, including on first load.
    const creation = projectDrafts.create, operationId = creation.pending?.body.operation_id;
    const receipt = operationId && listing.projects.find((project) => project.workspace_binding?.operation?.operation_id === operationId && ["completed", "failed"].includes(project.workspace_binding.operation.state));
    if (receipt) acceptProjectOperation(creation, receipt, true);
    const projects = authoritative ? [...listing.projects] : [...S.projects];
    if (!authoritative) for (const project of listing.projects) upsert(projects, project);
    if (creation.pending) {
      for (let index = projects.length - 1; index >= 0; --index) if (projects[index].workspace_binding?.operation?.operation_id === creation.pending.body.operation_id) projects.splice(index, 1);
      upsert(projects, provisionalProject());
    }
    const selected = projects.find((project) => project.id === S.selectedProjectId)
      || projects.find((project) => project.id === listing.selected_project_id) || projects[0] || null;
    const changedSelection = (selected?.id ?? null) !== (S.selectedProjectId || null);
    S.projects = projects;
    if (authoritative) {
      const live = new Set(projects.map((project) => project.id));
      for (const id of S.projectActivity.keys()) if (!live.has(id)) S.projectActivity.delete(id);
      for (const id of interventions.snapshots.keys()) if (!live.has(id)) interventions.snapshots.delete(id);
    }
    if (changedSelection) activateProject(selected);
    else { S.selectedProjectId = selected?.id ?? null; renderProjects(); controls(); }
    if (!selected && authoritative && (changedSelection || $("message").textContent === "Loading workspace…")) message("No active workspaces. Create a project to begin. Your local drafts are still available.");
    return changedSelection;
  };
  const projectSourceMessage = (error) => {
    const text = error ? `Can’t refresh workspaces. ${String(error).trimEnd().replace(/\.$/u, "")}. Your drafts are safe. The workspace list may be out of date. Trackr will keep checking without making changes. Use Reconnect to restore the connection.` : "";
    if ($("project-source-message").textContent !== text) message(text, Boolean(error), "project-source-message");
    $("project-source-message").hidden = !error;
  };
  const interruptProjectChanges = () => {
    ++projectChanges.epoch; projectChanges.revision = null;
    projectChanges.controller?.abort(); projectChanges.wake?.();
  };
  const beginProjectMembershipChange = () => {
    ++projectChanges.writes; interruptProjectChanges();
    let finished = false;
    return () => {
      if (finished) return;
      finished = true; --projectChanges.writes; interruptProjectChanges();
    };
  };
  const waitForProjectChanges = (delay) => new Promise((resolve) => {
    const timer = setTimeout(wake, delay);
    function wake() { clearTimeout(timer); if (projectChanges.wake === wake) projectChanges.wake = null; resolve(); }
    projectChanges.wake = wake;
  });
  const settleProjectRefresh = (available) => {
    const resolve = projectChanges.resolveRefresh;
    projectChanges.refresh = null; projectChanges.resolveRefresh = null; resolve?.(available);
  };
  const watchProjectChanges = async () => {
    if (projectChanges.running || projectChanges.stopped) return;
    projectChanges.running = true;
    let retryDelay = 1000;
    try {
      while (!projectChanges.stopped) {
        const epoch = projectChanges.epoch, controller = new AbortController();
        projectChanges.controller = controller;
        const timeout = setTimeout(() => controller.abort(), 25000);
        let failed = false;
        try {
          const after = projectChanges.revision ? `?after=${encodeURIComponent(projectChanges.revision)}` : "";
          const changes = await request(`/api/project-changes${after}`, { signal: controller.signal }, "");
          if (projectChanges.stopped || epoch !== projectChanges.epoch) continue;
          if (!changes?.revision || !Array.isArray(changes.listing?.projects) || !(changes.error === null || typeof changes.error === "string")) throw new Error("Invalid workspace changes response");
          // Mutation responses have no membership revision. Keep watching source
          // health during a write, then rebase membership after its response.
          const changed = !projectChanges.writes && changes.revision !== projectChanges.revision && acceptProjectListing(changes.listing, changes.error === null);
          projectChanges.revision = changes.revision;
          if (changes.error === null) retryDelay = 1000; else failed = true;
          projectSourceMessage(changes.error === null ? "" : changes.error || "the source supplied no diagnostic");
          if (!projectChanges.writes) settleProjectRefresh(changes.error === null);
          if (changed && S.selectedProjectId) { void refresh(false, true); void refreshProjectActivity(S.projects, S.projectEpoch); }
        } catch (error) {
          if (projectChanges.stopped || epoch !== projectChanges.epoch) continue;
          projectSourceMessage(error.name === "AbortError" ? "membership request timed out" : error.message);
          settleProjectRefresh(false); failed = true;
        } finally {
          clearTimeout(timeout);
          if (projectChanges.controller === controller) projectChanges.controller = null;
        }
        if (failed && !projectChanges.stopped) { await waitForProjectChanges(retryDelay); retryDelay = Math.min(retryDelay * 2, 30000); }
      }
    } finally { projectChanges.running = false; settleProjectRefresh(false); }
  };
  const loadProjects = () => {
    if (projectChanges.stopped) return Promise.resolve(false);
    if (!projectChanges.refresh) {
      projectChanges.refresh = new Promise((resolve) => { projectChanges.resolveRefresh = resolve; });
      interruptProjectChanges(); void watchProjectChanges();
    }
    return projectChanges.refresh;
  };
  const persistProjectSelection = async () => {
    if (projectSelection.running || projectChanges.stopped) return;
    projectSelection.running = true;
    try {
      while (projectSelection.pending && !projectChanges.stopped) {
        const { id, epoch } = projectSelection.pending; projectSelection.pending = null;
        if (id !== S.selectedProjectId || epoch !== S.projectEpoch) continue;
        const controller = new AbortController(); projectSelection.controller = controller;
        const timeout = setTimeout(() => controller.abort(), 25000);
        try {
          // Selection replies may contain older membership. Only the watcher
          // owns membership; browsing changes locally before this request starts.
          await request("/api/projects/selected", { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ project_id: id }), signal: controller.signal }, "");
        } catch (error) {
          if (!projectChanges.stopped && id === S.selectedProjectId && epoch === S.projectEpoch) message(`Selected in this browser, but Trackr couldn’t confirm the saved selection: ${error.message}.`, true, "project-message");
        } finally { clearTimeout(timeout); projectSelection.controller = null; }
      }
    } finally { projectSelection.running = false; }
  };
  const selectProject = async (id) => {
    const project = S.projects.find((entry) => entry.id === id);
    if (!project || id === S.selectedProjectId || S.busy || S.pick || S.drag) return;
    activateProject(project);
    if (isProvisionalProject(id)) { message(bindingSummary(project)); return; }
    projectSelection.pending = { id, epoch: S.projectEpoch }; void persistProjectSelection();
    message(`Selected ${project.name}. Its worker continues independently.`);
    void refreshProjectActivity(S.projects, S.projectEpoch);
    await refresh(false, true);
  };
  const projectStorageKey = "trackr.project-operations.v1";
  const workspaceCreationPolicy = "editable_when_configured";
  let projectDrafts = { create: { pending: null, message: "" }, projects: {} }, projectStorageError = "";
  let projectCreationRunning = false;
  const projectCreationPending = () => projectCreationRunning && !projectDrafts.create.error;
  const provisionalProject = () => ({
    id: `pending:${projectDrafts.create.pending.body.operation_id}`,
    name: projectDrafts.create.error ? "Workspace creation unresolved" : "",
    workspace_binding: { status: "uncertain", error: projectDrafts.create.error ? projectDrafts.create.message : null },
  });
  const restoreProjectDrafts = (stored) => {
    const drafts = JSON.parse(stored);
    if (!drafts.create || !drafts.projects) throw new Error("Invalid retained project operation data.");
    const pending = drafts.create.pending;
    // Before automatic Editable creation, omitting the source meant primary.
    // Keep that assertion on replay, even when the server's default has changed.
    if (pending?.path === "/api/projects" && !Object.hasOwn(pending, "creationPolicy")) {
      pending.path = "/api/projects?native_source=legacy";
    } else if (pending?.path === "/api/projects" && pending.creationPolicy !== workspaceCreationPolicy) {
      throw new Error("Unrecognized creation policy on the retained workspace request.");
    }
    return drafts;
  };
  try {
    const legacy = sessionStorage.getItem("trackr.project-binding-drafts.v1");
    if (legacy) {
      const previous = JSON.parse(legacy);
      if (previous.create?.pending || Object.values(previous.projects || {}).some((draft) => draft.pending)) throw new Error("A previous project change is still unresolved. Check its outcome before using the new controls. This browser session still has the original request.");
      sessionStorage.removeItem("trackr.project-binding-drafts.v1");
    }
    const stored = sessionStorage.getItem(projectStorageKey);
    if (stored) projectDrafts = restoreProjectDrafts(stored);
  } catch (error) { projectStorageError = `Couldn’t recover the previous project request: ${error.message}. Project changes are disabled to avoid repeating the request under a new UUID.`; }
  S.projectOpen = Boolean(projectStorageError || projectDrafts.create.pending || Object.values(projectDrafts.projects).some((draft) => draft.pending));
  const persistProjectDrafts = () => {
    if (projectStorageError) throw new Error(projectStorageError);
    try { sessionStorage.setItem(projectStorageKey, JSON.stringify(projectDrafts)); }
    catch (error) { projectStorageError = `This browser session can’t store operation UUIDs: ${error.message}. No new project operation will be sent.`; throw new Error(projectStorageError); }
  };
  const projectDraft = (project = selectedProject()) => {
    if (!project || isProvisionalProject(project.id)) return null;
    return projectDrafts.projects[project.id] ||= { name: project.name, pending: null, message: "" };
  };
  let projectEditorId = null, projectTargetWorkspace = "";
  const renderProjectControls = () => {
    const project = selectedProject(), draft = projectDraft(project), creation = projectDrafts.create;
    const locked = S.busy || S.uncertain || Boolean(S.pick) || Boolean(S.drag) || Boolean(projectStorageError);
    const binding = project?.workspace_binding;
    const targetWorkspace = JSON.stringify([S.selectedProjectId, binding?.workspace_id, binding?.endpoint, binding?.server_incarnation, binding?.durable_id, binding?.status, Boolean(draft?.pending)]);
    if (projectTargetWorkspace !== targetWorkspace) {
      projectTargetWorkspace = targetWorkspace; hierarchyOptions();
      if ($("roster-dialog").open) { rosterOptions(); rosterControls(); }
    }
    for (const node of document.querySelectorAll("[data-project-authority]")) { node.textContent = bindingSummary(); node.classList.toggle("failure", Boolean(project) && !bindingReady() && !(isProvisionalProject(project.id) && projectCreationPending())); }
    $("project-settings").hidden = !draft;
    if (project && draft) {
      $("project-settings-heading").textContent = project.name;
      if (projectEditorId !== project.id) { $("project-rename-name").value = draft.name; projectEditorId = project.id; }
      for (const control of $("project-rename").querySelectorAll("input, button")) control.disabled = locked || Boolean(draft.pending);
      $("project-delete").disabled = locked || Boolean(draft.pending) || Boolean(creation.pending);
      $("project-reconnect").disabled = locked || Boolean(draft.pending) || Boolean(creation.pending);
      $("project-operation-replay").hidden = !draft.pending; $("project-operation-replay").disabled = locked;
      message(projectStorageError || draft.message, Boolean(projectStorageError || draft.pending || draft.error), "project-operation-message");
    }
    const sourceLabel = { legacy: "Legacy source", private_editor: "Editable source", single: "Single source" }[nativeSourceInfo?.source];
    const capability = sourceLabel ? `${sourceLabel}. ${nativeSourceInfo.source === "legacy" || nativeSourceInfo.editor === "not_instrumented"
      ? "Native owners are not instrumented for live context editing."
      : "Live context editing requires a verified live connection to the exact owner in the operator TUI. The source alone grants no access."}`
      : nativeSourceError || "Native source and live context capability not yet known.";
    for (const node of document.querySelectorAll("[data-native-source-status]")) if (node.textContent !== capability) node.textContent = capability;
    for (const id of ["project-create", "project-add"]) {
      $(id).disabled = locked || projectCreationRunning;
      setTooltip($(id), creation.pending ? "Retry the original workspace request on the same source."
        : "Create a workspace with Herdr’s default Workspace N name.");
    }
    $("project-create-replay").hidden = !creation.pending; $("project-create-replay").disabled = locked || projectCreationRunning;
    $("project-status-refresh").disabled = S.busy || Boolean(S.pick) || Boolean(S.drag);
    for (const control of $("workspace-rename-form").querySelectorAll("input, button")) control.disabled = S.busy;
    message(projectStorageError || creation.message, Boolean(projectStorageError || creation.error), "project-create-message");
  };
  const workspaceCreationError = (detail, uncertain) => `${uncertain ? "Workspace creation was not confirmed." : "Workspace could not be created."} ${detail} ${uncertain ? "The workspace may already exist. " : ""}Check that Herdr is running and connected to Trackr, then press ${uncertain ? "+ or Retry to send the same request again" : "+ to try again"}.`;
  const settleProvisionalProject = (pending, project = null) => {
    const id = `pending:${pending.body.operation_id}`, selected = S.selectedProjectId === id;
    S.projects = S.projects.filter((entry) => entry.id !== id);
    S.projectStates.delete(id);
    if (project) upsert(S.projects, project);
    if (!selected) return;
    const replacement = project || S.projects.find((entry) => entry.id === projectDrafts.create.previousProjectId) || S.projects[0] || null;
    activateProject(replacement);
    S.projectStates.delete(id);
    if (replacement) {
      projectSelection.pending = { id: replacement.id, epoch: S.projectEpoch }; void persistProjectSelection();
      void refresh(false, true);
    }
  };
  const acceptProjectOperation = (draft, project, creating) => {
    if (!project?.workspace_binding || !project.id) throw new Error("Trackr couldn’t read the project response. The original request and operation UUID are still available.");
    const pending = draft.pending;
    if (!pending) return false;
    const operation = project.workspace_binding.operation;
    const terminal = operation?.operation_id === pending.body.operation_id && operation.kind === (creating ? "create" : "rename") && ["completed", "failed"].includes(operation.state);
    const completed = terminal && operation.state === "completed";
    draft.message = creating && !completed
      ? workspaceCreationError(operation?.error || project.workspace_binding.error || "Herdr has not confirmed this workspace operation.", !terminal)
      : `${project.name}${operation ? ` · ${operation.state}` : ""}${terminal ? completed ? " · Updated in Trackr and Herdr." : ` · ${operation.error || project.workspace_binding.error || "Operation failed."}` : " · The result is still unknown. Retry resends the same request and UUID, so it won’t create another workspace."}`;
    draft.error = !completed;
    if (terminal) draft.pending = null;
    if (creating) {
      if (terminal) settleProvisionalProject(pending, completed ? project : null);
      else upsert(S.projects, provisionalProject());
      if (!completed) { message(draft.message, true, "project-message"); setProjectOpen(true); }
    } else {
      upsert(S.projects, project);
      if (terminal) draft.name = project.name;
    }
    persistProjectDrafts();
    return completed;
  };
  const performProjectOperation = async (draft, operation, creating = false) => {
    if (S.busy || S.uncertain || S.pick || S.drag || projectStorageError || (creating && projectCreationRunning)) return;
    const replay = Boolean(draft.pending);
    if (!draft.pending) {
      draft.pending = operation;
      if (creating) { draft.previousProjectId = S.selectedProjectId; draft.message = "Creating workspace…"; draft.error = false; }
      persistProjectDrafts();
    }
    const pending = draft.pending;
    const finishMembershipChange = beginProjectMembershipChange();
    if (creating) {
      projectCreationRunning = true;
      if (!replay) activateProject(provisionalProject());
      else upsert(S.projects, provisionalProject());
    } else S.busy = true;
    controls(); renderProjects();
    try {
      const project = await send(pending.path, pending.method, pending.body, "");
      acceptProjectOperation(draft, project, creating);
      if (!creating && !draft.pending && selectedProject()?.id === project.id) $("project-rename-name").value = draft.name;
    } catch (error) {
      const rejected = error.rejected && !replay;
      if (rejected) draft.pending = null;
      draft.message = !draft.pending && !rejected ? `Workspace result confirmed, but this browser couldn’t save the recovery details: ${error.message}. Don’t create the workspace again.`
        : creating && replay && error.rejected ? `Retry rejected: ${error.message}. The original creation is still unresolved. Refresh project status to check for its receipt; no new request will replace it.`
        : creating ? workspaceCreationError(error.message, !rejected)
        : rejected ? `Project operation rejected: ${error.message}. Refresh project status before trying again.` : `Project operation outcome unknown: ${error.message}. Retry resends the original request with the same UUID: ${pending.body.operation_id}.`;
      draft.error = true;
      if (creating) {
        if (rejected) settleProvisionalProject(pending);
        else if (draft.pending) upsert(S.projects, provisionalProject());
        message(draft.message, true, "project-message"); setProjectOpen(true);
      }
      try { persistProjectDrafts(); } catch { /* Keep the exact request in memory when storage is unavailable. */ }
    } finally {
      finishMembershipChange();
      if (creating) projectCreationRunning = false; else S.busy = false;
      controls(); renderProjects();
    }
  };
  const createProject = async () => {
    const draft = projectDrafts.create;
    if (draft.pending) return performProjectOperation(draft, draft.pending, true);
    return performProjectOperation(draft, { creationPolicy: workspaceCreationPolicy, path: "/api/projects", method: "POST", body: { operation_id: crypto.randomUUID() } }, true);
  };
  const renameProject = async () => {
    const project = selectedProject(), draft = projectDraft(project);
    if (!project || !draft) throw new Error("Select a project first.");
    if (draft.pending) throw new Error("Retry the retained operation before submitting another rename.");
    return performProjectOperation(draft, { path: `/api/projects/${project.id}`, method: "PATCH", body: { name: draft.name, expected_binding_revision: project.workspace_binding.revision, operation_id: crypto.randomUUID() } });
  };
  const projectDeletePrompt = (project) => `Delete "${project.name}"? This will permanently remove the workspace from both Herdr and Trackr.`;
  const deleteProject = async (_event, confirmedTarget = null) => {
    const project = selectedProject(), draft = projectDraft(project);
    if (!project || !draft || S.busy || S.uncertain || S.pick || S.drag || projectStorageError || draft.pending || projectDrafts.create.pending) return;
    if (confirmedTarget) requireContextTarget(confirmedTarget, "delete");
    else if (!confirm(projectDeletePrompt(project))) return;
    const finishMembershipChange = beginProjectMembershipChange();
    S.busy = true; controls(); renderProjects();
    try {
      const listing = await send(`/api/projects/${project.id}`, "DELETE", undefined, "");
      if (!Array.isArray(listing?.projects) || listing.projects.some((entry) => entry.id === project.id)) throw new Error("Project deletion was not confirmed.");
      delete projectDrafts.projects[project.id]; persistProjectDrafts();
      acceptProjectListing(listing);
      message(`Deleted ${project.name} from Trackr and Herdr. Its history is kept separately.`, false, "project-message");
      finishMembershipChange();
      if (S.selectedProjectId) await refresh(true, true);
    } catch (error) {
      if (!error.rejected) S.uncertain = true;
      message(error.rejected ? `Deletion rejected: ${error.message}` : `Deletion outcome unknown: ${error.message}. Refresh project status before making another change. No replacement workspace or project was created.`, true, "project-message");
    } finally { finishMembershipChange(); S.busy = false; controls(); renderProjects(); }
  };
  const reconnectProject = async () => {
    const project = selectedProject(), draft = projectDraft(project);
    if (!project || !draft || S.busy || S.uncertain || S.pick || S.drag || projectStorageError || draft.pending || projectDrafts.create.pending) return;
    const projectId = project.id, epoch = S.projectEpoch, label = `${project.name} [${projectId}]`;
    const finishMembershipChange = beginProjectMembershipChange();
    S.busy = true; S.reading = false; ++S.readEpoch;
    draft.message = `Reconnecting ${label} to its saved workspace…`; draft.error = false;
    controls(); renderProjects();
    try {
      const result = await send(`/api/projects/${projectId}/reconcile`, "POST", {}, "");
      if (result?.id !== projectId || typeof result.workspace_binding?.status !== "string") throw new Error("Couldn’t confirm the workspace status for this project after reconnecting.");
      upsert(S.projects, result);
      draft.error = result.workspace_binding.status !== "ready";
      draft.message = `Reconnect result for ${label}: ${bindingSummary(result)} Trackr didn’t request a new workspace or start playback.`;
      if (!draft.error) draft.message += " A ready workspace prompts its existing queue to check pending attempts. This doesn’t count as watchdog activity, lift holds or change Play/Pause.";
    } catch (error) {
      if (!error.rejected) {
        if (projectId === S.selectedProjectId && epoch === S.projectEpoch) S.uncertain = true;
        else { const state = S.projectStates.get(projectId); if (state) state.uncertain = true; }
      }
      draft.error = true;
      draft.message = `Reconnect ${error.rejected ? "rejected" : "outcome unknown"} for ${label}: ${error.message}. ${error.rejected ? "If the configured directory is missing, restore it and choose Reconnect." : "Select Refresh project status and check the result before making another change."} No retry was made.`;
    } finally {
      finishMembershipChange();
      const [membershipAvailable, snapshotAvailable] = await Promise.all([
        loadProjects(),
        projectId === S.selectedProjectId && epoch === S.projectEpoch ? refresh(false, true) : Promise.resolve(true),
      ]);
      if (!membershipAvailable || !snapshotAvailable) { draft.message += " Status refresh was incomplete; displayed membership or queue may be stale. Refresh before taking another action."; draft.error = true; }
      S.busy = false; controls(); renderProjects();
      message(draft.message, draft.error, "project-message");
    }
  };
  const projectAttempt = (fn, creating = false) => async (event) => {
    event?.preventDefault();
    try { await fn(event); }
    catch (error) {
      const draft = creating ? projectDrafts.create : projectDraft();
      if (draft) { draft.message = error.message; draft.error = true; try { persistProjectDrafts(); } catch { /* Retain the exact request in memory and report the storage failure. */ } }
      message(error.message, true, creating ? "project-create-message" : "project-operation-message");
    }
  };
  const refreshProjectHistory = async () => {
    if (!S.selectedProjectId || isProvisionalProject(S.selectedProjectId) || projectHistoryReading) return;
    const epoch = ++projectHistoryEpoch, projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    projectHistoryReading = true; $("project-history").setAttribute("aria-busy", "true"); controls();
    message("Reading imported archives…", false, "project-history-message");
    try {
      const result = await request("/api/project-history", {}, projectId);
      if (epoch !== projectHistoryEpoch || projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
      $("project-history").replaceChildren(...result.archives.map((archive, index) => {
        const details = el("details"), summary = el("summary", `Archive ${index + 1} · source snapshot`);
        details.append(summary, el("pre", json(archive))); return details;
      }));
      message(result.archives.length ? `Imported archives: ${result.archives.length} for ${S.projects.find((project) => project.id === projectId)?.name || "this project"}.` : "This project has no imported archives.", false, "project-history-message");
    } catch (error) {
      if (epoch === projectHistoryEpoch && projectId === S.selectedProjectId) message(`Could not read archives: ${error.message}. Use Refresh archives to retry.`, true, "project-history-message");
    } finally {
      if (epoch === projectHistoryEpoch) { projectHistoryReading = false; $("project-history").removeAttribute("aria-busy"); controls(); }
    }
  };
  const saveProject = async () => {
    if (S.busy || S.uncertain || S.pick || S.drag || !S.selectedProjectId) return;
    const projectId = S.selectedProjectId, epoch = S.projectEpoch, name = S.projects.find((project) => project.id === projectId)?.name || "Project";
    S.busy = true; S.reading = false; ++S.readEpoch; controls(); renderProjects(); message(`Saving ${name}…`);
    try {
      const result = await send("/api/project-saves", "POST", {}, projectId);
      if (projectId === S.selectedProjectId && epoch === S.projectEpoch) message(`Saved ${name} as ${result.filename} (${result.task_count} tasks). Use Load to see saved projects on the server.`);
    } catch (error) {
      if (projectId === S.selectedProjectId && epoch === S.projectEpoch) {
        if (!error.rejected) S.uncertain = true;
        message(error.rejected ? `Save failed: ${error.message}` : `Save outcome unknown: ${error.message}. Check Load for the file, then Refresh before saving again. No retry was made.`, true);
      }
    } finally { S.busy = false; controls(); renderProjects(); }
  };
  const projectFileControls = () => {
    const pending = projectFiles.listing || projectFiles.loading;
    $("project-load-dialog").setAttribute("aria-busy", String(pending));
    $("project-load-open").disabled = pending || S.busy || S.uncertain || !projectFiles.filename;
    $("project-save-list-refresh").disabled = pending || S.busy;
    $("project-load-cancel").disabled = projectFiles.loading;
    for (const radio of $("project-save-files").querySelectorAll("input")) radio.disabled = pending || S.busy;
  };
  const listProjectFiles = async () => {
    if (projectFiles.loading || projectFiles.listing || S.busy) return;
    const epoch = ++projectFiles.epoch;
    projectFiles.listing = true; projectFiles.filename = ""; projectFiles.saves = [];
    $("project-save-files").replaceChildren(); $("project-save-directory").textContent = "Loading…";
    message("Reading saved projects…", false, "project-load-message"); projectFileControls();
    try {
      const listing = await request("/api/project-saves", {}, "");
      if (epoch !== projectFiles.epoch || !$("project-load-dialog").open) return;
      projectFiles.saves = listing.saves; $("project-save-directory").textContent = listing.directory;
      $("project-save-files").replaceChildren(...listing.saves.map((save, index) => {
        const row = el("tr"), cell = el("td"), label = el("label"), radio = el("input");
        radio.type = "radio"; radio.name = "project-save-file"; radio.value = save.filename; radio.id = `project-save-file-${index}`;
        label.append(radio, el("span", save.filename)); cell.append(label);
        row.append(cell, el("td", save.project_name), el("td", new Date(save.saved_at_ms).toLocaleString()), el("td", String(save.task_count)));
        const choose = () => {
          projectFiles.filename = save.filename;
          for (const entry of $("project-save-files").children) entry.classList.toggle("selected", entry === row);
          projectFileControls();
        };
        radio.addEventListener("change", choose);
        row.addEventListener("click", (event) => { if (!radio.disabled && !event.target.closest("label, input")) { radio.checked = true; radio.focus(); choose(); } });
        return row;
      }));
      message(listing.saves.length ? `Saved projects: ${listing.saves.length}. Select a file, then choose Open as new project.${S.uncertain ? " Refresh before importing to check the result of the previous operation." : ""}` : "No saved projects in this directory. Choose Cancel, then save an active project.", false, "project-load-message");
    } catch (error) {
      if (epoch === projectFiles.epoch && $("project-load-dialog").open) { $("project-save-directory").textContent = "Unavailable"; message(`Could not list saves: ${error.message}. Use Refresh files to retry.`, true, "project-load-message"); }
    } finally {
      if (epoch === projectFiles.epoch) { projectFiles.listing = false; projectFileControls(); }
    }
  };
  const openProjectFiles = async () => {
    if (S.busy || S.pick || S.drag || $("project-load-dialog").open) return;
    $("project-load-dialog").showModal(); await listProjectFiles();
  };
  const loadProjectFile = async () => {
    if (S.busy || S.uncertain || projectFiles.listing || projectFiles.loading || !projectFiles.saves.some((save) => save.filename === projectFiles.filename)) return;
    const filename = projectFiles.filename, epoch = S.projectEpoch, projectId = S.selectedProjectId;
    const finishMembershipChange = beginProjectMembershipChange();
    projectFiles.loading = true; S.busy = true; S.reading = false; ++S.readEpoch; controls(); renderProjects(); projectFileControls();
    message(`Validating ${filename} before opening it as a new paused project…`, false, "project-load-message");
    try {
      const result = await send("/api/project-load", "POST", { filename }, "");
      if (epoch !== S.projectEpoch || projectId !== S.selectedProjectId) return;
      activateProject(result.project); S.projectActivity.set(result.project.id, "paused");
      finishMembershipChange();
      const loadedEpoch = S.projectEpoch;
      const refreshed = await refresh(true, true);
      if (result.project.id !== S.selectedProjectId || loadedEpoch !== S.projectEpoch) return;
      const receipt = `Imported ${result.project.name} (${result.project.id}).`;
      const warnings = result.warnings.length ? ` ${result.warnings.join("; ")}` : "";
      if (result.project.workspace_binding.status !== "ready") {
        message(`${receipt} Workspace: ${result.project.workspace_binding.status}. Refresh Projects to check this ID; do not repeat Load.${warnings}`, true);
      } else if (refreshed) {
        message(`${receipt} Playback is paused. Play starts imported tasks in Doing from scratch. It won’t resume archived attempts.${warnings}`, result.warnings.length > 0);
      } else message(`${receipt} Refresh before continuing.${warnings}`, true);
      $("board").focus({ preventScroll: true }); void refreshProjectActivity(S.projects, S.projectEpoch);
    } catch (error) {
      if (epoch === S.projectEpoch && projectId === S.selectedProjectId) {
        if (!error.rejected) S.uncertain = true;
        message(error.rejected ? `Load failed: ${error.message}` : `Load outcome unknown: ${error.message}. Cancel, refresh, and inspect Projects before importing again. No retry was made.`, true, "project-load-message");
      }
    } finally { finishMembershipChange(); projectFiles.loading = false; S.busy = false; controls(); renderProjects(); projectFileControls(); }
  };
  const attempt = (fn, id = "message") => async (event) => { event?.preventDefault(); try { await fn(event); } catch (error) { message(error.message, true, id); } };
  const upsert = (list, value) => { const index = list.findIndex((item) => item.id === value.id); if (index < 0) list.push(value); else list[index] = value; };
  const mutate = async (path, method, body, accept, statusId = "message", onUncertain) => {
    if (S.busy || S.uncertain || S.pick || S.drag) throw new Error(S.uncertain ? "Outcome unknown. Select Refresh and check the result before making another change." : "Finish the current operation first.");
    const cleaning = method === "DELETE" && path === "/api/tasks/completed";
    if (cleaning && (!S.selectedProjectId || isProvisionalProject(S.selectedProjectId) || !S.projectLoaded)) throw new Error("Select and load an ordinary project board before Clean-up.");
    const taskPath = !cleaning && path.match(/^\/api\/tasks\/([^/?]+)(?:\/|$)/);
    const deletesTask = !cleaning && method === "DELETE" && /^\/api\/tasks\/[^/?]+$/.test(path);
    const task = taskPath ? S.tasks.find((task) => task.id === decodeURIComponent(taskPath[1])) : null;
    const deletesObservation = deletesTask && isNativeTask(task);
    if (path === "/api/tasks/order") {
      if (!validManagedTaskOrder(S.tasks, body?.task_ids)) throw new Error("Include every task exactly once; only managed tasks can be reordered, and each native observation must keep its current position.");
    } else if (taskPath && !deletesTask && !(method === "POST" && /^\/api\/tasks\/[^/?]+\/duplicate$/.test(path))) requireManagedTask(task);
    if (!body?.replay_native_tasks && path !== "/api/connection-generations") requireManagedConnection(body?.configuration);
    const connectionPath = path.match(/^\/api\/connections\/([^/?]+)(?:\/|$)/);
    if (connectionPath) requireManagedConnection(S.connections.find((connection) => connection.id === connectionPath[1])?.configuration);
    const projectParallelism = method === "PUT" && /^\/api\/projects\/[^/]+\/(?:parallelism|agent-limit)$/.test(path);
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch, owned = projectParallelism || scopedPath(path, projectId) !== path;
    // Named-owner controls address a project-scoped UUID. The queue verifies
    // runtime cleanup; an unavailable hierarchy is never proof of pane absence.
    const namedOwnerControl = (method === "DELETE" && /^\/api\/managed-agents\/[^/]+$/.test(path))
      || (method === "POST" && /^\/api\/managed-agents\/[^/]+\/playback$/.test(path));
    const stopping = (path === "/api/queue" && body?.playing === false) || (path.endsWith("/control") && ["pause", "cancel"].includes(body?.action)) || path.endsWith("/cancel");
    if (owned && !stopping && !namedOwnerControl && !projectParallelism && !deletesObservation && !cleaning) requireProjectBinding();
    const changesMembership = cleaning || deletesTask || (method === "POST" && ["/api/tasks", "/api/task-lists"].includes(path)) || (method === "POST" && /^\/api\/tasks\/[^/]+\/duplicate$/.test(path)) || Boolean(body?.replay_native_tasks);
    const changesStatus = method === "PATCH" && /^\/api\/tasks\/[^/]+\/status$/.test(path);
    const changesTaskDefinition = method === "PATCH" && /^\/api\/tasks\/[^/]+$/.test(path);
    S.busy = true; S.reading = false; ++S.readEpoch; controls();
    try {
      const value = await send(path, method, body, projectId);
      if (owned && (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch)) return value;
      if (changesStatus && value.deleted) {
        acceptTaskList({ tasks: S.tasks.filter((task) => task.id !== value.deleted.task.id), ordering_version: null, afk_deletions: [value.deleted] });
        clearSelection(); render();
      } else accept?.(value);
      let orderError = "";
      if (changesMembership || changesStatus || changesTaskDefinition) {
        S.orderingVersion = null;
        try {
          const [snapshot, queue, routes] = await Promise.all([
            request("/api/tasks", {}, projectId),
            changesStatus ? request("/api/queue", {}, projectId) : null,
            cleaning && value.deleted_ids.length ? request("/api/connections", {}, projectId) : null,
          ]);
          if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return value;
          acceptTaskList(snapshot);
          if (changesStatus) S.queue = queue;
          if (routes) S.connections = routes.connections;
        } catch (error) { orderError = `Change confirmed, but the task${changesStatus ? " and queue" : cleaning ? " and connection" : ""} refresh failed: ${error.message}. Refresh before dragging. Don’t repeat the change.`; }
      }
      if (owned && (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch)) return value;
      const revealed = (changesTaskDefinition || changesMembership) && value?.id && S.tasks.some((task) => task.id === value.id) ? revealTaskResult(value.id) : false;
      const agentMessage = cleaning ? `Clean-up: removed ${value.deleted_ids.length} Done tasks. Herdr history is unchanged.` : deletesObservation ? "Observation deleted from Trackr only. Herdr work and history are unaffected; this prompt will not reappear on sync or restart." : value?.agent_binding ? `Task saved. Agent ${value.agent_binding.name} is ready with ${value.agent_binding.model}; Play starts work.` : changesMembership ? "Task list updated. Deleting the last task keeps the named agent’s base runtime but releases any runtimes for task-specific context. Playback still controls when tasks run." : "Change confirmed. Editing doesn’t start work or trigger an automatic retry.";
      const feedback = orderError || (changesStatus ? value.deleted ? "Task deleted because you were AFK." : "Task status saved; task order and queue refreshed. No retry was made." : agentMessage);
      if (!projectParallelism) message(`${feedback}${revealed ? " Selected the saved task and its owner." : ""}`, Boolean(orderError), statusId);
      if (revealed && statusId !== "message") message("Selected the saved task and its owner; assignment is unchanged.");
      render();
      if (revealed) { centerAgentLane(); captureProjectNavigation(); }
      return value;
    }
    catch (error) {
      if (!error.rejected) {
        onUncertain?.();
        if (owned && (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch)) {
          const state = S.projectStates.get(projectId); if (state) state.uncertain = true;
        } else {
          S.uncertain = true; message(`Outcome unknown: ${error.message}. Select Refresh before making another change. No retry was made.`, true);
        }
      }
      throw error;
    }
    finally { S.busy = false; controls(); renderProjects(); }
  };
  const refresh = async (explicit = false, force = false) => {
    let membershipAvailable = true;
    if (explicit) [membershipAvailable] = await Promise.all([loadProjects(), refreshQuestions(true)]);
    if (!S.selectedProjectId || isProvisionalProject(S.selectedProjectId)) {
      if (explicit && membershipAvailable) { S.uncertain = false; controls(); }
      return membershipAvailable;
    }
    if (explicit) void refreshNativeSource();
    if (!force && (S.busy || S.pick || S.drag || (S.reading && !explicit))) return;
    const epoch = ++S.readEpoch, projectId = S.selectedProjectId, projectEpoch = S.projectEpoch; S.reading = true; controls();
    try {
      const [tasks, queue, connections, decisions, generations] = await Promise.all([request("/api/tasks", {}, projectId), request("/api/queue", {}, projectId), request("/api/connections", {}, projectId), request("/api/connection-decisions", {}, projectId), request("/api/connection-generations", {}, projectId), readTodoLists(todoState(projectId)), Promise.allSettled([refreshRosterHierarchy()])]);
      if (epoch !== S.readEpoch || projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
      const firstSnapshot = !S.projectLoaded; S.projectLoaded = true;
      acceptTaskList(tasks); S.queue = queue; acceptPresence(queue.user_presence); S.connections = connections.connections; S.decisions = decisions.decisions;
      S.generations = generations.generations; S.projectActivity.set(projectId, projectActivity({ queue, generations, decisions }));
      interventions.snapshots.set(projectId, { queue, tasks: tasks.tasks, decisions: decisions.decisions });
      if (S.selectedEdge && !S.connections.some((c) => c.id === S.selectedEdge)) clearSelection();
      if (explicit && membershipAvailable) S.uncertain = false;
      $("snapshot").textContent = `Updated ${new Date().toLocaleTimeString()} · drafts kept`;
      if (explicit || $("message").textContent === "Loading workspace…") message(explicit ? "Refreshed. If a change wasn’t confirmed, check the result before trying again." : "Kanban and Graph share all actions. Connections execute only after the source completes.");
      render(); renderProjects();
      if (firstSnapshot || explicit) void refreshGoalsReview();
      if (firstSnapshot) restoreProjectScroll(projectId, projectEpoch);
      if (!$("inspector-todos").hidden) void refreshTodos();
      followHierarchyFocus();
      return true;
    } catch (error) { if (epoch === S.readEpoch && projectId === S.selectedProjectId && projectEpoch === S.projectEpoch) message(`Refresh failed: ${error.message}. Your drafts are safe. The information shown may be out of date.`, true); }
    finally {
      if (epoch === S.readEpoch && projectId === S.selectedProjectId) {
        S.reading = false; void maybeShowGoalsReview();
      }
      controls();
    }
  };
  // User intent is serialized independently of task mutations. Reads started
  // before a selection (or before its acknowledgement) cannot rewind the UI.
  const agentFocus = { revision: 0, sending: false, pending: null, read: null, readScope: "", observed: "", arrival: null };
  const focusScope = () => {
    const binding = projectBinding();
    return JSON.stringify([S.selectedProjectId, S.projectEpoch, binding?.workspace_id, binding?.endpoint, binding?.server_incarnation, binding?.durable_id, binding?.revision, bindingReady()]);
  };
  const focusedPane = (hierarchy) => {
    const id = hierarchy.focused_agent_id;
    return id ? hierarchy.agents.find((agent) => agent.id === id && agent.pane_id === id && agent.tab_id && agent.workspace_id) : null;
  };
  const focusProject = (hierarchy, pane) => {
    const space = hierarchy.workspaces.find((space) => space.id === pane.workspace_id);
    if (!space?.endpoint || !space.server_incarnation) return null;
    const projects = S.projects.filter(({ id, workspace_binding: binding }) => binding?.status === "ready" && !projectDrafts.projects[id]?.pending
      && binding.workspace_id === space.id && binding.endpoint === space.endpoint && binding.server_incarnation === space.server_incarnation);
    return projects.length === 1 ? projects[0] : null;
  };
  const focusStamp = (project, pane) => JSON.stringify([project.id, project.workspace_binding.endpoint, project.workspace_binding.server_incarnation, project.workspace_binding.durable_id, pane.workspace_id, pane.tab_id, pane.id, pane.occupancy_id]);
  const liveOwnerKey = (pane) => {
    const owner = projectDisplayOwner(pane);
    return owner ? `managed:${owner.id}` : `native:${pane.id}`;
  };
  const ownerFocusPane = (key) => {
    if (agentFocus.readScope !== focusScope()) return null;
    const panes = projectLiveAgents().filter((pane) => pane.id && pane.id === pane.pane_id && pane.tab_id && pane.name && liveOwnerKey(pane) === key);
    if (key.startsWith("managed:") && !projectManagedAgents().some((agent) => `managed:${agent.id}` === key)) return null;
    return panes.find((pane) => pane.id === S.hierarchy.focused_agent_id) || (panes.length === 1 ? panes[0] : null);
  };
  const focusSelectedRosterRow = () => {
    const row = [...$("roster-list").querySelectorAll(".roster-entry")].find((row) => row.getAttribute("aria-pressed") === "true");
    row?.focus({ preventScroll: true });
    if (row) row.scrollIntoView({ block: "nearest", inline: "nearest" });
    return Boolean(row);
  };
  const syncRosterOwner = (key, explicitRow = false) => {
    if (key.startsWith("native:") && projectNativeAgents().some((agent) => `native:${agent.id}` === key)) {
      const id = key.slice("native:".length);
      if (explicitRow || S.rosterNativeId !== id) selectNativeRoster(id, explicitRow);
    } else {
      const owner = projectManagedAgents().find((agent) => `managed:${agent.id}` === key);
      if (S.rosterNativeId || S.rosterDraft?.id !== (owner?.id || "")) editRoster(owner?.id || "");
    }
  };
  const followHierarchyFocus = () => {
    if (!S.projectLoaded || !S.hierarchyAvailable || agentFocus.sending || agentFocus.readScope !== focusScope()) return;
    const pane = focusedPane(S.hierarchy), project = pane && focusProject(S.hierarchy, pane);
    if (!project) { agentFocus.observed = ""; agentFocus.arrival = null; return; }
    const stamp = focusStamp(project, pane), arrival = agentFocus.arrival;
    const arrived = arrival?.stamp === stamp && arrival.epoch === S.projectEpoch && project.id === S.selectedProjectId;
    if (stamp === agentFocus.observed && !arrived) return;
    // A dialog editor owns its draft. Polls may observe changes while it is
    // open, but must never retarget its save/delete actions or steal its focus.
    const modal = document.querySelector("dialog[open]");
    if (S.busy || S.uncertain || S.drag || S.pick || S.projectOpen || $("context-dialog").open || (modal && (modal !== $("roster-dialog") || $("roster-overview").hidden))) return;
    if (project.id !== S.selectedProjectId) {
      if (nativeSourceInfo?.source !== "single") return;
      agentFocus.observed = stamp;
      agentFocus.arrival = { stamp, epoch: S.projectEpoch + 1, rosterOpen: $("roster-dialog").open };
      void selectProject(project.id);
      return;
    }
    const key = liveOwnerKey(pane);
    if (key.startsWith("managed:") && !projectManagedAgents().some((agent) => `managed:${agent.id}` === key)) return;
    agentFocus.observed = stamp; agentFocus.arrival = null;
    const moveRow = document.activeElement?.classList.contains("roster-entry");
    syncRosterOwner(key);
    if (key !== S.agentFilter) applyBoardOwner(key);
    if (arrived && arrival.rosterOpen && !$("roster-dialog").open) openRoster();
    else if (moveRow && $("roster-dialog").open) focusSelectedRosterRow();
  };
  const drainAgentFocus = async () => {
    agentFocus.sending = true;
    try {
      while (agentFocus.pending) {
        const intent = agentFocus.pending; agentFocus.pending = null;
        const { id, target, key, scope, revision, projectId } = intent;
        if (scope !== focusScope()) continue;
        try {
          const live = ownerFocusPane(key);
          if (!live || live.id !== id || live.workspace_id !== target.workspace_id || live.tab_id !== target.tab_id
            || live.name !== target.expected_name || live.occupancy_id !== target.expected_occupancy_id) throw new Error("The selected Herdr pane changed before Trackr could focus it.");
          const hierarchy = await send(`/api/hierarchy/agents/${encodeURIComponent(id)}/focus`, "POST", target, projectId);
          const pane = focusedPane(hierarchy), project = pane && focusProject(hierarchy, pane);
          if (project?.id !== projectId || pane.name !== target.expected_name || focusStamp(project, pane) !== intent.stamp) throw new Error("Herdr couldn’t confirm the original session in the selected pane.");
          // Even an obsolete acknowledgement is our own movement, not a new
          // external selection. Never install its inventory in a newer scope.
          agentFocus.observed = intent.stamp;
          if (revision !== agentFocus.revision || scope !== focusScope()) continue;
          S.hierarchy = hierarchy; S.hierarchyAvailable = true; agentFocus.readScope = scope;
          refreshHierarchyControls();
        } catch (error) {
          if (revision !== agentFocus.revision || scope !== focusScope()) continue;
          agentFocus.observed = ""; agentFocus.readScope = "";
          message(`Herdr focus not confirmed: ${error.message}. No retry was made.`, true, $("roster-dialog").open ? "roster-message" : "message");
        }
      }
    } finally { agentFocus.sending = false; ++agentFocus.revision; }
  };
  const chooseAgentOwner = (key, explicitRow = false) => {
    if (S.busy || S.uncertain || S.drag) return;
    const pane = ownerFocusPane(key);
    syncRosterOwner(key, explicitRow);
    applyBoardOwner(key);
    const revision = ++agentFocus.revision;
    agentFocus.arrival = null;
    const project = pane && focusProject(S.hierarchy, pane);
    agentFocus.pending = pane?.occupancy_id && project && project.id === S.selectedProjectId ? {
      id: pane.id, key, projectId: project.id, scope: focusScope(), revision, stamp: focusStamp(project, pane),
      target: { workspace_id: pane.workspace_id, tab_id: pane.tab_id, expected_name: pane.name, expected_occupancy_id: pane.occupancy_id },
    } : null;
    if (pane && !pane.occupancy_id) message("Selected in Trackr only. Trackr couldn’t verify the session in this Herdr pane, so it didn’t switch focus.", true, $("roster-dialog").open ? "roster-message" : "message");
    if (agentFocus.pending && !agentFocus.sending) void drainAgentFocus();
  };
  const refreshHierarchyControls = () => {
    if ($("task-dialog").open) hierarchyOptions();
    if ($("roster-dialog").open) { rosterOptions(); rosterControls(); }
    syncTaskContextControls(selected()?.task);
    if ($("context-dialog").open) syncContextInspector();
  };
  const refreshRosterHierarchy = () => {
    if (!S.selectedProjectId || isProvisionalProject(S.selectedProjectId)) return Promise.resolve(false);
    const scope = focusScope(), revision = agentFocus.revision;
    // Only a confirmed single-source installation can follow external focus
    // across its workspaces. Unknown and coexisting sources stay project-scoped.
    const single = nativeSourceInfo?.source === "single";
    if (agentFocus.read?.scope === scope && agentFocus.read.revision === revision && agentFocus.read.single === single) return agentFocus.read.promise;
    const read = { scope, revision, single }, current = () => agentFocus.read === read && scope === focusScope()
      && revision === agentFocus.revision && single === (nativeSourceInfo?.source === "single") && !agentFocus.sending;
    agentFocus.read = read;
    read.promise = request("/api/hierarchy", {}, single ? "" : S.selectedProjectId).then((hierarchy) => {
      if (!current()) return false;
      S.hierarchy = hierarchy; S.hierarchyAvailable = true; agentFocus.readScope = scope;
      followHierarchyFocus();
      return true;
    }, (error) => {
      if (current()) S.hierarchyAvailable = false;
      throw error;
    }).finally(() => {
      if (agentFocus.read === read) agentFocus.read = null;
      if (scope === focusScope()) refreshHierarchyControls();
    });
    return read.promise;
  };
  const discover = async () => {
    const projectId = S.selectedProjectId, epoch = S.projectEpoch;
    if (!projectId || isProvisionalProject(projectId)) return;
    const results = await Promise.allSettled([request("/api/models", {}, projectId), refreshRosterHierarchy()]);
    if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
    if (results[0].status === "fulfilled") S.models = results[0].value.models;
    S.discoveryError = results.filter((r) => r.status === "rejected").map((r) => r.reason.message).join("; ");
    message(S.discoveryError || `Models with credentials: ${S.models.length}. Ask User can reach existing tabs and agents in this project’s workspace.`, Boolean(S.discoveryError), "discovery-message");
    message(S.discoveryError || `Models with credentials: ${S.models.length}. This connection uses the project’s workspace and working directory.`, Boolean(S.discoveryError), "connection-discovery");
    for (const id of ["task-model", "loop-model", "roster-model", ...CONNECTION_SECTIONS.map((kind) => `connection-${kind}-model`)]) modelOptions($(id), $(id).value);
    for (const select of document.querySelectorAll('#todo-definition-phases [data-field="model"]')) modelOptions(select, select.value);
    message(S.discoveryError || `Models with credentials: ${S.models.length}. A new named agent starts idle in this Herdr workspace. Creating one won’t start tasks or playback.`, Boolean(S.discoveryError), "roster-message");
    taskAssignmentControls(); rosterControls();
    hierarchyOptions(); connectionControls(); renderProjectControls();
  };
  const rosterModels = (models) => {
    const ranked = [], other = [];
    for (const model of models) {
      const release = /^openai-codex\/gpt-(\d+(?:\.\d+)*)(?:-[^/]+)?$/.exec(model.selector);
      if (!release) { other.push(model); continue; }
      const costs = ["input", "output", "cacheRead", "cacheWrite"].map(key => model.cost?.[key]).filter(cost => Number.isFinite(cost) && cost >= 0);
      ranked.push({ model, version: release[1].split(".").map(BigInt), cost: costs.length ? costs.reduce((a, b) => a + b) : Infinity });
    }
    ranked.sort((a, b) => {
      for (let i = 0; i < Math.max(a.version.length, b.version.length); i++) {
        const left = a.version[i] ?? 0n, right = b.version[i] ?? 0n;
        if (left !== right) return left > right ? -1 : 1;
      }
      if (a.cost !== b.cost) return a.cost - b.cost;
      return a.model.selector < b.model.selector ? -1 : a.model.selector > b.model.selector ? 1 : 0;
    });
    return ranked.map(entry => entry.model).concat(other);
  };
  const modelOptions = (select, value) => {
    const roster = select.id === "roster-model", models = roster ? rosterModels(S.models) : S.models;
    const choices = models.map(m => new Option(m.selector, m.selector));
    if (!roster || !choices.length) choices.unshift(new Option("No model selected", ""));
    if (value && !models.some(m => m.selector === value)) choices.push(new Option(`${value} — unavailable; choose a model with credentials`, value));
    select.replaceChildren(...choices);
    select.value = value || (roster && !S.rosterDraft?.id ? models[0]?.selector ?? "" : "");
    if (select.dataset.modelLocked === "true" && select.selectedOptions[0]) select.selectedOptions[0].textContent += " (locked)";
  };
  const requireModel = (value) => { if (!S.models.some((m) => m.selector === value)) throw new Error("Choose an available model with credentials. Refresh the model list if needed."); return value; };
  const activeTaskIds = () => S.queue.active_task_ids || [];
  const projectParallelismLimit = () => {
    const limit = selectedProject()?.max_parallel_tasks;
    return Number.isInteger(limit) && limit >= 1 && limit <= 16 ? limit : null;
  };
  const renderQueueActivity = () => {
    const ids = activeTaskIds();
    $("queue-activity-status").textContent = `${ids.length} active project task${ids.length === 1 ? "" : "s"}`;
    const rows = $("queue-active-tasks");
    rows.replaceChildren(...ids.map((id) => {
      const task = S.tasks.find((entry) => entry.id === id), row = el("li");
      row.dataset.taskId = id;
      row.textContent = task ? `${task.title} · ${taskAgentLane(task)?.name || (task.model ? `Shared model agent · ${task.model}` : kinds[task.task_kind] || task.task_kind)} · ${id}` : `Active task ${id} · details unavailable in this snapshot`;
      return row;
    }));
    rows.hidden = !ids.length;
  };
  const queueInputWait = () => {
    if (S.userPresence?.mode === "afk") return "";
    const task = S.tasks.find((item) => activeTaskIds().includes(item.id) && ["prompt_user_to_complete_task", "ask_user"].includes(item.task_kind));
    if (!task || isNativeTask(task) || task.status === "done") return "";
    if (task.task_kind === "prompt_user_to_complete_task") return "Select Done on the active Prompt User to Complete Task request before starting playback.";
    if (task.task_kind === "ask_user" && S.queue.ask_user_prompt?.questions?.length) return "Answer the active Ask User request before playing the queue.";
    return "";
  };
  const projectPlaybackUnavailable = () => {
    if (S.busy || S.uncertain || S.pick || S.drag) return S.uncertain ? "Outcome unknown. Refresh before making another change." : "Finish the current operation first.";
    if (!S.selectedProjectId || isProvisionalProject(S.selectedProjectId) || !S.projectLoaded || typeof S.queue.playing !== "boolean") return "Select a saved project and refresh it before changing playback.";
    return !S.queue.playing ? queueInputWait() || (!bindingReady() ? "This project’s workspace is unavailable. Refresh project status before starting playback." : "") : "";
  };
  const controlProjectPlayback = async (control, statusId = "message") => {
    const projectId = S.selectedProjectId, epoch = S.projectEpoch;
    const rosterDialog = control === $("roster-project-playback") ? $("roster-dialog") : null;
    const restoreRosterFocus = Boolean(rosterDialog?.open && document.activeElement === control);
    if (control?.dataset.projectId !== projectId || control?.dataset.projectEpoch !== String(epoch)) throw new Error("The playback control is out of date. Refresh, then use the control for the current project.");
    const reason = projectPlaybackUnavailable();
    if (reason) throw new Error(reason);
    const playing = !S.queue.playing;
    await mutate("/api/queue", "POST", { playing }, (queue) => {
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      if (typeof queue?.playing !== "boolean") throw new Error("The response did not confirm this project's playback state.");
      S.queue = queue;
    }, statusId);
    // A pending mutation can disable the focused button and move focus to body.
    // Restore only that lost focus, within the same project and open Agents dialog.
    if (restoreRosterFocus && projectId === S.selectedProjectId && epoch === S.projectEpoch && rosterDialog === $("roster-dialog") && rosterDialog.open && control.isConnected && !control.disabled && (document.activeElement === document.body || document.activeElement === control)) control.focus();
  };
  const controls = () => {
    const lock = S.busy || S.uncertain || Boolean(S.pick) || Boolean(S.drag); const item = selected();
    for (const button of document.querySelectorAll("#top-actions button, header button")) button.disabled = lock;
    for (const button of $("board").querySelectorAll(".checklist-disclosure")) button.disabled = Boolean(S.pick || S.drag);
    for (const button of $("presence-control").querySelectorAll("button")) button.disabled = lock || !S.userPresence;
    $("project-save").disabled = lock || !S.selectedProjectId || isProvisionalProject(S.selectedProjectId);
    $("project-load").disabled = S.busy || Boolean(S.pick) || Boolean(S.drag);
    $("project-tab").disabled = S.busy || Boolean(S.drag); for (const entry of document.querySelectorAll(".project-entry")) entry.disabled = S.busy || Boolean(S.pick) || Boolean(S.drag);
    renderProjectControls();
    $("refresh").disabled = S.busy || Boolean(S.pick) || Boolean(S.drag) || S.reading;
    $("decisions").disabled = S.busy || Boolean(S.pick) || Boolean(S.drag) || interventions.opening;
    interventionControls(lock);
    $("edit-task").disabled = lock || !(selectedConnection() || (item && !isNativeTask(item.task) && item.task?.execution_state !== "running")); $("delete-task").disabled = lock || !(item || selectedConnection());
    $("duplicate-task").disabled = lock || !item?.task;
    for (const id of ["new-task", "connect", "orchestrate", "agents"]) $(id).disabled = lock || !S.selectedProjectId || isProvisionalProject(S.selectedProjectId);
    for (const id of ["new-task", "orchestrate", "agents"]) $(id).disabled ||= !S.projectLoaded;
    $("connect").disabled ||= items().length < 2;
    renderAgentFilter();
    screenshotControls();
    setTooltip($("connect"), "Choose a source and destination for a saved connection.");
    $("play").textContent = S.queue.playing ? "Pause" : "Play";
    $("play").dataset.playbackInk = String(!S.queue.playing);
    $("play").dataset.playbackTone = S.queue.playing ? "pause" : "play";
    $("play").dataset.projectId = S.selectedProjectId; $("play").dataset.projectEpoch = String(S.projectEpoch);
    const playWait = !S.queue.playing && queueInputWait();
    const maintenanceHelp = S.queue.maintenance.operation_id ? `Maintenance (${S.queue.maintenance.operation_id}): current work can finish, but queued work must wait. Play saves your choice without bypassing the hold. Pause still takes effect after the current model or tool call.` : "";
    const playHelp = playWait || (S.queue.usage?.paused ? S.queue.playing ? "Pause stops managed root and child agents between model or tool calls and prevents automatic restarts. Calls already in progress may finish." : "Select Play to resume the same step automatically once all quota holds clear." : "");
    const inhibitionHelp = "On Linux, Trackr asks the system to prevent idle locking and sleep while any workspace is playing or has unpaused orchestration or routing work. This includes AFK, quota holds and closed dashboards. The request ends when the last active work stops or pauses, or when the server exits. Trackr logs D-Bus failures and keeps playing. System timeouts and manual locking don’t change.";
    setTooltip($("play"), [playHelp, maintenanceHelp, "Play lets eligible work run. It won’t change the owner, make a decision or repeat an action whose outcome is unknown.", inhibitionHelp].filter(Boolean).join(" "));
    $("play").disabled = Boolean(projectPlaybackUnavailable());
    setTooltip($("play-help"), $("play").dataset.tooltip); $("play-help").tabIndex = playWait || maintenanceHelp ? 0 : -1;
    $("play-help").setAttribute("aria-label", playWait || maintenanceHelp || "Queue playback");
    $("play-reason").textContent = playWait || (maintenanceHelp ? "Maintenance: current work can finish; queued work waits" : "");
    for (const id of ["zoom-in", "zoom-out", "zoom-reset"]) $(id).disabled = Boolean(S.drag);
    $("graph-direction").disabled = Boolean(S.drag || S.pick) || S.view !== "dag";
    for (const button of document.querySelectorAll(".cleanup-control")) button.disabled = cleanupDisabled(button);
    $("inspector").inert = Boolean(S.pick) || Boolean(S.drag);
    $("inspector-resize").setAttribute("aria-disabled", String(Boolean(lock || document.querySelector("dialog[open]"))));
    if (S.inspectorResize && inspectorResizeBlocked()) finishInspectorResize();
    for (const button of document.querySelectorAll("#inspector button")) button.disabled = lock;
    $("inspector-edit").disabled = $("edit-task").disabled;
    $("inspector-connect").disabled = $("connect").disabled || !item;
    $("task-status").disabled = lock || !item?.task || isNativeTask(item.task);
    $("task-status").querySelector('option[value="doing"]').disabled = requiresConnectionEntry(item?.task);
    $("set-status").disabled = $("task-status").disabled || (requiresConnectionEntry(item?.task) && $("task-status").value === "doing");
    setTooltip($("set-status"), requiresConnectionEntry(item?.task) ? connectionOnlyHelp : "Apply the selected task status.");
    $("project-history-refresh").disabled = lock || projectHistoryReading || !S.selectedProjectId || isProvisionalProject(S.selectedProjectId);
    $("human-submit").disabled = lock || !currentHuman();
    const receipt = currentDecision(); $("decision-resolve").disabled = lock || !currentDecisionQuestion() || !$("decision-choice").value;
    $("decision-retry").disabled = lock || !receipt || !["failed", "interrupted"].includes(receipt.status) || !$("decision-evidence").value.trim();
    $("decision-cancel").disabled = lock || !receipt || ["resolved", "cancelled"].includes(receipt.status);
    $("task-save").disabled = S.busy || S.uncertain || !bindingReady();
    for (const field of document.querySelectorAll("#task-form input, #task-form select, #task-form textarea")) field.disabled = S.busy;
    taskTriggerSelect.disabled ||= Boolean(S.taskDraft?.orchestrate || activeTaskIds().includes(S.taskDraft?.original?.id));
    for (const button of document.querySelectorAll("#task-form button")) button.disabled = S.busy || (S.uncertain && !button.hasAttribute("data-close") && button.id !== "discovery-refresh");
    $("task-save").disabled ||= !bindingReady() || isNativeTask(S.taskDraft?.original) || isNativeTask(S.tasks.find((task) => task.id === S.taskDraft?.original?.id));
    taskAssignmentControls(); rosterControls(); parallelismControls();
    taskImageControls();
    if (S.taskDraft?.orchestrate) orchestrationGoalsControls();
    taskPrerequisiteControls();
    todoDefinitionCounts();
    subagentDefinitionControls();
    connectionControls();
    todoControls();
    // Native disabled remains the interaction guard; only lasting unavailability dims controls.
    const pendingProject = isProvisionalProject(S.selectedProjectId) && projectCreationPending();
    const hasProject = Boolean(S.selectedProjectId) && (!isProvisionalProject(S.selectedProjectId) || pendingProject);
    const presentation = {
      "new-task": hasProject, connect: hasProject, orchestrate: hasProject,
      "edit-task": Boolean(selectedConnection() || (item && !isNativeTask(item.task) && item.task?.execution_state !== "running")),
      "delete-task": Boolean(item || selectedConnection()), "duplicate-task": Boolean(item?.task),
      play: !playWait && (pendingProject || bindingReady() || S.queue.playing),
      refresh: true, decisions: true, "project-save": hasProject, "project-load": true,
      "presence-afk": Boolean(S.userPresence), "presence-active": Boolean(S.userPresence),
      "view-kanban": true, "view-dag": true, "project-add": !projectStorageError,
    };
    for (const [id, available] of Object.entries(presentation)) {
      const button = $(id);
      button.classList.toggle("transient-disabled", button.disabled && Boolean(available) && !S.uncertain && !S.pick && !S.drag);
    }
    refreshMenuCounters();
  };
  const usageTime = (timestamp) => {
    const remaining = Math.max(0, timestamp - Date.now()), minutes = Math.ceil(remaining / 60000);
    const countdown = remaining === 0 ? "due; awaiting provider check" : minutes < 60 ? `in ${minutes}m` : `in ${Math.floor(minutes / 60)}h ${minutes % 60}m`;
    return `${new Date(timestamp).toLocaleString()} (${countdown})`;
  };
  const renderUsage = () => {
    const usage = S.queue.usage, maintenance = S.queue.maintenance.operation_id, root = $("usage-status");
    root.classList.toggle("held", Boolean(usage?.paused || maintenance)); root.classList.toggle("disabled", usage?.policy.enabled === false && !maintenance);
    $("usage-heading").textContent = maintenance ? usage?.paused ? "Maintenance + usage held" : "Admission-only maintenance" : !usage ? "Checking usage…" : !usage.policy.enabled ? "Usage guard off" : usage.paused ? "Usage held" : "Usage";
    const intent = S.queue.playing ? maintenance ? "Playback is on. New work waits for maintenance to end and all other holds to clear." : usage?.paused ? "The queue will resume this step automatically when all quota holds clear. No confirmation needed. Select Pause to prevent this." : "Playback is on. Trackr remembers your Play or Pause setting across restarts." : "The queue is paused and won’t restart when holds clear. Play saves your choice without bypassing maintenance or quota holds.";
    $("usage-intent").textContent = `${usage ? intent : "Waiting for the backend snapshot."}${maintenance ? ` Maintenance owner: ${maintenance}. Current work can finish; queued work waits. Maintenance never pauses active agent turns. Only the owning operation may release it.` : ""}${usage?.paused ? " Quota hold: managed root and child agents wait at their next model/tool boundary. In-flight calls/tools may finish; human prompts and other pauses still apply." : ""}`;
    const timing = [];
    if (usage?.policy.enabled) {
      timing.push(`Hold at ≥${usage.policy.five_hour_percent}% (5h) or ≥${usage.policy.weekly_percent}% (weekly)`);
      if (usage.paused) timing.push(usage.resume_at_ms == null ? "Automatic release: waiting for fresh quota data; reset time unknown" : `Automatic release estimate: ${usageTime(usage.resume_at_ms)}; fresh provider confirmation required`);
      if (usage.next_check_at_ms != null) timing.push(`${usage.error ? "Retry" : "Next check"}: ${usageTime(usage.next_check_at_ms)}`);
    }
    if (usage?.checked_at_ms != null) timing.push(`Last check: ${new Date(usage.checked_at_ms).toLocaleString()}`);
    if (!$("auto-refresh").checked) timing.push("Display refresh is off; backend monitoring continues");
    $("usage-timing").textContent = timing.join(" · ");
    for (const id of ["usage-intent", "usage-timing"]) $(id).classList.add("usage-policy-text");
    root.setAttribute("aria-describedby", "usage-intent usage-timing");
    setTooltip(root, `${$("usage-intent").textContent}\n${timing.join("\n")}`);
    const groups = new Map();
    for (const window of usage?.windows || []) {
      // usage.rs CODEX_SCOPES: public primary/secondary slot fingerprints, not
      // account IDs. Never suppress independent model, tier or extra quotas.
      if (window.window === "other" && window.provider === "openai-codex" && window.duration_ms === 30 * 86_400_000 &&
          (window.scope === "0ebae7986b31e02b612db6e4f6de3e87ae302555c19d24cdec31e89657cfc4ab" ||
           window.scope === "a55f30c53c1d267733a4a834284b6e71a89b8337df005e22eb4e161f9ce88093")) continue;
      const key = ["five_hour", "weekly"].includes(window.window) ? window.window : window;
      const group = groups.get(key);
      if (group) { group.windows.push(window); if (window.used_percent > group.window.used_percent) group.window = window; }
      else groups.set(key, { window, windows: [window] });
    }
    const focusedWindow = document.activeElement?.closest(".usage-window")?.dataset.usageKey;
    $("usage-windows").replaceChildren(...[...groups.values()].map(({ window, windows }) => {
      const guarded = window.window === "five_hour" || window.window === "weekly";
      const threshold = window.window === "five_hour" ? usage.policy.five_hour_percent : window.window === "weekly" ? usage.policy.weekly_percent : 100;
      const label = guarded ? window.window === "five_hour" ? "5h" : "Weekly" : `${window.provider} · ${window.window_label || window.scope}`;
      const percent = Math.round(window.used_percent), limitPercent = Math.round(threshold);
      const row = el("li", undefined, windows.some((item) => item.blocking) ? "usage-window usage-window-blocking" : "usage-window");
      const amount = el("span", `${percent}% / ${limitPercent}% ${guarded ? "limit" : "quota"}`);
      const meter = el("div", undefined, "quota-meter"), fill = el("span", undefined, "quota-used"), limit = el("span", undefined, "quota-threshold");
      meter.setAttribute("role", "meter"); meter.setAttribute("aria-label", label); meter.setAttribute("aria-valuemin", "0"); meter.setAttribute("aria-valuemax", "100"); meter.setAttribute("aria-valuenow", String(Math.max(0, Math.min(100, window.used_percent)))); meter.setAttribute("aria-valuetext", amount.textContent);
      fill.style.width = `${Math.max(0, Math.min(100, window.used_percent))}%`; limit.style.left = `${Math.max(0, Math.min(100, threshold))}%`;
      meter.append(fill); if (guarded) meter.append(limit); row.append(el("span", label), meter, amount);
      const resets = !window.reset_label || window.reset_label === "resets";
      if (resets && window.duration_ms > 0 && window.reset_at_ms >= window.duration_ms) {
        row.append(elapsedTimePie((Date.now() - (window.reset_at_ms - window.duration_ms)) / window.duration_ms));
      }
      setTooltip(row, `${label} usage\n${amount.textContent}\n${guarded ? "Most restrictive usage; configured pause limit" : "No configured pause limit for this window."}\n\n${windows.map((item) => `${item.provider}${windows.length > 1 ? " account " + item.account.slice(0, 8) : ""} · ${Math.round(item.used_percent)}%${item.blocking ? " · blocking" : ""}${item.limit_label ? "\n" + item.limit_label : ""}\n${item.reset_at_ms != null ? `${item.reset_label || "Resets"}: ${usageTime(item.reset_at_ms)}` : "Reset time unknown"}\nObserved ${new Date(item.observed_at_ms).toLocaleString()}\nBucket ${item.scope}`).join("\n\n")}`);
      row.tabIndex = 0; row.setAttribute("aria-label", row.dataset.tooltip);
      row.dataset.usageKey = guarded ? window.window : JSON.stringify([window.provider, window.account, window.window, window.scope]);
      return row;
    }));
    if (focusedWindow) [...$("usage-windows").children].find(row => row.dataset.usageKey === focusedWindow)?.focus({preventScroll:true});
    if (usage && !groups.size) $("usage-windows").append(el("li", !usage.policy.enabled ? "No quota observations." : usage.paused ? "Waiting for quota data." : "No supported windows reported.", "muted"));
    $("usage-error").hidden = !usage?.error; $("usage-error").textContent = usage?.error ? `Usage lookup: ${usage.error}` : "";
  };
  const render = () => {
    if (S.projectLoaded) reconcileBoardSelection();
    if (S.projectLoaded && S.selectedEdge && !S.connections.some((c) => c.id === S.selectedEdge)) S.selectedEdge = "";
    renderSegments($("view-control"), S.view);
    renderSegments($("presence-control"), S.userPresence?.mode);
    if (!S.pick && !S.drag) $("board-help").textContent = boardHelp();
    renderBoard(); renderInspector(); renderDecisions(); renderProjects(); renderUsage(); renderInterventions(); controls();
    if ($("context-dialog").open) syncContextInspector();
  };
  const hue = (id) => { let n = 2166136261; for (const c of id) n = Math.imul(n ^ c.charCodeAt(0), 16777619); return `hsl(${(n >>> 0) % 360} 83% 73%)`; };
  const selectedConnection = () => S.connections.find((c) => c.id === S.selectedEdge && !nativeRef(c.configuration.source) && !c.configuration.options.some((option) => nativeRef(option.target)));
  // Deleted groups retain every receipt; non-normal resolved receipts consume one traversal each.
  const traversalCount = (connection) => S.connections.find((c) => c.id === connection.id)?.traversals ?? S.decisions.filter((d) => d.connection_id === connection.id && d.status === "resolved" && d.choice && d.choice !== "normal").length;
  const connectionDegrees = (connections, excludedId = null) => {
    const degrees = new Map();
    const increment = (ref, side) => { const key = refKey(ref); if (!degrees.has(key)) degrees.set(key, { ref, incoming: 0, outgoing: 0 }); degrees.get(key)[side]++; };
    const arrow = (source, target) => { increment(source, "outgoing"); increment(target, "incoming"); };
    for (const connection of connections) if (connection.id !== excludedId) for (const option of connection.configuration.options) arrow(connection.configuration.source, option.target);
    return degrees;
  };
  const degreeErrors = (degrees) => [...degrees.values()].flatMap(({ ref, incoming, outgoing }) => [["incoming", incoming], ["outgoing", outgoing]].filter(([, count]) => count > MAX_CONNECTIONS_PER_SIDE).map(([side, count]) => `${ref.task_id}: ${count}/${MAX_CONNECTIONS_PER_SIDE} ${side} authored arrows`));
  const assertDegrees = (degrees) => { const errors = degreeErrors(degrees); if (errors.length) throw new Error(`${errors.join("; ")}. A task can have up to five incoming and five outgoing arrows, not counting FIFO links. Remove or change destinations to stay within the limit. Nothing is removed automatically.`); };
  const savedConnectionDegrees = () => connectionDegrees(S.connections, S.connectionDraft?.id);
  const boardEdges = (graphOwners = null) => {
    const result = [];
    const previous = new Map();
    for (const task of S.tasks) {
      const lane = graphOwners?.keys.get(task) || taskAgentKey(task);
      let key = lane;
      if (lane === "unassigned") {
        const managed = task.agent_id || task.assigned_agent?.id;
        key = managed ? `history:managed:${managed}` : `history:native:${task.native_source?.agent_id || task.agent_binding?.agent_id || ""}`;
      }
      const before = previous.get(key);
      previous.set(key, task);
      if (!before) continue;
      const managed = !isNativeTask(before) && !isNativeTask(task);
      if (connectionOnly(task)) continue;
      if (!managed && S.view !== "dag") continue;
      result.push({ id: (managed ? "fifo:" : "order:") + task.id, source: { kind: "task", task_id: before.id }, target: { kind: "task", task_id: task.id }, label: S.view === "dag" ? "Agent task order; not an explicit prerequisite" : "Normal FIFO continuation", normal: true, color: { todo: "#89b4fa", doing: "#f9e2af", done: "#a6e3a1" }[task.status] });
    }
    for (const connection of S.connections) {
      for (const option of connection.configuration.options) {
        if (nativeRef(connection.configuration.source) || nativeRef(option.target)) continue;
        result.push({ id: option.id, source: connection.configuration.source, target: option.target, label: option.label, connection, color: hue(connection.id) });
      }
    }
    return result;
  };
  // Creation order is authoritative. An absent newest generation must hide older
  // children; shared agents, titles and session IDs never establish task ownership.
  const todoListFreshRead = (state) => Boolean(state?.listReadAt && !state.listError && Date.now() - state.listReadAt < 45000);
  const taskTodoProjection = (item) => {
    if (!item?.task) return null;
    const state = todoState();
    const native = state?.latestTaskLists.get(item.id);
    const stale = !todoListFreshRead(state);
    if (native) {
      const pending = native.synchronization === "pending", historical = !native.current && !pending;
      const labels = [pending ? "Pending native acknowledgement" : historical ? "Historical native list" : "Native list", native.synchronization];
      if (!native.present) labels.push("absent");
      if (native.identity_ambiguous) labels.push("ambiguous identities");
      if (stale) labels.push("stale read");
      return { native, phases: native.present ? native.phases : [], label: labels.join(" · "), stale, pending, historical };
    }
    if (isNativeTask(item.task)) {
      const source = item.task.native_source, observed = source.todo;
      if (!observed) return null;
      const historical = source.activity === "archived", stale = source.activity === "offline";
      return { native: null, observed, phases: observed.phases.map((phase, phaseIndex) => ({ title: phase.name,
        items: phase.tasks.map((child, index) => ({ ...child, id: `journal:${observed.generation_id}:${phaseIndex}:${index}` })) })),
        label: `Observed OMP checklist · session journal · read-only${historical ? " · archived" : stale ? " · offline snapshot" : ""}`, stale, pending: false, historical };
    }
    const config = item.task.task_config;
    if (config?.type !== "todo_list") return null;
    return { native: null, phases: config.phases, label: `Authored preview · awaiting native initialization${stale ? " · native read unavailable or stale" : ""}`, stale, pending: true, historical: false };
  };
  const taskSubagentProjection = (item) => {
    const task = item?.task;
    const plan = task?.task_config?.type === "subagents" ? task.task_config.agents : [];
    const observed = item?.task?.subagents ?? [];
    if (!plan.length && !observed.length) return null;
    const counts = new Map();
    for (const row of observed) counts.set(row.status, (counts.get(row.status) || 0) + 1);
    const summary = observed.length ? [...counts].map(([status, n]) => `${n} ${status}`).join(" · ") : "no child evidence";
    return { plan, observed, label: `Subagents: ${plan.length ? `${plan.length} planned · ` : ""}${summary}` };
  };
  const taskBoardProjection = (item) => {
    const checklist = taskTodoProjection(item), children = taskSubagentProjection(item);
    if (!children) return checklist;
    return { ...(checklist || { phases: [] }), children, childrenOnly: !checklist, label: checklist ? `${checklist.label} · ${children.label}` : children.label };
  };
  const renderSelectedSubagents = (item) => {
    const children = taskSubagentProjection(item), legacy = item?.task?.subtasks || [];
    const root = $("selected-subagents"), rows = $("selected-subagent-list");
    root.hidden = !children && !legacy.length;
    if (root.hidden) { delete rows.dataset.key; rows.replaceChildren(); return; }
    const key = JSON.stringify([S.selectedProjectId, refKey(item.ref), children, legacy]);
    if (rows.dataset.key === key) return;
    rows.dataset.key = key; rows.replaceChildren();
    if (children) {
      rows.append(el("p", children.label));
      for (const [observed, entries] of [[true, children.observed], [false, children.plan]]) {
        if (!entries.length) continue;
        rows.append(el("h5", observed ? "Observed OMP children · read-only" : "Authored assignments · not execution evidence"));
        for (const child of entries) {
          const identity = observed ? `${child.id} · ${child.agent} · ${child.status}` : `${child.name} · ${child.agent}`;
          const row = el("article"); row.dataset.childRef = `${observed ? "observed" : "plan"}:${observed ? child.id : child.name}`; row.tabIndex = -1;
          row.append(el("h6", identity), el("p", child.task, "preserve-lines"));
          if (observed) row.append(el("p", child.result == null ? "No result recorded." : `Result: ${child.result}`, "preserve-lines"));
          rows.append(row);
        }
      }
    }
    if (legacy.length && !children?.observed.length) rows.append(el("p", `Legacy child names only (no status or result): ${legacy.join(", ")}`, "muted"));
  };
  const hasChecklistPhases = (projection) => Boolean(projection?.phases.length || projection?.children);
  const renderInspectorAccent = (item = selected()) => {
    $("inspector").style.setProperty("--standard-accent", taskOwnerColor(item?.task));
  };
  const checklistDisplay = (item, projection) => {
    const owner = refKey(item.ref);
    if (!projection) { S.checklistDisplay.delete(owner); return null; }
    const native = projection.native, source = item.task?.native_source;
    const generation = JSON.stringify(native
      ? ["native", native.id, native.source_instance_id, native.branch_id, native.generation_id]
      : projection.observed ? ["observed", source.endpoint, source.session_id, projection.observed.generation_id]
      : projection.childrenOnly ? ["subagents", projection.children.plan.map((child) => child.name)]
      : ["preview", projection.phases.map((phase) => [phase.id, phase.items.map((child) => child.id)])]);
    const finished = (item.status === "done" && !failedTerminalTask(item.task)) || item.status === "succeeded" || item.task?.execution_state === "succeeded"
      || Boolean(native || projection.observed)
      && projection.phases.some((phase) => phase.items.length)
      && projection.phases.every((phase) => phase.items.every((child) => child.status === "completed"));
    let state = S.checklistDisplay.get(owner);
    if (!state || state.projectId !== S.selectedProjectId || state.generation !== generation || state.finished !== finished) {
      state = { projectId: S.selectedProjectId, generation, finished, expanded: hasChecklistPhases(projection) && !finished };
      S.checklistDisplay.set(owner, state);
    }
    return state;
  };
  const checklistRegionId = (item) => `checklist-${encodeURIComponent(S.selectedProjectId)}-${encodeURIComponent(refKey(item.ref))}`;
  const positionChecklistDisclosures = () => {
    const geometry = S.geometry;
    if (!geometry?.canvas.isConnected) return;
    const origin = geometry.canvas.getBoundingClientRect();
    const placements = geometry.disclosures.map(({ button, heading, card }) => {
      const rect = heading.getBoundingClientRect();
      return { button, left: (rect.left - origin.left) / S.zoom, top: (rect.top + rect.height / 2 - origin.top) / S.zoom,
        color: getComputedStyle(card).getPropertyValue("--kind") };
    });
    for (const { button, left, top, color } of placements) {
      button.style.left = `${left}px`; button.style.top = `${top}px`;
      button.style.setProperty("--kind", color);
    }
  };
  const checklistResizeObserver = new ResizeObserver(positionChecklistDisclosures);
  document.fonts.addEventListener("loadingdone", positionChecklistDisclosures);
  const checklistDisclosure = (item, projection, card, heading) => {
    const action = `${projection.expanded ? "Collapse" : "Expand"} ${projection.childrenOnly ? "subagents" : projection.children ? "checklist and subagents" : "checklist"}`;
    const button = el("button", undefined, "checklist-disclosure");
    const icon = svgEl("svg", { viewBox: "0 0 18 18", "aria-hidden": "true" });
    icon.append(svgEl("path", { d: projection.expanded ? "m5 7 4 4 4-4" : "m7 5 4 4-4 4" }));
    button.append(icon);
    button.type = "button"; button.dataset.ownerRef = refKey(item.ref);
    button.setAttribute("aria-expanded", String(projection.expanded));
    button.setAttribute("aria-controls", checklistRegionId(item));
    button.setAttribute("aria-label", action);
    button.disabled = Boolean(S.pick || S.drag);
    // Keep the native button beside the card, with one screen-sized title inset.
    // Measure rendered header bounds after mounting, never rounded offset chains.
    S.geometry.disclosures.push({ button, heading, card });
    checklistResizeObserver.observe(card); checklistResizeObserver.observe(heading);
    button.title = action;
    setTooltip(button, action);
    button.addEventListener("pointerdown", (event) => event.stopPropagation());
    button.addEventListener("dblclick", (event) => event.stopPropagation());
    button.addEventListener("keydown", (event) => event.stopPropagation());
    button.addEventListener("keyup", (event) => event.stopPropagation());
    button.addEventListener("click", (event) => {
      event.stopPropagation();
      if (S.pick || S.drag) return;
      const state = S.checklistDisplay.get(refKey(item.ref));
      if (!state || state.projectId !== S.selectedProjectId) return;
      state.expanded = !state.expanded; renderBoard();
    });
    return button;
  };
  const todoStatusLabel = (status) => ({ pending: "Pending", in_progress: "In progress", completed: "Completed", abandoned: "Abandoned", blocked: "Blocked", preview: "Authored preview" }[status] || status);
  const inspectTaskTodo = (item, projection) => {
    if (S.pick) { selectCard(item); return; }
    selectCard(item);
    if (projection.native) {
      const state = todoState();
      state.scope = "task";
      selectTodoList(state, projection.native.id);
      selectInspectorTab("todos", true);
    } else {
      selectInspectorTab("details", true);
      $("selected-todo-preview").open = true;
      $("selected-todo-preview").scrollIntoView({ block: "nearest" });
    }
  };
  const graphLoopLabel = (item) => {
    const condition = item.task?.task_config?.end_condition;
    return typeof condition === "string" && condition.trim() ? `While: not (${condition})` : "While: condition unavailable";
  };
  // Checklist size comes from document flow, including every empty phase header.
  // The loop condition follows the complete repeated body, never precedes it.
  const layoutGraphTask = (p, checklistSize, loop) => {
    p.continuationY = p.y + p.height;
    if (checklistSize) {
      p.checklist = { y: p.continuationY + 28, width: checklistSize.width, height: checklistSize.height };
      p.continuationY = p.checklist.y + p.checklist.height + 28;
    }
    if (loop) {
      p.loop = { y: p.continuationY + 24, width: 320, height: 160 };
      p.loop.continuationY = p.loop.y + p.loop.height + 64;
      p.continuationY = p.loop.continuationY;
    }
  };
  // Canonical canvas-space bounds drive both the outlined shapes and every attachment.
  const graphLoopGeometry = (p) => {
    const cx = p.x + p.width / 2, cy = p.loop.y + p.loop.height / 2;
    const left = cx - p.loop.width / 2, right = cx + p.loop.width / 2;
    const top = p.loop.y, bottom = top + p.loop.height;
    const trueBadge = { left: right + 22, top: cy - 12, width: 52, height: 24 };
    const falseBadge = { left: cx - 26, top: bottom + 22, width: 52, height: 24 };
    return { cx, cy, left, right, top, bottom, trueBadge, falseBadge,
      rail: Math.max(trueBadge.left + trueBadge.width + 14, cx + (p.checklist?.width ?? p.width) / 2 + 40),
      entry: [cx, p.y + p.height], returnTip: [p.x + p.width, p.y + p.height / 2] };
  };
  const graphTaskRight = (p) => p.loop ? graphLoopGeometry(p).rail
    : p.x + p.width / 2 + (p.checklist?.width ?? p.width) / 2 + (p.checklist ? 24 : 0);
  const graphCompletion = (done) => {
    const square = el("span", undefined, "graph-completion");
    square.setAttribute("aria-hidden", "true");
    if (done) {
      const check = svgEl("svg", { viewBox: "0 0 24 24" });
      check.append(svgEl("path", { d: "m5 12 4 4L19 6" })); square.append(check);
    }
    return square;
  };
  const graphKindIcon = (item) => {
    const icon = svgEl("svg", { viewBox: "0 0 24 24", class: "graph-kind-icon", "aria-hidden": "true" });
    const path = isNativeTask(item.task) ? "M4 4h16v12H9l-5 4V4M8 8h8M8 12h5"
      : item.kind === "agentic_loop" ? "M19 8a8 8 0 0 0-13-2L3 9m0-6v6h6M5 16a8 8 0 0 0 13 2l3-3m0 6v-6h-6"
      : item.kind === "prompt_user_to_complete_task" ? "M8 20H4v-3a5 5 0 0 1 10 0M9 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8M15 17l3 3 5-6"
      : item.kind === "ask_user" ? "M4 4h16v12H9l-5 4V4M9 8a3 3 0 0 1 6 0c0 2-3 2-3 4M12 14h.01"
      : "M5 3h14v18H5V3M8 7h8M8 12h8M8 17h5";
    icon.append(svgEl("path", { d: path }));
    return icon;
  };
  const graphCardHeading = (item, ordinal, title) => {
    const heading = el("div", undefined, "graph-card-heading");
    heading.append(el("span", `${ordinal}.`, "graph-card-number"), el("strong", title));
    if (item.kind !== "standard" || isNativeTask(item.task)) heading.append(graphKindIcon(item));
    if (!failedTerminalTask(item.task)) heading.append(graphCompletion(item.status === "done"));
    return heading;
  };
  const measureSteeringCard = (canvas, item, ordinal, width) => {
    const card = el("button", undefined, "node-card");
    card.type = "button"; card.dataset.nativeSteering = "true";
    card.style.width = `${width}px`; card.style.visibility = "hidden";
    card.setAttribute("aria-hidden", "true"); card.tabIndex = -1;
    card.append(graphCardHeading(item, ordinal, cardTitle(item)));
    canvas.append(card);
    const height = card.offsetHeight;
    card.remove();
    return height;
  };
  const syncGraphZoom = () => {
    const percent = `${Math.round(S.zoom * 100)}%`;
    $("board").style.setProperty("--graph-scale", S.zoom);
    // At the smallest Kanban zoom, keep only the broom.
    $("board").classList.toggle("compact-cleanup", S.view === "kanban" && S.zoom < .5);
    $("zoom-reset").textContent = percent;
    $("graph-zoom-value").textContent = percent;
    $("graph-zoom").setAttribute("aria-label", `Graph zoom ${percent}`);
    setTooltip($("graph-zoom"), `Zoom ${percent}.\n${boardHelp()}`);
    const clockwise = graphHorizontal(), rotation = clockwise ? "clockwise" : "counterclockwise";
    $("graph-direction").setAttribute("aria-label", `Rotate graph ${clockwise ? "vertical" : "horizontal"} (G)`);
    const icon = $("graph-direction-icon");
    if (icon.dataset.rotation !== rotation) {
      const paths = clockwise
        ? ["M12 5H6a2 2 0 0 0-2 2v3", "m9 8 3-3-3-3", "M4 14v4a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7a2 2 0 0 0-2-2h-2"]
        : ["M20 9V7a2 2 0 0 0-2-2h-6", "m15 2-3 3 3 3", "M20 13v5a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h2"];
      $("graph-direction-paths").replaceChildren(...paths.map((d) => svgEl("path", { d })));
      icon.dataset.rotation = rotation;
    }
  };
  const ROMAN_NUMERALS = [[1000, "M"], [900, "CM"], [500, "D"], [400, "CD"], [100, "C"], [90, "XC"], [50, "L"], [40, "XL"], [10, "X"], [9, "IX"], [5, "V"], [4, "IV"], [1, "I"]];
  const romanNumeral = (value) => {
    let numeral = "";
    for (const [amount, symbol] of ROMAN_NUMERALS) while (value >= amount) { numeral += symbol; value -= amount; }
    return numeral;
  };
  const todoPhaseTitle = (index, phase) => {
    const total = phase.items.length;
    const progress = total === 0 ? "no items" : `${phase.items.filter((child) => child.status === "completed").length}/${total} complete`;
    return `${romanNumeral(index + 1)}. ${phase.title} · ${progress}`;
  };
  const subagentGraphSection = (item, children) => {
    const section = el("section", undefined, "todo-graph-phase subagent-group");
    const title = el("h4", children.label, "todo-graph-phase-title"); title.tabIndex = 0; section.append(title);
    const observed = children.observed.length > 0;
    for (const child of observed ? children.observed : children.plan) {
      const id = observed ? child.id : child.name, status = observed ? child.status : "Authored preview";
      const button = el("button", undefined, "todo-graph-item"); button.type = "button";
      button.dataset.ownerRef = refKey(item.ref); button.dataset.todoItem = `subagent:${observed ? "observed" : "plan"}:${id}`; button.dataset.status = observed ? child.status : "preview";
      button.setAttribute("aria-pressed", String(S.selected === refKey(item.ref)));
      const label = `${id} · ${child.agent} · ${status}`, heading = el("span", label, "todo-graph-item-heading");
      button.append(heading, el("strong", child.task)); setTooltip(button, `${label}\n${child.task}\nInspect the owning task for full child details.`);
      button.addEventListener("click", () => {
        if (S.pick) { selectCard(item); return; }
        selectCard(item); selectInspectorTab("details", true);
        const row = [...$("selected-subagent-list").children].find((entry) => entry.dataset.childRef === `${observed ? "observed" : "plan"}:${id}`);
        if (row) { row.focus({ preventScroll: true }); row.scrollIntoView({ block: "nearest" }); }
      });
      section.append(button);
    }
    return section;
  };
  const todoGraphGroup = (item, projection) => {
    const group = el("section", undefined, "todo-graph-group");
    group.setAttribute("aria-label", projection.children ? `${item.title}: ${projection.label}` : `${item.title} checklist; ordered work within one task`);
    group.dataset.ownerRef = refKey(item.ref);
    if (S.view === "dag" && isNativeTask(item.task)) group.dataset.nativeObserved = "true";
    group.style.setProperty("--kind", taskOwnerColor(item.task));
    group.id = checklistRegionId(item);
    for (const [phaseIndex, phase] of projection.phases.entries()) {
      const section = el("section", undefined, "todo-graph-phase");
      const phaseTitle = todoPhaseTitle(phaseIndex, phase);
      const heading = el("h4", phaseTitle, "todo-graph-phase-title");
      setTooltip(heading, phaseTitle); heading.setAttribute("aria-label", phaseTitle); heading.tabIndex = 0; section.append(heading);
      for (const [itemIndex, child] of phase.items.entries()) {
        const itemNumber = `${romanNumeral(phaseIndex + 1)}.${itemIndex + 1}`;
        const status = projection.native || projection.observed ? child.status : "preview", button = el("button", undefined, "todo-graph-item");
        button.type = "button"; button.dataset.ownerRef = refKey(item.ref); button.dataset.todoItem = child.id; button.dataset.status = status;
        button.dataset.evidence = projection.historical ? "historical" : projection.pending ? "pending" : projection.stale || projection.native && projection.native.synchronization !== "live" ? "stale" : projection.observed ? "observed" : "live";
        button.setAttribute("aria-pressed", String(S.selected === refKey(item.ref)));
        button.setAttribute("aria-label", `${itemNumber}. ${child.content}; ${todoStatusLabel(status)}; ${phaseTitle}; ${projection.label}. Inspect owning task checklist.`);
        const heading = el("span", undefined, "todo-graph-item-heading");
        const evidence = projection.historical ? " · history" : projection.native && projection.pending ? " · unacknowledged" : projection.stale || projection.native && projection.native.synchronization !== "live" ? " · stale" : projection.observed ? " · observed" : "";
        if (S.view === "kanban") {
          const label = el("span", undefined, "todo-tree-label");
          label.append(el("span", `${itemNumber} · `, "todo-graph-ordinal"), el("span", `${todoStatusLabel(status)}${evidence}`, "todo-graph-status"));
          heading.append(graphCompletion(status === "completed"), label);
          button.append(heading, el("strong", child.content));
        } else {
          heading.append(graphCompletion(status === "completed"), el("span", `${todoStatusLabel(status)}${evidence}`, "todo-graph-status"));
          button.append(el("span", itemNumber, "todo-graph-ordinal"), heading, el("strong", child.content));
        }
        if (child.blocker) button.append(el("small", `Blocked: ${child.blocker}`));
        setTooltip(button, `${phase.title}\n${child.content}\n${todoStatusLabel(status)} · ${projection.label}${child.blocker ? `\nBlocker: ${child.blocker}` : ""}`);
        button.addEventListener("click", () => inspectTaskTodo(item, projection));
        section.append(button);
      }
      if (!phase.items.length) section.append(el("p", "Empty phase", "muted"));
      group.append(section);
    }
    if (!projection.childrenOnly && !projection.phases.length) group.append(el("p", projection.native && !projection.native.present ? "There’s no native checklist for this generation." : "This checklist has no phases.", "muted"));
    if (projection.children) group.append(subagentGraphSection(item, projection.children));
    return group;
  };
  const zoomBoardGeometry = () => {
    const g = S.geometry;
    g.canvas.style.transform = `scale(${S.zoom})`;
    g.canvas.style.setProperty("--graph-scale", S.zoom);
    g.canvas.parentElement.style.width = `${g.width * S.zoom}px`;
    g.canvas.parentElement.style.height = `${g.height * S.zoom}px`;
    if (g.view === "dag") {
      // Graph routes are canonical canvas coordinates; only their screen-sized
      // glow and hit widths change. Retain paths, hover and the active preview.
      for (const path of g.glows.children) path.setAttribute("stroke-width", 10 / S.zoom);
      for (const path of g.hits.children) {
        path.setAttribute("stroke-width", 18 / S.zoom);
        path.style.strokeWidth = `${18 / S.zoom}px`;
      }
    } else {
      // Kanban arrow tips retain a screen-space gap, so their paths must change.
      const hovered = new Set([...g.canvas.querySelectorAll("[data-connection-id].hovered")].map((node) => node.dataset.connectionId));
      const focused = document.activeElement?.closest(".portal");
      const portalFocus = focused && [focused.dataset.edgeId, focused.dataset.side];
      drawEdges(S.pick?.source && S.hover ? { id: "preview", source: S.pick.source, target: S.hover, label: "Unsaved connection preview" } : null);
      for (const id of hovered) glowEdge(id, true);
      if (portalFocus) [...g.canvas.querySelectorAll(".portal")].find((portal) => portal.dataset.edgeId === portalFocus[0] && portal.dataset.side === portalFocus[1])?.focus({ preventScroll: true });
    }
    g.zoom = S.zoom;
    positionChecklistDisclosures();
    positionAgentLabels();
  };
  const modelDisplayName = (model) => {
    const family = /^openai-codex\/gpt-[^/]+-(astra|sol|luna|terra)$/.exec(model)?.[1];
    return family ? family[0].toUpperCase() + family.slice(1) : model;
  };
  const agentDisplayLabel = (name, model) => model ? `${name} (${modelDisplayName(model)})` : name;
  // Tasks retain provenance; only the current project roster can supply a board owner.
  const taskAgentLane = (task, lanes = null, panes = null) => {
    if (!task || task.project_id !== S.selectedProjectId) return null;
    const assigned = task.agent_id || task.assigned_agent?.id, source = task.native_source;
    if (assigned) {
      if (source || task.assigned_agent && (task.assigned_agent.id !== assigned || task.assigned_agent.project_id !== task.project_id)) return null;
      if (lanes) return lanes.get(`managed:${assigned}`) || null;
      const owner = projectManagedAgents().find((agent) => agent.id === assigned);
      return owner && { ...owner, key: `managed:${owner.id}` };
    }
    const runtime = source || task.agent_binding;
    if (!runtime?.agent_id || !runtime.tab_id) return null;
    const binding = projectBinding();
    if (source && (source.agent_deleted || !binding?.durable_id || source.endpoint !== binding.endpoint || source.workspace_durable_id !== binding.durable_id)) return null;
    if (panes) {
      const entry = panes.get(runtime.agent_id);
      return entry?.pane.tab_id === runtime.tab_id && (!source?.occupancy_id || source.occupancy_id === entry.pane.occupancy_id) ? lanes.get(entry.key) : null;
    }
    const live = projectLiveAgents().find((pane) => pane.id === runtime.agent_id && pane.pane_id === runtime.agent_id && pane.tab_id === runtime.tab_id);
    if (!live || (source?.occupancy_id && source.occupancy_id !== live.occupancy_id)) return null;
    const owner = projectDisplayOwner(live);
    if (owner) return owner.project_id === S.selectedProjectId ? { ...owner, key: `managed:${owner.id}` } : null;
    return { id: live.id, key: `native:${live.id}`, name: live.name, model: runtime.model || task.model || "" };
  };
  const taskOwnerColor = (task) => {
    const lane = taskAgentLane(task);
    return lane?.color || agentLaneColor(lane?.id ?? null);
  };
  const taskAgentKey = (task) => taskAgentLane(task)?.key || "unassigned";
  // Display order follows the full snapshot within the current resolved owner,
  // including native observations and connection-only work, never visible columns.
  const taskDisplayOrdinals = () => {
    const counts = new Map(), ordinals = new Map();
    for (const task of S.tasks) {
      const owner = taskAgentKey(task), ordinal = (counts.get(owner) || 0) + 1;
      counts.set(owner, ordinal); ordinals.set(task.id, ordinal);
    }
    return ordinals;
  };
  const taskDisplayOrdinal = (task) => {
    const owner = taskAgentKey(task);
    let ordinal = 0;
    for (const candidate of S.tasks) {
      if (taskAgentKey(candidate) === owner) ordinal++;
      if (candidate.id === task.id) return ordinal;
    }
    return null;
  };
  const reconcileBoardSelection = () => {
    if (S.projectLoaded === false) return;
    if (S.selected && !selected()) clearSelection();
    const item = selected();
    if (item?.task) S.agentFilter = taskAgentKey(item.task);
    else {
      const choices = agentFilterChoices();
      if (!choices.some((choice) => choice.key === S.agentFilter)) S.agentFilter = choices[0]?.key || (S.tasks.length ? "unassigned" : "");
    }
  };
  const agentFilterChoices = () => {
    const panes = new Map(), choices = new Map(projectBoardAgents(panes).map((agent) => [agent.key, { ...agent, count: 0 }]));
    for (const task of S.tasks) {
      const lane = taskAgentLane(task, choices, panes);
      if (lane) lane.count++;
    }
    return [...choices.values()];
  };
  const renderAgentFilter = () => {
    const root = $("agent-filter-control");
    const choices = agentFilterChoices(), select = $("agent-filter"), key = JSON.stringify([choices, S.agentFilter]);
    if (select.dataset.snapshot !== key) {
      select.replaceChildren(...choices.map((choice) => { const option = el("option", agentDisplayLabel(choice.name, choice.model)); option.value = choice.key; return option; }));
      if (!choices.some((choice) => choice.key === S.agentFilter)) { const placeholder = el("option", choices.length ? "No agent selected" : "No agents"); placeholder.value = S.agentFilter || ""; placeholder.disabled = true; select.prepend(placeholder); }
      select.dataset.snapshot = key;
    }
    select.value = S.agentFilter || "";
    const choice = choices.find((entry) => entry.key === select.value);
    root.style.setProperty("--agent-accent", /^#[0-9a-f]{6}$/i.test(choice?.color || "") ? choice.color : "#c6c3cf");
    setTooltip(select, "");
    const locked = S.busy || S.uncertain || Boolean(S.drag) || S.projectLoaded === false;
    for (const id of ["agent-filter-prev", "agent-filter-next"]) $(id).disabled = locked || !choices.length || choices.length === 1 && Boolean(choice);
    select.disabled = locked || !choices.length;
    const visible = S.tasks.filter((task) => taskAgentKey(task) === S.agentFilter);
    const done = visible.filter((task) => task.status === "done").length;
    const activeIds = new Set(activeTaskIds());
    const activeOwners = new Set(S.tasks.filter((task) => activeIds.has(task.id)).map(taskAgentKey).filter((key) => key !== "unassigned"));
    $("board-task-counts").textContent = `To do ${visible.filter((task) => task.status === "todo").length} · Doing ${visible.filter((task) => task.status === "doing").length} · Done ${done}`;
    $("board-active-agents").textContent = `${activeOwners.size} Active Agents`;
    $("board-completion").textContent = `${visible.length ? Math.floor(done / visible.length * 100) : 0}% complete`;
    $("board-completion").setAttribute("aria-label", `${done} of ${visible.length} tasks done`);
    $("agent-filter-status").textContent = `${visible.length} owner tasks · ${S.view === "dag" ? "Graph shows all project owners" : "Kanban shows selected owner"}. Playback remains project-wide.`;
  };
  const applyBoardOwner = (key) => {
    S.laneSelection = null;
    S.agentFilter = key; S.selectedEdge = "";
    const matching = items().filter((item) => !key || taskAgentKey(item.task) === key);
    if (!matching.some((item) => refKey(item.ref) === S.selected)) S.selected = matching[0] ? refKey(matching[0].ref) : "";
    S.boardKey = "";
    if (S.pick) { S.hover = null; renderBoard(true); }
    render(); if (S.pick) syncPick(); centerAgentLane(); captureProjectNavigation();
  };
  const setAgentFilter = (key) => {
    if (S.busy || S.uncertain || S.drag || document.querySelector("dialog[open]")) return;
    if (!agentFilterChoices().some((choice) => choice.key === key)) return;
    chooseAgentOwner(key);
  };
  const cycleAgentFilter = (direction) => {
    const choices = agentFilterChoices(), index = choices.findIndex((choice) => choice.key === (S.agentFilter || ""));
    if (!choices.length) return;
    setAgentFilter(choices[index < 0 ? direction < 0 ? choices.length - 1 : 0 : (index + direction + choices.length) % choices.length].key);
  };
  const centerAgentLane = () => {
    const g = S.geometry, board = $("board");
    if (!g) return;
    const point = g.positions.get(S.selected);
    if (point) {
      if (S.view !== "dag" || g.horizontal) board.scrollLeft = Math.max(0, (point.x + point.width / 2) * S.zoom - board.clientWidth / 2);
      if (S.view !== "dag" || !g.horizontal) board.scrollTop = Math.max(0, (point.y + point.height / 2) * S.zoom - board.clientHeight / 2);
    }
    if (S.view !== "dag") return;
    const lane = g.agentLanes?.find((entry) => entry.key === S.agentFilter) || (!S.agentFilter && !S.selected ? g.agentLanes?.[0] : null);
    if (g.horizontal) {
      const center = lane ? lane.start + lane.thickness / 2 : point ? point.y + point.height / 2 : null;
      if (center !== null) board.scrollTop = Math.max(0, center * S.zoom - board.clientHeight / 2);
    } else {
      const center = lane ? lane.start + lane.thickness / 2 : point ? point.x + point.width / 2 : null;
      if (center !== null) board.scrollLeft = Math.max(0, center * S.zoom - board.clientWidth / 2);
    }
    positionAgentLabels();
  };
  const revealTaskResult = (id) => {
    const task = S.tasks.find((entry) => entry.id === id);
    if (!task) return false;
    S.agentFilter = taskAgentKey(task); S.selected = `task:${id}`; S.selectedEdge = ""; S.boardKey = "";
    captureProjectNavigation(); return true;
  };
  const followBoardRef = (ref) => {
    const item = items().find((entry) => sameRef(entry.ref, ref)); if (!item) return;
    selectCard(item);
    centerAgentLane(); captureProjectNavigation();
    [...$("board").querySelectorAll(".node-card")].find((card) => card.dataset.ref === refKey(ref))?.focus({ preventScroll: true });
  };
  const agentLaneColor = (id) => {
    if (id === null) return "#c6c3cf";
    let hash = 2166136261;
    for (const byte of new TextEncoder().encode(id)) hash = Math.imul(hash ^ byte, 16777619) >>> 0;
    return ["#89b4fa", "#a6e3a1", "#fab387", "#cba6f7", "#94e2d5", "#f5c2e7", "#f9e2af", "#74c7ec"][hash % 8];
  };
  const agentBotIcon = () => {
    const icon = svgEl("svg", { viewBox: "0 0 24 24", class: "outline-icon agent-bot", "aria-hidden": "true" });
    icon.append(svgEl("path", { d: "M12 8V4H8M2 12h2m16 0h2M9 13v2m6-2v2" }), svgEl("rect", { x: 4, y: 8, width: 16, height: 12, rx: 2 }));
    return icon;
  };
  const menuActionIcon = (action) => {
    if (action === null) return el("span");
    if (action === "agents") return agentBotIcon();
    if (action === "load") return $("project-load").querySelector("svg").cloneNode(true);
    // The text-only web actions use the same established artwork as the native toolbar.
    const paths = {
      new: "M12 3.84v16.32M3.84 12h16.32",
      edit: "m3.84 20.16 1.68-6L16.32 3.36l4.32 4.32-10.8 10.8-6 1.68M13.92 5.76l4.32 4.32M5.52 14.16l4.32 4.32",
      goals: "M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0z M18 12a6 6 0 1 1-12 0 6 6 0 1 1 12 0z M14 12a2 2 0 1 1-4 0 2 2 0 1 1 4 0z",
      connect: "M2.88 13.2v5.52l5.52 2.4 5.52-5.52v-5.52M10.08 13.92V8.4l5.52-5.52 5.52 2.4v5.52l-5.52 5.52M2.88 13.2l5.52-5.52M8.4 15.6l7.2-7.2",
      orchestrate: "m2.88 18.72 12-12 2.88 2.88-12 12-2.88-2.88M12.24 9.36l2.88 2.88M6.48 2.16v7.2M2.88 5.76h7.2M19.44 14.64v6.24M16.32 17.76h6.24",
      decisions: "M12 3.36V14.4M12 18.72v1.44",
      person: "M8 20H4v-3a5 5 0 0 1 10 0M9 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8M15 17l3 3 5-6",
      message: "M4 4h16v12H9l-5 4V4M8 8h8M8 12h5",
      document: "M5 2h9l5 5v15H5z M14 2v6h5 M8 13h8 M8 17h6",
      duplicate: "M5 17H3V3h12v2 M7 7h13v15H7z M10 12h7 M10 17h5",
      hidden: "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0z M6 18 18 6",
      layers: "M2 7l10-5 10 5-10 5z M2 12l10 5 10-5 M2 17l10 5 10-5",
      cube: "M2 7l10-5 10 5v11l-10 5-10-5z M2 7l10 5 10-5 M12 12v11",
      calendar: "M2 5h20v17H2z M7 2v6 M17 2v6 M9 12h6 M12 12v4",
      fastForward: "M2 4l10 8-10 8z M13 4l10 8-10 8z",
      database: "M2 5a10 4 0 1 0 20 0 10 4 0 1 0-20 0 M2 5v14a10 4 0 0 0 20 0V5 M2 12a10 4 0 0 0 20 0",
      chevronLeft: "m15 6-6 6 6 6",
      refresh: "M20 8a8 8 0 0 0-14-2L3 9m0-6v6h6M4 16a8 8 0 0 0 14 2l3-3m0 6v-6h-6",
      empty: "M3 3h18v18H3z",
    };
    const icon = svgEl("svg", { viewBox: "0 0 24 24", class: "outline-icon", "aria-hidden": "true" });
    icon.append(svgEl("path", { d: paths[action] }));
    return icon;
  };
  const setMenuTitle = (target, action, ...content) => {
    const heading = typeof target === "string" ? $(target) : target;
    const label = el("span", undefined, "menu-title-text");
    // Strings are application labels. DOM nodes carry literal content such as a project name.
    label.append(...content.map((part) => typeof part === "string" ? document.createTextNode(
      part.replace(/[A-Za-z]+/g, word => word[0].toUpperCase() + word.slice(1).toLowerCase())
    ) : part));
    heading.classList.add("menu-title");
    heading.dataset.menuTitleIcon = action || "";
    const icon = menuActionIcon(action);
    icon.classList.add("menu-title-icon");
    icon.setAttribute("aria-hidden", "true");
    heading.replaceChildren(icon, label);
  };
  for (const [heading, action] of [
    [$("project-switcher-heading"), null],
    [$("intervention-heading"), "decisions"],
    [$("project-load-heading"), "load"],
    [$("workspace-rename-heading"), "edit"],
    [$("workspace-goals-heading"), "goals"],
    [$("owner-delete-heading"), null],
    [$("roster-heading"), "agents"],
    [$("context-heading"), "layers"],
    [$("context-public-heading"), null],
    [$("task-heading"), "new"],
    [$("connection-heading"), "connect"],
  ]) {
    heading.parentElement.classList.add("menu-header");
    setMenuTitle(heading, action, heading.textContent);
  }
  agentsAction.prepend(agentBotIcon());
  // Order edges retain recorded provenance even when a card has no current owner.
  const graphOwnersFor = (layout) => {
    const panes = new Map(), keys = new Map();
    const lanes = new Map(projectBoardAgents(panes).map((agent) => [agent.key, { ...agent, items: [] }]));
    for (const item of layout) {
      const task = item.task, lane = taskAgentLane(task, lanes, panes), key = lane?.key || "unassigned";
      if (!lanes.has(key)) lanes.set(key, { id: null, key, name: "Unassigned", model: "", items: [] });
      keys.set(task, key);
      lanes.get(key).items.push(item);
    }
    if (!S.laneOrder.length) return { lanes, keys };
    const ordered = new Map();
    for (const key of S.laneOrder) if (lanes.has(key)) ordered.set(key, lanes.get(key));
    for (const [key, lane] of lanes) if (!ordered.has(key)) ordered.set(key, lane);
    return { lanes: ordered, keys };
  };
  const laneInteractionBlocked = () => S.view !== "dag" || !S.projectLoaded || !S.selectedProjectId
    || isProvisionalProject(S.selectedProjectId) || S.projectOpen || S.busy || S.uncertain || S.pick || S.inspectorResize || multilineDrag || document.querySelector("dialog[open]");
  const sameLaneSelection = (selection, lane) => lane && selection.projectId === S.selectedProjectId && selection.epoch === S.projectEpoch
    && selection.key === lane.key && selection.nativeIdentity === lane.nativeIdentity;
  const currentGraphLanes = () => graphOwnersFor([...items(), ...visibleAfkGhosts()]).lanes;
  const selectLaneHeader = (lane) => {
    if (laneInteractionBlocked() || S.drag || lane.heading.hidden || !$("board").contains(lane.heading)) return false;
    const selection = { projectId: lane.projectId, epoch: lane.epoch, key: lane.key, nativeIdentity: lane.nativeIdentity };
    if (!sameLaneSelection(selection, currentGraphLanes().get(lane.key))) return false;
    clearSelection(); S.laneSelection = selection;
    $("board").focus({ preventScroll: true }); render();
    message(lane.key === "unassigned" ? "Unassigned selected. Drag its header to swap lanes; it has no agent to delete." : `${agentDisplayLabel(lane.name, lane.model)} selected. Drag its header to swap lanes; Delete removes this agent, not its task history.`);
    return true;
  };
  const modifiedGesture = (event) => event.altKey || event.ctrlKey || event.metaKey || event.shiftKey;
  const beginLaneDrag = (event, lane) => {
    event.stopPropagation();
    if (event.button !== 0 || event.buttons !== 1 || !event.isPrimary || modifiedGesture(event)) return;
    event.preventDefault();
    const rect = lane.heading.getBoundingClientRect();
    if (!selectLaneHeader(lane)) return;
    // Selection may rebuild the canvas; capture on its stable viewport. All
    // ghost dimensions and offsets are CSS screen pixels, independent of zoom.
    const source = S.geometry.agentLanes.find((entry) => entry.key === lane.key);
    S.drag = { lane: source, card: source.heading, projectId: S.selectedProjectId, projectEpoch: S.projectEpoch, view: S.view, direction: S.graphDirection,
      pointerId: event.pointerId, startX: event.clientX, startY: event.clientY, grabX: event.clientX - rect.left, grabY: event.clientY - rect.top, width: rect.width, height: rect.height };
    $("board").setPointerCapture(event.pointerId); controls();
  };
  const laneGestureCurrent = (drag) => !laneInteractionBlocked() && drag.direction === S.graphDirection
    && S.laneSelection && sameLaneSelection(S.laneSelection, drag.lane) && $("board").contains(drag.card);
  const moveLaneDrag = (event, drag) => {
    if (!laneGestureCurrent(drag) || !event.isPrimary || event.buttons !== 1 || modifiedGesture(event)) { cancelTaskDrag(); return; }
    if (!drag.active && Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY) < 6) return;
    event.preventDefault();
    if (!drag.active) {
      drag.active = true;
      const ghost = el("div", undefined, "lane-drag-ghost");
      ghost.inert = true; ghost.setAttribute("aria-hidden", "true");
      ghost.classList.toggle("horizontal-graph", S.geometry.horizontal);
      ghost.style.setProperty("--agent-accent", drag.lane.color);
      const copy = drag.card.cloneNode(true);
      copy.hidden = false;
      copy.tabIndex = -1;
      Object.assign(copy.style, { left: "0", top: "0", transform: "none", width: `${drag.width}px`, height: `${drag.height}px` });
      ghost.append(copy); document.body.append(ghost);
      drag.ghost = ghost; drag.card.classList.add("drag-source");
    }
    drag.ghost.style.transform = `translate3d(${event.clientX - drag.grabX}px, ${event.clientY - drag.grabY}px, 0)`;
  };
  // The painted exterior bands extend to the viewport edges. Account for
  // scroll and zoom, excluding the scrollbar and board-external overlays.
  const graphLaneAt = (event, hit = document.elementFromPoint(event.clientX, event.clientY)) => {
    const g = S.geometry, board = $("board");
    if (!g?.agentLanes?.length || !board.contains(hit)) return null;
    const rect = board.getBoundingClientRect(), x = event.clientX - rect.left - board.clientLeft, y = event.clientY - rect.top - board.clientTop;
    if (!(x >= 0 && x < board.clientWidth && y >= 0 && y < board.clientHeight)) return null;
    const cross = (g.horizontal ? y + board.scrollTop : x + board.scrollLeft) / S.zoom;
    return g.agentLanes.findLast((lane, index) => !index || cross >= lane.start);
  };
  const finishLaneDrag = (event, drag) => {
    const valid = laneGestureCurrent(drag) && event.isPrimary && event.button === 0 && !event.buttons && !modifiedGesture(event);
    const lanes = S.geometry?.agentLanes;
    const moved = drag.active || Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY) >= 6;
    const destination = valid && moved && graphLaneAt(event);
    if (destination && destination !== drag.lane) {
      const current = [...currentGraphLanes().values()];
      if (current.length === lanes.length && lanes.every((lane, index) => lane.key === current[index].key && lane.nativeIdentity === current[index].nativeIdentity)) {
        const source = lanes.indexOf(drag.lane), target = lanes.indexOf(destination), order = lanes.map((lane) => lane.key);
        [order[source], order[target]] = [order[target], order[source]];
        S.laneOrder = order; captureProjectNavigation();
      }
    }
    cancelTaskDrag(Boolean(valid)); renderBoard();
  };
  const deleteLaneHeader = async (event) => {
    const selection = S.laneSelection;
    if (!selection || event.key !== "Delete" || event.defaultPrevented || event.isComposing || event.repeat || modifiedGesture(event)
      || document.activeElement !== $("board") || event.target !== $("board") || laneInteractionBlocked() || S.drag || S.selected || S.selectedEdge) return;
    event.preventDefault();
    if (selection.key === "unassigned") return;
    const lane = currentGraphLanes().get(selection.key);
    if (!sameLaneSelection(selection, lane)) { S.laneSelection = null; renderBoard(); return; }
    try {
      if (lane.key.startsWith("native:")) selectNativeRoster(lane.id);
      else editRoster(lane.id);
      await deleteRoster();
    } catch (error) {
      if (selection.projectId === S.selectedProjectId && selection.epoch === S.projectEpoch) message(error.message, true);
    }
  };
  // Each owner has its own ordered DAG. Thickness follows that DAG's actual
  // checklist/loop bounds, never the largest sibling or global queue length.
  const arrangeAgentLanes = (canvas, owners, positions, ghostPositions, todoGroups, horizontal, width, height) => {
    const { lanes } = owners;
    if (!lanes.size) return { width, height, panels: [], lanes: [] };
    // Exterior runway permits centering the first lane even at minimum zoom.
    let cross = (horizontal ? $("board").clientHeight || 600 : $("board").clientWidth || 800) / .75, progression = horizontal ? 720 : 440;
    for (const lane of lanes.values()) {
      const points = lane.items.map((item) => item.ref ? positions.get(refKey(item.ref)) : ghostPositions.get(item.key));
      // Align card entry/exit centers, not their top edges: loop metadata and
      // wrapped observed prompts change height without changing the flow axis.
      if (horizontal && points.length) {
        const center = Math.max(...points.map((p) => p.y + p.height / 2));
        for (const [index, p] of points.entries()) {
          const shift = center - (p.y + p.height / 2);
          p.y += shift; p.continuationY += shift;
          if (p.checklist) p.checklist.y += shift;
          if (p.loop) { p.loop.y += shift; p.loop.continuationY += shift; }
          const group = lane.items[index].ref && todoGroups.get(refKey(lane.items[index].ref));
          if (group) group.style.top = `${parseFloat(group.style.top) + shift}px`;
        }
      }
      const left = horizontal ? 40 : Math.min(160, ...points.map((p) => p.x + p.width / 2 - (p.checklist?.width || p.width) / 2 - (p.checklist ? 24 : 0)));
      const right = horizontal ? Math.max(96, ...points.map((p) => p.continuationY)) : Math.max(496, ...points.map(graphTaskRight));
      lane.start = cross; lane.thickness = Math.max(horizontal ? 184 : 464, right - left + 80);
      lane.color = /^#[0-9a-f]{6}$/i.test(lane.color || "") ? lane.color : agentLaneColor(lane.id);
      const dx = horizontal ? 256 : cross + 40 - left, dy = horizontal ? cross + 40 - left : 80;
      for (const [index, item] of lane.items.entries()) {
        const p = points[index]; p.x += dx; p.y += dy; p.continuationY += dy;
        p.laneKey = lane.key; p.laneIndex = index;
        p.laneName = agentDisplayLabel(lane.name, lane.model); p.laneColor = lane.color;
        if (p.checklist) p.checklist.y += dy;
        if (p.loop) { p.loop.y += dy; p.loop.continuationY += dy; }
        const group = item.ref && todoGroups.get(refKey(item.ref));
        if (group) { group.style.left = `${parseFloat(group.style.left) + dx}px`; group.style.top = `${parseFloat(group.style.top) + dy}px`; }
        progression = Math.max(progression, (horizontal ? graphTaskRight(p) : p.continuationY) + 96);
      }
      const first = points[0];
      lane.labelCenter = !horizontal && first ? first.x + first.width / 2 : cross + lane.thickness / 2;
      const panel = el("section", undefined, "agent-lane"), heading = el("button", undefined, "agent-lane-heading"), label = el("span", undefined, "agent-lane-label"), text = el("span", undefined, "agent-lane-name"), modelLabel = el("small", lane.model);
      text.append(el("span", agentDisplayLabel(lane.name, lane.model)), modelLabel);
      label.append(agentBotIcon(), text); heading.append(label); heading.hidden = true;
      heading.type = "button";
      lane.projectId = S.selectedProjectId; lane.epoch = S.projectEpoch;
      heading.setAttribute("aria-pressed", String(lane.key === S.laneSelection?.key));
      heading.addEventListener("pointerdown", (event) => beginLaneDrag(event, lane));
      heading.addEventListener("click", (event) => {
        event.stopPropagation();
        if (!event.detail && !modifiedGesture(event)) selectLaneHeader(lane);
      });
      heading.addEventListener("dblclick", (event) => event.stopPropagation());
      heading.addEventListener("contextmenu", (event) => openLaneMenu(event, lane));
      panel.dataset.agentId = lane.id ?? ""; panel.dataset.agentKey = lane.key;
      panel.setAttribute("aria-label", `${agentDisplayLabel(lane.name, lane.model)} · ${lane.model} · ${lane.id || "unassigned"}${lane.permission ? ` · ${lane.permission}` : ""}`);
      heading.setAttribute("aria-label", panel.getAttribute("aria-label"));
      setTooltip(heading, panel.getAttribute("aria-label"));
      panel.style.setProperty("--agent-accent", lane.color);
      panel.append(heading); canvas.prepend(panel); lane.panel = panel; lane.heading = heading; lane.label = label; lane.modelLabel = modelLabel;
      cross += lane.thickness;
    }
    for (const lane of lanes.values()) {
      Object.assign(lane.panel.style, { left: `${horizontal ? 0 : lane.start}px`, top: `${horizontal ? lane.start : 0}px`, width: `${horizontal ? progression : lane.thickness}px`, height: `${horizontal ? lane.thickness : progression}px` });
    }
    return { width: horizontal ? progression : cross, height: horizontal ? cross : progression, panels: [...lanes.values()].map((lane) => lane.panel), lanes: [...lanes.values()] };
  };
  const positionAgentLabels = () => {
    const g = S.geometry, board = $("board");
    if (g?.view !== "dag" || !g.agentLanes?.length) { board.style.setProperty("--lane-bands", "linear-gradient(transparent, transparent)"); return; }
    const lanes = g.agentLanes, zoom = S.zoom;
    // Lane fills change only with layout/zoom, not when their viewport headers move.
    if (g.laneBandZoom !== zoom) {
      const stops = [];
      for (let index = 0; index < lanes.length; index++) {
        const lane = lanes[index], color = `${lane.color}12`, start = index ? lane.start * zoom : 0;
        if (index) stops.push(`color-mix(in srgb, ${lane.color} 24%, #131217) ${start}px`, `color-mix(in srgb, ${lane.color} 24%, #131217) ${start + 1}px`);
        stops.push(`${color} ${start + (index ? 1 : 0)}px`, `${color} ${index === lanes.length - 1 ? "100%" : `${lanes[index + 1].start * zoom}px`}`);
      }
      board.style.setProperty("--lane-bands", `linear-gradient(to ${g.horizontal ? "bottom" : "right"}, ${stops.join(", ")})`);
      g.laneBandZoom = zoom;
    }
    const scroll = g.horizontal ? board.scrollTop : board.scrollLeft;
    const extent = g.horizontal ? board.clientHeight : board.clientWidth;
    const progression = g.horizontal ? board.scrollLeft : board.scrollTop;
    // Find the first intersecting lane without scanning the offscreen DAG. Only
    // the exterior lanes extend outward; every interior edge is shared exactly.
    let first = 0, last = lanes.length - 1;
    while (first < last) {
      const middle = (first + last) >>> 1;
      if (lanes[middle + 1].start * zoom <= scroll) first = middle + 1;
      else last = middle;
    }
    let end = first;
    for (; end < lanes.length; end++) {
      const lane = lanes[end];
      const start = end ? Math.max(0, lane.start * zoom - scroll) : 0;
      const finish = end === lanes.length - 1 ? extent : Math.min(extent, lanes[end + 1].start * zoom - scroll);
      if (start >= extent) break;
      const band = finish - start, heading = lane.heading, center = g.horizontal ? band / 2 : lane.labelCenter * zoom - scroll - start;
      heading.hidden = false;
      heading.style.transform = `scale(${1 / zoom})`;
      // Measure both forms once per layout at the normal text and icon sizes.
      if (lane.labelWidth === undefined) {
        lane.labelWidth = lane.label.scrollWidth;
        lane.modelLabel.hidden = true;
        lane.compactLabelWidth = lane.label.scrollWidth;
      }
      const fullWidth = lane.labelWidth;
      const compact = center - fullWidth / 2 < 4 || center + fullWidth / 2 > band - 4;
      lane.modelLabel.hidden = compact;
      const compactWidth = lane.compactLabelWidth;
      // Side captions stay centered even in narrow, partially visible lanes.
      const captionCenter = g.horizontal || !compact ? center : compactWidth + 8 > band
        ? 4 + compactWidth / 2
        : Math.max(4 + compactWidth / 2, Math.min(band - 4 - compactWidth / 2, center));
      if (g.horizontal) {
        heading.style.left = `${progression / zoom}px`;
        heading.style.top = `${(scroll + start) / zoom - lane.start}px`;
        heading.style.height = `${finish - start}px`;
        lane.label.style.top = `${captionCenter}px`;
      } else {
        heading.style.left = `${(scroll + start) / zoom - lane.start}px`;
        heading.style.top = `${progression / zoom}px`;
        heading.style.width = `${finish - start}px`;
        lane.label.style.left = `${captionCenter}px`;
      }
    }
    for (let index = g.visibleLaneStart ?? 0; index < (g.visibleLaneEnd ?? 0); index++) {
      if (index < first || index >= end) lanes[index].heading.hidden = true;
    }
    g.visibleLaneStart = first; g.visibleLaneEnd = end;
    // Headers are clipped overlay chrome, never obstacles in canonical routes.
  };
  const extendGraphWorkspace = (anchor = null) => {
    const g = S.geometry, board = $("board");
    if (g?.view !== "dag" || S.pick) return;
    if (S.drag) { positionAgentLabels(); return; }
    const width = Math.max(g.width, ((anchor?.left ?? board.scrollLeft) + (board.clientWidth || 800) * 2) / S.zoom);
    const height = Math.max(g.height, ((anchor?.top ?? board.scrollTop) + (board.clientHeight || 600) * 2) / S.zoom);
    if (width !== g.width || height !== g.height) {
      g.width = width; g.height = height;
      g.canvas.style.width = `${width}px`; g.canvas.style.height = `${height}px`;
      g.canvas.parentElement.style.width = `${width * S.zoom}px`; g.canvas.parentElement.style.height = `${height * S.zoom}px`;
      g.svg.setAttribute("width", width); g.svg.setAttribute("height", height);
      for (const lane of g.agentLanes || []) lane.panel.style[g.horizontal ? "width" : "height"] = `${g.horizontal ? width : height}px`;
    }
    positionAgentLabels();
  };
  const cleanupDisabled = (button) => !S.selectedProjectId || isProvisionalProject(S.selectedProjectId) || !S.projectLoaded
    || button.dataset.projectId !== S.selectedProjectId || button.dataset.projectEpoch !== String(S.projectEpoch)
    || button.dataset.view !== S.view || Boolean(S.busy || S.uncertain || S.pick || S.drag);
  const cleanCompleted = async (button) => {
    if (cleanupDisabled(button)) return;
    const { projectId, projectEpoch } = button.dataset;
    try {
      await mutate("/api/tasks/completed", "DELETE", undefined, (receipt) => {
        if (!Array.isArray(receipt?.deleted_ids) || !receipt.deleted_ids.every((id) => typeof id === "string")) throw new Error("Invalid Clean-up receipt");
        const removed = new Set(receipt.deleted_ids);
        if (removed.size) {
          if (S.selected.startsWith("task:") && removed.has(S.selected.slice(5))) clearSelection();
          S.tasks = S.tasks.filter((task) => !removed.has(task.id));
        }
      });
    } catch (error) {
      if (S.selectedProjectId === projectId && String(S.projectEpoch) === projectEpoch && !S.uncertain) message(`Clean-up failed: ${error.message}`, true);
    }
  };
  const cleanupButton = (view) => {
    const graph = view === "dag";
    const button = el("button", undefined, `${graph ? "header-group" : "standard-toolbar-button"} cleanup-control`);
    button.id = view === "dag" ? "graph-cleanup" : "done-cleanup";
    button.type = "button";
    Object.assign(button.dataset, { view, projectId: S.selectedProjectId, projectEpoch: String(S.projectEpoch) });
    button.setAttribute("aria-label", "Clean-up all Done tasks in this project (Shift+U)");
    button.setAttribute("aria-keyshortcuts", "Shift+U");
    setTooltip(button, "Shift+U Clean-up: delete all Done tasks in the active project, across owners. Herdr history is unchanged.");
    const content = graph ? el("span", undefined, "header-value") : button;
    const broom = svgEl("svg", { class: "outline-icon control-icon", viewBox: "0 0 24 24", "aria-hidden": "true" });
    broom.append(svgEl("path", { d: "M12.5 10.8 21 2M9 9l7 5.5-5.5 8L2 16zM7 11l7 5.5m-6-2-3 3.5m6-1.5-3 3.5" }));
    content.append(broom, el("span", "Clean-up", "control-label"));
    if (graph) button.append(content);
    button.disabled = cleanupDisabled(button);
    button.addEventListener("click", () => cleanCompleted(button));
    return button;
  };
  const renderBoard = (ownerNavigation = false) => {
    if (S.view === "dag") S.zoom = Math.max(.5, S.zoom);
    reconcileBoardSelection(); renderAgentFilter();
    const graph = S.view === "dag", horizontal = graphHorizontal();
    $("board").closest(".board-panel").classList.toggle("graph-view", graph);
    $("graph-navigation").hidden = !graph;
    $("graph-direction").hidden = !graph;
    const navigation = $("graph-navigation"), broom = navigation.querySelector(".cleanup-control");
    if (broom && (!graph || broom.dataset.projectId !== S.selectedProjectId || broom.dataset.projectEpoch !== String(S.projectEpoch))) broom.remove();
    if (graph && !broom?.parentElement) navigation.append(cleanupButton("dag"));
    syncGraphZoom();
    const nativeState = todoState(), nativeStatus = $("board-native-status");
    nativeStatus.hidden = !S.selectedProjectId;
    nativeStatus.textContent = nativeState?.listError || (nativeState?.listReadAt ? `Native lists checked at ${new Date(nativeState.listReadAt).toLocaleTimeString()}${todoListFreshRead(nativeState) ? "" : " · out of date; refresh to check for changes"}. Preview, pending and historical work are labeled separately.` : "Waiting for native lists. Plan previews don’t confirm that work has run.");
    nativeStatus.classList.toggle("warning", Boolean(nativeState && !todoListFreshRead(nativeState)));
    if (S.drag && (S.view !== S.drag.view || S.selectedProjectId !== S.drag.projectId || S.projectEpoch !== S.drag.projectEpoch)) cancelTaskDrag();
    const canonical = items(), indices = new Map(canonical.map((item, index) => [refKey(item.ref), index]));
    const displayOrdinals = taskDisplayOrdinals();
    const allGhosts = visibleAfkGhosts(), canonicalLayout = canonical.slice();
    const ownerVisible = (item) => graph || taskAgentKey(item.task) === S.agentFilter;
    const list = canonical.filter(ownerVisible), ghosts = allGhosts.filter(ownerVisible);
    const visible = new Set(list.map((item) => refKey(item.ref)));
    // Deletions record their index at removal time. Undo them newest-first only
    // for visual slots; ghosts never enter task state, dependency edges or selection.
    for (const ghost of allGhosts.toReversed()) canonicalLayout.splice(Math.min(ghost.position, canonicalLayout.length), 0, ghost);
    const layout = canonicalLayout.filter(ownerVisible);
    const graphOwners = graph ? graphOwnersFor(layout) : null;
    const selection = S.laneSelection;
    if (selection && (S.selected || S.selectedEdge || S.pick || !sameLaneSelection(selection, graphOwners?.lanes.get(selection.key)))) S.laneSelection = null;
    if (S.drag?.lane && (!S.laneSelection || S.drag.direction !== S.graphDirection || laneInteractionBlocked())) cancelTaskDrag();
    const edges = boardEdges(graphOwners).filter((edge) => visible.has(refKey(edge.source)) && visible.has(refKey(edge.target)));
    const owners = new Set(canonical.map((item) => refKey(item.ref)));
    for (const owner of S.checklistDisplay.keys()) if (!owners.has(owner)) S.checklistDisplay.delete(owner);
    const projections = new Map(list.map((item) => {
      const projection = taskBoardProjection(item), display = checklistDisplay(item, projection);
      if (projection) {
        projection.expandable = hasChecklistPhases(projection);
        projection.expanded = projection.expandable && display.expanded;
      }
      return [refKey(item.ref), projection];
    }));
    // The exact render inputs, not counts or a hash, own retained geometry.
    // Navigation identity also prevents reuse across otherwise identical projects.
    const key = JSON.stringify([S.selectedProjectId, S.projectEpoch, S.view, S.graphDirection, graph && S.laneOrder, S.laneSelection?.key, S.agentFilter, S.managedAgents, projectBinding(), projectLiveAgents(), canonical, layout, ghosts, edges, [...projections], S.selected, S.selectedEdge, innerHeight, $("board").clientWidth, $("board").clientHeight], function (key, value) {
      // These samples paint only the inspector. Keep the mounted board and
      // focus during clock-only polls; loop_progress.elapsed_ms paints a card.
      return key === "iteration_elapsed_ms" || (key === "elapsed_ms" && this.task_kind) ? undefined : value;
    });
    const g = S.geometry, mounted = g?.canvas.parentElement?.parentElement === $("board");
    const retained = mounted && g.contentKey === key && S.boardKey === key;
    if (retained || (S.pick && mounted && !ownerNavigation)) {
      // Zoom is tracked on the actual canvas, separate from content identity.
      // Picking keeps its frozen scene without claiming newer data was rendered.
      if (g.zoom !== S.zoom) zoomBoardGeometry();
      return;
    }
    if ((S.pick && !ownerNavigation) || S.drag) return; S.boardKey = key;
    checklistResizeObserver.disconnect();
    const focused = document.activeElement, focus = focused?.closest(".node-card")?.dataset.ref, childFocus = focused?.closest(".todo-graph-item"), edgeFocus = focused?.closest(".edge-chip")?.dataset.edgeId;
    const laneFocus = focused?.closest(".agent-lane-heading")?.parentElement.dataset.agentKey;
    const portalFocus = focused?.closest(".portal")?.dataset;
    const focusedChild = childFocus && [childFocus.dataset.ownerRef, childFocus.dataset.todoItem];
    const focusedCondition = focused?.closest(".loop-condition")?.dataset.ownerRef;
    const focusedDisclosure = focused?.closest(".checklist-disclosure")?.dataset.ownerRef;
    const focusedBranch = focused?.closest(".loop-branch-label");
    const branchFocus = focusedBranch && [focusedBranch.dataset.ownerRef, focusedBranch.dataset.branch];
    const focusedPhase = focused?.closest(".todo-graph-phase-title");
    const phaseFocus = focusedPhase && [focusedPhase.closest(".todo-graph-group").dataset.ownerRef, [...focusedPhase.closest(".todo-graph-group").querySelectorAll(".todo-graph-phase-title")].indexOf(focusedPhase)];
    const checklistScroll = [...$("board").querySelectorAll(".todo-graph-group, .todo-graph-item, .todo-graph-phase-title")].map((node) => ({
      owner: node.closest(".todo-graph-group")?.dataset.ownerRef, item: node.dataset.todoItem,
      phase: node.matches(".todo-graph-phase-title") ? [...node.closest(".todo-graph-group").querySelectorAll(".todo-graph-phase-title")].indexOf(node) : null,
      left: node.scrollLeft, top: node.scrollTop,
    })).filter((entry) => entry.left || entry.top);
    const scroll = { left: $("board").scrollLeft, top: $("board").scrollTop };
    const canvas = el("div", undefined, "graph-canvas"); const wrap = el("div", undefined, "canvas-wrap"); const svg = svgEl("svg", { "aria-hidden": "true" }); canvas.append(svg);
    canvas.classList.toggle("dag", S.view === "dag");
    canvas.classList.toggle("ordinary-graph", graph);
    canvas.classList.toggle("horizontal-graph", horizontal);
    const positions = new Map(), ghostPositions = new Map(), todoGroups = new Map();
    const place = (item, position) => {
      if (!item.ref) { ghostPositions.set(item.key, position); return; }
      const key = refKey(item.ref);
      if (graph) position.taskLabel = `#${displayOrdinals.get(item.id)} ${item.title}`;
      positions.set(key, position);
    };
    const rowHeight = graph ? 104 : 235; const columnWidth = 450, graphCardWidth = graph ? 336 : 272; let cardInset = graph ? 160 : 100, width, height;
    if (S.view === "kanban") {
      const degree = new Map();
      for (const edge of edges) for (const ref of [edge.source, edge.target]) {
        const key = refKey(ref); degree.set(key, (degree.get(key) || 0) + 1);
      }
      const maxDegree = Math.min(MAX_CONNECTIONS_PER_SIDE, Math.max(1, ...degree.values()));
      const columns = [["To do", ["todo"]], ["Doing", ["doing"]], ["Done", ["done"]]];
      const groups = columns.map(([, states]) => layout.filter((i) => states.includes(i.status))), top = 75 + maxDegree * 14;
      wrap.append(canvas); $("board").replaceChildren(wrap);
      width = columns.length * columnWidth + 20; height = top + rowHeight;
      columns.forEach(([name, states], col) => {
        const panel = el("section", undefined, "kanban-column");
        panel.dataset.status = states[0];
        panel.style.left = `${10 + col * columnWidth}px`; panel.style.width = `${columnWidth - 20}px`;
        panel.append(el("h3", `${name} · ${groups[col].filter((item) => item.ref).length}`)); canvas.prepend(panel);
        if (states[0] === "done") panel.append(cleanupButton("kanban"));
        let y = top;
        groups[col].forEach((item, row) => {
          const p = { x: cardInset + col * columnWidth, y, width: 230, height: (loopCardProgress(item) ? 172 : 124) + (item.task?.blocked_by?.length ? 24 : 0) + (item.task && !isNativeTask(item.task) ? 24 : 0), col, row, left: 10 + col * columnWidth, right: (col + 1) * columnWidth - 10 };
          place(item, p); y += p.height;
          const projection = item.ref && projections.get(refKey(item.ref));
          if (projection?.expanded) {
            const group = todoGraphGroup(item, projection); group.classList.add("kanban-todos");
            group.style.left = `${p.x}px`; group.style.top = `${y + 4}px`;
            canvas.append(group); todoGroups.set(refKey(item.ref), group);
            y += group.offsetHeight + 8;
          }
          y = Math.max(y + 48, p.y + rowHeight);
        });
        height = Math.max(height, y + 15);
      });
    } else {
      // Measure ordinary document flow for every phase; no item count or title
      // length is discarded to make the scene fit the viewport.
      wrap.append(canvas); $("board").replaceChildren(wrap);
      let y = 40, x = cardInset, bottom = 40;
      const ownerProgress = new Map();
      const ports = new Map();
      for (const edge of edges) if (!edge.normal) for (const ref of [edge.source, edge.target]) ports.set(refKey(ref), (ports.get(refKey(ref)) || 0) + 1);
      layout.forEach((item, row) => {
        const lane = graphOwners?.keys.get(item.task);
        const progress = ownerProgress.get(lane); x = progress?.x ?? cardInset; y = progress?.y ?? 40;
        const p = { x: horizontal ? x : cardInset, y: horizontal ? 40 : y, width: graphCardWidth, height: Math.max(56, ((item.ref && ports.get(refKey(item.ref))) || 0) * 8 + 24), col: horizontal ? row : 0, row: horizontal ? 0 : row };
        if (isSteeringTask(item.task)) p.height = Math.max(p.height, measureSteeringCard(canvas, item, displayOrdinals.get(item.id), p.width));
        if (loopCardProgress(item)) p.height += 48;
        if (item.task?.blocked_by?.length) p.height += 24;
        if (item.task && !isNativeTask(item.task)) p.height += 24;
        place(item, p);
        const projection = item.ref && projections.get(refKey(item.ref));
        if (projection?.children) p.height += 24;
        let group;
        if (projection?.expanded) {
          group = todoGraphGroup(item, projection);
          group.style.width = `${p.width + 34}px`;
          canvas.append(group); todoGroups.set(refKey(item.ref), group);
        }
        layoutGraphTask(p, group ? { width: group.offsetWidth, height: group.offsetHeight } : null, item.ref && item.kind === "agentic_loop");
        if (group) {
          group.style.left = `${p.x + p.width / 2 - p.checklist.width / 2}px`;
          group.style.top = `${p.checklist.y}px`;
        }
        bottom = Math.max(bottom, p.continuationY);
        if (horizontal) {
          x = graphTaskRight(p) + 128;
        } else y = p.continuationY + 48;
        ownerProgress.set(lane, { x, y });
      });
      width = Math.max(720, horizontal ? x : cardInset + graphCardWidth + 128, ...[...todoGroups.values()].map((group) => group.offsetLeft + group.offsetWidth + 64));
      height = Math.max(440, horizontal ? bottom + 48 : y);
    }
    const agentLanes = graph
      ? arrangeAgentLanes(canvas, graphOwners, positions, ghostPositions, todoGroups, horizontal, width, height)
      : { width, height, panels: [] };
    width = agentLanes.width; height = agentLanes.height;
    canvas.style.width = `${width}px`; canvas.style.height = `${height}px`; canvas.style.transform = `scale(${S.zoom})`; wrap.style.width = `${width * S.zoom}px`; wrap.style.height = `${height * S.zoom}px`; svg.setAttribute("width", width); svg.setAttribute("height", height);
    const loopShapes = [...positions.values()].filter((p) => p.loop).map(graphLoopGeometry);
    const contentLeft = agentLanes.panels.length ? 16 : Math.min(cardInset, ...[...positions.values()].map((p) => p.x), ...loopShapes.map((shape) => shape.left - .75), ...[...todoGroups.values()].map((group) => group.offsetLeft - 24));
    const contentRight = agentLanes.panels.length ? width - 16 : Math.max(cardInset + graphCardWidth, ...[...positions.values()].map((p) => p.x + p.width), ...loopShapes.map((shape) => shape.rail + 1), ...[...todoGroups.values()].map((group) => group.offsetLeft + group.offsetWidth + 24));
    const contentTop = agentLanes.panels.length ? 16 : Math.min(40, ...[...positions.values()].map((p) => p.y));
    const contentBottom = agentLanes.panels.length ? height : Math.max(40, ...[...positions.values(), ...ghostPositions.values()].map((p) => p.continuationY ?? p.y + p.height));
    S.geometry = { canvas, svg, positions, width, height, rowHeight, columnWidth, cardInset, contentLeft, contentRight, contentTop, contentBottom, edges, todoGroups, agentLanes: agentLanes.lanes || [], disclosures: [], view: S.view, horizontal, contentKey: key, zoom: S.zoom };
    let lanes = null;
    if (graph) {
      lanes = planGraphLanes(edges, S.geometry, true);
      let near = horizontal ? contentTop : contentLeft, far = -Infinity;
      if (lanes) for (const plan of lanes.values()) {
        if (plan.edge.normal) continue;
        near = Math.min(near, plan.out, plan.into);
        far = Math.max(far, plan.out, plan.into);
      }
      const shift = Math.max(0, 24 - near);
      if (shift) {
        // Paths and portal mouths contain absolute coordinates. Replan against
        // the final positions rather than translating a rounded intermediate.
        lanes = null;
        if (horizontal) {
          S.geometry.contentTop += shift; S.geometry.contentBottom += shift;
          for (const p of [...positions.values(), ...ghostPositions.values()]) {
            p.y += shift; p.continuationY += shift;
            if (p.checklist) p.checklist.y += shift;
            if (p.loop) { p.loop.y += shift; p.loop.continuationY += shift; }
          }
          for (const group of todoGroups.values()) group.style.top = `${parseFloat(group.style.top) + shift}px`;
          for (const panel of agentLanes.panels) panel.style.top = `${parseFloat(panel.style.top) + shift}px`;
        } else {
          cardInset += shift; S.geometry.cardInset = cardInset;
          S.geometry.contentLeft += shift; S.geometry.contentRight += shift;
          for (const p of [...positions.values(), ...ghostPositions.values()]) p.x += shift;
          for (const group of todoGroups.values()) group.style.left = `${parseFloat(group.style.left) + shift}px`;
          for (const panel of agentLanes.panels) panel.style.left = `${parseFloat(panel.style.left) + shift}px`;
        }
        for (const lane of S.geometry.agentLanes) { lane.start += shift; lane.labelCenter += shift; }
      }
      const exterior = far + shift + 32;
      if (horizontal) {
        height = Math.max(height + shift, S.geometry.contentBottom + 32, exterior);
        S.geometry.height = height;
        canvas.style.height = `${height}px`; wrap.style.height = `${height * S.zoom}px`; svg.setAttribute("height", height);
      } else {
        width = Math.max(width + shift, S.geometry.contentRight + 32, exterior);
        S.geometry.width = width;
        canvas.style.width = `${width}px`; wrap.style.width = `${width * S.zoom}px`; svg.setAttribute("width", width);
      }
    }
    drawEdges(null, lanes);
    for (const item of list) {
      const index = indices.get(refKey(item.ref));
      const ordinal = displayOrdinals.get(item.id);
      const p = positions.get(refKey(item.ref)); if (!p) continue;
      const projection = projections.get(refKey(item.ref)), kind = item.kind;
      const taskGroup = graph && (p.loop || !isNativeTask(item.task)) ? el("div", undefined, p.loop ? "loop-owner-group" : "") : null;
      if (taskGroup && !isNativeTask(item.task)) taskGroup.classList.add("graph-drag-unit");
      const titleLabel = cardTitle(item, graph ? projection : null);
      let titleHeading;
      const card = el("button", undefined, "node-card"); card.type = "button"; card.dataset.ref = refKey(item.ref); card.dataset.kind = kind; card.dataset.status = item.status; card.style.left = `${p.x}px`; card.style.top = `${p.y}px`; card.setAttribute("aria-pressed", String(S.selected === refKey(item.ref))); card.setAttribute("aria-label", `${titleLabel}; ${kinds[kind] || kind}; ${item.detail}${projection ? `; ${projection.label}` : ""}`);
      if (kind === "standard") card.style.setProperty("--standard-accent", taskOwnerColor(item.task));
      if (failedTerminalTask(item.task)) card.dataset.failed = "true";
      if (projection) card.style.setProperty("--kind", taskOwnerColor(item.task));
      if (S.view === "dag") { card.style.width = `${p.width}px`; card.style.height = `${p.height}px`; }
      else card.style.height = `${p.height}px`;
      card.dataset.column = p.col; card.dataset.row = p.row; card.dataset.order = index + 1;
      card.dataset.displayOrdinal = ordinal;
      card.setAttribute("aria-label", `Task ${ordinal}: ${card.getAttribute("aria-label")}`);
      if (item.task && !isNativeTask(item.task)) {
        card.dataset.taskId = item.id; card.classList.add("reorderable");
        const dragHelp = S.view === "dag"
          ? `Drag this task or an attached checklist node onto a managed task or FIFO arrow in this lane to reorder.${taskCanReassign(item.task) ? " Drop in a different named lane to adopt its owner and model at the indicated queue position; status stays unchanged." : ""}`
          : connectionOnly(item.task)
            ? "Drag within this column to reorder, or move the task to To do or Done. Only a Connection that selects this task can move it to Doing."
            : "Drag within the column to reorder managed tasks without moving native observations. Drag to another column to change status. Doing starts work if quota, capacity and ownership rules allow. A usage hold blocks the move before any work is cancelled.";
        setTooltip(card, `${titleLabel}\n${projection ? `${projection.label}\n` : ""}${dragHelp}`);
      }
      if (isNativeTask(item.task)) { card.dataset.nativeObserved = "true"; setTooltip(card, `${titleLabel}\n${item.task.description ?? ""}`); }
      if (isSteeringTask(item.task)) card.dataset.nativeSteering = "true";
      if (graph) {
        const heading = graphCardHeading(item, ordinal, titleLabel), task = item.task;
        titleHeading = heading;
        card.append(heading);
        setTooltip(card, `${titleLabel}\n${task?.description ?? item.detail}\n${card.dataset.tooltip || ""}`);
        if (p.loop) {
          const condition = el("button", undefined, "loop-condition"), shape = graphLoopGeometry(p);
          condition.type = "button"; condition.dataset.ownerRef = refKey(item.ref);
          condition.style.left = `${shape.left}px`; condition.style.top = `${shape.top}px`;
          condition.style.width = `${shape.right - shape.left}px`; condition.style.height = `${shape.bottom - shape.top}px`;
          const label = graphLoopLabel(item), text = el("strong");
          text.append(el("span", "While: ", "loop-prefix"), el("span", label.slice("While: ".length), "loop-expression control-label"));
          condition.append(text);
          condition.setAttribute("aria-label", `${label}. Inspect ${item.title}.`);
          setTooltip(condition, label);
          condition.addEventListener("click", () => selectCard(item)); taskGroup.append(condition);
          for (const [caption, bounds] of [["True", shape.trueBadge], ["False", shape.falseBadge]]) {
            const branch = el("button", undefined, "loop-branch-label"); branch.type = "button";
            branch.dataset.ownerRef = refKey(item.ref); branch.dataset.branch = caption;
            branch.append(el("span", caption));
            Object.assign(branch.style, { left: `${bounds.left}px`, top: `${bounds.top}px`, width: `${bounds.width}px`, height: `${bounds.height}px` });
            branch.setAttribute("aria-label", `${caption} branch of ${item.title}. Inspect owning Loop.`);
            setTooltip(branch, `${caption} branch of ${item.title}; inspect owning Loop.`);
            branch.addEventListener("click", () => selectCard(item)); taskGroup.append(branch);
          }
        }
      } else {
        titleHeading = el("strong", `${ordinal}. ${titleLabel}`);
        card.append(titleHeading, el("span", isNativeTask(item.task) ? nativeActivityLabel(item.task) : item.detail));
        if (!isNativeTask(item.task)) card.append(el("small", projection ? `${kinds[kind] || kind} · ${projection.label}` : `${kinds[kind] || kind} · ${item.id.slice(0, 10)}`));
      }
      if (projection?.children && (graph || isNativeTask(item.task))) card.append(el("small", projection.children.label, "subagent-summary"));
      if (item.task && !isNativeTask(item.task)) {
        card.dataset.triggerMode = item.task.trigger_mode || "fifo";
        card.append(el("small", taskTriggerLabelText(item.task), "task-trigger-badge"));
        card.setAttribute("aria-label", `${card.getAttribute("aria-label")}; ${taskTriggerLabelText(item.task)}`);
        setTooltip(card, `${card.dataset.tooltip || titleLabel}\n${taskTriggerLabelText(item.task)}${connectionOnly(item.task) ? `\n${connectionOnlyHelp}` : ""}`);
      }
      if (item.task?.blocked_by?.length) {
        const summary = `Blocked by ${item.task.blocked_by.length} prerequisite${item.task.blocked_by.length === 1 ? "" : "s"} · requires Done`;
        card.dataset.blocked = "true"; card.append(el("small", summary, "prerequisite-blocked"));
        card.setAttribute("aria-label", `${card.getAttribute("aria-label")}; ${summary}`);
        setTooltip(card, `${card.dataset.tooltip || titleLabel}\n${summary}\n${item.task.blocked_by.map(prerequisiteIdentity).join("\n")}`);
      }
      const progress = loopCardProgress(item);
      if (progress) {
        card.dataset.loopProgress = "true";
        card.append(loopCardMetadata(progress));
        const summary = `Iterations ${progress.iteration ?? "unknown"}/${progress.max}; time ${loopElapsed(progress.elapsed)} / ${progress.minutes}m`;
        card.setAttribute("aria-label", `${card.getAttribute("aria-label")}; ${summary}`);
        setTooltip(card, `${card.dataset.tooltip || titleLabel}\n${summary}`);
      }
      if (projection?.expandable) titleHeading.classList.add("checklist-title");
      card.addEventListener("click", () => selectCard(item)); card.addEventListener("pointerenter", () => preview(item.ref)); card.addEventListener("focus", () => preview(item.ref)); card.addEventListener("pointerleave", () => { if (S.hover && sameRef(S.hover, item.ref)) preview(null); }); card.addEventListener("blur", () => { if (S.pick) preview(null); });
      if (taskGroup) { taskGroup.prepend(card); canvas.append(taskGroup); } else canvas.append(card);
      if (projection?.expandable) {
        const disclosure = checklistDisclosure(item, projection, card, titleHeading);
        (taskGroup || canvas).append(disclosure);
        if (!projection.expanded) { const region = el("section"); region.id = checklistRegionId(item); region.hidden = true; canvas.append(region); }
      }
      const group = todoGroups.get(refKey(item.ref)); if (group) (taskGroup || canvas).append(group);
    }
    for (const ghost of ghosts) {
      const position = ghost.priorPositions[graphLayoutKey()] || ghostPositions.get(ghost.key);
      if (!position) continue;
      const card = el("div", undefined, "afk-deletion-ghost"); card.inert = true; card.dataset.ghostKey = ghost.key;
      card.style.left = `${position.x}px`; card.style.top = `${position.y}px`; card.style.animationDelay = `${-Math.max(0, performance.now() - ghost.started)}ms`;
      if (S.view === "dag" && position.height) card.style.height = `${position.height}px`;
      card.append(el("strong", "Task deleted because you were AFK.")); canvas.append(card);
    }
    if (!layout.length) {
      const empty = el("p", "No tasks yet. Choose New Task or use Orchestrate to generate a task list.", "empty-state");
      Object.assign(empty.style, { position: "absolute", left: `${cardInset}px`, top: "75px", width: "272px", margin: "0", padding: "0" }); canvas.append(empty);
    }
    wrap.append(canvas); $("board").replaceChildren(wrap);
    positionChecklistDisclosures();
    extendGraphWorkspace(scroll);
    $("board").scrollLeft = scroll.left; $("board").scrollTop = scroll.top;
    positionAgentLabels();
    $("board").setAttribute("aria-label", graph ? `Task graph in source order, ${horizontal ? "left to right" : "top to bottom"}; expanded checklists remain top to bottom; scroll to inspect every task and checklist item` : "Task workspace; scroll horizontally to see all columns");
    $("edge-list").replaceChildren();
    for (const edge of edges.filter((e) => !e.normal)) {
      const button = el("button", `${edge.connection ? edge.id.slice(0, 4) + " · " : ""}${titleFor(edge.source)} → ${titleFor(edge.target)} · ${edge.label}`, "edge-chip");
      button.style.setProperty("--edge", edge.color || "#9399b2"); button.setAttribute("aria-pressed", String(Boolean(edge.connection) && S.selectedEdge === edge.connection.id)); button.dataset.connectionId = edge.connection?.id || ""; button.dataset.edgeId = edge.id;
      button.addEventListener("click", () => selectEdge(edge)); bindEdgeHover(button, edge.connection?.id); $("edge-list").append(button);
    }
    if (focused?.id === "done-cleanup") canvas.querySelector(".cleanup-control")?.focus({ preventScroll: true });
    if (laneFocus) S.geometry.agentLanes.find(lane => lane.key === laneFocus)?.heading.focus({preventScroll:true});
    if (portalFocus) [...canvas.querySelectorAll(".portal")].find(node => node.dataset.edgeId === portalFocus.edgeId && node.dataset.side === portalFocus.side)?.focus({preventScroll:true});
    if (focus) ([...canvas.querySelectorAll(".node-card")].find((c) => c.dataset.ref === focus) || [...canvas.querySelectorAll(".node-card")].find((c) => c.dataset.ref === S.selected) || $("board")).focus({ preventScroll: true });
    if (focusedChild) ([...canvas.querySelectorAll(".todo-graph-item")].find((c) => c.dataset.ownerRef === focusedChild[0] && c.dataset.todoItem === focusedChild[1]) || [...canvas.querySelectorAll(".checklist-disclosure")].find((c) => c.dataset.ownerRef === focusedChild[0]))?.focus({ preventScroll: true });
    if (focusedCondition) [...canvas.querySelectorAll(".loop-condition")].find((condition) => condition.dataset.ownerRef === focusedCondition)?.focus({ preventScroll: true });
    if (focusedDisclosure) [...canvas.querySelectorAll(".checklist-disclosure")].find((c) => c.dataset.ownerRef === focusedDisclosure)?.focus({ preventScroll: true });
    if (branchFocus) [...canvas.querySelectorAll(".loop-branch-label")].find((c) => c.dataset.ownerRef === branchFocus[0] && c.dataset.branch === branchFocus[1])?.focus({ preventScroll: true });
    if (phaseFocus) (todoGroups.get(phaseFocus[0])?.querySelectorAll(".todo-graph-phase-title")[phaseFocus[1]] || [...canvas.querySelectorAll(".checklist-disclosure")].find((c) => c.dataset.ownerRef === phaseFocus[0]))?.focus({ preventScroll: true });
    for (const entry of checklistScroll) {
      const group = todoGroups.get(entry.owner);
      const node = entry.item ? [...(group?.querySelectorAll(".todo-graph-item") || [])].find((child) => child.dataset.todoItem === entry.item)
        : entry.phase != null ? group?.querySelectorAll(".todo-graph-phase-title")[entry.phase] : group;
      if (node) { node.scrollLeft = entry.left; node.scrollTop = entry.top; }
    }
    if (edgeFocus) [...$("edge-list").children].find((c) => c.dataset.edgeId === edgeFocus)?.focus({ preventScroll: true });
  };
  const cancelTaskDrag = (keepLane = false) => {
    const drag = S.drag; if (!drag) return;
    S.drag = null;
    suppressDragClick ||= Boolean(drag.lane || drag.active);
    if (drag.lane && keepLane !== true) {
      S.laneSelection = null; drag.card.setAttribute("aria-pressed", "false"); S.boardKey = "";
    }
    (drag.unit || drag.card).classList.remove("drag-source");
    for (const route of drag.routes || []) route.classList.remove("drag-source-route");
    drag.ghost?.remove();
    drag.target?.classList.remove("drop-before", "drop-after");
    drag.column?.classList.remove("drop-status");
    drag.ownerPanel?.classList.remove("drop-owner");
    for (const lane of drag.ownerTargets || []) lane.panel.classList.remove("owner-drop-available");
    document.body.classList.remove("task-dragging");
    if ($("board").hasPointerCapture(drag.pointerId)) $("board").releasePointerCapture(drag.pointerId);
    $("board-help").textContent = boardHelp(); controls();
  };
  const taskCanReassign = (task) => task && task.project_id === S.selectedProjectId && !isNativeTask(task)
    && ["standard", "agentic_loop"].includes(task.task_kind) && task.status !== "doing" && task.execution_state !== "running" && !activeTaskIds().includes(task.id);
  const taskDropAgent = (drag, lane) => {
    if (laneInteractionBlocked() || !bindingReady() || drag.projectId !== S.selectedProjectId || drag.projectEpoch !== S.projectEpoch
      || drag.direction !== S.graphDirection || !lane || lane.projectId !== drag.projectId || lane.epoch !== drag.projectEpoch
      || lane.key !== `managed:${lane.id}` || lane.key === drag.sourceLaneKey || lane.id === drag.sourceOwner) return null;
    const task = S.tasks.find((task) => task.id === drag.taskId);
    if (!taskCanReassign(task) || task !== drag.sourceTask || (task.agent_id ?? null) !== drag.sourceOwner || taskAgentKey(task) !== drag.sourceLaneKey) return null;
    return S.managedAgents.find((agent) => agent.project_id === drag.projectId && agent.id === lane.id && agent.model === lane.model);
  };
  const graphLaneSlot = (event, lane) => {
    const g = S.geometry, rect = g.canvas.getBoundingClientRect();
    const progress = (g.horizontal ? event.clientX - rect.left : event.clientY - rect.top) / S.zoom;
    if (!Number.isFinite(progress)) return null;
    let last = null;
    for (const item of lane.items) {
      if (!item.ref || isNativeTask(item.task)) continue; // Ghosts and fixed observations are not insertion anchors.
      const p = g.positions.get(refKey(item.ref));
      if (!p || p.laneKey !== lane.key) return null;
      const center = g.horizontal ? p.x + p.width / 2 : p.y + p.height / 2;
      if (progress < center) return { targetTaskId: item.id, placement: "before" };
      last = item.id;
    }
    return { targetTaskId: last, placement: "after" };
  };
  const taskDropTarget = (event, drag) => {
    // Native hit testing follows the rendered SVG curves, canvas scale, and scroll clipping.
    // Both elementFromPoint and pointer coordinates use viewport CSS pixels.
    const hit = document.elementFromPoint(event.clientX, event.clientY);
    if (!hit || !$("board").contains(hit)) return null;
    if (nativeRef({ kind: "task", task_id: drag.taskId }) || hit.closest('[data-native-observed="true"]')) return null;
    if (drag.view === "dag") {
      if (hit.closest(".checklist-disclosure, .portal, .edge-hit") || hit.closest("[data-connection-id]")?.dataset.connectionId) return null;
      const lane = graphLaneAt(event, hit);
      if (!lane || !drag.sourceLaneKey) return null;
      if (lane.key !== drag.sourceLaneKey) {
        if (!drag.ownerTargets?.includes(lane)) return null;
        if (!event.isPrimary || modifiedGesture(event) || (event.buttons !== 0 && event.buttons !== 1)) return null;
        const agent = taskDropAgent(drag, lane), slot = agent && graphLaneSlot(event, lane);
        return slot ? { kind: "owner", lane, agent, ...slot } : null;
      }
    }
    if (drag.view === "kanban") {
      // Columns are behind cards, SVG routes and blank canvas, so use their
      // rendered bounds rather than the hit element's ancestry.
      const column = [...S.geometry.canvas.querySelectorAll(".kanban-column[data-status]")].find((panel) => {
        const rect = panel.getBoundingClientRect();
        return event.clientX >= rect.left && event.clientX < rect.right && event.clientY >= rect.top && event.clientY < rect.bottom;
      });
      if (!column) return null;
      if (column.dataset.status === "doing" && drag.sourceStatus !== "doing" && requiresConnectionEntry(S.tasks.find((task) => task.id === drag.taskId))) return null;
      if (column.dataset.status !== drag.sourceStatus) return { kind: "status", column, status: column.dataset.status };
    }
    const card = hit.closest(".node-card[data-task-id]");
    if (card) {
      const targetTaskId = card.dataset.taskId, targetIndex = drag.taskIds.indexOf(targetTaskId);
      if (targetTaskId === drag.taskId || targetIndex < 0 || nativeRef({ kind: "task", task_id: targetTaskId })) return null;
      if (drag.view === "dag" && S.geometry.positions.get(card.dataset.ref)?.laneKey !== drag.sourceLaneKey) return null;
      return { kind: "card", card, targetTaskId, placement: targetIndex > drag.taskIds.indexOf(drag.taskId) ? "after" : "before" };
    }
    const edge = drag.view === "dag" && hit.closest(".fifo-drop-hit");
    if (!edge) return null;
    const { sourceTaskId, targetTaskId } = edge.dataset;
    if (S.geometry.positions.get(refKey({ kind: "task", task_id: targetTaskId }))?.laneKey !== drag.sourceLaneKey) return null;
    const currentFifo = S.geometry.edges.some((route) => route.normal && route.source.task_id === sourceTaskId && route.target.task_id === targetTaskId);
    if (sourceTaskId === drag.taskId || targetTaskId === drag.taskId || !drag.taskIds.includes(sourceTaskId) || !drag.taskIds.includes(targetTaskId) || !currentFifo || nativeRef({ kind: "task", task_id: sourceTaskId }) || nativeRef({ kind: "task", task_id: targetTaskId })) return null;
    return { kind: "fifo", sourceTaskId, targetTaskId, placement: "before" };
  };
  const createTaskDragGhost = (drag) => {
    const ghost = el("div", undefined, "task-drag-ghost");
    ghost.classList.toggle("dag", drag.view === "dag");
    ghost.classList.toggle("ordinary-graph", drag.view === "dag");
    ghost.inert = true; ghost.setAttribute("aria-hidden", "true");
    ghost.style.setProperty("--graph-scale", drag.scale);
    if (drag.unit) {
      // Children and internal connectors share canvas coordinates. Keep that origin
      // and shift it by the card's position, not the bounds of the grabbed child.
      const origin = el("div", undefined, "drag-graph-origin"), copy = drag.unit.cloneNode(true);
      origin.style.left = `${-parseFloat(drag.card.style.left)}px`;
      origin.style.top = `${-parseFloat(drag.card.style.top)}px`;
      drag.routes = S.geometry.ownerRoutes?.get(drag.card.dataset.ref);
      if (drag.routes?.length) {
        const svg = svgEl("svg", { width: 1, height: 1, "aria-hidden": "true" });
        for (const route of drag.routes) svg.append(route.cloneNode(true));
        origin.append(svg);
      }
      for (const element of copy.querySelectorAll("[id], [aria-controls], [data-task-id], [data-ref]")) {
        for (const name of ["id", "aria-controls", "data-task-id", "data-ref"]) element.removeAttribute(name);
      }
      origin.append(copy); ghost.append(origin);
      ghost.classList.toggle("horizontal-graph", S.geometry.horizontal);
      ghost.style.setProperty("--grab-x", `${drag.grabX / drag.scale}px`);
      ghost.style.setProperty("--grab-y", `${drag.grabY / drag.scale}px`);
      document.body.append(ghost);
      return ghost;
    }
    const card = drag.card.cloneNode(true);
    // Copy only card presentation, never its task identity or interaction targets.
    for (const attribute of [...card.attributes]) if (!["data-kind", "aria-pressed"].includes(attribute.name)) card.removeAttribute(attribute.name);
    card.className = "node-card"; card.type = "button"; card.tabIndex = -1;
    if (card.dataset.kind === "standard") card.style.setProperty("--standard-accent", drag.card.style.getPropertyValue("--standard-accent"));
    card.style.width = `${drag.card.offsetWidth}px`; card.style.height = `${drag.card.offsetHeight}px`;
    ghost.append(card); document.body.append(ghost);
    return ghost;
  };
  const beginTaskDrag = (event) => {
    suppressDragClick = false;
    const unit = S.view === "dag" && event.target.closest(".graph-drag-unit");
    const card = unit ? unit.querySelector(".node-card[data-task-id]") : event.target.closest(".node-card[data-task-id]");
    if (!card || event.button !== 0 || !event.isPrimary || S.pick || S.busy || S.uncertain || S.drag || S.inspectorResize || document.querySelector("dialog[open]")) return;
    if (S.view === "dag" && (event.buttons !== 1 || modifiedGesture(event) || laneInteractionBlocked())) return;
    if (nativeRef({ kind: "task", task_id: card.dataset.taskId })) return;
    if (!Number.isSafeInteger(S.orderingVersion)) { message("Refresh the task order before dragging.", true); return; }
    // Freeze the exact snapshot throughout this gesture, including in-flight polling.
    ++S.readEpoch; S.reading = false;
    const rect = card.getBoundingClientRect();
    S.drag = { pointerId: event.pointerId, card, taskId: card.dataset.taskId, sourceStatus: card.dataset.status, startX: event.clientX, startY: event.clientY, grabX: event.clientX - rect.left, grabY: event.clientY - rect.top, scale: rect.width / card.offsetWidth, ghost: null, active: false, target: null, column: null, projectId: S.selectedProjectId, projectEpoch: S.projectEpoch, view: S.view, version: S.orderingVersion, taskIds: S.tasks.map((task) => task.id) };
    if (S.view === "dag") {
      S.drag.sourceTask = S.tasks.find((task) => task.id === card.dataset.taskId);
      S.drag.unit = unit;
      S.drag.sourceOwner = S.drag.sourceTask?.agent_id ?? null;
      S.drag.sourceLaneKey = S.geometry.positions.get(card.dataset.ref)?.laneKey;
      S.drag.direction = S.graphDirection;
    }
    controls();
  };
  const moveTaskDrag = (event) => {
    const drag = S.drag; if (!drag || event.pointerId !== drag.pointerId) return;
    if (drag.lane) { moveLaneDrag(event, drag); return; }
    if (!(event.buttons & 1) || (drag.view === "dag" && (!event.isPrimary || event.buttons !== 1 || modifiedGesture(event)))) { cancelTaskDrag(); return; }
    if (!drag.active && Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY) < 6) return;
    event.preventDefault();
    if (!drag.active) {
      drag.active = true; suppressDragClick = true;
      $("board").setPointerCapture(drag.pointerId);
      drag.ghost = createTaskDragGhost(drag);
      (drag.unit || drag.card).classList.add("drag-source"); document.body.classList.add("task-dragging");
      for (const route of drag.routes || []) route.classList.add("drag-source-route");
      if (drag.view === "dag") {
        drag.ownerTargets = S.geometry.agentLanes.filter((lane) => taskDropAgent(drag, lane));
        drag.slotCards = new Map([...S.geometry.canvas.querySelectorAll(".node-card[data-task-id]")].map((card) => [card.dataset.taskId, card]));
        for (const lane of drag.ownerTargets) lane.panel.classList.add("owner-drop-available");
      }
    }
    drag.ghost.style.transform = `translate3d(${event.clientX - drag.grabX}px, ${event.clientY - drag.grabY}px, 0) scale(${drag.scale})`;
    drag.target?.classList.remove("drop-before", "drop-after");
    drag.column?.classList.remove("drop-status");
    drag.ownerPanel?.classList.remove("drop-owner");
    delete drag.ghost.dataset.ownerDrop;
    const drop = taskDropTarget(event, drag); drag.target = drop?.card || (drop?.kind === "owner" && drag.slotCards.get(drop.targetTaskId)) || null; drag.column = drop?.column || null;
    drag.ownerPanel = drop?.lane?.panel || null;
    if (drop?.kind === "owner") {
      drag.ownerPanel.classList.add("drop-owner");
      const label = agentDisplayLabel(drop.agent.name, drop.agent.model);
      const slot = drag.target ? `${drop.placement} ${S.geometry.positions.get(drag.target.dataset.ref).taskLabel}` : "first managed task in this lane";
      drag.target?.classList.add(drop.placement === "after" ? "drop-after" : "drop-before");
      drag.ghost.dataset.ownerDrop = `Assign to ${label} · ${slot}`;
      $("board-help").textContent = `Release to assign to ${label}: ${slot}. Status and saved connections stay unchanged. Escape cancels.`;
    } else if (drop?.kind === "status") {
      drop.column.classList.add("drop-status");
      $("board-help").textContent = drop.status === "doing"
        ? "Drop in Doing to start this task. A usage hold blocks the move without cancelling work. Otherwise, active ordinary work moves to the front of To do. Press Escape to cancel."
        : `Release in ${drop.status === "todo" ? "To do" : "Done"} to change task status. If this task is active, its work is cancelled. Escape cancels.`;
    } else if (drop?.kind === "card") {
      drop.card.classList.add(drop.placement === "after" ? "drop-after" : "drop-before");
      $("board-help").textContent = `Release to move ${drop.placement} ${titleFor({ kind: "task", task_id: drop.card.dataset.taskId })}; intervening managed tasks shift, while native observations keep their positions. Task status and saved connections stay unchanged. Escape cancels.`;
    } else if (drop?.kind === "fifo") {
      $("board-help").textContent = `Release to insert between ${titleFor({ kind: "task", task_id: drop.sourceTaskId })} and ${titleFor({ kind: "task", task_id: drop.targetTaskId })}. Native observations keep their positions; task status and saved connections stay unchanged. Escape cancels.`;
    } else $("board-help").textContent = drag.view === "dag" ? "Drop on a task or FIFO arrow in the same lane to reorder. Drop in a highlighted named agent lane to reassign. Release elsewhere or press Escape to cancel." : "Drag onto a task in this column to reorder, or anywhere in another column to change status. Release outside columns or press Escape to cancel.";
  };
  const finishTaskDrag = async (event) => {
    const drag = S.drag; if (!drag || event.pointerId !== drag.pointerId) return;
    if (drag.lane) { finishLaneDrag(event, drag); return; }
    const validRelease = drag.view !== "dag" || (event.isPrimary && !event.buttons && !modifiedGesture(event)
      && !laneInteractionBlocked() && drag.direction === S.graphDirection);
    const drop = drag.active && validRelease && event.button === 0 ? taskDropTarget(event, drag) : null;
    cancelTaskDrag();
    if (!drop) return;
    const source = S.tasks.find((task) => task.id === drag.taskId);
    const graphChanged = drag.view === "dag" && (source !== drag.sourceTask || (source?.agent_id ?? null) !== drag.sourceOwner || taskAgentKey(source) !== drag.sourceLaneKey);
    if (S.view !== drag.view || S.selectedProjectId !== drag.projectId || S.projectEpoch !== drag.projectEpoch || S.orderingVersion !== drag.version
        || S.tasks.length !== drag.taskIds.length || S.tasks.some((task, index) => task.id !== drag.taskIds[index]) || source?.status !== drag.sourceStatus || graphChanged) {
      message("The board changed while you were dragging. Nothing was saved. Refresh and try the move again.", true); return;
    }
    if (drop.kind === "status") {
      try {
        await mutate(`/api/tasks/${drag.taskId}/status`, "PATCH", { status: drop.status }, () => {
          S.selected = refKey({ kind: "task", task_id: drag.taskId }); S.selectedEdge = "";
        });
      } catch (error) {
        if (error.rejected) { S.orderingVersion = null; message(`Status was not changed: ${error.message}. Refresh before choosing another move. No retry was made.`, true); }
        // An uncertain mutation requires explicit refresh; never replay it.
      }
      return;
    }
    const moving = drop.kind === "owner";
    if (moving) {
      // The render is frozen during a gesture. Roster/runtime reconciliation can
      // change which tasks belong to this lane without changing the mixed ID list.
      const rendered = drop.lane.items.filter((item) => item.ref);
      const current = currentGraphLanes().get(drop.lane.key)?.items.filter((item) => item.ref);
      if (!current || rendered.length !== current.length || rendered.some((item, index) => item.id !== current[index].id)) {
        message("The destination lane changed while you were dragging. Nothing was saved. Refresh and try the move again.", true); return;
      }
    }
    const taskIds = moving && !drop.targetTaskId ? drag.taskIds : taskInsertionOrder(S.tasks, drag.taskId, drop.targetTaskId, drop.placement, moving);
    if (!taskIds) return;
    const body = { expected_version: drag.version, task_ids: taskIds };
    if (moving) body.lane_move = { task_id: drag.taskId, expected_agent_id: drag.sourceOwner, agent_id: drop.agent.id, model: drop.agent.model };
    try {
      await mutate("/api/tasks/order", "PUT", body, (snapshot) => {
        if (moving) {
          const saved = snapshot.tasks?.find((task) => task.id === drag.taskId);
          if (saved?.project_id !== drag.projectId || saved.agent_id !== drop.agent.id || saved.model !== drop.agent.model
              || snapshot.tasks.length !== taskIds.length || snapshot.tasks.some((task, index) => task.id !== taskIds[index]))
            throw new Error("Task response did not confirm the requested assignment and order");
        }
        acceptTaskList(snapshot); S.selected = refKey({ kind: "task", task_id: drag.taskId }); S.selectedEdge = "";
      });
      if (S.selectedProjectId !== drag.projectId || S.projectEpoch !== drag.projectEpoch) return;
      if (moving) { centerAgentLane(); captureProjectNavigation(); }
      message(`${moving ? "Task assignment and order saved." : "Task order saved."} Numbers updated; statuses and saved connections are unchanged.`);
    } catch (error) {
      if (S.selectedProjectId === drag.projectId && S.projectEpoch === drag.projectEpoch && error.rejected) { S.orderingVersion = null; message(`${moving ? "Assignment and order were" : "Order was"} not saved: ${error.message}. Refresh before choosing a new move. No retry was made.`, true); }
      // mutate retains the explicit reconciliation warning for an uncertain response.
    }
  };
  $("board").addEventListener("pointerdown", beginTaskDrag);
  $("board").addEventListener("keydown", deleteLaneHeader);
  $("board").addEventListener("dragstart", (event) => { if (event.target.closest(".node-card[data-task-id]")) event.preventDefault(); });
  document.addEventListener("pointermove", moveTaskDrag, { passive: false });
  document.addEventListener("pointerup", finishTaskDrag);
  document.addEventListener("pointercancel", (event) => { if (event.pointerId === S.drag?.pointerId) cancelTaskDrag(); });
  $("board").addEventListener("lostpointercapture", (event) => { if (event.pointerId === S.drag?.pointerId) cancelTaskDrag(); });
  document.addEventListener("click", (event) => { if (suppressDragClick && event.detail !== 0) { suppressDragClick = false; event.preventDefault(); event.stopImmediatePropagation(); } }, true);
  // Some browsers don't focus a button on pointer activation. Establish the
  // target before its click handler renders, opens a dialog or disables it.
  // Forwarded .click() calls (e.g. Shift+Arrow adjustment) must not take focus.
  const focusClickedButton = (event) => {
    if (!event.detail || event.defaultPrevented) return;
    const button = event.target.closest?.("button");
    // Lane headers select and capture on pointerdown; the viewport owns Delete.
    if (!button || button.disabled || button.getAttribute("aria-disabled") === "true" || button.classList.contains("agent-lane-heading")) return;
    const focus = button.matches(".selector-previous, .selector-next") ? button.parentElement.querySelector(".selector-value") : button;
    if (focus && focus !== document.activeElement && !focus.disabled) focus.focus({ preventScroll: true });
  };
  document.addEventListener("click", focusClickedButton, true);
  document.addEventListener("pointerdown", (event) => {
    suppressDragClick = false;
    if (!S.drag && S.laneSelection && !event.target.closest(".agent-lane-heading")) {
      S.geometry?.agentLanes.find((lane) => lane.key === S.laneSelection.key)?.heading.setAttribute("aria-pressed", "false");
      S.laneSelection = null;
    }
  }, true);
  document.addEventListener("keydown", (event) => {
    if (!S.drag) return;
    if (event.key === "Escape") cancelTaskDrag();
    event.preventDefault(); event.stopImmediatePropagation();
  }, true);
  const menuTextKeepsArrow = (target, key) => {
    if (target.isContentEditable) return true;
    if (!target.matches("input, textarea") || ["checkbox", "radio", "button", "submit", "reset", "range", "color", "file"].includes(target.type)) return false;
    const start = target.selectionStart, end = target.selectionEnd;
    if (start === null || end === null) return key === "ArrowLeft" || key === "ArrowRight";
    if (start !== end) return true;
    if (key === "ArrowLeft") return start > 0;
    if (key === "ArrowRight") return end < target.value.length;
    return target.tagName === "TEXTAREA" && (key === "ArrowUp" ? start > 0 : end < target.value.length);
  };
  const adjustMenuSelector = (event, target) => {
    const direction = event.key === "<" || (event.shiftKey && event.key === "ArrowLeft") ? -1
      : event.key === ">" || (event.shiftKey && event.key === "ArrowRight") ? 1 : 0;
    if (!direction || target.disabled || target.isContentEditable) return false;
    const group = target.classList.contains("selector-piece") && target.closest(".selector-group");
    if (!group && !(target.tagName === "SELECT" && !target.multiple)) return false;
    // Once editing a selector's text, Shift selection and literal < > stay native.
    if (target.dataset.navigationField === "edit" && target.matches("input, textarea") && target.type !== "color") return false;
    event.preventDefault(); event.stopImmediatePropagation();
    if (group) group.querySelector(direction < 0 ? ".selector-previous" : ".selector-next")?.click();
    else stepMenuOption(target, direction);
    return true;
  };
  const navigateMenu = (event) => {
    if (event.defaultPrevented || event.isComposing || event.altKey || event.ctrlKey || event.metaKey || S.drag || S.inspectorResize) return;
    const target = event.target;
    if (!(target instanceof Element)) return;
    // Open native pickers own selection keys until committed or dismissed.
    if (target.tagName === "SELECT" && (!globalThis.CSS || CSS.supports("selector(:open)")) && target.matches(":open")) return;
    if (adjustMenuSelector(event, target)) return;
    if (event.shiftKey) {
      if (event.key.startsWith("Arrow") && target.dataset.navigationField === "browse") target.dataset.navigationField = "edit";
      return;
    }
    const textSelector = target.classList.contains("selector-value") && target.matches("input") && target.type !== "color";
    const browsing = target.dataset.navigationField === "browse" || (textSelector && target.dataset.navigationField !== "edit");
    if (event.key === "Enter") {
      if (target.matches("input[type='checkbox'], input[type='radio']")) {
        event.preventDefault(); event.stopImmediatePropagation();
        if (!event.repeat && !target.disabled) target.click();
      } else if (browsing && target.id !== "context-query") {
        // Enter starts caret mode; subsequent Enter/newlines remain native.
        target.dataset.navigationField = "edit";
        event.preventDefault(); event.stopImmediatePropagation();
      } else if (target.matches("button") && event.repeat) {
        event.preventDefault(); event.stopImmediatePropagation();
      }
      return;
    }
    if (!["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"].includes(event.key)) return;
    if (!browsing && menuTextKeepsArrow(target, event.key)) return;
    const root = target.closest("dialog") || document.querySelector("dialog:modal:focus-within") || document.querySelector("dialog:modal")
      || (S.projectOpen ? $("project-switcher") : document.body);
    const items = TrackrNavigation.stops(root, target);
    const value = target.matches(".selector-previous, .selector-next") ? target.parentElement.querySelector(".selector-value") : target;
    const next = TrackrNavigation.nearest(items, items.find(item => item.control === value), event.key);
    // Edge presses never fall through to native select/radio changes or scroll.
    event.preventDefault(); event.stopImmediatePropagation();
    if (!next) return;
    const control = next.control;
    control.focus({ preventScroll: true });
    control.scrollIntoView({ block: "nearest", inline: "nearest" });
    if (control.isContentEditable || control.matches("textarea, input") && !["checkbox", "radio", "color", "file", "button", "submit", "reset"].includes(control.type)) control.dataset.navigationField = "browse";
  };
  for (const type of ["focusout", "pointerdown", "beforeinput"]) document.addEventListener(type, event => {
    if (event.type === "focusout") delete event.target.dataset.navigationField;
    else if (event.target.isContentEditable || event.target.matches?.("textarea, input")) event.target.dataset.navigationField = "edit";
  }, true);
  document.addEventListener("keydown", navigateMenu, true);
  window.addEventListener("blur", cancelTaskDrag);
  document.addEventListener("visibilitychange", () => { if (document.hidden) cancelTaskDrag(); });
  const roundedRoute = (points) => {
    const route = points.filter((point, i) => !i || point[0] !== points[i - 1][0] || point[1] !== points[i - 1][1]);
    let d = `M ${route[0][0]} ${route[0][1]}`;
    for (let i = 1; i < route.length - 1; i++) {
      const before = route[i - 1], at = route[i], after = route[i + 1];
      const incoming = Math.hypot(at[0] - before[0], at[1] - before[1]), outgoing = Math.hypot(after[0] - at[0], after[1] - at[1]);
      const radius = Math.min(10, incoming / 2, outgoing / 2);
      const start = at.map((v, axis) => v + (before[axis] - v) * radius / incoming), end = at.map((v, axis) => v + (after[axis] - v) * radius / outgoing);
      d += ` L ${start[0]} ${start[1]} Q ${at[0]} ${at[1]} ${end[0]} ${end[1]}`;
    }
    const end = route.at(-1); return `${d} L ${end[0]} ${end[1]}`;
  };
  const glowEdge = (id, active) => { if (!id || S.pick) return; for (const node of document.querySelectorAll("[data-connection-id]")) if (node.dataset.connectionId === id) node.classList.toggle("hovered", active); };
  const bindEdgeHover = (node, id) => {
    node.addEventListener("pointerenter", () => glowEdge(id, true)); node.addEventListener("pointerleave", () => glowEdge(id, false));
    node.addEventListener("focus", () => glowEdge(id, true)); node.addEventListener("blur", () => glowEdge(id, false));
  };
  const edgeIdentity = (edge) => JSON.stringify([refKey(edge.source), refKey(edge.target), edge.connection?.id || "", edge.id]);
  const compactRoute = (points) => {
    const result = [];
    for (const point of points) {
      if (result.length && point[0] === result.at(-1)[0] && point[1] === result.at(-1)[1]) continue;
      while (result.length > 1 && ((result.at(-2)[0] === result.at(-1)[0] && point[0] === result.at(-1)[0]) || (result.at(-2)[1] === result.at(-1)[1] && point[1] === result.at(-1)[1]))) result.pop();
      result.push(point);
    }
    return result;
  };
  const routeSegmentClear = (a, b, obstacles) => !obstacles.some((r) => a[0] === b[0]
    ? a[0] > r.left && a[0] < r.right && Math.max(a[1], b[1]) > r.top && Math.min(a[1], b[1]) < r.bottom
    : a[1] > r.top && a[1] < r.bottom && Math.max(a[0], b[0]) > r.left && Math.min(a[0], b[0]) < r.right);
  // Prefer direct and nearby two-bend corridors. Only obstructed routes need a
  // rectilinear visibility search; its grid is local to the addressed endpoints.
  const orthogonalRoute = (start, end, obstacles) => {
    const clear = (points) => points.every((p, i) => !i || routeSegmentClear(points[i - 1], p, obstacles));
    const cost = (points) => points.reduce((sum, p, i) => sum + (i ? Math.abs(p[0] - points[i - 1][0]) + Math.abs(p[1] - points[i - 1][1]) : 0), Math.max(0, points.length - 2) * 32);
    let best = null, bestCost = Infinity;
    const consider = (points) => {
      const route = compactRoute(points), score = cost(route);
      if (score < bestCost && clear(route)) { best = route; bestCost = score; }
    };
    if (start[0] === end[0] || start[1] === end[1]) consider([start, end]);
    if (best) return best;
    const left = Math.min(start[0], end[0]) - 64, right = Math.max(start[0], end[0]) + 64;
    const top = Math.min(start[1], end[1]) - 64, bottom = Math.max(start[1], end[1]) + 64;
    const nearby = obstacles.filter((r) => r.right >= left && r.left <= right && r.bottom >= top && r.top <= bottom);
    const xs = [...new Set([start[0], end[0], left, right, ...nearby.flatMap((r) => [r.left, r.right])])].sort((a, b) => a - b);
    const ys = [...new Set([start[1], end[1], top, bottom, ...nearby.flatMap((r) => [r.top, r.bottom])])].sort((a, b) => a - b);
    consider([start, [end[0], start[1]], end]); consider([start, [start[0], end[1]], end]);
    for (const x of xs) consider([start, [x, start[1]], [x, end[1]], end]);
    for (const y of ys) consider([start, [start[0], y], [end[0], y], end]);
    if (best) return best;
    // Dijkstra state retains arrival direction so extra bends have a real cost.
    const width = xs.length, index = (x, y) => y * width + x, heap = [], distance = new Map(), previous = new Map();
    const push = (entry) => {
      heap.push(entry); let i = heap.length - 1;
      while (i) { const parent = (i - 1) >> 1; if (heap[parent][0] <= entry[0]) break; heap[i] = heap[parent]; i = parent; }
      heap[i] = entry;
    };
    const pop = () => {
      const result = heap[0], last = heap.pop();
      if (heap.length) { let i = 0; while (i * 2 + 1 < heap.length) { let child = i * 2 + 1; if (child + 1 < heap.length && heap[child + 1][0] < heap[child][0]) child++; if (heap[child][0] >= last[0]) break; heap[i] = heap[child]; i = child; } heap[i] = last; }
      return result;
    };
    const first = index(xs.indexOf(start[0]), ys.indexOf(start[1])), goal = index(xs.indexOf(end[0]), ys.indexOf(end[1]));
    for (const direction of [0, 1]) { const state = first * 2 + direction; distance.set(state, 0); push([0, state]); }
    while (heap.length) {
      const [score, state] = pop(); if (distance.get(state) !== score) continue;
      const node = Math.floor(state / 2), direction = state % 2, x = node % width, y = Math.floor(node / width);
      if (node === goal) {
        const points = [];
        for (let cursor = state; cursor !== undefined; cursor = previous.get(cursor)) { const n = Math.floor(cursor / 2); points.push([xs[n % width], ys[Math.floor(n / width)]]); }
        return compactRoute(points.reverse());
      }
      for (const [nx, ny, nextDirection] of [[x - 1, y, 0], [x + 1, y, 0], [x, y - 1, 1], [x, y + 1, 1]]) {
        if (nx < 0 || nx >= width || ny < 0 || ny >= ys.length) continue;
        const a = [xs[x], ys[y]], b = [xs[nx], ys[ny]];
        if (!routeSegmentClear(a, b, obstacles)) continue;
        const next = index(nx, ny) * 2 + nextDirection, nextCost = score + Math.abs(a[0] - b[0]) + Math.abs(a[1] - b[1]) + (direction === nextDirection ? 0 : 32);
        if (nextCost >= (distance.get(next) ?? Infinity)) continue;
        distance.set(next, nextCost); previous.set(next, state); push([nextCost, next]);
      }
    }
    return null;
  };
  const graphRouteObstacles = (g) => {
    const obstacles = [], add = (left, top, right, bottom, padding = 12) => obstacles.push({ left: left - padding, top: top - padding, right: right + padding, bottom: bottom + padding });
    for (const p of g.positions.values()) {
      add(p.x, p.y, p.x + p.width, p.y + p.height);
      if (p.checklist) add(p.x + p.width / 2 - p.checklist.width / 2, p.checklist.y, p.x + p.width / 2 + p.checklist.width / 2, p.checklist.y + p.checklist.height);
      if (p.loop) {
        const shape = graphLoopGeometry(p);
        add(shape.left, shape.top, shape.rail, p.loop.continuationY - 16);
        add(shape.rail - 2, p.y + p.height / 2, shape.rail + 2, shape.cy, 8);
        add(p.x + p.width, p.y + p.height / 2 - 2, shape.rail, p.y + p.height / 2 + 2, 8);
      }
    }
    return obstacles;
  };
  const planGraphLanes = (edges, g, forExtents = false) => {
    let ownerIndex, obstacles;
    const usesPortals = (a, b) => {
      if (!a.laneKey || !b.laneKey || a.laneKey === b.laneKey) return false;
      ownerIndex ??= new Map(g.agentLanes?.map((lane, i) => [lane.key, i]));
      return Math.abs(ownerIndex.get(a.laneKey) - ownerIndex.get(b.laneKey)) > 1;
    };
    // FIFO edges do not contribute to the exterior. Portal extents are
    // interior dividers: at least one full lane inside each workspace edge.
    if (forExtents && !edges.some((edge) => {
      if (edge.normal) return false;
      const a = g.positions.get(refKey(edge.source)), b = g.positions.get(refKey(edge.target));
      return a && b && !usesPortals(a, b);
    })) return null;
    const plans = new Map(), endpoints = new Map(), boundaries = new Map();
    // If the content itself forces a shift, no preflight plan can be drawn.
    // FIFO edges affect neither authored endpoint reservations nor extents.
    const skipFifo = forExtents && (g.horizontal ? g.contentTop : g.contentLeft) < 24;
    const addEndpoint = (key, entry) => { if (!endpoints.has(key)) endpoints.set(key, []); endpoints.get(key).push(entry); };
    for (const edge of edges) {
      if (skipFifo && edge.normal) continue;
      const a = g.positions.get(refKey(edge.source)), b = g.positions.get(refKey(edge.target));
      if (!a || !b) continue;
      const route = edge.normal ? g.horizontal ? "across" : "down" : (g.horizontal ? b.x <= a.x : b.y <= a.y) ? "return" : "forward";
      const crossLane = g.horizontal ? a.y !== b.y : a.x !== b.x;
      const side = g.horizontal ? route === "return" ? "top" : "bottom" : route === "return" ? "left" : "right";
      const sourceSide = crossLane ? g.horizontal ? b.y > a.y ? "bottom" : "top" : b.x > a.x ? "right" : "left" : g.horizontal ? "top" : side;
      const targetSide = crossLane ? ({ left: "right", right: "left", top: "bottom", bottom: "top" })[sourceSide] : sourceSide;
      const plan = { edge, a, b, route, side, sourceSide: a.loop && sourceSide === "right" ? "left" : sourceSide, targetSide: b.loop && targetSide === "right" ? "left" : targetSide, span: Math.abs(b.x - a.x) + Math.abs(b.y - a.y), identity: edgeIdentity(edge), sourceOffset: 0, targetOffset: 0, sourceLane: 0, targetLane: 0, out: a.x + a.width / 2, into: b.x + b.width / 2 };
      if (!edge.normal && usesPortals(a, b)) {
        plan.route = "agent-portals";
        const from = ownerIndex.get(a.laneKey), to = ownerIndex.get(b.laneKey), increasing = from < to;
        plan.sourceSide = g.horizontal ? increasing ? "bottom" : "top" : increasing ? "right" : "left";
        plan.targetSide = g.horizontal ? increasing ? "top" : "bottom" : increasing ? "left" : "right";
        // Only an intervening displayed lane needs portal mouths. Adjacent
        // owners use the same obstacle-aware routing as same-owner edges.
        for (const [index, role] of [[increasing ? from + 1 : from, "source"], [increasing ? to : to + 1, "target"]]) {
          if (!boundaries.has(index)) boundaries.set(index, []);
          boundaries.get(index).push({ plan, role });
        }
      }
      plans.set(edge, plan);
      if (!edge.normal) {
        addEndpoint(`${refKey(edge.source)}:${plan.sourceSide}`, { plan, offset: "sourceOffset" });
        addEndpoint(`${refKey(edge.target)}:${plan.targetSide}`, { plan, offset: "targetOffset" });
      }
    }
    for (const entries of endpoints.values()) {
      entries.sort((a, b) => a.plan.identity.localeCompare(b.plan.identity) || a.offset.localeCompare(b.offset));
      entries.forEach(({ plan, offset }, index) => {
        const p = offset === "sourceOffset" ? plan.a : plan.b, side = offset === "sourceOffset" ? plan.sourceSide : plan.targetSide;
        const extent = ["top", "bottom"].includes(side) ? p.width : p.height;
        plan[offset] = (index - (entries.length - 1) / 2) * Math.min(12, (extent - 24) / Math.max(1, entries.length - 1));
      });
    }
    const port = (p, side, offset) => {
      const x = p.x + p.width / 2, y = p.y + p.height / 2;
      return side === "left" ? [p.x, y + offset] : side === "right" ? [p.x + p.width, y + offset] : side === "top" ? [x + offset, p.y] : [x + offset, p.y + p.height];
    };
    for (const [index, mouths] of boundaries) {
      const along = g.horizontal ? 0 : 1, cross = 1 - along, boundary = g.agentLanes[index].start;
      for (const mouth of mouths) {
        const { plan, role } = mouth;
        mouth.card = port(role === "source" ? plan.a : plan.b, plan[`${role}Side`], plan[`${role}Offset`]);
      }
      mouths.sort((a, b) => a.card[along] - b.card[along] || a.plan.identity.localeCompare(b.plan.identity) || a.role.localeCompare(b.role));
      // Average the two directional packings so an isolated overlap spreads
      // symmetrically along the divider. A 38px mouth gets 4px of clearance.
      let previous = -Infinity, next = Infinity;
      for (const mouth of mouths) previous = mouth.forward = Math.max(mouth.card[along], previous + 42);
      for (let i = mouths.length - 1; i >= 0; i--) {
        const { plan, role, card, forward } = mouths[i];
        next = Math.min(card[along], next - 42);
        const center = [...card]; center[cross] = boundary; center[along] = (forward + next) / 2;
        const points = [card];
        if (card[along] !== center[along]) {
          const bend = [...card]; bend[cross] = (card[cross] + boundary) / 2;
          const approach = [...bend]; approach[along] = center[along]; points.push(bend, approach);
        }
        points.push(center);
        if (role === "source") { plan.exitPath = points; plan.out = boundary; }
        else { plan.entryPath = points.reverse(); plan.into = boundary; }
      }
    }
    const direction = { left: [-1, 0], right: [1, 0], top: [0, -1], bottom: [0, 1] };
    // A stub's collision test depends only on its own card, side and offset,
    // not on which opposite port it will be paired with. Preserve tie order.
    const candidates = (p, preferred, offset) => {
      obstacles ??= graphRouteObstacles(g);
      const sides = [preferred, ...["left", "right", "top", "bottom"].filter((side) => side !== preferred)];
      const clear = [];
      for (const [rank, side] of sides.entries()) {
        const point = port(p, side, offset), stub = point.map((n, axis) => n + direction[side][axis] * 24);
        if (!obstacles.some((r) => stub[0] > r.left && stub[0] < r.right && stub[1] > r.top && stub[1] < r.bottom)) clear.push({ rank, side, point, stub });
      }
      return clear;
    };
    for (const plan of plans.values()) {
      if (plan.edge.normal || plan.route === "agent-portals") continue;
      const sources = candidates(plan.a, plan.sourceSide, plan.sourceOffset);
      if (!sources.length) continue;
      const targets = candidates(plan.b, plan.targetSide, plan.targetOffset);
      let bestScore = Infinity;
      for (const source of sources) for (const target of targets) {
        const start = source.point, end = target.point, preference = (source.rank + target.rank) * 8;
        if (Math.abs(start[0] - end[0]) + Math.abs(start[1] - end[1]) + preference >= bestScore) continue;
        const middle = orthogonalRoute(source.stub, target.stub, obstacles); if (!middle) continue;
        const points = compactRoute([start, ...middle, end]);
        const score = points.reduce((sum, p, i) => sum + (i ? Math.abs(p[0] - points[i - 1][0]) + Math.abs(p[1] - points[i - 1][1]) : 0), Math.max(0, points.length - 2) * 32 + preference);
        if (score >= bestScore) continue;
        bestScore = score; plan.points = points; plan.sourceSide = source.side; plan.targetSide = target.side;
      }
      if (plan.points) {
        plan.out = plan.into = Math.max(...plan.points.map((p) => p[g.horizontal ? 1 : 0]));
        plan.sourceCorridor = `graph:${plan.sourceSide}`; plan.targetCorridor = `graph:${plan.targetSide}`;
      }
    }
    return plans;
  };
  // Plan against the entire world, never the visible viewport or draw order.
  // A corridor owns five x coordinates shared by every kind of authored edge.
  const planLanes = (edges, g) => {
    if (g.view === "dag") return planGraphLanes(edges, g);
    const plans = new Map(), corridors = new Map(), overhead = new Map();
    const add = (map, key, value) => { if (!map.has(key)) map.set(key, []); map.get(key).push(value); };
    const compare = (a, b) => a.span - b.span || (a.identity < b.identity ? -1 : a.identity > b.identity ? 1 : 0);
    const top = Math.min(...[...g.positions.values()].map((p) => p.y));
    for (const edge of edges) {
      const a = g.positions.get(refKey(edge.source)), b = g.positions.get(refKey(edge.target)); if (!a || !b) continue;
      const vertical = edge.normal && a.col === b.col && b.y - a.y === g.rowHeight;
      const route = vertical ? "down" : a.col !== b.col ? "portals" : "overhead";
      const plan = { edge, a, b, route, span: Math.abs(b.y - a.y), identity: edgeIdentity(edge), sourceOffset: 0, targetOffset: 0, sourceLane: 0, targetLane: 0, track: 0 };
      plans.set(edge, plan);
      if (route === "overhead") { plan.top = a.col === b.col ? Math.min(a.y, b.y) : top; add(overhead, plan.top, plan); }
      if (route === "portals" && !edge.normal) { add(overhead, `exit:${a.col}:${a.row}`, plan); }
    }
    for (const entries of overhead.values()) entries.sort(compare).forEach((plan, rank) => { plan.track = rank % MAX_CONNECTIONS_PER_SIDE; });
    const reserve = (plan, key, side) => add(corridors, key, { plan, side });
    for (const plan of plans.values()) {
      const { a, b, route } = plan; plan.sy = a.y + 62 + plan.sourceOffset; plan.ty = b.y + 62 + plan.targetOffset;
      if (route === "down") continue;
      plan.sourceCorridor = `column:${a.col}:right`; plan.targetCorridor = `column:${b.col}:left`;
      if (plan.edge.normal) {
        // FIFO is not an authored lane: reserve a separate bus outside all five.
        plan.sourceCorridor = "fifo:" + plan.sourceCorridor; plan.targetCorridor = "fifo:" + plan.targetCorridor;
        plan.crossY = a.y - 22; plan.entryY = b.y - 22;
        continue;
      }
      plan.crossY = (route === "portals" ? a.y : plan.top) - 22 - plan.track * 12;
      plan.entryY = b.y - 22 - plan.track * 12;
      reserve(plan, plan.sourceCorridor, "sourceLane");
      reserve(plan, plan.targetCorridor, "targetLane");
    }
    for (const entries of corridors.values()) {
      entries.sort((a, b) => compare(a.plan, b.plan) || (a.side < b.side ? -1 : 1));
      // Overflow may share the farthest lane, never move a longer span left.
      entries.forEach((entry, rank) => { entry.plan[entry.side] = Math.min(rank, MAX_CONNECTIONS_PER_SIDE - 1); });
    }
    for (const plan of plans.values()) {
      const { a, b } = plan;
      plan.out = a.x + 252 + plan.sourceLane * 16;
      plan.into = b.x - 86 + plan.targetLane * 16;
      if (plan.edge.normal && plan.route === "portals") { plan.out = a.x + 328; plan.into = b.x - 98; }
    }
    return plans;
  };
  // Pure canvas-space geometry: real child and phase border boxes in source order.
  // Empty phases are annotations, never synthetic execution endpoints.
  const orderedTodoRoutes = ({ parent, children, phases, continuation = null }) => {
    if (!children.length) return { entry: [], links: [], exit: [] };
    const centerX = (rect) => (rect.left + rect.right) / 2;
    const centerY = (rect) => (rect.top + rect.bottom) / 2;
    const phaseFor = (child) => phases.find((phase) => child.left >= phase.left && child.right <= phase.right && child.top >= phase.top && child.bottom <= phase.bottom);
    const left = Math.min(...phases.map((rect) => rect.left)) - 24;
    const rail = centerX(parent), above = (parent.bottom + phases[0].top) / 2, first = children[0];
    // Phase titles are annotations: enter through the exterior gutter, never
    // through their text. Within a phase every ordered link is vertical.
    const entry = [[rail, parent.bottom], [rail, above], [left, above], [left, centerY(first)], [first.left, centerY(first)]];
    const links = [];
    for (let index = 1; index < children.length; index++) {
      const child = children[index - 1], next = children[index], phase = phaseFor(child);
      const source = [centerX(child), child.bottom];
      if (phase === phaseFor(next)) links.push([source, [centerX(next), next.top]]);
      else {
        const below = phase.bottom + 12;
        links.push([source, [source[0], below], [left, below], [left, centerY(next)], [next.left, centerY(next)]]);
      }
    }
    if (!continuation) return { entry, links, exit: [] };
    const last = children.at(-1), phase = phaseFor(last), x = centerX(last), below = phase.bottom + 12;
    if (phase !== phases.at(-1)) {
      const right = Math.max(...phases.map((bounds) => bounds.right)) + 24;
      return { entry, links, exit: [[x, last.bottom], [x, below], [right, below], [right, continuation[1]], continuation] };
    }
    return { entry, links, exit: [[x, last.bottom], [x, below], [continuation[0], below], continuation] };
  };
  const drawEdges = (previewEdge = null, lanes = null) => {
    const g = S.geometry; if (!g) return;
    g.todoExits = new Map();
    g.ownerRoutes = new Map();
    g.svg.replaceChildren(); g.canvas.style.setProperty("--graph-scale", S.zoom); for (const portal of g.canvas.querySelectorAll(".portal")) portal.remove();
    g.lanes = lanes ?? planLanes(previewEdge ? [...g.edges, previewEdge] : g.edges, g);
    const defs = svgEl("defs", {}), shimmer = svgEl("linearGradient", { id: "route-shimmer", gradientUnits: "userSpaceOnUse", x1: 0, y1: 0, x2: g.width, y2: g.height });
    for (const [offset, className] of [["0%", "shimmer-start"], ["50%", "shimmer-middle"], ["100%", "shimmer-end"]]) shimmer.append(svgEl("stop", { offset, class: className }));
    defs.append(shimmer);
    g.glows = svgEl("g", { "data-edge-layer": "glow" }); g.authored = svgEl("g", { "data-edge-layer": "authored" }); g.sequential = svgEl("g", { "data-edge-layer": "sequential" });
    g.hits = svgEl("g", { "data-edge-layer": "hits" });
    g.svg.append(defs, g.glows, g.sequential, g.authored, g.hits);
    if (g.view === "dag") {
      const childMarker = svgEl("marker", { id: "graph-arrow", viewBox: "0 0 10 10", refX: 10, refY: 5, markerWidth: 10, markerHeight: 10, markerUnits: "userSpaceOnUse", orient: "auto" });
      childMarker.append(svgEl("path", { d: "M 0 0 L 10 5 L 0 10 z", fill: "rgb(238,237,242)", stroke: "none" })); defs.append(childMarker);
      const canvasRect = g.canvas.getBoundingClientRect();
      const measure = (element) => {
        const rect = element.getBoundingClientRect();
        return { left: (rect.left - canvasRect.left) / S.zoom, top: (rect.top - canvasRect.top) / S.zoom, right: (rect.right - canvasRect.left) / S.zoom, bottom: (rect.bottom - canvasRect.top) / S.zoom };
      };
      const continuationOwners = new Set();
      for (const edge of g.edges) if (edge.normal && g.positions.has(refKey(edge.target))) continuationOwners.add(refKey(edge.source));
      const ownerPath = (owner, node) => {
        if (!g.ownerRoutes.has(owner)) g.ownerRoutes.set(owner, []);
        g.ownerRoutes.get(owner).push(node);
        g.sequential.append(node);
      };
      for (const [owner, group] of g.todoGroups) {
        // The child group is one unit of work inside the parent. Its rows are
        // not sequential Todo items or individually addressable routing nodes.
        const p = g.positions.get(owner), children = [...group.querySelectorAll(".todo-graph-phase")].flatMap((phase) =>
          phase.classList.contains("subagent-group") ? [measure(phase)] : [...phase.querySelectorAll(".todo-graph-item")].map(measure));
        const continuation = p.loop ? [p.x + p.width / 2, p.loop.y]
          : continuationOwners.has(owner)
            ? [p.x + p.width / 2, p.continuationY] : null;
        const routes = orderedTodoRoutes({ parent: { left: p.x, top: p.y, right: p.x + p.width, bottom: p.y + p.height }, children,
          phases: [...group.querySelectorAll(".todo-graph-phase")].map(measure), continuation });
        const append = (points) => {
          if (points.length) ownerPath(owner, svgEl("path", { d: roundedRoute(points), class: "todo-order-route", "marker-end": "url(#graph-arrow)" }));
        };
        append(routes.entry);
        for (const points of routes.links) append(points);
        if (p.loop) append(routes.exit);
        else if (routes.exit.length) g.todoExits.set(owner, routes.exit);
      }
      for (const [owner, p] of g.positions) {
        if (!p.loop) continue;
        const shape = graphLoopGeometry(p), { cx, cy, left, right, top, bottom, trueBadge, falseBadge, rail, entry, returnTip } = shape;
        const line = (points, arrow = false) => ownerPath(owner, svgEl("path", { d: roundedRoute(points), class: "task-loop-route", ...(arrow ? { "marker-end": "url(#graph-arrow)" } : {}) }));
        if (!p.checklist) line([entry, [cx, top]], true);
        line([[right, cy], [trueBadge.left, cy]], true);
        line([[trueBadge.left + trueBadge.width, cy], [rail, cy], [rail, returnTip[1]], returnTip], true);
        line([[cx, bottom], [cx, falseBadge.top]], true);
        ownerPath(owner, svgEl("rect", { x: left, y: top, width: right - left, height: bottom - top, class: "loop-outline" }));
      }
    }
    g.edges.forEach((edge, index) => drawEdge(edge, index));
    if (previewEdge) drawEdge(previewEdge, g.edges.length, true);
  };
  const drawEdge = (edge, index, previewOnly = false) => {
    const g = S.geometry, plan = g?.lanes.get(edge); if (!plan) return; const { a, b, route, sy, ty, out, into } = plan;
    const color = g.view === "dag" ? "rgb(238,237,242)" : edge.color || (previewOnly ? "#f5c2e7" : edge.normal ? "#89b4fa" : "#9399b2"); const markerId = g.view === "dag" ? "graph-arrow" : `arrow-${previewOnly ? "preview" : index}`; const cls = `${previewOnly ? "preview" : ""} ${edge.normal ? "sequential" : ""} ${route === "return" ? "loop" : ""} ${edge.connection?.id === S.selectedEdge ? "selected" : ""}`;
    const vertical = route === "down";
    const sourceSide = !edge.normal && g.view === "dag" ? plan.sourceSide : vertical ? "bottom" : g.horizontal && route === "across" ? a.loop || a.checklist ? "bottom" : "right" : g.horizontal && plan.side === "bottom" ? "right" : plan.side || "right";
    const targetSide = !edge.normal && g.view === "dag" ? plan.targetSide : vertical ? "top" : g.horizontal && (route === "across" || plan.side === "bottom") ? "left" : plan.side || "left";
    const layer = edge.normal ? g.sequential : g.authored;
    // A one-unit overlap seats the shaft inside the triangle's base in every direction.
    const arrowLength = 9;
    // Graph endpoints are border coordinates; only Kanban retains screen-space gaps.
    const clearance = g.view === "dag" ? 0 : 3 / S.zoom;
    if (g.view !== "dag") {
      const defs = svgEl("defs", { class: previewOnly ? "preview" : "" }); const marker = svgEl("marker", { id: markerId, viewBox: "0 0 10 10", refX: 1, refY: 5, markerWidth: 10, markerHeight: 10, markerUnits: "userSpaceOnUse", orient: "auto" }); marker.append(svgEl("path", { d: "M 0 0 L 10 5 L 0 10 z", fill: color, stroke: "none" })); defs.append(marker); g.svg.append(defs);
    }
    const path = (points, arrow = false, destination = false) => {
      const falseBadge = edge.normal && a.loop ? graphLoopGeometry(a).falseBadge : null;
      const exit = falseBadge
        ? [[a.x + a.width / 2, falseBadge.top + falseBadge.height], [a.x + a.width / 2, a.continuationY]]
        : edge.normal && g.todoExits.get(refKey(edge.source));
      if (exit?.length) points = [...exit, ...points.slice(1)];
      let tip;
      if (arrow) {
        const end = points.at(-1), before = points.at(-2), length = Math.hypot(end[0] - before[0], end[1] - before[1]);
        // Destination coordinates are the outside edge of the card's border box.
        const gap = destination ? clearance : 0;
        tip = end.map((value, axis) => value - (value - before[axis]) * gap / length);
        if (g.view !== "dag") points[points.length - 1] = end.map((value, axis) => value - (value - before[axis]) * (arrowLength + gap) / length);
      }
      const d = roundedRoute(points); const attributes = { "data-connection-id": edge.connection?.id || "", "data-edge-id": edge.id, "data-source-ref": refKey(edge.source), "data-source-side": sourceSide, "data-target-side": targetSide, "data-route": route, "data-source-offset": plan.sourceOffset, "data-target-offset": plan.targetOffset, "data-span": plan.span, "data-source-lane": plan.sourceLane, "data-target-lane": plan.targetLane, "data-source-corridor": plan.sourceCorridor || "", "data-target-corridor": plan.targetCorridor || "", "data-source-lane-x": out, "data-target-lane-x": into };
      if (edge.connection || previewOnly) g.glows.append(svgEl("path", { d, class: `edge-glow ${cls}`, ...attributes, "stroke-width": 10 / S.zoom }));
      const p = svgEl("path", { d, class: `edge-path ${cls}`, ...attributes, ...(destination ? { "data-target-ref": refKey(edge.target) } : {}), ...(arrow ? { "marker-end": `url(#${markerId})` } : {}) }); p.style.setProperty("--edge", color); layer.append(p);
      if (!previewOnly && edge.connection) { const hit = svgEl("path", { d: tip ? `${d} L ${tip[0]} ${tip[1]}` : d, class: "edge-hit", ...attributes, "stroke-width": 18 / S.zoom }); hit.style.strokeWidth = `${18 / S.zoom}px`; hit.addEventListener("click", (event) => { event.stopPropagation(); selectEdge(edge); }); bindEdgeHover(hit, edge.connection.id); g.hits.append(hit); }
      if (!previewOnly && edge.normal && S.view === "dag" && !nativeRef(edge.source) && !nativeRef(edge.target)) {
        layer.append(svgEl("path", { d: tip ? `${d} L ${tip[0]} ${tip[1]}` : d, class: "fifo-drop-hit", "data-source-task-id": edge.source.task_id, "data-target-task-id": edge.target.task_id }));
      }
    };
    const portal = (x, y, side, ink = color, hint = null) => {
      const p = el("button", undefined, `portal ${previewOnly ? "preview" : ""}`);
      const graphPortal = route === "agent-portals";
      p.type = "button"; p.style.left = `${graphPortal ? x : x - 5}px`; p.style.top = `${graphPortal ? y : y - 11}px`;
      if (graphPortal) p.classList.add("owner-portal");
      p.style.setProperty("--edge", ink);
      setTooltip(p, hint ?? `${side} ${edge.label}: ${titleFor(edge.source)} → ${titleFor(edge.target)}`);
      p.setAttribute("aria-label", p.dataset.tooltip);
      p.dataset.connectionId = edge.connection?.id || ""; p.dataset.edgeId = edge.id;
      p.dataset.side = side === "Exit" ? sourceSide : targetSide;
      p.append(el("span", previewOnly ? "new" : edge.id.slice(0, 4))); p.tabIndex = -1;
      p.disabled = previewOnly;
      p.addEventListener("click", (event) => { event.stopPropagation(); if (!previewOnly) selectEdge(edge); });
      bindEdgeHover(p, edge.connection?.id); g.canvas.append(p);
    };
    if (route === "agent-portals") {
      path(plan.exitPath); path(plan.entryPath, true, true);
      portal(...plan.exitPath.at(-1), "Exit", b.laneColor, `Destination: ${b.laneName} · ${b.taskLabel}`);
      portal(...plan.entryPath[0], "Entry", a.laneColor, `Origin: ${a.laneName} · ${a.taskLabel}`);
      return;
    }
    const gap = clearance, sx = a.x + (a.width || 230) + gap, tx = b.x;
    if (g.view === "dag" && !edge.normal && plan.points) { path(plan.points, true, true); return; }
    // A shared history band does not make neighboring cards successors. Route
    // former-owner continuations past intervening cards on the band's clear rail.
    if (g.view === "dag" && edge.normal && a.laneKey === "unassigned" && b.laneKey === a.laneKey && b.laneIndex > a.laneIndex + 1) {
      const lane = g.agentLanes.find((entry) => entry.key === a.laneKey), rail = lane.start + lane.thickness - 16;
      if (g.horizontal) {
        const start = a.loop || a.checklist ? [a.x + a.width / 2, a.continuationY] : [a.x + a.width, a.y + a.height / 2];
        const x = graphTaskRight(a) + 24, targetY = b.y + b.height / 2;
        path([start, [x, start[1]], [x, rail], [b.x - 32, rail], [b.x - 32, targetY], [b.x, targetY]], true, true);
      } else {
        const x = a.x + a.width / 2, targetX = b.x + b.width / 2;
        path([[x, a.continuationY], [x, a.continuationY + 16], [rail, a.continuationY + 16], [rail, b.y - 24], [targetX, b.y - 24], [targetX, b.y]], true, true);
      }
      return;
    }
    if (route === "across") {
      const start = a.loop || a.checklist ? [a.x + a.width / 2, a.continuationY] : [a.x + a.width, a.y + a.height / 2];
      const corridor = b.x - 64, targetY = b.y + b.height / 2;
      path([start, [corridor, start[1]], [corridor, targetY], [b.x, targetY]], true, true);
    } else if (g.horizontal && plan.side === "top") {
      path([[sy, a.y], [sy, out], [ty, out], [ty, b.y]], true, true);
    } else if (g.horizontal && plan.side === "bottom") {
      path([[a.x + a.width, sy], [plan.sourceX, sy], [plan.sourceX, out], [plan.targetX, out], [plan.targetX, ty], [b.x, ty]], true, true);
    } else if (vertical) {
      const start = [a.x + (a.width || 230) / 2, (a.continuationY ?? a.y + 124) + (g.view === "dag" && g.todoGroups.has(refKey(edge.source)) ? 0 : gap)];
      const end = [b.x + (b.width || 230) / 2, b.y], channel = b.y - 24;
      path(start[0] === end[0] ? [start, end] : [start, [start[0], channel], [end[0], channel], end], true, true);
    } else if (route === "return" || route === "forward") {
      const start = plan.side === "left" ? a.x - gap : sx, end = plan.side === "left" ? b.x : b.x + b.width;
      path([[start, sy], [out, sy], [out, ty], [end, ty]], true, true);
    } else if (route === "portals") {
      path([[sx, sy], [out, sy], [out, plan.crossY], [a.right, plan.crossY]], true);
      path([[b.left, plan.entryY], [into, plan.entryY], [into, ty], [tx, ty]], true, true); portal(a.right, plan.crossY, "Exit"); portal(b.left, plan.entryY, "Entry");
    } else {
      path([[sx, sy], [out, sy], [out, plan.crossY], [into, plan.crossY], [into, ty], [tx, ty]], true, true);
    }
  };
  const selectEdge = (edge) => {
    if (S.pick) return;
    clearSelection(); S.selectedEdge = edge.connection?.id || "";
    if (document.activeElement?.closest(".node-card")) $("board").focus({ preventScroll: true });
    render();
    if (!S.uncertain) message(edge.connection ? `Selected ${edge.label}. Edit (E) changes the saved connection group.` : edge.label);
  };
  const selectCard = (item) => {
    if (S.pick) {
      if (!S.pick.source) {
        S.pick.source = item.ref; S.selected = refKey(item.ref);
        if (item.task) S.agentFilter = taskAgentKey(item.task);
        $("board-help").textContent = "Choose a destination. Press Escape to cancel without saving.";
        renderAgentFilter(); captureProjectNavigation(); syncPick();
      } else if (!sameRef(S.pick.source, item.ref)) {
        const source = S.pick.source; cancelPick(); openConnection(source, item.ref);
      }
      return;
    }
    const binding = humanBinding();
    if (binding?.taskId === item.id && !currentHuman()) { S.humanDraft = binding; $("human-response").value = ""; }
    S.selected = refKey(item.ref); S.selectedEdge = "";
    if (item.task) S.agentFilter = taskAgentKey(item.task);
    render(); centerAgentLane(); captureProjectNavigation();
    if (!S.uncertain) message(`Selected ${item.title}. ${isNativeTask(item.task) ? nativeReadOnlyMessage : item.task?.execution_state === "running" ? "Editing is disabled while this task is running." : "Edit (E) opens this task."}`);
  };
  const syncPick = () => { document.body.classList.toggle("connecting", Boolean(S.pick)); for (const card of document.querySelectorAll(".node-card")) { card.setAttribute("aria-pressed", String(card.dataset.ref === S.selected)); card.classList.toggle("connection-source", Boolean(S.pick?.source) && card.dataset.ref === refKey(S.pick.source)); card.classList.toggle("connection-target", Boolean(S.hover) && card.dataset.ref === refKey(S.hover)); } controls(); };
  const preview = (ref) => { if (!S.pick?.source || !S.geometry) return; S.hover = ref && !sameRef(ref, S.pick.source) ? ref : null; drawEdges(S.hover ? { id: "preview", source: S.pick.source, target: S.hover, label: "Unsaved connection preview" } : null); syncPick(); };
  const cancelPick = () => { S.pick = null; S.hover = null; drawEdges(); $("board-help").textContent = boardHelp(); syncPick(); render(); };
  // Project/list identities own drafts. Read refreshes never submit or rewrite an intent.
  const todoProjects = new Map();
  const todoState = (projectId = S.selectedProjectId) => {
    if (!projectId) return null;
    if (!todoProjects.has(projectId)) todoProjects.set(projectId, {
      projectId, sources: [], bindings: [], lists: [], latestTaskLists: new Map(), workspace: null, sourceId: "", listId: "", scope: "project",
      bindingDrafts: new Map(), drafts: new Map(), transitions: new Map(), transitionErrors: new Map(), histories: new Map(),
      loaded: false, reading: false, epoch: 0, readAt: null, error: "", listEpoch: 0, listReadAt: null, listError: "",
    });
    return todoProjects.get(projectId);
  };
  const todoPath = (state, suffix) => `/api/projects/${encodeURIComponent(state.projectId)}/${suffix}`;
  const todoListPath = (state, id, suffix) => todoPath(state, `todo-lists/${encodeURIComponent(id)}/${suffix}`);
  const todoSource = (state) => state?.sources.find((source) => source.id === state.sourceId);
  const todoSourceBinding = (state) => state?.bindings.find((binding) => binding.source_id === state.sourceId);
  const todoList = (state) => state?.lists.find((list) => list.id === state.listId);
  const todoBindingDraft = (state) => state?.bindingDrafts.get(state.sourceId);
  const todoListDraft = (state) => state?.drafts.get(state.listId);
  const selectTodoList = (state, id) => {
    state.listId = id;
    const list = todoList(state);
    if (list && !state.drafts.has(list.id)) state.drafts.set(list.id, { sourceId: list.source_id, text: "", guards: todoListGuards(list), pending: null, result: null, terminal: false, message: "", error: false });
  };
  const readTodoLists = async (state) => {
    const epoch = ++state.listEpoch;
    try {
      const result = await request(todoPath(state, "todo-lists"));
      if (epoch !== state.listEpoch) return;
      state.lists = result.lists; state.listReadAt = Date.now(); state.listError = "";
      state.latestTaskLists.clear();
      for (const list of result.lists) if (list.task_id) state.latestTaskLists.set(list.task_id, list);
    } catch (error) {
      if (epoch === state.listEpoch) state.listError = `Couldn’t load native lists: ${error.message}. The lists shown are out of date.`;
    }
  };
  const todoUnresolved = (draft) => Boolean(draft?.pending && !draft.terminal);
  const todoListGuards = (list) => ({
    expected_revision: list.native_revision, expected_source_instance_id: list.source_instance_id,
    expected_branch_id: list.branch_id, expected_generation_id: list.generation_id,
  });
  const todoFreshRead = (state) => state?.loaded && !state.error && Date.now() - state.readAt < 45000;
  const todoBindingReason = (state, draft) => {
    const source = todoSource(state), binding = todoSourceBinding(state), workspace = state?.workspace;
    if (!todoFreshRead(state)) return "Refresh sources and project status before accepting a binding.";
    if (!source) return "Select a published source.";
    if (source.connection_state !== "live") return `Source was ${source.connection_state} at the last read; binding is unavailable.`;
    if (workspace?.status !== "ready" || projectDrafts.projects[state.projectId]?.pending) return "Wait until the project workspace is ready and all workspace changes are confirmed.";
    if (source.cwd !== workspace.cwd) return "The source working directory must exactly match the project’s configured working directory.";
    if (source.project_id && source.project_id !== state.projectId) return "This source is associated with a different project.";
    if (!draft?.guards || draft.guards.expected_source_sequence !== source.sequence
      || draft.guards.expected_workspace_revision !== workspace.revision
      || draft.guards.expected_revision !== (binding?.revision ?? null) || draft.bindingId !== (binding?.id ?? null)) return "The binding checks have changed. Review the source, workspace and binding, then select Use latest binding guards.";
    return "";
  };
  const todoEditReason = (state, list) => {
    if (!list) return "Select a list.";
    if (!todoFreshRead(state) || !todoListFreshRead(state)) return "Refresh the list, source and workspace before editing.";
    if (list.synchronization === "pending") return "This list is read-only until OMP confirms the saved snapshot.";
    if (!list.current) return "Historical lists are read-only. Select a current list to edit.";
    if (list.identity_ambiguous) return "This list is read-only because the native labels don’t uniquely identify the items.";
    if (list.synchronization !== "live") return `List synchronization is ${list.synchronization}. Native editing is unavailable.`;
    const source = state.sources.find((entry) => entry.id === list.source_id), snapshot = source?.snapshot;
    if (!source || source.connection_state !== "live" || snapshot.durability !== "committed" || snapshot.error !== null) return "Editing requires a saved snapshot from a live native source with no errors.";
    if (source.project_id !== state.projectId || snapshot.sourceInstanceId !== list.source_instance_id
      || snapshot.sessionId !== list.session_id || snapshot.branchId !== list.branch_id
      || snapshot.generationId !== list.generation_id || snapshot.revision !== list.native_revision || snapshot.present !== list.present) return "The source and the displayed list have different IDs or revisions. Refresh to continue. You can’t redirect this request to another list.";
    const binding = state.bindings.find((entry) => entry.id === list.binding_id), workspace = state.workspace;
    if (!binding?.active || binding.capability !== "edit" || binding.source_id !== source.id) return "This list needs an active edit binding. An observe binding is read-only.";
    if (workspace?.status !== "ready" || projectDrafts.projects[state.projectId]?.pending
      || source.cwd !== workspace.cwd || ["endpoint", "server_incarnation", "workspace_id", "cwd"].some((key) => binding.workspace[key] !== workspace[key])) return "The workspace must be ready. Its endpoint, server incarnation, ID and working directory must match the accepted binding.";
    if (todoUnresolved(state.bindingDrafts.get(source.id))) return "Confirm the outcome of the original binding request before sending a native operation.";
    for (const related of state.lists.filter((entry) => entry.source_id === source.id)) {
      if (!state.transitions.has(related.id) || state.transitionErrors.has(related.id)) return "Review this source’s transition history before editing.";
      if (state.transitions.get(related.id).some((entry) => ["pending", "uncertain"].includes(entry.outcome))) return "A change to this source is pending or unconfirmed. Refresh and check the transition history. Trackr won’t send another change.";
    }
    if ([...state.drafts.values()].some((draft) => draft.sourceId === source.id && todoUnresolved(draft))) return "A request for this source is unresolved. Refresh or replay the same request with its original UUID.";
    return "";
  };
  const todoOutcome = (transition) => {
    const receipt = transition.receipt;
    if (receipt && ["applied", "replayed"].includes(receipt.outcome) && receipt.snapshot.durability === "committed") return `Native acknowledged ${receipt.outcome} · accepted entry ${receipt.acceptedSourceEntryId ?? "none"} · receipt revision ${receipt.snapshot.revision}`;
    if (receipt) return `Native receipt ${receipt.outcome} · durability ${receipt.snapshot.durability}${receipt.reason ? ` · ${receipt.reason}` : ""}`;
    return `${transition.outcome} · ${transition.delivered ? "delivered; no native acknowledgement" : "not delivered; no native acknowledgement"}`;
  };
  const acceptTodoTransition = (state, transition) => {
    const rows = state.transitions.get(transition.list_id) || [];
    const index = rows.findIndex((entry) => entry.operation_id === transition.operation_id);
    if (index < 0) rows.push(transition); else rows[index] = transition;
    state.transitions.set(transition.list_id, rows);
    const draft = state.drafts.get(transition.list_id);
    if (draft?.pending?.body.operation_id === transition.operation_id) {
      draft.result = transition; draft.terminal = ["applied", "replayed", "rejected"].includes(transition.outcome);
      draft.error = ["rejected", "uncertain"].includes(transition.outcome);
      draft.message = `${todoOutcome(transition)}${transition.reason ? ` · ${transition.reason}` : ""}. Operation ${transition.operation_id}. Your draft is still available. No task or item status changed locally.`;
    }
  };
  const refreshTodos = async (force = false, state = todoState()) => {
    if (!state || isProvisionalProject(state.projectId) || (state.reading && !force)) return;
    const epoch = ++state.epoch;
    state.reading = true; if (state.projectId === S.selectedProjectId) todoControls();
    try {
      const [sources, bindings, , projects] = await Promise.all([
        request("/api/todo-sources"), request(todoPath(state, "todo-bindings")),
        readTodoLists(state), request("/api/projects"),
      ]);
      if (epoch !== state.epoch) return;
      state.sources = sources.sources; state.bindings = bindings.bindings;
      state.workspace = projects.projects.find((project) => project.id === state.projectId)?.workspace_binding ?? null;
      state.loaded = true; state.readAt = Date.now(); state.error = "";
      const list = todoList(state), ids = new Set(state.lists.filter((entry) => entry.source_id === list?.source_id).map((entry) => entry.id));
      for (const [id, draft] of state.drafts) if (todoUnresolved(draft)) ids.add(id);
      await Promise.all([...ids].map(async (id) => {
        try {
          const result = await request(todoListPath(state, id, "transitions"));
          if (epoch !== state.epoch) return;
          state.transitions.set(id, result.transitions); state.transitionErrors.delete(id);
          for (const transition of result.transitions) acceptTodoTransition(state, transition);
        } catch (error) { if (epoch === state.epoch) state.transitionErrors.set(id, error.message); }
      }));
    } catch (error) {
      if (epoch === state.epoch) state.error = `Todo refresh failed: ${error.message}. Showing the previous lists. Your drafts are safe, but editing is disabled.`;
    } finally {
      if (epoch === state.epoch) state.reading = false;
      if (state.projectId === S.selectedProjectId) { renderTodos(); renderBoard(); renderSelectedTodo(); renderInspectorAccent(); }
    }
  };
  const reviewTodoBinding = (state) => {
    const source = todoSource(state), binding = todoSourceBinding(state), draft = todoBindingDraft(state);
    if (!draft || (!source && !binding)) throw new Error("Select a source or retained binding first.");
    if (todoUnresolved(draft)) throw new Error("Replay the unresolved binding request first. Its UUID and contents must stay the same.");
    if (!todoFreshRead(state)) throw new Error("Refresh sources and project status before accepting new binding guards.");
    draft.guards = { expected_source_sequence: source?.sequence ?? null, expected_workspace_revision: state.workspace?.revision ?? null, expected_revision: binding?.revision ?? null };
    draft.bindingId = binding?.id ?? null; draft.pending = null; draft.terminal = false;
    draft.message = "Using the binding guards shown here. Check the source and requested capability before submitting."; draft.error = false;
  };
  const reviewTodoList = (state) => {
    const list = todoList(state), draft = todoListDraft(state);
    if (!list || !draft) throw new Error("Select a list first.");
    if (todoUnresolved(draft)) throw new Error("This change is still unconfirmed. Refresh or replay it with the same UUID. Don’t send a replacement request.");
    const reason = todoEditReason(state, list); if (reason) throw new Error(reason);
    draft.guards = todoListGuards(list); draft.pending = null; draft.result = null; draft.terminal = false; draft.error = false;
    draft.message = "Using the list guards shown here. Your JSON draft is unchanged and hasn’t been submitted.";
  };
  const performTodoRequest = async (state, draft, pending, kind) => {
    if (S.busy || S.uncertain || S.pick || S.drag) throw new Error("Finish the workspace action or check its outcome first.");
    if (!draft.pending) draft.pending = pending;
    const intent = draft.pending;
    if (!intent) throw new Error("There’s no saved request to replay.");
    ++state.epoch; state.reading = false; S.busy = true; draft.busy = true; controls(); renderTodos();
    try {
      const result = await send(intent.path, intent.method, intent.body, state.projectId);
      if (kind === "transition") {
        if (result?.operation_id !== intent.body.operation_id || result.list_id !== intent.listId || result.source_id !== draft.sourceId) throw new Error("Trackr couldn’t read the transition result. The original request is still available to check.");
        acceptTodoTransition(state, result);
      } else {
        if (!result?.id || result.project_id !== state.projectId || result.source_id !== intent.sourceId) throw new Error("Trackr couldn’t read the binding result. You can replay the original request.");
        upsert(state.bindings, result); draft.terminal = true; draft.error = false;
        draft.message = `Binding ${result.id} · revision ${result.revision} · ${result.active ? result.capability : "removed; history retained"}. Operation ${intent.body.operation_id} confirmed. This confirms the binding, not a change to the native list.`;
      }
    } catch (error) {
      draft.terminal = Boolean(error.rejected); draft.error = true;
      draft.message = `${error.rejected ? "Request rejected" : "Request outcome unknown"}: ${error.message}. Your draft and operation ${intent.body.operation_id} are still available.${error.rejected ? " Review the refreshed state before using new guards." : " Refresh the history or replay this request. You can’t use a new UUID."}`;
    } finally {
      draft.busy = false; S.busy = false; controls();
      await refreshTodos(true, state);
    }
  };
  const submitTodoBinding = async (remove = false) => {
    const state = todoState(), draft = todoBindingDraft(state), binding = todoSourceBinding(state);
    if (!draft) throw new Error("Select a source.");
    if (draft.pending) throw new Error("Review the previous result, then select Use latest binding guards. If the result is unknown, replay the original request.");
    let body, path, method;
    if (remove) {
      if (!todoFreshRead(state) || !binding?.active || draft.bindingId !== binding.id || draft.guards?.expected_revision !== binding.revision) throw new Error("Check the active binding and its current revision before removing it.");
      body = { expected_revision: draft.guards.expected_revision, operation_id: crypto.randomUUID() };
      path = todoPath(state, `todo-bindings/${encodeURIComponent(binding.id)}`); method = "DELETE";
    } else {
      const reason = todoBindingReason(state, draft); if (reason) throw new Error(reason);
      body = { source_id: state.sourceId, ...draft.guards, capability: draft.capability, operation_id: crypto.randomUUID() };
      path = todoPath(state, "todo-bindings"); method = "POST";
    }
    await performTodoRequest(state, draft, { path, method, body, sourceId: state.sourceId }, "binding");
  };
  const submitTodoOperation = async () => {
    const state = todoState(), list = todoList(state), draft = todoListDraft(state);
    if (!draft || draft.pending) throw new Error("Review the selected list, then select Use latest list guards before starting a new request.");
    const reason = todoEditReason(state, list); if (reason) throw new Error(reason);
    if (json(draft.guards) !== json(todoListGuards(list))) throw new Error("The native revision changed. Review the snapshot, then select Use latest list guards. Your draft is unchanged.");
    const operation = parse("todo-operation", "Native operation");
    if (!operation || Array.isArray(operation) || !["init", "append", "start", "done", "drop", "block", "unblock", "rm"].includes(operation.op)) throw new Error("Enter a JSON object with a supported op. Nothing was sent.");
    if (!list.present && operation.op !== "init") throw new Error("This native list doesn’t exist yet. Use init to create it.");
    await performTodoRequest(state, draft, {
      path: todoListPath(state, list.id, "transitions"), method: "POST", listId: list.id,
      body: { operation_id: crypto.randomUUID(), ...draft.guards, operation },
    }, "transition");
  };
  const readTodoHistory = async (more = false) => {
    const state = todoState(), list = todoList(state); if (!list) return;
    let history = state.histories.get(list.id);
    if (!history) { history = { events: [], next: null, loaded: false, reading: false, error: "" }; state.histories.set(list.id, history); }
    if (history.reading || (more && history.next === null)) return;
    history.reading = true; renderTodos();
    try {
      const result = await request(`${todoListPath(state, list.id, "history")}?limit=50${more ? `&cursor=${encodeURIComponent(history.next)}` : ""}`);
      history.events = more ? history.events.concat(result.events) : result.events;
      history.next = result.next_cursor; history.loaded = true; history.error = "";
    } catch (error) { history.error = `Couldn’t load history: ${error.message}. Showing previously loaded history.`; }
    finally { history.reading = false; if (state.projectId === S.selectedProjectId) renderTodos(); }
  };
  const todoOptions = (select, entries, value, empty) => {
    const key = json([entries, value, empty]);
    if (select.dataset.todoKey !== key) { options(select, entries, value, empty); select.dataset.todoKey = key; }
  };
  const todoRecords = (root, records, empty) => {
    const key = json(records); if (root.dataset.todoKey === key) return;
    const open = new Set([...root.querySelectorAll("details[open]")].map((record) => record.dataset.recordId));
    const focusId = root.contains(document.activeElement) ? document.activeElement.closest("details")?.dataset.recordId : null;
    root.replaceChildren(...records.map(([id, label, value]) => {
      const record = el("details"); record.dataset.recordId = String(id); record.open = open.has(String(id));
      record.append(el("summary", label), el("pre", json(value))); return record;
    }));
    if (!records.length) root.append(el("p", empty, "muted"));
    root.dataset.todoKey = key;
    if (focusId) [...root.children].find((record) => record.dataset.recordId === focusId)?.querySelector("summary")?.focus({ preventScroll: true });
  };
  const todoCounts = (phases) => {
    const count = phases.reduce((sum, phase) => { for (const key of ["closed", "completed", "abandoned", "total"]) sum[key] += phase[key]; return sum; }, { closed: 0, completed: 0, abandoned: 0, total: 0 });
    return `${count.closed}/${count.total} closed · ${count.completed} completed · ${count.abandoned} abandoned`;
  };
  const renderTodoPhases = (list) => {
    const root = $("todo-phases"), key = json([list.id, list.present, list.phases]);
    if (root.dataset.todoKey === key) return;
    root.replaceChildren();
    for (const phase of list.phases) {
      const section = el("section", undefined, "todo-phase");
      section.append(el("h4", phase.title), el("p", `Phase ID ${phase.id}`, "todo-phase-identity"), el("p", todoCounts([phase]), "muted"));
      const items = el("ol", undefined, "todo-items");
      for (const item of phase.items) {
        const row = el("li", undefined, "todo-item"); row.dataset.status = item.status;
        row.append(el("strong", item.status), el("p", item.content, "todo-content"), el("span", `Item ID ${item.id}`, "todo-item-identity"));
        if (item.blocker !== null) row.append(el("p", `Blocker: ${item.blocker}`, "todo-blocker warning"));
        if (item.execution) {
          const execution = el("details"), assignment = item.execution.assignment;
          execution.append(el("summary", `Configured execution · ${assignment.agent} · ${assignment.model}`), el("p", `Authored item ID ${item.execution.definition_item_id}`, "todo-item-identity"), el("pre", assignment.instructions), el("p", "This assignment describes who should run the item. OMP tracks checklist status. The assignment alone doesn’t show that the item succeeded.", "muted"));
          row.append(execution);
        } else row.append(el("p", "No specialist assigned. The root agent runs this item. The native status doesn’t confirm that the item was dispatched.", "muted"));
        items.append(row);
      }
      section.append(items);
      if (!phase.items.length) section.append(el("p", "Empty native phase (retained).", "muted"));
      root.append(section);
    }
    if (!list.phases.length) root.append(el("p", list.present ? "This native list has no phases." : "This native list doesn’t exist yet. You can only use init to create it.", "muted"));
    root.dataset.todoKey = key;
  };
  const renderTodos = () => {
    const state = todoState(), list = todoList(state), source = todoSource(state), binding = todoSourceBinding(state), bindingDraft = todoBindingDraft(state), draft = todoListDraft(state);
    $("todo-project").textContent = state ? `Project ${state.projectId}\n${bindingSummary()}` : "Select a project to read native todos.";
    $("todo-read-status").textContent = state?.error || state?.listError || (state?.reading ? "Loading public snapshots and saved transitions without making changes." : state?.readAt ? `Observed ${new Date(state.readAt).toLocaleString()}${todoFreshRead(state) ? "" : " · snapshot is old; refresh before editing"}. Source status is as of that time. Your drafts and request UUIDs are unchanged.` : "Open Todos or Refresh todos to read sources and project lists.");
    $("todo-read-status").classList.toggle("failure", Boolean(state?.error || state?.listError));
    const sources = new Map((state?.sources || []).map((entry) => [entry.id, `${entry.title} · ${entry.connection_state} · ${entry.id} · ${entry.project_id ? `project ${entry.project_id}` : "unbound"}`]));
    for (const entry of state?.bindings || []) if (!sources.has(entry.source_id)) sources.set(entry.source_id, `Retained binding source unavailable · ${entry.source_id}`);
    if (state?.sourceId && !sources.has(state.sourceId)) sources.set(state.sourceId, `Selected source unavailable · ${state.sourceId}`);
    todoOptions($("todo-source"), [...sources], state?.sourceId, "Select a source");
    $("todo-capability").value = bindingDraft?.capability || "observe";
    $("todo-bind-reason").textContent = todoBindingReason(state, bindingDraft) || (todoUnresolved(bindingDraft) ? "The binding request is still unconfirmed. Replay resends it with the same UUID and contents. You can’t send a new request yet." : bindingDraft?.pending ? "Binding result saved. Select Use latest binding guards before making another change." : "Ready to bind this source with the selected capability. This won’t start work or link a managed task.");
    $("todo-source-identity").textContent = source ? [
      `Source ${source.id} · ${source.title}`, `Connection ${source.connection_state} at last read · sequence ${source.sequence}`,
      `Instance ${source.snapshot.sourceInstanceId} · session ${source.snapshot.sessionId}`, `Session file ${source.snapshot.sessionFile ?? "none"}`,
      `Branch ${source.snapshot.branchId} · generation ${source.snapshot.generationId ?? "none"}`, `Native revision ${source.snapshot.revision} · ${source.snapshot.durability} · ${source.snapshot.present ? "present" : "absent"}`,
      `Cwd ${source.cwd}`, `Project association ${source.project_id ?? "none"}`,
      binding ? `Binding ${binding.id} · revision ${binding.revision} · ${binding.active ? binding.capability : "inactive"}` : "No binding in this project",
      source.snapshot.error ? `Native error: ${source.snapshot.error}` : "",
    ].filter(Boolean).join("\n") : binding ? `Source unavailable. Binding ${binding.id} · revision ${binding.revision} · ${binding.active ? binding.capability : "inactive"}` : "No source selected.";
    $("todo-source-snapshot").textContent = source ? json(source.snapshot) : "No public source snapshot available.";
    $("todo-bind-guards").textContent = bindingDraft?.guards ? json({ project_id: state.projectId, source_id: state.sourceId, binding_id: bindingDraft.bindingId, ...bindingDraft.guards, capability: bindingDraft.capability, ...(bindingDraft.pending ? { retained_request: bindingDraft.pending } : {}) }) : "Select a source and review its binding guards.";
    message(bindingDraft?.message || "", Boolean(bindingDraft?.error), "todo-bind-message");
    todoRecords($("todo-bindings"), (state?.bindings || []).map((entry) => [entry.id, `${entry.active ? entry.capability : "removed"} · source ${entry.source_id} · revision ${entry.revision}`, entry]), "No explicit bindings for this project.");
    $("todo-list-scope").value = state?.scope || "project";
    const task = selected()?.task, lists = (state?.lists || []).filter((entry) => state.scope !== "task" || entry.task_id === task?.id);
    if (list && !lists.includes(list)) lists.unshift(list);
    const entries = lists.map((entry) => [entry.id, `${entry.synchronization === "pending" ? "PENDING ACKNOWLEDGEMENT" : entry.current ? "CURRENT" : "HISTORICAL"} · ${entry.present ? "present" : "ABSENT / init target"} · ${entry.synchronization} · ${entry.task_id ? S.tasks.find((task) => task.id === entry.task_id)?.title || entry.task_id : "observed project source"} · ${entry.id}`]);
    if (state?.listId && !list) entries.unshift([state.listId, `Retained draft · list unavailable ${state.listId}`]);
    todoOptions($("todo-list"), entries, state?.listId, "Select a list to inspect");
    $("todo-list-help").textContent = `${state?.scope === "task" ? task ? `Filtering by task ${task.id}. ` : "Select an ordinary task on the board. " : "All current and historical project lists, including sources without a task. "}${list && state.scope === "task" && list.task_id !== task?.id ? "Your selected list is outside this filter. Trackr hasn’t changed your selection. " : ""}${!lists.length ? "No matching lists. Bind an observed source above. If its saved snapshot has no list, you can create one with init." : "Select a list by UUID. Refreshing won’t switch you to a newer generation."}`;
    $("todo-list-inspector").hidden = !list;
    const draftKey = `${state?.projectId || ""}:${state?.listId || ""}`;
    if ($("todo-operation").dataset.draftKey !== draftKey) { $("todo-operation").value = draft?.text || ""; $("todo-operation").dataset.draftKey = draftKey; }
    if (list) {
      const activeBinding = state.bindings.find((entry) => entry.id === list.binding_id), activeSource = state.sources.find((entry) => entry.id === list.source_id);
      const lifecycle = list.synchronization === "pending" ? "Pending native acknowledgement" : list.current ? "Current" : "Historical";
      $("todo-list-heading").textContent = `${lifecycle} · ${list.present ? "native todo list" : "no committed native list in this projection"}`;
      $("todo-list-identity").textContent = [
        `List ${list.id} · ${lifecycle} · ${list.synchronization} at last read`,
        `Project ${list.project_id} · task ${list.task_id ?? "none"}`,
        `Source ${list.source_id} · instance ${list.source_instance_id}`,
        `Session ${list.session_id} · branch ${list.branch_id} · generation ${list.generation_id ?? "none"}`,
        `Native revision ${list.native_revision} · source sequence ${list.source_sequence} · durability ${activeSource?.snapshot.durability ?? "unavailable"}`,
        `Binding ${list.binding_id} · revision ${activeBinding?.revision ?? "unavailable"} · capability ${activeBinding?.active ? activeBinding.capability : "inactive"}`,
        `Identity ${list.identity_ambiguous ? "AMBIGUOUS — read-only" : "stored stable UUIDs"}`,
      ].join("\n");
      $("todo-list-counts").textContent = list.present ? `${todoCounts(list.phases)}. Closed includes abandoned items, not just successful work.` : list.synchronization === "pending" ? "OMP hasn’t confirmed initialization yet. This doesn’t mean the work is complete." : "No native list existed at the last check. This is different from an empty list.";
      renderTodoPhases(list);
      const reason = todoEditReason(state, list), stale = draft && json(draft.guards) !== json(todoListGuards(list));
      $("todo-edit-reason").textContent = reason || (draft?.pending ? "Review the previous result, then select Use latest list guards to start a new request." : stale ? "Your draft is out of date. Review this snapshot, then select Use latest list guards. Your JSON is unchanged." : list.present ? "The edit binding and live snapshot are ready. The server rechecks all guards. Items change only after OMP confirms the operation." : "No native list yet. Use init to create one.");
      $("todo-operation-guards").textContent = draft ? json({ list_id: list.id, ...draft.guards, ...(draft.pending ? { retained_request: draft.pending.body } : {}) }) : "No operation draft selected.";
      message(draft?.message || "", Boolean(draft?.error), "todo-operation-message");
      const related = state.lists.filter((entry) => entry.source_id === list.source_id);
      const transitions = related.flatMap((entry) => state.transitions.get(entry.id) || []);
      const evidenceErrors = related.flatMap((entry) => state.transitionErrors.has(entry.id) ? [`${entry.id}: ${state.transitionErrors.get(entry.id)}`] : []);
      $("todo-transition-status").textContent = evidenceErrors.length ? `Couldn’t load transitions: ${evidenceErrors.join("; ")}. Showing the previous records. Editing is disabled.` : related.some((entry) => !state.transitions.has(entry.id)) ? "Refresh to see the transition history." : `Saved transitions across this source’s lists: ${transitions.length}. Pending or delivered doesn’t mean OMP has confirmed the change.`;
      todoRecords($("todo-transitions"), transitions.map((entry) => [entry.operation_id, `${entry.outcome} · ${todoOutcome(entry)} · ${entry.operation_id} · list ${entry.list_id}`, entry]), "No saved transitions for this source.");
      const history = state.histories.get(list.id);
      $("todo-history-message").textContent = history?.error || (history?.reading ? "Loading history…" : history?.loaded ? `${history.events.length} events loaded, oldest first.${history.next === null ? " End of available history." : " Another page is available."}` : "Load history to review it. Automatic refresh won’t replace the page you’re reading.");
      todoRecords($("todo-history"), (history?.events || []).map((event) => [event.id, `Event ${event.id} · ${event.kind} · source sequence ${event.source_sequence} · ${new Date(event.at_ms).toLocaleString()}`, event]), "No history page loaded.");
    }
    todoControls();
  };
  const todoControls = () => {
    const state = todoState(), list = todoList(state), draft = todoListDraft(state), bindingDraft = todoBindingDraft(state), binding = todoSourceBinding(state);
    const lock = S.busy || S.uncertain || Boolean(S.pick) || Boolean(S.drag), readLock = S.busy || Boolean(S.pick) || Boolean(S.drag);
    $("open-todos").disabled = readLock;
    $("inspector-tab-todos").disabled = readLock;
    $("todo-refresh").disabled = readLock || !state || state.reading;
    for (const id of ["todo-source", "todo-list", "todo-list-scope"]) $(id).disabled = readLock || !state;
    $("todo-capability").disabled = lock || !bindingDraft || todoUnresolved(bindingDraft);
    $("todo-bind-review").disabled = lock || !bindingDraft || !todoFreshRead(state) || todoUnresolved(bindingDraft);
    $("todo-bind-submit").disabled = lock || !bindingDraft || Boolean(bindingDraft.pending) || Boolean(todoBindingReason(state, bindingDraft));
    $("todo-unbind").disabled = lock || !todoFreshRead(state) || !binding?.active || !bindingDraft?.guards || Boolean(bindingDraft.pending) || bindingDraft.bindingId !== binding.id || bindingDraft.guards.expected_revision !== binding.revision;
    $("todo-bind-replay").hidden = !todoUnresolved(bindingDraft); $("todo-bind-replay").disabled = lock;
    $("todo-operation").disabled = readLock || !draft;
    $("todo-operation-review").disabled = lock || !draft || todoUnresolved(draft) || Boolean(todoEditReason(state, list));
    $("todo-operation-submit").disabled = lock || !draft || Boolean(draft.pending) || !draft.text.trim() || Boolean(todoEditReason(state, list)) || json(draft.guards) !== json(todoListGuards(list));
    $("todo-operation-replay").hidden = !todoUnresolved(draft) || Boolean(draft.result); $("todo-operation-replay").disabled = lock;
    const history = state?.histories.get(state.listId);
    $("todo-history-refresh").disabled = readLock || !list || Boolean(history?.reading);
    $("todo-history-more").hidden = !history?.loaded || history.next === null;
    $("todo-history-more").disabled = readLock || Boolean(history?.reading);
  };
  const todoAttempt = (kind, action) => async (event) => {
    event?.preventDefault();
    try { await action(); }
    catch (error) {
      const state = todoState(), draft = kind === "binding" ? todoBindingDraft(state) : todoListDraft(state);
      if (draft) { draft.message = error.message; draft.error = true; }
      message(error.message, true, kind === "binding" ? "todo-bind-message" : "todo-operation-message");
    }
    renderTodos();
  };
  const inspectorResizeBlocked = () => S.busy || S.uncertain || S.drag || S.pick || $("inspector").inert || Boolean(document.querySelector("dialog[open]"));
  const inspectorHeightBounds = () => {
    const workspace = $("inspector").parentElement, board = $("board"), boardPanel = board.closest(".board-panel");
    const gap = parseFloat(getComputedStyle(workspace).rowGap) || 0;
    const minimum = Math.max(144, document.querySelector(".inspector-tabs").offsetHeight + document.querySelector(".inspector-heading").offsetHeight + 74);
    // After Graph → Kanban the heading and help can overflow the previous
    // panel height. Reserve their full extent, not the old flex allocation.
    const boardChrome = Math.max(0, boardPanel.scrollHeight - board.offsetHeight);
    const footer = $("main-footer"), footerStyle = getComputedStyle(footer);
    const footerHeight = footer.offsetHeight + (parseFloat(footerStyle.marginTop) || 0);
    const bottom = parseFloat(getComputedStyle(document.body).paddingBottom) || 0;
    const top = workspace.getBoundingClientRect().top + window.scrollY;
    // Tiny windows scroll the document instead of clipping either header or the
    // action legend. Keep a real board viewport and some inspector content.
    const available = (window.visualViewport?.height || innerHeight) - top - footerHeight - bottom;
    const height = Math.max(minimum + gap + boardChrome + 128, available);
    return { minimum, maximum: height - gap - boardChrome - 128, height };
  };
  const layoutInspector = () => {
    const bounds = inspectorHeightBounds(), inspector = $("inspector"), grip = $("inspector-resize");
    const height = Math.max(bounds.minimum, Math.min(bounds.maximum, S.inspectorHeight));
    const workspaceHeight = `${bounds.height}px`, inspectorHeight = `${height}px`;
    if (inspector.parentElement.style.getPropertyValue("--workspace-height") !== workspaceHeight) inspector.parentElement.style.setProperty("--workspace-height", workspaceHeight);
    if (inspector.style.getPropertyValue("--inspector-height") !== inspectorHeight) inspector.style.setProperty("--inspector-height", inspectorHeight);
    grip.setAttribute("aria-valuemin", String(Math.round(bounds.minimum)));
    grip.setAttribute("aria-valuemax", String(Math.round(bounds.maximum)));
    grip.setAttribute("aria-valuenow", String(Math.round(height)));
    grip.setAttribute("aria-valuetext", `${Math.round(height)} pixels high; Up grows, Down shrinks`);
    return { ...bounds, rendered: height };
  };
  const finishInspectorResize = (event) => {
    const resize = S.inspectorResize;
    if (!resize || (event && event.pointerId !== resize.pointerId)) return;
    S.inspectorResize = null;
    suppressDragClick = true;
    const grip = $("inspector-resize");
    grip.removeAttribute("data-resizing"); document.body.classList.remove("inspector-resizing");
    if (grip.hasPointerCapture(resize.pointerId)) grip.releasePointerCapture(resize.pointerId);
  };
  const beginInspectorResize = (event) => {
    if (event.target !== $("inspector-resize") && event.target.parentElement !== $("inspector-resize")) return;
    if (event.button !== 0 || !event.isPrimary || S.inspectorResize || inspectorResizeBlocked()) return;
    event.preventDefault(); event.stopPropagation();
    const grip = $("inspector-resize"), bounds = layoutInspector();
    grip.setPointerCapture(event.pointerId);
    S.inspectorResize = { pointerId: event.pointerId, y: event.clientY, height: bounds.rendered };
    grip.dataset.resizing = "true"; document.body.classList.add("inspector-resizing");
    grip.focus({ preventScroll: true });
  };
  const moveInspectorResize = (event) => {
    const resize = S.inspectorResize;
    if (!resize || event.pointerId !== resize.pointerId) return;
    if (inspectorResizeBlocked() || !(event.buttons & 1)) { finishInspectorResize(event); return; }
    event.preventDefault(); event.stopPropagation();
    const bounds = inspectorHeightBounds();
    S.inspectorHeight = Math.max(bounds.minimum, Math.min(bounds.maximum, resize.height + resize.y - event.clientY));
    layoutInspector();
  };
  const resizeInspectorKey = (event) => {
    if (event.defaultPrevented || event.isComposing || event.ctrlKey || event.metaKey || event.shiftKey || !["ArrowUp", "ArrowDown"].includes(event.key)) return;
    if (!event.altKey) return;
    if (S.inspectorResize || inspectorResizeBlocked()) return;
    event.preventDefault(); event.stopImmediatePropagation();
    const bounds = layoutInspector();
    S.inspectorHeight = Math.max(bounds.minimum, Math.min(bounds.maximum, bounds.rendered + (event.key === "ArrowUp" ? 24 : -24)));
    layoutInspector();
  };
  const markFooterTab = (tab, active) => {
    tab.setAttribute("aria-selected", String(active)); tab.tabIndex = active ? 0 : -1;
  };
  const bindFooterTabs = (group, activate) => {
    const tabs=[...group.querySelectorAll('[role="tab"]')];
    for (const tab of tabs) {
      tab.addEventListener("click",()=>activate(tab,false));
      tab.addEventListener("keydown",event=>{
        if (event.altKey || event.metaKey || event.ctrlKey || event.shiftKey || event.isComposing) return;
        const next = event.key === "Home" ? 0 : event.key === "End" ? tabs.length - 1 : null;
        if(next!==null){ event.preventDefault(); if(!tabs[next].disabled) tabs[next].focus(); }
      });
    }
  };
  const selectInspectorTab = (name, focus = false) => {
    if (name === "context" && workspaceContextUnavailable()) return;
    for (const tab of document.querySelectorAll("[data-inspector-tab]")) {
      const active = tab.dataset.inspectorTab === name;
      markFooterTab(tab,active);
      $(tab.getAttribute("aria-controls")).hidden = !active;
      if (active && focus) tab.focus();
    }
    $("inspector-edit").hidden = name === "activity" || name === "todos";
    $("activity-filter-label").hidden = name !== "activity";
    if (name === "todos") { renderTodos(); void refreshTodos(); }
  };
  const renderTaskActivity = () => {
    const item = selected(), entries = [], root = $("task-activity"), filter = $("activity-filter").value;
    if (item?.task?.execution_output != null) entries.push({ kind: "execution", title: "Execution output", value: item.task.execution_output });
    if (item?.task?.execution_error != null) entries.push({ kind: "error", title: "Execution error", value: item.task.execution_error });
    if (item) for (const decision of S.decisions.filter((decision) => sameRef(decision.source, item.ref))) entries.push({ kind: decision.error ? "error" : "routing", title: `Routing · ${decision.status} · ${decision.id.slice(0, 8)}`, value: json(decision) });
    const visible = entries.filter((entry) => filter === "all" || entry.kind === filter);
    $("activity-heading").textContent = `▤ Activity Log (${visible.length})`;
    root.replaceChildren(...visible.map((entry) => {
      const record = el("details"); record.append(el("summary", entry.title), el("pre", entry.value)); return record;
    }));
    if (!visible.length) root.append(el("p", entries.length ? "No activity matches this filter." : "No retained activity records for this task.", "inspector-empty"));
  };
  const renderInspectorConnections = (item) => {
    const incoming = [], outgoing = [];
    if (item) {
      for (const connection of S.connections) for (const option of connection.configuration.options) {
        const row = { connection, source: connection.configuration.source, target: option.target, label: connection.configuration.kind, id: connection.id };
        if (sameRef(row.target, item.ref)) incoming.push(row);
        if (sameRef(row.source, item.ref)) outgoing.push(row);
      }
    }
    $("inspector-connection-count").textContent = `(${incoming.length + outgoing.length})`;
    for (const [side, rows] of [["incoming", incoming], ["outgoing", outgoing]]) {
      $(side + "-heading").textContent = `⌄ ${side === "incoming" ? "Incoming" : "Outgoing"} (${rows.length})`;
      const root = $("inspector-" + side); root.replaceChildren();
      for (const row of rows) {
        const record = el("details", undefined, "inspector-connection-row"), summary = el("summary");
        summary.append(el("span", side === "incoming" ? "IN" : "OUT", "connection-direction"), el("span", side === "incoming" ? "←" : "→"), el("span", row.label), el("span", titleFor(side === "incoming" ? row.source : row.target)), el("small", `[${row.id.slice(0, 8)}]`));
        const actions = el("div", undefined, "inspector-connection-actions"), more = el("button", "⋮", "connection-more");
        more.type = "button"; more.setAttribute("aria-label", "Connection actions"); more.setAttribute("aria-expanded", "false");
        more.addEventListener("click", (event) => {
          event.preventDefault(); event.stopPropagation(); record.open = !record.open;
          if (record.open) actions.querySelector("button")?.focus({ preventScroll: true });
        });
        record.addEventListener("toggle", () => more.setAttribute("aria-expanded", String(record.open)));
        summary.append(more);
        record.append(summary, actions, el("pre", json(row.connection)));
        const endpoint = side === "incoming" ? row.source : row.target, endpointItem = items().find((entry) => sameRef(entry.ref, endpoint));
        if (endpointItem) {
          const follow = el("button", "Go to endpoint"); follow.type = "button";
          follow.addEventListener("click", () => followBoardRef(endpoint)); actions.append(follow);
        }
        const inspect = el("button", "Select connection"); inspect.type = "button";
        inspect.addEventListener("click", () => { S.selected = ""; S.selectedEdge = row.connection.id; render(); });
        actions.append(inspect);
        if (!nativeRef(row.connection.configuration.source) && !row.connection.configuration.options.some((option) => nativeRef(option.target))) {
          const edit = el("button", "Edit connection"); edit.type = "button";
          edit.addEventListener("click", () => { S.selected = ""; S.selectedEdge = row.connection.id; render(); $("edit-task").click(); });
          actions.append(edit);
        }
        root.append(record);
      }
      if (!rows.length) root.append(el("p", `No ${side} connections.`, "inspector-empty"));
    }
  };
  const renderSelectedTodo = () => {
    const item = selected(), projection = taskTodoProjection(item), root = $("selected-todo");
    root.hidden = !projection;
    if (!projection) return;
    $("selected-todo-status").textContent = `${projection.label}. Checklist items run in order within this task, not as separate tasks in the queue.`;
    const native = projection.native;
    $("selected-todo-open").hidden = !native;
    $("selected-todo-open").textContent = native?.present ? "View native checklist" : "View missing checklist details";
    const preview = $("selected-todo-preview"), key = json([item.id, projection.phases, Boolean(native), projection.observed]);
    preview.hidden = Boolean(native);
    if (!native && preview.dataset.todoKey !== key) {
      preview.replaceChildren(el("summary", projection.observed ? "Full observed OMP checklist · read-only session journal" : "Full plan preview · not confirmation from OMP"));
      if (projection.observed) preview.append(el("p", `Generation ${projection.observed.generation_id} · source entry ${projection.observed.source_entry_id}. This record covers only this prompt. It doesn’t grant permission to edit TodoList.`, "muted"));
      for (const phase of projection.phases) {
        const section = el("section", undefined, "todo-phase"), rows = el("ol", undefined, "todo-items");
        section.append(el("h4", phase.title));
        for (const child of phase.items) {
          const row = el("li", undefined, "todo-item");
          row.append(el("p", child.content, "todo-content"), el("p", projection.observed ? `${todoStatusLabel(child.status)}${child.blocker ? ` · Blocked: ${child.blocker}` : ""}` : child.execution ? `Specialist: ${child.execution.agent} · ${child.execution.model}` : "The root agent runs this item.", "muted"));
          if (child.execution) row.append(el("pre", child.execution.instructions));
          rows.append(row);
        }
        section.append(rows); preview.append(section);
      }
      if (!projection.phases.length) preview.append(el("p", projection.observed ? "The observed generation has no phases." : "Empty plan: native initialization only.", "muted"));
      preview.dataset.todoKey = key;
    }
  };
  const prerequisiteIdentity = (id) => {
    const task = S.tasks.find((task) => task.id === id);
    return task ? `#${taskDisplayOrdinal(task)} · ${task.title} · ${id} · ${task.status} / ${task.execution_state || "idle"}` : `Unavailable prerequisite · ${id}`;
  };
  const renderInspectorPrerequisites = (item) => {
    const task = item?.task, root = $("selected-prerequisites"), rows = $("selected-prerequisite-list");
    root.hidden = !task || isNativeTask(task); rows.replaceChildren();
    if (root.hidden) return;
    const declared = task.prerequisite_ids || [], blocked = task.blocked_by || [];
    const admitted = task.status === "done" || task.execution_state === "running";
    $("selected-prerequisite-status").textContent = blocked.length ? `Blocked: ${blocked.length} prerequisite${blocked.length === 1 ? "" : "s"} unresolved. The task is waiting, not failed.` : declared.length ? admitted ? "No blockers. Prerequisites don’t apply retroactively to Running or Done tasks." : "All prerequisites are satisfied. Other requirements still apply." : "[] · No explicit prerequisites.";
    $("selected-prerequisite-status").classList.toggle("warning", blocked.length > 0);
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    for (const id of new Set([...declared, ...blocked])) {
      const prerequisite = S.tasks.find((entry) => entry.id === id), row = el("li");
      row.dataset.prerequisiteId = id;
      row.append(el("p", prerequisiteIdentity(id)), el("p", blocked.includes(id) ? "Unresolved · must be Done without failure and meet any reported goal" : admitted ? "Doesn’t block work already started" : "Satisfied · Done", "muted"));
      if (prerequisite) {
        const follow = el("button", "Go to prerequisite"); follow.type = "button";
        follow.addEventListener("click", () => {
          if (S.selectedProjectId !== projectId || S.projectEpoch !== projectEpoch) return;
          followBoardRef({ kind: "task", task_id: id });
        });
        row.append(follow);
      }
      rows.append(row);
    }
  };
  let goalRead = 0;
  const bindGoalHistory = (task) => {
    const panel = $("selected-goals");
    panel.hidden = !task || isNativeTask(task) || task.project_id !== S.selectedProjectId;
    const key = panel.hidden ? "" : `${S.projectEpoch}:${task.project_id}:${task.id}`;
    if (panel.dataset.selection === key) return;
    panel.dataset.selection = key;
    ++goalRead;
    $("goal-attempts").replaceChildren(); $("goal-status").textContent = "";
    $("read-goals").disabled = false;
  };
  $("read-goals").addEventListener("click", async () => {
    const task = selected()?.task, project = S.selectedProjectId, epoch = S.projectEpoch;
    if (!task || isNativeTask(task) || task.project_id !== project) return;
    const read = ++goalRead;
    const current = () => read === goalRead && project === S.selectedProjectId && epoch === S.projectEpoch && selected()?.task?.id === task.id;
    $("read-goals").disabled = true;
    $("goal-attempts").replaceChildren(); $("goal-status").textContent = "Reading goal attempts…";
    try {
      const { attempts, recoveries = [] } = await request(`/api/tasks/${task.id}/goal-attempts`, {}, project);
      if (!current()) return;
      $("goal-attempts").replaceChildren(...attempts.map(({ attempt_id, parent_attempt_id, execution_succeeded, execution_error, report, disposition, checkpoint, diagnostic_readback, wait_prerequisite_ids }) => {
        const row = el("details"), execution = execution_succeeded ? "succeeded" : "failed";
        const lines = [`Attempt: ${attempt_id}`];
        if (parent_attempt_id != null) lines.push(`Continues attempt: ${parent_attempt_id}`);
        if (execution_error != null) lines.push(`Execution error: ${execution_error}`);
        if (checkpoint != null) lines.push(`Effect checkpoint: ${checkpoint}`);
        if (diagnostic_readback != null) lines.push(`Diagnostic readback: ${diagnostic_readback}`);
        if (report) lines.push(`Reason: ${report.reason}`, `Evidence: ${report.evidence}`, `Replay safe: ${report.replay_safe}`);
        else lines.push("No replay permission.");
        row.append(el("summary", `Execution: ${execution} · Goal: ${report?.outcome ?? "no structured report"} · ${disposition}`),
          el("pre", lines.join("\n")));
        let decision;
        switch (disposition) {
          case "retry_scheduled":
            decision = "One retry is scheduled. Check this task’s history again for the next attempt ID and report to see whether it started.";
            break;
          case "repair_scheduled":
            decision = "A changed-approach repair scheduled for the same owner is not proof of dispatch. Compare the linked evidence and check this task’s history for the repair attempt ID and result.";
            break;
          case "diagnostic_scheduled":
            decision = "Read-only reconciliation scheduled. Check the latest result for the linked attempt. Do not repeat the original action.";
            break;
          case "prerequisite_wait":
            decision = `This task won’t start or ask for a decision until these prerequisites succeed. Check these tasks in this project: ${wait_prerequisite_ids.join(", ")}. The original requirements still apply afterward. Play or elapsed time does not clear this wait.`;
            break;
          case "waiting":
          case "escalated":
            decision = "This attempt is on hold. Check its recovery incident and any related decision before acting. Play does not release the hold.";
            break;
        }
        if (decision) row.append(el("p", `Queue decision: ${decision}`));
        return row;
      }), ...recoveries.map((incident) => {
        const row = el("details");
        const open = incident.resolved_ms == null;
        const state = incident.disposition ?? (!open ? "resolved" : incident.escalated_ms == null ? "recovering" : "needs attention");
        const lines = [
          `Attempt: ${incident.attempt_id}`,
          `Runtime: ${incident.runtime_id ?? "unverified"} · Run: ${incident.run_id ?? "unverified"}`,
          `First observation: ${incident.first_failure}`,
          `${open ? "Outstanding uncertainty" : "Last observation"} (${incident.observation}): ${incident.detail}`,
          `Cleanup: ${incident.cleanup_phase ?? "no cleanup proof"}`,
          `Progress: ${incident.progress}`,
          `Recent actions: ${incident.recent_actions?.join(", ") || "none recorded"}`,
          `Guarded stop: ${incident.stop_state ?? "none recorded"}`,
          `Reported capabilities: ${incident.capabilities?.join(", ") || "none recorded"}`,
          `Retry spent: ${incident.retry_spent} · Play generation: ${incident.play_generation}`,
          `First/last/deadline (Unix ms): ${incident.first_ms}/${incident.last_ms}/${incident.deadline_ms}`,
        ];
        if (incident.elapsed_ms != null) lines.push(`Elapsed (ms): ${incident.elapsed_ms}`);
        if (incident.escalated_ms != null) lines.push(`Escalated (Unix ms): ${incident.escalated_ms}`);
        if (open) lines.push(`Next safe readback: ${incident.next_readback || "not recorded"}`);
        else lines.push(`Resolved (Unix ms): ${incident.resolved_ms}`);
        row.append(el("summary", open ? `Recovery-owner handoff: ${state} (not a user question)` : `Recovery history: ${state}`),
          el("pre", lines.join("\n")));
        return row;
      }));
      $("goal-status").textContent = attempts.length || recoveries.length
        ? `Goal attempts: ${attempts.length}. Worker incidents: ${recoveries.length}. Select Read goal attempts to refresh.`
        : "No recorded goal attempts or worker recovery incidents.";
    } catch (error) {
      if (current()) $("goal-status").textContent = `Goal history unavailable: ${error.message}`;
    } finally {
      if (current()) $("read-goals").disabled = false;
    }
  });
  const renderInspector = () => {
    layoutInspector();
    const item = selected(), connection = S.connections.find((c) => c.id === S.selectedEdge);
    $("selected-title").textContent = item?.title || (connection ? "Selected connection" : "Nothing selected"); $("selected-summary").textContent = item ? `${kinds[item.kind] || item.kind} · ${item.detail} · ${item.id}` : connection ? "Edit (E) changes the saved connection." : "Select a card or saved arrow in either view.";
    const task = item?.task;
    bindGoalHistory(task);
    $("inspector").dataset.taskKind = task?.task_kind || "";
    renderInspectorAccent(item);
    const source = task?.native_source;
    $("selected-number").textContent = item?.task ? `#${taskDisplayOrdinal(item.task)}` : "";
    $("selected-status").textContent = failedTerminalTask(task) ? "· Done · Failed" : source ? `· ${nativeActivityLabel(task)}` : item ? `· ${ { todo: "To do", doing: "Doing", done: "Done" }[item.status] || item.status}` : "";
    $("selected-status").dataset.failed = String(failedTerminalTask(task));
    $("selected-status").dataset.status = source?.activity || item?.status || "";
    if (task?.blocked_by?.length) $("selected-status").textContent += ` · Blocked (${task.blocked_by.length})`;
    $("selected-description").textContent = task?.description ?? (connection ? `${titleFor(connection.configuration.source)} → ${connection.configuration.options.map((option) => titleFor(option.target)).join(", ")}` : "Select a task or saved connection.");
    const metadata = $("selected-metadata"); metadata.replaceChildren();
    if (task) {
      const times = !source && task.task_kind === "agentic_loop"
        ? [["Loop total", task.loop_progress?.elapsed_ms], ["This iteration", task.loop_progress?.iteration_elapsed_ms]]
        : [[source ? "Observed span" : "Task elapsed", task.elapsed_ms]];
      for (const [label, ms] of times) metadata.append(el("dt", label), el("dd", ms == null ? "Not recorded" : loopElapsed(ms)));
    }
    const workspace = task?.execution_state ? `${bindingSummary()} · ${task.execution_state}` : bindingSummary();
    const lane = taskAgentLane(task);
    if (lane?.key.startsWith("managed:")) metadata.append(el("dt", "Named owner"), el("dd", agentDisplayLabel(lane.name, lane.model)));
    else if (task?.assigned_agent || task?.agent_id) metadata.append(el("dt", "Recorded owner"), el("dd", agentDisplayLabel(task.assigned_agent?.name || task.agent_id, task.assigned_agent?.model)));
    const recordedAgent = source?.agent_name ?? task?.agent_binding?.name;
    for (const [label, value] of [["◇ Model", task?.model], ["Agent", recordedAgent == null ? recordedAgent : agentDisplayLabel(recordedAgent, source?.model || task?.agent_binding?.model || task?.model)], ["Agent ID", source?.agent_id ?? task?.agent_binding?.agent_id], ["Agent tab", source?.tab_id ?? task?.agent_binding?.tab_id], ["▱ Workspace", workspace], ["♧ Type", item ? kinds[item.kind] || item.kind : connection?.configuration.kind], ["▤ Task ID", item?.id || connection?.id], ...(failedTerminalTask(task) ? [["Execution error", task.execution_error]] : []), ...(source ? [["Input kind", source.steering ? "Steering" : "Prompt"], ["Parent prompt ID", source.parent_prompt_id ?? "None"], ["Native activity", nativeActivityLabel(task)], ["Herdr endpoint", source.endpoint], ["Durable workspace ID", source.workspace_durable_id], ["Session ID", source.session_id], ["Prompt ID", source.prompt_id], ["Session file", source.session_file], ["Diagnostic", source.diagnostic ?? "None reported"]] : [])]) {
      const term = el("dt", label), detail = el("dd", value ?? "—"); metadata.append(term, detail);
      if (label === "▤ Task ID" && value) {
        const copy = el("button", "⧉"); copy.type = "button"; copy.setAttribute("aria-label", "Copy task or connection ID");
        copy.addEventListener("click", attempt(async () => { await navigator.clipboard.writeText(value); message("ID copied."); })); detail.append(copy);
      }
    }
    if (task) metadata.append(el("dt", "Images"), el("dd", imageSummary(task.images)));
    syncTaskContextControls(task);
    $("selected-context").textContent = source ? `Observed context is read-only. You can’t assign context to this native agent from its task card.${task.context_spaces?.length ? `\n${json(task.context_spaces)}` : "\nNo retained context spaces."}` : task ? task.context_spaces?.length ? json(task.context_spaces) : "No retained context spaces for this task." : "Select a task to inspect retained context.";
    $("selected-execution").textContent = source ? `Observed execution: ${item.task.execution_state} · ${nativeActivityLabel(task)}. Playback and task controls do not affect this native agent. Delete removes this observation from Trackr only, without affecting Herdr work or history; this prompt will not reappear on sync or restart.` : item ? `◷ Execution: ${task.execution_state}` : "Select a task to inspect execution.";
    if (task && !source) metadata.append(el("dt", "Admission mode"), el("dd", taskTriggerLabelText(task)));
    renderSelectedSubagents(item);
    renderInspectorPrerequisites(item); renderInspectorConnections(item); renderTaskActivity(); renderSelectedTodo();
    $("task-status-row").hidden = !item?.task || Boolean(source); if (item?.task) $("task-status").value = item.task.status;
    $("selected-output").hidden = Boolean(connection); $("selected-output").textContent = item ? displayJson(task) : "Select a task or saved connection.";
    const activeIds = activeTaskIds();
    renderQueueActivity();
    const idle = S.queue.idle_wait;
    $("execution-summary").textContent = `${S.queue.playing ? S.queue.usage?.paused ? "ARMED · USAGE HELD · automatic resume" : "PLAYING" : "PAUSED · no automatic resume"} · active ${activeIds.length}: ${activeIds.join(", ") || "none"}${S.queue.error ? " · " + S.queue.error : ""}${idle ? ` · ${idle.stage} · Task: ${idle.task_id} · Named owner: ${idle.owner_id ?? "none recorded"} · since ${new Date(idle.since_ms).toISOString()} · Next readback: ${idle.next_readback}` : ""}`;
    $("dialogue-admission-status").textContent = task?.task_kind === "ask_user" && activeIds.includes(item.id) ? S.queue.ask_user_status || "" : "";
    $("dialogue-admission-status").hidden = !$("dialogue-admission-status").textContent;
    $("selected-connection").replaceChildren(); if (connection) $("selected-connection").append(el("p", `Connection ${connection.id} · revision ${connection.revision} · ${connection.configuration.kind} · ${traversalCount(connection)}/${connection.configuration.max_traversals} route traversals`));
    if (connection?.code) { const code = el("details"); code.append(el("summary", `Approved code · SHA-256 ${connection.code_sha256}`), el("pre", connection.code)); $("selected-connection").append(code); }
    renderHuman(); renderHistory();
    renderTodos();
  };
  const pendingQuestion = (id) => interventions.available && !interventions.uncertain.has(id) ? interventions.questions.get(id) : null;
  const sourceQuestion = (kind, matches) => [...interventions.questions.values()].find((question) => question.project_id === S.selectedProjectId && question.source.kind === kind && matches(question.source));
  const humanBinding = () => {
    const question = sourceQuestion("prompt_user_to_complete_task", (source) => activeTaskIds().includes(source.task_id));
    return question ? { questionId: question.id, taskId: question.source.task_id, attemptId: question.source.attempt_id, projectId: question.project_id, projectEpoch: S.projectEpoch } : null;
  };
  const currentHuman = () => {
    const draft = S.humanDraft, question = draft && pendingQuestion(draft.questionId);
    return question?.source.kind === "prompt_user_to_complete_task" && draft.projectId === S.selectedProjectId && draft.projectEpoch === S.projectEpoch && question.source.task_id === draft.taskId && question.source.attempt_id === draft.attemptId ? draft : null;
  };
  const questionText = (question) => [...new Set([question.intent, ...question.questions.map((item) => item.question)].filter(Boolean))].join("\n\n");
  const renderHuman = () => {
    const binding = humanBinding();
    $("human-form").hidden = (!binding && !S.humanDraft);
    if (binding && !S.humanDraft) { S.humanDraft = binding; $("human-response").value = interventions.drafts.get(binding.questionId)?.response || ""; }
    const live = currentHuman(), question = live && pendingQuestion(live.questionId);
    $("human-prompt").textContent = question ? question.questions[0].question : "You can’t answer this request right now. Refresh shared questions before continuing.";
    $("human-binding").textContent = S.humanDraft ? `Question ${S.humanDraft.questionId} · task ${S.humanDraft.taskId} · attempt ${S.humanDraft.attemptId}. Your answer applies only to this request.` : "";
    $("human-submit").textContent = "Complete";
  };
  const currentDecision = () => S.decisions.find((d) => d.id === S.decisionDraft?.id && S.decisionDraft.projectId === S.selectedProjectId && S.decisionDraft.projectEpoch === S.projectEpoch && d.connection_id === S.decisionDraft.connectionId && d.revision === S.decisionDraft.revision && d.source_attempt_id === S.decisionDraft.attemptId);
  const decisionOptions = (d) => d.context?.options || [];
  const decisionDestination = (d, choice) => {
    if (choice === "normal") {
      const next = S.tasks.find((task) => !isNativeTask(task) && task.status === "todo");
      return next ? `Continue to Task ${taskDisplayOrdinal(next)} · ${next.title}` : "Finish the queue; no tasks remain queued";
    }
    const target = decisionOptions(d).find((option) => option.id === choice)?.target;
    if (!target) return "Destination unavailable";
    const task = S.tasks.find((task) => task.id === target.task_id);
    return task ? `Task ${taskDisplayOrdinal(task)} · ${task.title}` : titleFor(target);
  };
  const currentDecisionQuestion = () => {
    const decision = currentDecision(), question = pendingQuestion(S.decisionDraft?.questionId);
    return decision?.status === "waiting" && question?.source.kind === "routing" && question.source.decision_id === decision.id ? question : null;
  };
  const bindDecision = (d, choice = "") => {
    const question = d && sourceQuestion("routing", (source) => source.decision_id === d.id);
    S.decisionDraft = d ? { questionId: question?.id, id: d.id, connectionId: d.connection_id, revision: d.revision, attemptId: d.source_attempt_id, projectId: S.selectedProjectId, projectEpoch: S.projectEpoch } : null;
    options($("decision-choice"), question ? question.choices.map((item) => [item.id, `${item.label} → ${decisionDestination(d, item.id)}`]) : [], choice, "Select an option");
  };
  const destinationPreview = (d, choice, prefix = "Destination: ") => {
    if (!choice) return "Choose an option to preview its destination. Nothing has been routed.";
    if (choice === "normal") return `${prefix}${decisionDestination(d, choice)}\nThe queue won’t follow a custom route.`;
    const option = decisionOptions(d).find((entry) => entry.id === choice);
    return option ? `${prefix}${decisionDestination(d, choice)}${option.condition ? "\n" + option.condition : ""}` : "This option is no longer available. Choose an option from the selected receipt.";
  };
  const renderDecisions = () => {
    const receipts = S.decisions; const entries = receipts.map((d) => [d.id, `${d.status} · ${titleFor(d.source)} · r${d.revision} · ${d.id.slice(0, 8)}`]); if (S.decisionDraft && !receipts.some((d) => d.id === S.decisionDraft.id)) entries.unshift([S.decisionDraft.id, `Retained draft · ${S.decisionDraft.id}`]); options($("decision-select"), entries, S.decisionDraft?.id, "Select a decision receipt");
    const d = currentDecision(); $("decision-binding").textContent = d ? `Receipt ${d.id} · connection ${d.connection_id} r${d.revision} · attempt ${d.source_attempt_id || "none"} · ${d.status}` : S.decisionDraft ? "You can’t submit this draft because its receipt is missing from the current snapshot." : "No receipt selected. Refreshing won’t apply your choice to a newer decision.";
    $("decision-message").textContent = d ? `${d.message || ""}${d.error ? "\nError: " + d.error : ""}${d.choice ? "\nResolved choice: " + d.choice : ""}` : ""; $("decision-context").textContent = d ? json(d) : "No receipt selected.";
    let preview = $("decision-destination");
    if (!preview) { preview = el("p", "", "route-preview"); preview.id = "decision-destination"; preview.setAttribute("aria-live", "polite"); $("decision-choice").closest("label").after(preview); }
    preview.textContent = d ? destinationPreview(d, $("decision-choice").value) : "";
  };
  const questionEntry = (question) => {
    const snapshot = question.project_id === S.selectedProjectId ? S : interventions.snapshots.get(question.project_id);
    const source = question.source;
    const decision = source.kind === "routing" ? snapshot?.decisions.find((item) => item.id === source.decision_id) : null;
    const task = source.kind === "prompt_user_to_complete_task" ? snapshot?.tasks.find((item) => item.id === source.task_id) : null;
    // Recovery uses the same typed selection/text editor, not a routing decision.
    return { key: question.id, projectId: question.project_id, kind: source.kind === "recovery" ? "omp" : source.kind, title: question.title, question, decision, task };
  };
  const interventionOwner = (entry, compact = false) => {
    const project = S.projects.find((item) => item.id === (entry.projectId || S.selectedProjectId))?.name;
    return project || (compact ? "" : "No associated Trackr project");
  };
  const interventionKind = (entry) => {
    if (entry.question.source.kind === "recovery") return "Recovery permission";
    if (entry.kind !== "routing") return { omp: "Ask User", prompt_user_to_complete_task: "Prompt User to Complete Task" }[entry.kind];
    const labels = entry.question.choices.map((item) => item.label.trim().toLowerCase());
    return labels.length === 2 && labels.includes("yes") && labels.includes("no") ? "Yes / No decision" : `Multiple-choice decision · ${labels.length} options`;
  };
  const questionIdentity = (question) => {
    const source = question.source;
    if (source.kind === "recovery") return `Question ${question.id}\nTask ${source.task_id} · attempt ${source.attempt_id} · recovery ${source.operation_id}`;
    const identity = source.kind === "omp" ? `Session ${source.session_id} · tool call ${source.tool_call_id}` : source.kind === "prompt_user_to_complete_task" ? `Task ${source.task_id} · attempt ${source.attempt_id}` : `Decision ${source.decision_id}`;
    return `Question ${question.id}\n${identity}`;
  };
  const questionOutcome = (question) => {
    if (question.status === "cancelled") return `${question.title}: request cancelled${question.error ? " — " + question.error : ""}. No answer was recorded.`;
    const answer = question.answer;
    if (question.source.kind === "recovery") return `${question.title}: decision recorded for this attempt. Check the incident to see what happened.`;
    if (question.source.kind === "omp") return `${question.title}: ${answer?.kind === "chat" ? "chat requested" : "answer recorded"} for OMP session ${question.source.session_id}. This does not mark a Trackr task Done.`;
    if (question.source.kind === "prompt_user_to_complete_task") return `${question.title}: ${answer?.outcome === "cannot_complete" ? "unable to complete" : "completed"} — recorded for this Prompt User to Complete Task attempt.`;
    return `${question.title}: routing choice ${answer?.choice || ""} saved for this decision. Pause and usage holds still apply.`;
  };
  const retireQuestion = (question, announce = false) => {
    const id = question.id, visible = interventions.selected?.key === id;
    const bound = [S.humanDraft, S.decisionDraft].some((draft) => draft?.questionId === id);
    interventions.questions.delete(id); interventions.drafts.delete(id); interventions.uncertain.delete(id); interventions.seen.delete(id); interventions.dismissed.delete(id);
    if (S.humanDraft?.questionId === id) { S.humanDraft = null; $("human-response").value = ""; }
    if (S.decisionDraft?.questionId === id) { S.decisionDraft = null; $("decision-choice").value = ""; $("decision-evidence").value = ""; }
    if (visible) {
      interventions.selected = null;
      $("intervention-questions").replaceChildren();
      $("intervention-response").value = "";
      $("intervention-dialog").close();
    }
    if (visible || bound || announce) message(`${questionOutcome(question)} [${id}]`, question.status === "cancelled");
  };
  const refreshQuestions = async (force = false) => {
    if (!force && (S.busy || interventions.reading)) return false;
    const epoch = ++interventions.readEpoch;
    interventions.reading = true; controls();
    try {
      const [listing, presence] = await Promise.all([request("/api/questions", {}, ""), request("/api/presence", {}, "")]);
      if (epoch !== interventions.readEpoch) return false;
      acceptPresence(presence);
      const pending = new Map(listing.questions.filter((question) => question.status === "pending").map((question) => [question.id, question]));
      const retained = new Set([...interventions.drafts.keys(), ...interventions.uncertain, interventions.selected?.key, S.humanDraft?.questionId, S.decisionDraft?.questionId].filter(Boolean));
      const reconciled = await Promise.all([...retained].filter((id) => !pending.has(id) || interventions.uncertain.has(id)).map(async (id) => {
        const question = await request(`/api/questions/${id}`, {}, "");
        if (question.id !== id) throw new Error("Question identity changed in the response.");
        return question;
      }));
      if (epoch !== interventions.readEpoch) return false;
      interventions.questions = pending; interventions.available = true; interventions.error = "";
      for (const question of reconciled) {
        interventions.uncertain.delete(question.id);
        if (question.status === "pending") interventions.questions.set(question.id, question);
        else retireQuestion(question);
      }
      for (const ids of [interventions.seen, interventions.dismissed]) for (const id of ids) if (!interventions.questions.has(id)) ids.delete(id);
      renderInterventions(); renderHuman(); renderDecisions();
      return true;
    } catch (error) {
      if (epoch === interventions.readEpoch) {
        interventions.available = false; interventions.error = `Shared questions unavailable: ${error.message}. Your drafts are safe. Refresh before answering.`;
        renderInterventions();
        if (force) message(interventions.error, true);
      }
      return false;
    } finally { if (epoch === interventions.readEpoch) interventions.reading = false; controls(); }
  };
  const interventionChoice = () => $("intervention-choice").querySelector("input:checked")?.value || "";
  const interventionOptionSelector = ".intervention-choice-card input, #intervention-selector button, .ask-note-selector";
  const interventionEditable = (target) => target.closest("textarea, select, input:not([type='radio']):not([type='checkbox']), [contenteditable]:not([contenteditable='false'])");
  const interventionOptions = (root = $("intervention-dialog")) => [...root.querySelectorAll(interventionOptionSelector)]
    .filter((option) => !option.disabled && option.getClientRects().length);
  const revealInterventionOption = (option) => {
    (option.closest(".intervention-choice-card") || option).scrollIntoView({ block: "nearest", inline: "nearest" });
  };
  const navigateInterventionOptions = (target, direction) => {
    const root = target.closest("#intervention-selector, #intervention-questions, #intervention-choice") || $("intervention-dialog");
    const options = interventionOptions(root);
    if (!options.length) return false;
    const index = options.indexOf(document.activeElement);
    const next = index < 0 ? (direction > 0 ? 0 : options.length - 1) : Math.max(0, Math.min(options.length - 1, index + direction));
    if (next === index) return false;
    options[next].focus({ preventScroll: true });
    revealInterventionOption(options[next]);
    return true;
  };
  const renderInterventionChoices = (entry, choice = interventionChoice()) => {
    const root = $("intervention-choice");
    const choices = entry.question.choices.map((item) => [item.id, item.label, entry.decision && entry.projectId === S.selectedProjectId ? decisionDestination(entry.decision, item.id) : ""]);
    const snapshot = json([entry.key, choices]);
    if (root.dataset.snapshot !== snapshot) {
      root.dataset.snapshot = snapshot;
      root.replaceChildren(el("legend", "Choose the next step"), ...choices.map(([id, text, destination]) => {
        const label = el("label", undefined, "intervention-choice-card"), input = el("input");
        input.type = "radio"; input.name = "intervention-route"; input.value = id;
        label.append(input, el("strong", text));
        if (destination) label.append(el("span", `→ ${destination}`, "choice-destination"));
        return label;
      }));
    }
    for (const input of root.querySelectorAll("input")) input.checked = input.value === choice;
  };
  const canAutoOpenDecision = () => S.userPresence?.mode === "active" && !S.busy && !S.uncertain && !S.reading && !S.pick && !S.drag && !S.projectOpen
    && !projectFiles.listing && !projectFiles.loading && !projectHistoryReading
    && !(currentHuman() && $("human-response").value.trim())
    && !(currentDecision()?.status === "waiting" && $("decision-choice").value)
    && !document.hidden && !document.querySelector("dialog[open]")
    && !document.activeElement?.matches("input, textarea, select, [contenteditable='true']");
  const canAutoOpenIntervention = () => interventions.available && canAutoOpenDecision();
  const scheduleIntervention = () => {
    if (interventions.opening || interventions.scheduled) return;
    const epoch = interventions.epoch;
    interventions.scheduled = true;
    queueMicrotask(() => {
      interventions.scheduled = false;
      if (epoch !== interventions.epoch || interventions.opening || !canAutoOpenIntervention()) return;
      const next = interventions.pending.find((entry) => !interventions.seen.has(entry.key) && !interventions.dismissed.has(entry.key));
      if (next) void openInterventions(next.key, true).catch((error) => message(error.message, true));
    });
  };
  const saveAskEditor = () => {
    const entry = interventions.selected, editor = $("intervention-response");
    if (entry?.kind !== "omp" || editor.dataset.askEntry !== entry.key) return;
    const answer = interventions.drafts.get(entry.key)?.answers?.find((item) => item.id === editor.dataset.askQuestion);
    if (answer) answer[editor.dataset.askMode] = editor.value;
  };
  const showAskEditor = (entry, index) => {
    const draft = interventions.drafts.get(entry.key), question = entry.question.questions[index];
    const answer = draft.answers.find((item) => item.id === question.id), editor = $("intervention-response");
    draft.activeAskId = question.id;
    editor.dataset.askEntry = entry.key; editor.dataset.askQuestion = question.id; editor.dataset.askMode = answer.other ? "custom_input" : "note";
    editor.value = answer[editor.dataset.askMode];
    const count = entry.question.questions.length;
    $("intervention-response-label").dataset.title = `${count > 1 ? `Question ${index + 1} of ${count} · ` : ""}${answer.other ? "Reply to agent" : "Add a note"}`;
    $("intervention-response-label").dataset.requirement = answer.other ? "Required" : "Optional"; interventionNoteLabel();
  };
  const readAskResults = (entry) => {
    saveAskEditor();
    return entry.question.questions.map((question) => {
      const answer = interventions.drafts.get(entry.key)?.answers?.find((item) => item.id === question.id);
      if (!answer) return { id: question.id, selected_options: [], custom_input: null, note: null };
      const other = question.allow_custom_input && answer.other;
      return { id: question.id, selected_options: other && !question.multi ? [] : answer.selected_options.slice(), custom_input: other ? answer.custom_input || null : null, note: other ? null : answer.note || null };
    });
  };
  const askResultsReady = (entry, results) => results.length === entry.question.questions.length
    && entry.question.questions.every((question, index) => {
      const answer = interventions.drafts.get(entry.key)?.answers?.find((item) => item.id === question.id);
      return answer?.other ? question.allow_custom_input && Boolean(results[index].custom_input?.trim()) : question.multi || results[index].selected_options.length > 0;
    });
  const saveInterventionDraft = () => {
    const entry = interventions.selected;
    if (!entry || !$("intervention-dialog").open) return;
    const draft = interventions.drafts.get(entry.key) || {};
    if (entry.kind === "omp") saveAskEditor();
    else Object.assign(draft, { response: $("intervention-response").value, choice: interventionChoice() });
    interventions.drafts.set(entry.key, draft);
  };
  const liveIntervention = () => {
    const question = pendingQuestion(interventions.selected?.key);
    return question ? questionEntry(question) : null;
  };
  const interventionControls = (lock = S.busy || S.uncertain || Boolean(S.pick) || Boolean(S.drag)) => {
    const live = liveIntervention(), entry = interventions.selected;
    for (const button of $("intervention-selector").querySelectorAll("button")) button.disabled = S.busy || interventions.opening;
    for (const input of $("intervention-form").querySelectorAll("input, textarea, select, .ask-note-selector")) input.disabled = S.busy || interventions.opening || !live;
    const unanswered = live?.kind === "omp" && !askResultsReady(live, readAskResults(live));
    $("intervention-submit").disabled = lock || interventions.opening || !live || unanswered || (live.kind === "routing" && !live.question.choices.some((item) => item.id === interventionChoice()));
    $("intervention-later").disabled = S.busy || interventions.opening || (["omp", "prompt_user_to_complete_task"].includes(entry?.kind) && !live);
    $("intervention-inspect").disabled = S.busy || interventions.opening || !entry?.projectId || !S.projects.some((project) => project.id === entry.projectId) || entry.kind === "omp";
    $("intervention-refresh").disabled = S.busy || interventions.opening || interventions.reading;
    if (S.uncertain) $("intervention-help").textContent = "A previous change is unconfirmed. Select Refresh and check the result before submitting.";
  };
  const renderInterventions = () => {
    interventions.pending = [...interventions.questions.values()].map(questionEntry);
    const review = currentGoalsReview();
    $("intervention-workspace-goals").hidden = !review;
    $("decisions").classList.toggle("has-pending", Boolean(review) || interventions.pending.length > 0);
    setTooltip($("decisions"), review ? "Workspace goals need your decision" : S.goalsReviewError || interventions.error || (interventions.pending.length ? `${interventions.pending.length} shared questions across projects and OMP sessions` : "No pending shared questions"));
    if (interventions.available) scheduleIntervention();
    if (!$("intervention-dialog").open) return;
    const selectedEntry = interventions.selected, entries = [...interventions.pending];
    const selector = $("intervention-selector"), selectorSnapshot = json(entries.map((entry) => [entry.key, entry.title, interventionOwner(entry), interventionKind(entry)]));
    if (selector.dataset.snapshot !== selectorSnapshot) {
      selector.dataset.snapshot = selectorSnapshot;
      const focusedKey = selector.contains(document.activeElement) ? document.activeElement.dataset.interventionKey : null;
      selector.replaceChildren(...entries.map((entry) => {
        const button = el("button"); button.type = "button"; button.dataset.interventionKey = entry.key;
        button.append(el("strong", entry.title), el("small", `${interventionOwner(entry)} · ${interventionKind(entry)}`));
        return button;
      }));
      if (focusedKey) {
        const focused = [...selector.children].find((button) => button.dataset.interventionKey === focusedKey);
        if (focused) { focused.focus({ preventScroll: true }); revealInterventionOption(focused); }
      }
    }
    for (const button of selector.children) button.setAttribute("aria-current", String(button.dataset.interventionKey === selectedEntry?.key));
    $("intervention-selector-label").hidden = entries.length <= 1 && Boolean(selectedEntry);
    if (!selectedEntry) {
      $("intervention-dialog").dataset.kind = "selector";
      setMenuTitle("intervention-heading", "decisions", "Shared Questions & Decisions");
      $("intervention-dialog").setAttribute("aria-labelledby", "intervention-heading intervention-title");
      $("intervention-selector-label").open = true;
      $("intervention-title").textContent = entries.length ? "Choose a question to review" : "No questions pending"; $("intervention-title").hidden = false;
      $("intervention-question").hidden = true;
      $("intervention-eyebrow").textContent = "Across projects and OMP sessions"; $("intervention-eyebrow").hidden = false;
      $("intervention-help").textContent = interventions.error || "Only the first answer is recorded, wherever you reply. Questions stay up to date even when board auto-refresh is off.";
      for (const id of ["intervention-composer", "intervention-submit"]) $(id).hidden = true;
      $("intervention-later").textContent = "Later";
      $("intervention-status").textContent = `${entries.length} awaiting human`;
      $("intervention-dialog").querySelector(".intervention-details").hidden = true;
      return;
    }
    const live = liveIntervention(), entry = live || selectedEntry;
    const owner = interventionOwner(entry);
    $("intervention-owner").textContent = owner;
    const snapshot = entry.projectId === S.selectedProjectId ? S : interventions.snapshots.get(entry.projectId);
    const human = ["omp", "prompt_user_to_complete_task"].includes(entry.kind);
    if (human) {
      const task = entry.kind === "prompt_user_to_complete_task";
      const name = entry.projectId ? owner : entry.title;
      const kind = task ? "Human Task" : interventionKind(entry);
      const heading = $("intervention-heading");
      if (heading.querySelector(".intervention-project")?.textContent !== name || heading.querySelector(".intervention-kind")?.textContent !== kind) {
        const project = el("span", name, "intervention-project");
        setTooltip(project, name);
        setMenuTitle(heading, task ? "person" : "message", project, " ", el("span", kind, "intervention-kind"));
      }
      if (task) {
        const title = entry.task?.title || entry.title;
        const description = entry.task ? entry.task.description || "" : "Task information unavailable. Refresh the project snapshot.";
        const info = $("intervention-info");
        if ($("intervention-title").textContent !== title) $("intervention-title").textContent = title;
        if (info.textContent !== description) info.textContent = description;
        info.hidden = !description;
      }
    } else setMenuTitle("intervention-heading", "decisions", interventionKind(entry));
    $("intervention-eyebrow").textContent = human ? "" : interventionOwner(entry, true); $("intervention-eyebrow").hidden = human;
    $("intervention-status").textContent = !live ? "Awaiting reconciliation" : entry.kind === "omp" ? "Awaiting your answer" : snapshot?.queue?.playing === false ? "Queue paused" : "Awaiting you";
    $("intervention-help").textContent = interventions.error || (interventions.uncertain.has(entry.key) ? "Your answer wasn’t confirmed. Refresh this question before trying again. Trackr hasn’t retried." : live ? entry.kind === "omp" ? "Select Send to submit your answer. Other includes your custom reply. With any other choice, Send includes the optional note. You can also reply in OMP. Only the first answer is recorded." : "Your answer applies only to this request. Pause and usage holds still apply." : "You can no longer answer this request. Refresh to see its status.");
    $("intervention-binding").textContent = questionIdentity(entry.question);
    $("intervention-source").textContent = json({ question: entry.question, ...(entry.decision ? { decision: entry.decision } : {}) });
    if (entry.kind === "routing") {
      renderInterventionChoices(entry);
      const prompt = questionText(entry.question);
      $("intervention-question").textContent = prompt.startsWith(`${entry.title}\n\n`) ? prompt.slice(entry.title.length + 2) : prompt;
      $("intervention-error").textContent = entry.question.error || entry.decision?.error || "";
      const choice = interventionChoice();
      $("intervention-destination").textContent = entry.decision && entry.projectId === S.selectedProjectId ? destinationPreview(entry.decision, choice, "") : choice ? `${entry.question.choices.find((item) => item.id === choice)?.label || ""}\nChoice ID: ${choice}` : "Choose an option. Nothing has been routed.";
    }
  };
  const renderAskQuestions = (entry, draft) => {
    draft.answers ??= entry.question.questions.map((question) => ({ id: question.id, selected_options: [], custom_input: "", note: "", other: false }));
    $("intervention-questions").replaceChildren(...entry.question.questions.map((question, index) => {
      const answer = draft.answers.find((result) => result.id === question.id);
      const fieldset = el("fieldset"); fieldset.dataset.askQuestion = String(index);
      const count = entry.question.questions.length;
      if (count > 1) {
        const legend = el("legend", undefined, "preserve-lines");
        legend.append(el("span", `Question ${index + 1} of ${count} `, "ask-position"), question.question);
        fieldset.append(legend);
      } else fieldset.setAttribute("aria-labelledby", "intervention-title");
      if (question.header && question.header.trim() !== question.question.trim()) fieldset.append(el("p", question.header, "ask-header preserve-lines"));
      if (question.options.length) fieldset.append(el("p", question.multi ? "Select any that apply" : "Choose one", "ask-guidance muted"));
      const addOption = (option, optionIndex, other = false) => {
        const label = el("label", undefined, "intervention-choice-card"), input = el("input"), content = el("span", undefined, "ask-option-content");
        input.type = question.multi ? "checkbox" : "radio"; input.name = `ask-${entry.key}-${index}`;
        if (other) input.dataset.askOther = ""; else input.value = option.label;
        input.checked = other ? answer.other : answer.selected_options.includes(option.label);
        content.append(el("strong", option.label, "preserve-lines"));
        if (!other && question.recommended === optionIndex) content.append(el("span", "Recommended", "ask-recommended"));
        if (option.description) content.append(el("span", option.description, "ask-description preserve-lines"));
        if (option.preview) content.append(el("pre", option.preview, "ask-preview"));
        input.addEventListener("click", () => {
          // Re-activating a checked radio emits no change event. It still
          // opens this exact question's editor, but browsing its row does not.
          if (!question.multi && draft.activeAskId !== question.id && (other ? answer.other : answer.selected_options.includes(option.label))) {
            saveAskEditor(); showAskEditor(entry, index);
          }
        });
        input.addEventListener("change", () => {
          saveAskEditor();
          answer.other = other && input.checked;
          if (other && answer.other && !question.multi) answer.selected_options = [];
          else if (!other) answer.selected_options = [...fieldset.querySelectorAll("input:checked:not([data-ask-other])")].map((choice) => choice.value);
          for (const choice of fieldset.querySelectorAll("input")) choice.checked = choice.hasAttribute("data-ask-other") ? answer.other : answer.selected_options.includes(choice.value);
          showAskEditor(entry, index); interventionControls();
        });
        label.append(input, content); fieldset.append(label);
      };
      question.options.forEach((option, optionIndex) => addOption(option, optionIndex));
      if (question.allow_custom_input) addOption({ label: "Other (type your own)" }, question.options.length, true);
      if (!question.options.length && !question.allow_custom_input) {
        const note = el("button", "Add optional note", "ask-note-selector");
        note.type = "button";
        note.addEventListener("click", () => { saveAskEditor(); showAskEditor(entry, index); $("intervention-response").focus(); });
        fieldset.append(note);
      }
      return fieldset;
    }));
    const activeIndex = entry.question.questions.findIndex((question) => question.id === draft.activeAskId);
    showAskEditor(entry, activeIndex < 0 ? 0 : activeIndex);
  };
  const bindIntervention = (entry) => {
    saveInterventionDraft();
    const draft = interventions.drafts.get(entry.key) || {};
    if (S.humanDraft?.questionId === entry.key) draft.response ??= $("human-response").value;
    if (S.decisionDraft?.questionId === entry.key) draft.choice ??= $("decision-choice").value;
    interventions.drafts.set(entry.key, draft); interventions.selected = entry;
    $("intervention-dialog").dataset.kind = entry.kind === "omp" ? "dialogue" : entry.kind;
    $("intervention-dialog").setAttribute("aria-labelledby", entry.kind === "routing" ? "intervention-heading intervention-question" : "intervention-heading intervention-title");
    $("intervention-title").textContent = entry.kind === "omp"
      ? entry.question.questions.length === 1 ? entry.question.questions[0].question : `Answer ${entry.question.questions.length} questions`
      : entry.title;
    $("intervention-title").hidden = entry.kind === "routing";
    $("intervention-question").hidden = entry.kind !== "routing";
    $("intervention-selector-label").open = false;
    $("intervention-dialog").querySelector(".intervention-details").hidden = ["omp", "prompt_user_to_complete_task"].includes(entry.kind);
    $("intervention-composer").hidden = !["omp", "prompt_user_to_complete_task"].includes(entry.kind);
    $("intervention-submit").hidden = false;
    $("intervention-later").textContent = { prompt_user_to_complete_task: "Complete Later", omp: "Reply Later" }[entry.kind] || "Later";
    $("intervention-inspect").hidden = entry.kind === "omp" || !entry.projectId;
    message("", false, "intervention-message");
    $("intervention-human").hidden = !["omp", "prompt_user_to_complete_task"].includes(entry.kind);
    $("intervention-routing").hidden = entry.kind !== "routing";
    $("intervention-info").hidden = entry.kind !== "prompt_user_to_complete_task";
    $("intervention-response").value = draft.response ?? "";
    $("intervention-response-label").dataset.title = "Add a note"; $("intervention-response-label").dataset.requirement = "Optional";
    delete $("intervention-response").dataset.askEntry;
    if (entry.kind === "omp") $("intervention-response").removeAttribute("maxlength");
    else $("intervention-response").maxLength = 5000;
    interventionNoteLabel();
    if (entry.kind === "routing") renderInterventionChoices(entry, draft.choice || "");
    else { $("intervention-choice").replaceChildren(); delete $("intervention-choice").dataset.snapshot; }
    $("intervention-submit").textContent = { routing: "Confirm", prompt_user_to_complete_task: "Done", omp: "Send" }[entry.kind];
    if (entry.kind === "omp") renderAskQuestions(entry, draft);
    else $("intervention-questions").replaceChildren();
    for (const pane of $("intervention-form").querySelectorAll(".intervention-panes, .intervention-content-heading, .intervention-body")) pane.scrollTop = 0;
  };
  const openInterventions = async (key = "", automatic = false) => {
    if (S.busy || S.pick || S.drag || interventions.opening || (automatic && !canAutoOpenIntervention())) return;
    saveInterventionDraft();
    const epoch = ++interventions.epoch;
    interventions.opening = true; controls();
    let opened = false;
    try {
      if (!await refreshQuestions(true)) throw new Error(interventions.error || "Shared questions could not be refreshed.");
      if (epoch !== interventions.epoch || (automatic && !canAutoOpenIntervention())) return;
      const requested = interventions.pending.find((entry) => entry.key === key) || (!key && interventions.pending.length === 1 ? interventions.pending[0] : null);
      if (key && !requested) throw new Error("This question is no longer pending. Nothing was sent.");
      if (requested) {
        const questionEpoch = interventions.readEpoch;
        const question = await request(`/api/questions/${requested.key}`, {}, "");
        if (epoch !== interventions.epoch || questionEpoch !== interventions.readEpoch || (automatic && !canAutoOpenIntervention())) return;
        if (question.id !== requested.key) throw new Error("Question identity changed in the response.");
        if (question.status !== "pending") { retireQuestion(question, true); renderInterventions(); return; }
        interventions.questions.set(question.id, question);
        bindIntervention(questionEntry(question));
      } else {
        interventions.selected = null; $("intervention-owner").textContent = "Shared questions";
        for (const id of ["intervention-human", "intervention-routing"]) $(id).hidden = true;
        $("intervention-binding").textContent = ""; message("", false, "intervention-message");
      }
      if (!$("intervention-dialog").open) $("intervention-dialog").showModal();
      if (requested) interventions.seen.add(requested.key);
      renderInterventions();
      opened = true;
    } catch (error) { message(error.message, true, $("intervention-dialog").open ? "intervention-message" : "message"); }
    finally {
      interventions.opening = false; controls();
      if (opened) {
        if (["prompt_user_to_complete_task", "omp"].includes(interventions.selected?.kind)) $("intervention-heading").focus({ preventScroll: true });
        else {
          const options = interventionOptions(), option = options.find((item) => item.checked || item.getAttribute("aria-current") === "true") || options[0];
          if (option) { option.focus({ preventScroll: true }); revealInterventionOption(option); }
        }
      }
    }
  };
  const submitQuestion = async (id, answer, statusId = "message") => {
    const question = pendingQuestion(id);
    if (!question) throw new Error("You can’t answer this question right now. Refresh shared questions. No answer was sent.");
    if (S.busy || S.uncertain || S.pick || S.drag || interventions.opening) throw new Error("Finish the current operation or check its outcome first.");
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    S.busy = true; ++S.readEpoch; S.reading = false; ++interventions.readEpoch; interventions.reading = false; controls();
    try {
      const result = await send(`/api/questions/${id}/answer`, "POST", answer, "");
      if (result.id !== id || result.status !== "answered") throw new Error("Trackr couldn’t confirm that the answer was recorded for this question.");
      retireQuestion(result, true);
      if (projectId === S.selectedProjectId && projectEpoch === S.projectEpoch) await refresh(false, true);
    } catch (error) {
      interventions.uncertain.add(id);
      let reconciled = null;
      try {
        reconciled = await request(`/api/questions/${id}`, {}, "");
        if (reconciled.id !== id) throw new Error("Question identity changed in the response.");
        interventions.uncertain.delete(id);
      } catch { reconciled = null; }
      if (reconciled && reconciled.status !== "pending") {
        retireQuestion(reconciled);
        message(`${question.title}: ${error.rejected ? "this answer was rejected" : "the response was not confirmed"}. ${questionOutcome(reconciled)} [${id}]`, true);
        if (projectId === S.selectedProjectId && projectEpoch === S.projectEpoch) await refresh(false, true);
      } else {
        if (reconciled) interventions.questions.set(id, reconciled);
        const target = statusId === "intervention-message" && interventions.selected?.key !== id ? "message" : statusId;
        message(`${question.title} [${id}]: ${error.message}. ${reconciled ? "This request is still pending; your draft is retained." : "Outcome unknown. Refresh this question to check its status."} No retry was made.`, true, target);
      }
    } finally { S.busy = false; renderInterventions(); renderHuman(); renderDecisions(); controls(); }
  };
  const submitHuman = async (response, statusId = "message") => {
    const binding = currentHuman();
    if (!binding) throw new Error("This request is out of date. Select the current request again.");
    await submitQuestion(binding.questionId, { kind: "prompt_user_to_complete_task", outcome: "finished", response: response || null }, statusId);
  };
  const submitDecision = async (choice, statusId = "message") => {
    const question = currentDecisionQuestion();
    if (!question?.choices.some((item) => item.id === choice)) throw new Error("Choose one of the options for this shared decision.");
    await submitQuestion(question.id, { kind: "routing", choice }, statusId);
  };
  const renderHistory = () => {
    const root = $("history"); const open = new Set([...root.querySelectorAll("details[open]")].map((d) => d.dataset.historyId)); root.replaceChildren();
    const add = (id, label, value) => { const d = el("details"); d.dataset.historyId = id; d.open = open.has(id); d.append(el("summary", label), el("pre", displayJson(value))); root.append(d); return d; };
    for (const d of S.decisions) add(d.id, `Decision ${d.id.slice(0, 8)} · r${d.revision} · ${d.status} · ${d.choice || "unresolved"}`, d);
    for (const g of S.generations) {
      const entry = add("generation:" + g.id, `Generation ${g.id.slice(0, 8)} · ${g.status} · never activates by itself`, g);
      const recover = el("button", "Recover generation draft"); recover.dataset.generationId = g.id;
      recover.addEventListener("click", attempt(async () => {
        const loading = openConnection(g.configuration.source, null, null, g.configuration), d = S.connectionDraft;
        d.generationKey = canonical(authoredConfiguration(g.configuration)); acceptGeneration(g); await loading;
        if (S.connectionDraft !== d) return;
        try { const key = canonical(connectionConfig()); if (key === d.generationKey) d.generationInputKey = key; } catch { /* Legacy drafts must satisfy current authoring requirements before generation. */ }
        if (g.status === "running") pollGeneration();
      }, "connection-message")); entry.append(recover);
    }
    if (!root.childNodes.length) root.append(el("p", "No retained connection history in this project.", "muted"));
  };
  const hierarchyOptions = (tab = $("task-tab").value, agent = $("task-agent").value) => {
    const workspace = projectBinding()?.workspace_id, tabSelect = $("task-tab"), agentSelect = $("task-agent");
    const retain = (select, entries, value, empty) => { options(select, entries, value, empty); if (value && !entries.some(([id]) => id === value)) { const missing = new Option(`${value} — unavailable in project workspace`, value); missing.disabled = true; select.add(missing); select.value = value; } };
    retain(tabSelect, S.hierarchy.tabs.filter((t) => t.workspace_id === workspace).map((t) => [t.id, `${t.name} · ${t.id}`]), tab, "Select an existing tab");
    retain(agentSelect, projectLiveAgents().filter((a) => a.tab_id === tabSelect.value).map((a) => [a.id, `${a.name} · ${a.id}`]), agent, "Select an existing agent");
  };
  const projectManagedAgents = () => S.managedAgents.filter((agent) => agent.project_id === S.selectedProjectId);
  const projectLiveAgents = () => {
    const binding = projectBinding();
    if (!S.projectLoaded || !S.hierarchyAvailable || !bindingReady() || !binding?.workspace_id || !binding.endpoint || !binding.server_incarnation) return [];
    const workspace = S.hierarchy.workspaces.find((workspace) => workspace.id === binding.workspace_id && workspace.endpoint === binding.endpoint && workspace.server_incarnation === binding.server_incarnation);
    return workspace ? S.hierarchy.agents.filter((agent) => agent.workspace_id === workspace.id) : [];
  };
  // Only a live backend annotation associates a pane with a managed owner.
  const projectDisplayOwner = (live) => {
    if (live.managed_agent_id == null) return null;
    return projectManagedAgents().find((owner) => owner.id === live.managed_agent_id)
      || { id: live.managed_agent_id, name: "Unavailable agent", model: "" };
  };
  const projectBoardAgents = (panes = new Map()) => {
    const agents = new Map(projectManagedAgents().map((agent) => [`managed:${agent.id}`, { id: agent.id, key: `managed:${agent.id}`, name: agent.name, model: agent.model, permission: agentPlaybackLabel(agent), color: agent.color }]));
    for (const agent of projectLiveAgents()) {
      const owner = projectDisplayOwner(agent), id = owner?.id || agent.id, key = `${owner ? "managed" : "native"}:${id}`;
      if (owner && !agents.has(key)) continue;
      if (agent.id === agent.pane_id) panes.set(agent.id, { pane: agent, key });
      if (!agents.has(key)) agents.set(key, { id, key, name: agent.name, model: "", color: agentLaneColor(agent.id),
        nativeIdentity: JSON.stringify([focusScope(), agent.workspace_id, agent.tab_id, agent.pane_id, agent.name, agent.occupancy_id]) });
    }
    for (const task of S.tasks) {
      const lane = taskAgentLane(task, agents, panes);
      if (lane?.key.startsWith("native:")) lane.model = (task.native_source || task.agent_binding)?.model || task.model || "";
    }
    return [...agents.values()];
  };
  const projectNativeAgents = () => {
    const binding = projectBinding();
    if (!S.projectLoaded || !binding?.endpoint) return [];
    const tasks = S.tasks.filter((task) => task.project_id === S.selectedProjectId);
    const observations = binding.durable_id ? tasks.filter((task) => !task.native_source?.agent_deleted && task.native_source?.endpoint === binding.endpoint && task.native_source.workspace_durable_id === binding.durable_id) : [];
    const live = projectLiveAgents();
    const agents = new Map();
    for (const agent of live) {
      if (!agent.id || projectDisplayOwner(agent) || agents.has(agent.id)) continue;
      agents.set(agent.id, { id: agent.id, name: agent.name, tabId: agent.tab_id, liveAgent: agent, observation: null, model: "" });
    }
    // History decorates exact current runtimes, never adds roster membership.
    for (const task of observations) {
      const source = task.native_source, agent = agents.get(source.agent_id);
      if (!agent || agent.tabId !== source.tab_id || !source.occupancy_id || source.occupancy_id !== agent.liveAgent.occupancy_id) continue;
      agent.observation = task; agent.model = source.model || task.model || "";
    }
    return [...agents.values()];
  };
  // Context membership is reported for the current occupant, not inferred from its task history or edit permissions.
  const nativeContextEligible = agent => agent?.liveAgent?.context_eligible === true && Boolean(agent.liveAgent.occupancy_id);
  const workspaceContextUnavailable = () => {
    if (projectManagedAgents().length) return false;
    const native = projectNativeAgents();
    // With no live roster, task history remains inspectable.
    return native.length > 0 && !native.some(nativeContextEligible);
  };
  const syncTaskContextControls = task => {
    const tab = $("inspector-tab-context"), unavailable = workspaceContextUnavailable();
    if (unavailable && tab.getAttribute("aria-selected") === "true") {
      selectInspectorTab("details", tab === document.activeElement || $("inspector-context").contains(document.activeElement));
    }
    tab.disabled = unavailable;
    setTooltip(tab, unavailable ? "Context is unavailable: this workspace has no verified Trackr agent." : "");
    $("task-inspect-context").disabled = unavailable || !task || task.project_id !== S.selectedProjectId;
  };
  const selectedRosterAgent = () => S.rosterNativeId
    ? projectNativeAgents().find(agent => agent.id === S.rosterNativeId)
    : projectManagedAgents().find(agent => agent.id === S.rosterDraft?.id);
  const nativeRosterStatus = (agent) => `${agent.liveAgent.native_mutable === true ? "Native · Live · Pane rename available" : "Native · Live · Protected"}${agent.observation ? ` · Last observed ${nativeActivityLabel(agent.observation)}` : ""}`;
  const nativeRosterModel = (agent) => agent.model ? `Last observed: ${agent.model}` : "Not reported";
  const nativeRosterHelp = (agent) => !agent ? "This native agent is no longer listed in this workspace. Refresh the agent list."
    : agent.liveAgent.native_mutable !== true ? "You can’t rename this protected runtime. Delete requires Herdr to verify the pane and its owner. Task and session history stay intact. Requeue or reassign any remaining shared-worker tasks. Play alone won’t restart them."
    : "Edit renames this live Herdr pane. Delete closes only this pane and stops its active work. Saved session history stays intact. You can’t change the agent’s model, color or playback here. The agent stays native, not a managed owner.";
  const nativeRosterTarget = (agent) => ({ workspace_id: agent.liveAgent.workspace_id, tab_id: agent.tabId, expected_name: agent.name, expected_occupancy_id: agent.liveAgent.occupancy_id });
  const nativeRosterDeleteReason = (agent, draft = null) => {
    if (!agent || !bindingReady() || !S.hierarchyAvailable) return "Refresh the workspace’s agent list before deleting.";
    return nativeRosterEditReason(agent, draft, true);
  };
  const nativeRosterEditReason = (agent, draft = null, deleting = false) => {
    if (!agent || !deleting && agent.liveAgent.native_mutable !== true) return nativeRosterHelp(agent);
    const live = agent.liveAgent, binding = projectBinding();
    if (!live.occupancy_id) return "Trackr couldn’t verify which session is in this pane, so you can’t rename or delete it.";
    if (!bindingReady() || !binding || live.id !== live.pane_id || !live.tab_id || !live.name || live.workspace_id !== binding.workspace_id || !deleting && projectDisplayOwner(live)) return "Trackr couldn’t verify the native pane. Refresh the agent list before editing.";
    if (draft?.nativeReadback) return "Outcome unknown. Return to Agents and select Refresh before making another change. Trackr hasn’t retried. Your name draft is still available.";
    if (draft && (draft.endpoint !== binding.endpoint || draft.incarnation !== binding.server_incarnation || json(draft.target) !== json(nativeRosterTarget(agent)))) return "Native identity changed. Return to Agents, select Refresh and choose the same agent again. Your name draft is unchanged. Nothing was sent.";
    return "";
  };
  const agentPlaybackLabel = (agent) => agent.paused ? "Agent paused" : "Agent permitted";
  // Retained execution state identifies the attempt, not live model/tool activity.
  const agentOwnedAttempts = (agent) => agent?.project_id === S.selectedProjectId
    ? S.tasks.filter((task) => !task.native_source && task.project_id === agent.project_id && task.agent_id === agent.id && task.status === "doing" && task.execution_state === "running")
    : [];
  const rosterActivityLabel = (agent) => {
    const attempts = agentOwnedAttempts(agent), permission = agent.paused ? "Paused" : "Permitted";
    if (attempts.some((task) => task.execution_activity === "running")) return `${permission} · Running`;
    if (attempts.some((task) => !["paused", "waiting"].includes(task.execution_activity))) return `${permission} · Unknown`;
    return agent.paused ? "Paused" : `Permitted · ${attempts.length ? "Armed" : "Idle"}`;
  };
  const taskManagedAgentOptions = (value = $("task-managed-agent").value) => {
    const agents = projectManagedAgents(), select = $("task-managed-agent"), preferred = S.taskDraft?.preferredAgent;
    const index = agents.findIndex((agent) => agent.id === preferred);
    if (index > 0) agents.unshift(agents.splice(index, 1)[0]);
    select.replaceChildren(...agents.map((agent) => new Option(`${agentDisplayLabel(agent.name, agent.model)} · ${agent.model}`, agent.id)));
    if (!value || !agents.some((agent) => agent.id === value)) {
      const placeholder = new Option(value ? `${value} · unavailable` : S.taskDraft?.preserveExistingOwnership ? "Existing model ownership · unchanged" : agents.length ? "Select a named agent" : "No agents · create one in Agents", value || "");
      placeholder.disabled = true; select.prepend(placeholder);
    }
    select.value = value || "";
  };
  const taskAssignmentControls = () => {
    const draft = S.taskDraft; if (!draft) return;
    const supported = !draft.orchestrate && !["prompt_user_to_complete_task", "ask_user"].includes($("task-kind").value);
    $("task-managed-agent-field").hidden = !supported;
    $("task-managed-agent").disabled = S.busy || !supported || !projectManagedAgents().length;
    $("task-managed-agent").required = supported && !draft.original;
    const id = supported ? $("task-managed-agent").value : "", agent = projectManagedAgents().find((entry) => entry.id === id);
    if (agent && $("task-model").value !== agent.model) modelOptions($("task-model"), agent.model);
    $("task-model").disabled = S.busy || Boolean(id);
    const model = $("task-model"); model.dataset.modelLocked = String(Boolean(id));
    for (const option of model.options) {
      const text = option.textContent.replace(/ \(locked\)$/, "") + (id && option.selected ? " (locked)" : "");
      if (option.textContent !== text) option.textContent = text;
    }
  };
  const taskAssignmentPayload = (kind) => {
    if (["prompt_user_to_complete_task", "ask_user"].includes(kind)) return { model: null, agent_id: null };
    const id = $("task-managed-agent").value || null;
    const agent = id ? projectManagedAgents().find((entry) => entry.id === id) : null;
    if (id && !agent) throw new Error("Selected agent is no longer available. Choose a current named agent.");
    return { model: agent ? agent.model : $("task-model").value || null, agent_id: id };
  };
  const agentLimitDrafts = new Map();
  const projectAgentLimit = () => {
    const limit = selectedProject()?.max_agents;
    return Number.isInteger(limit) && limit >= 1 && limit <= 65535 ? limit : null;
  };
  const agentLimitDraft = () => {
    if (!selectedProject() || isProvisionalProject(S.selectedProjectId)) return null;
    if (!agentLimitDrafts.has(S.selectedProjectId)) agentLimitDrafts.set(S.selectedProjectId, { value: "", dirty: false, message: "", error: false });
    return agentLimitDrafts.get(S.selectedProjectId);
  };
  const lockLimitField = (stepper, input, disabled) => {
    // A confirmed adjustment may temporarily disable its own field. Retain a
    // local focus anchor, but never steal focus back after the user moves away.
    stepper.tabIndex = disabled ? 0 : -1;
    if (disabled && document.activeElement === input) stepper.focus({preventScroll:true});
    input.disabled = disabled;
    if (!disabled && document.activeElement === stepper) input.focus({preventScroll:true});
  };
  const agentLimitControls = () => {
    const limit = projectAgentLimit(), draft = agentLimitDraft(), input = $("agent-limit"), count = projectManagedAgents().length;
    const locked = S.busy || S.uncertain || Boolean(S.pick || S.drag) || !S.projectLoaded || !draft || limit === null;
    if (draft && !draft.dirty) draft.value = limit === null ? "" : String(limit);
    if (input.value !== (draft?.value || "")) input.value = draft?.value || "";
    lockLimitField($("agent-limit-stepper"), input, locked);
    input.dataset.projectId = S.selectedProjectId; input.dataset.projectEpoch = String(S.projectEpoch);
    $("agent-limit-save").disabled = locked;
    $("agent-limit-save").hidden = !draft?.dirty;
    const valid = /^[1-9][0-9]{0,4}$/.test(input.value) && Number(input.value) >= Math.max(1, count) && Number(input.value) <= 65535;
    $("agent-limit-less").disabled = locked || !valid || Number(input.value) <= Math.max(1, count);
    $("agent-limit-more").disabled = locked || !valid || Number(input.value) >= 65535;
    const state = $("roster-project-playback");
    state.textContent = S.queue.playing ? "⏸ Pause project" : "▶ Play project";
    state.dataset.playbackTone = S.queue.playing ? "pause" : "play";
    state.dataset.projectId = S.selectedProjectId; state.dataset.projectEpoch = String(S.projectEpoch);
    state.disabled = Boolean(projectPlaybackUnavailable());
    setTooltip(state, projectPlaybackUnavailable() || `${S.queue.playing ? "Pause" : "Play"} this project's ordinary task queue. Unsaved drafts are unchanged.`);
    $("roster-agent-total").textContent = `(${count}/${limit ?? "unavailable"})`;
    $("roster-new").disabled = locked || !bindingReady() || count >= limit;
    setTooltip($("roster-new"), limit === null ? "Refresh project capacity before creating agents." : count >= limit ? "Agent limit reached. Increase Project Agent Limit or remove an unused agent." : "Add an idle agent without starting playback. If both sources are configured, open Herdr with both sources and select an Editable workspace first.");
    const restriction = S.uncertain ? "Project Agent Limit change unconfirmed. Refresh before making another change." : S.busy ? "A change is pending. Wait for confirmation." : S.pick || S.drag ? "Finish or cancel the current selection or drag." : !S.projectLoaded || !draft || limit === null ? "Select and refresh a saved project before changing Project Agent Limit." : !valid ? `Enter a whole number from ${Math.max(1, count)} to 65535. Correct the value before using the arrows.` : "";
    $("agent-limit-availability").textContent = restriction;
    message(draft?.message || "", Boolean(draft?.error), "agent-limit-message");
  };
  const editAgentLimit = () => {
    const draft = agentLimitDraft(), input = $("agent-limit");
    if (!draft || S.busy || input.dataset.projectId !== S.selectedProjectId || input.dataset.projectEpoch !== String(S.projectEpoch)) return;
    draft.value = input.value; draft.dirty = true;
    agentLimitControls();
  };
  const saveAgentLimit = async () => {
    const draft = agentLimitDraft(), projectId = S.selectedProjectId, epoch = S.projectEpoch, input = $("agent-limit");
    if (!draft || S.busy || S.uncertain || S.pick || S.drag || !S.projectLoaded || projectAgentLimit() === null || input.dataset.projectId !== projectId || input.dataset.projectEpoch !== String(epoch)) return;
    editAgentLimit();
    const limit = Number(draft.value), count = projectManagedAgents().length;
    if (!/^[1-9][0-9]{0,4}$/.test(draft.value) || limit > 65535 || limit < count) {
      draft.message = `Project Agent Limit: enter a whole number from ${Math.max(1, count)} to 65535. The limit can’t be lower than the number of agents on the roster. Nothing was sent.`;
      draft.error = true; agentLimitControls(); return;
    }
    const finishMembershipChange = beginProjectMembershipChange();
    try {
      await mutate(`/api/projects/${encodeURIComponent(projectId)}/agent-limit`, "PUT", { max_agents: limit }, (project) => {
        if (project?.id !== projectId || !Number.isInteger(project.max_agents) || project.max_agents !== limit) throw new Error("Trackr couldn’t confirm the requested Project Agent Limit for this project.");
        upsert(S.projects, project); draft.dirty = false;
      }, "agent-limit-message");
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      draft.message = ""; draft.error = false;
    } catch (error) {
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      draft.message = `${error.rejected ? "Change rejected" : "Outcome unknown"}: ${error.message}. Draft retained.${error.rejected ? "" : " Refresh before making another change. No retry was made."}`; draft.error = true;
    } finally { finishMembershipChange(); }
    if (projectId === S.selectedProjectId && epoch === S.projectEpoch) { agentLimitControls(); rosterControls(); }
  };
  const stepLimit = async (kind, delta) => {
    const input = $(kind === "parallelism" ? "parallelism-limit" : "agent-limit");
    const projectId = S.selectedProjectId, epoch = S.projectEpoch;
    if (input.disabled || S.busy || S.uncertain || S.pick || S.drag || !S.projectLoaded || input.dataset.projectId !== projectId || input.dataset.projectEpoch !== String(epoch)) return;
    const minimum = kind === "parallelism" ? 1 : Math.max(1, projectManagedAgents().length), maximum = kind === "parallelism" ? 16 : 65535;
    if (!(kind === "parallelism" ? /^(?:[1-9]|1[0-6])$/ : /^[1-9][0-9]{0,4}$/).test(input.value)) return;
    const current = Number(input.value);
    if (current < minimum || current > maximum || (kind === "parallelism" && parallelismUnavailable())) return;
    const next = Math.max(minimum, Math.min(maximum, current + delta));
    if (next === current) return;
    const focused = document.activeElement === input;
    input.value = String(next);
    if (kind === "parallelism") { editParallelism(); await saveParallelism(); } else { editAgentLimit(); await saveAgentLimit(); }
    // Disabling a pending input can move browser focus to the body. Restore only
    // that lost focus, never steal it after navigation or a deliberate focus move.
    if (focused && !input.disabled && projectId === S.selectedProjectId && epoch === S.projectEpoch && $("roster-dialog").open && (document.activeElement === input || document.activeElement === document.body)) input.focus();
  };
  const parallelismDrafts = new Map();
  const parallelismDraft = () => {
    if (!selectedProject() || isProvisionalProject(S.selectedProjectId)) return null;
    if (!parallelismDrafts.has(S.selectedProjectId)) parallelismDrafts.set(S.selectedProjectId, { value: "", dirty: false, message: "", error: false });
    return parallelismDrafts.get(S.selectedProjectId);
  };
  const parallelismUnavailable = () => {
    if (!S.projectLoaded || !Array.isArray(S.queue.active_task_ids) || projectParallelismLimit() === null) return "Refresh the project and queue before changing Project Concurrency.";
    return "";
  };
  const parallelismControls = () => {
    const draft = parallelismDraft(), limit = projectParallelismLimit(), input = $("parallelism-limit"), unavailable = parallelismUnavailable();
    const locked = S.busy || S.uncertain || Boolean(S.pick || S.drag) || !draft;
    const restriction = S.uncertain ? "Project Concurrency change unconfirmed. Select Refresh and check the result before making another change." : S.busy ? "A change is pending. Wait for confirmation before changing Project Concurrency." : S.pick || S.drag ? "Finish or cancel the current selection or drag before changing Project Concurrency." : !draft ? "Select a saved project before changing Project Concurrency." : unavailable;
    if (draft && !draft.dirty) draft.value = limit === null ? "" : String(limit);
    if (input.value !== (draft?.value || "")) input.value = draft?.value || "";
    input.dataset.projectId = S.selectedProjectId; input.dataset.projectEpoch = String(S.projectEpoch);
    const stepper = $("parallelism-stepper");
    lockLimitField(stepper, input, locked || Boolean(unavailable));
    $("parallelism-save").disabled = locked || Boolean(unavailable);
    $("parallelism-save").hidden = !draft?.dirty;
    const valid = /^(?:[1-9]|1[0-6])$/.test(input.value), invalid = valid ? "" : "Enter a whole number from 1 to 16 for Project Concurrency, then select Save. Correct the value before using the arrows.";
    $("parallelism-less").disabled = input.disabled || !valid || Number(input.value) <= 1;
    $("parallelism-more").disabled = input.disabled || !valid || Number(input.value) >= 16;
    setTooltip(input, restriction || "Project Concurrency: run 1–16 ordinary tasks at a time in this project.");
    setTooltip($("parallelism-save"), restriction || "Save the Project Concurrency value you entered.");
    setTooltip($("parallelism-less"), restriction || invalid || (Number(input.value) <= 1 ? "Project Concurrency is at its minimum of 1." : "Decrease Project Concurrency and save immediately."));
    setTooltip($("parallelism-more"), restriction || invalid || (Number(input.value) >= 16 ? "Project Concurrency is at its maximum of 16." : "Increase Project Concurrency and save immediately."));
    setTooltip(stepper, restriction || invalid);
    $("parallelism-refresh").disabled = S.busy || Boolean(S.pick || S.drag);
    $("roster-close").disabled = S.busy;
    $("parallelism-form").setAttribute("aria-busy", String(S.busy));
    message(draft?.message || "", Boolean(draft?.error), "parallelism-message");
  };
  const editParallelism = () => {
    const input = $("parallelism-limit"), draft = parallelismDraft();
    if (!draft || S.busy || input.dataset.projectId !== S.selectedProjectId || input.dataset.projectEpoch !== String(S.projectEpoch)) return;
    draft.value = input.value; draft.dirty = true;
    parallelismControls();
  };
  const saveParallelism = async () => {
    const draft = parallelismDraft(), projectId = S.selectedProjectId, epoch = S.projectEpoch, input = $("parallelism-limit");
    if (!draft || input.dataset.projectId !== projectId || input.dataset.projectEpoch !== String(epoch)) return;
    if (S.busy || S.uncertain || S.pick || S.drag) return;
    editParallelism();
    const unavailable = parallelismUnavailable();
    if (unavailable || draft.value !== draft.value.trim() || !/^(?:[1-9]|1[0-6])$/.test(draft.value)) {
      draft.message = unavailable || "Project Concurrency: enter a whole number from 1 to 16, with no spaces, signs, fractions or exponents. Nothing was sent.";
      draft.error = true; parallelismControls(); return;
    }
    const limit = Number(draft.value), finishMembershipChange = beginProjectMembershipChange();
    let confirmed = false;
    try {
      await mutate(`/api/projects/${encodeURIComponent(projectId)}/parallelism`, "PUT", { max_parallel_tasks: limit }, (project) => {
        if (project?.id !== projectId || !Number.isInteger(project.max_parallel_tasks) || project.max_parallel_tasks !== limit) throw new Error("Trackr couldn’t confirm the requested Project Concurrency for this project.");
        upsert(S.projects, project); draft.dirty = false; confirmed = true;
      }, "parallelism-message");
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      draft.message = "";
      draft.error = false;
    } catch (error) {
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      draft.message = `${error.rejected ? "Change rejected" : "Outcome unknown"}: ${error.message}. Draft retained.${error.rejected ? "" : " Refresh persisted state before another change."}`;
      draft.error = true;
    } finally { finishMembershipChange(); }
    if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
    if (confirmed) {
      const refreshed = await refresh(false, true);
      if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
      if (!refreshed) { draft.message = "Saved; queue refresh failed. Refresh persisted state before another change."; draft.error = true; }
    }
    parallelismControls();
  };
  const refreshParallelism = async () => {
    const projectId = S.selectedProjectId, epoch = S.projectEpoch, draft = parallelismDraft();
    const refreshed = await refresh(true);
    if (!draft || projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
    draft.message = refreshed ? "" : "Refresh failed. Previous state and draft retained.";
    draft.error = !refreshed; parallelismControls();
  };
  const rosterOptions = () => {
    const agents = projectManagedAgents(), natives = projectNativeAgents(), id = S.rosterNativeId ? `native:${S.rosterNativeId}` : S.rosterDraft?.id || "", select = $("roster-selection");
    options(select, [
      ...agents.map((agent) => [agent.id, `${agentPlaybackLabel(agent)} · ${agent.id} · ${agentDisplayLabel(agent.name, agent.model)} · ${agent.model}`]),
      ...natives.map((agent) => [`native:${agent.id}`, `${nativeRosterStatus(agent)} · ${agent.id} · ${agentDisplayLabel(agent.name, agent.model)} · ${nativeRosterModel(agent)}`]),
    ], id, "Create a named agent");
    if (id && ![...select.options].some((option) => option.value === id)) { const missing = new Option(`${id} — unavailable; draft retained`, id); missing.disabled = true; select.add(missing); select.value = id; }
    renderRosterRows(natives);
  };
  const renderRosterDetails = (natives = projectNativeAgents()) => {
    const id = S.rosterDraft?.id || "", agent = projectManagedAgents().find((entry) => entry.id === id);
    const owner = $("roster-details-owner"), tasks = $("roster-details-tasks");
    if (S.rosterNativeId) {
      const native = natives.find((entry) => entry.id === S.rosterNativeId);
      owner.textContent = native ? `${agentDisplayLabel(native.name || "Native agent", native.model)} · ${native.id} · Tab ${native.tabId} · ${nativeRosterStatus(native)} · ${nativeRosterModel(native)}` : "Selected native agent is no longer available in this workspace. No managed agent is selected.";
      const source = native?.observation?.native_source, binding = projectBinding();
      tasks.replaceChildren(...(native ? [
        el("li", "This agent is listed in the current workspace. Its presence doesn’t tell you which model it uses or whether it’s working."),
        el("li", nativeRosterHelp(native)),
        el("li", `Endpoint: ${binding.endpoint} · Workspace identity: ${binding.durable_id}`),
        ...(source ? [
          el("li", `Last observed task: ${native.observation.title} · ${native.observation.id} · Tab ${source.tab_id}`),
          el("li", `Session: ${source.session_id} · Prompt: ${source.prompt_id}`),
          ...(source.diagnostic ? [el("li", source.diagnostic)] : []),
        ] : [el("li", "No task observation reports this agent's model or activity.")]),
      ] : []));
      return;
    }
    owner.textContent = agent ? `${agentDisplayLabel(agent.name, agent.model)} · ${agent.id} · ${rosterActivityLabel(agent)}` : id ? "Selected agent is no longer available in this project." : "Select a named agent to see its recorded attempts.";
    const attempts = agentOwnedAttempts(agent);
    tasks.replaceChildren(...(attempts.length ? attempts.map((task) => {
      const activity = { running: "Running", paused: "Paused at boundary", waiting: "Waiting at boundary" }[task.execution_activity] || "Unknown · live evidence unavailable";
      const row = el("li", `${task.title} · Doing · execution state Running · activity ${activity}`);
      row.dataset.taskId = task.id;
      return row;
    }) : [el("li", "None")]));
  };
  const renderRosterRows = (natives = projectNativeAgents()) => {
    const root = $("roster-list"), projectId = S.selectedProjectId, epoch = S.projectEpoch;
    const scope = focusScope();
    const focused = root.contains(document.activeElement) ? { id: document.activeElement.dataset.agentId, native: document.activeElement.dataset.nativeAgent === "true", permission: document.activeElement.classList.contains("roster-permission") } : null;
    root.replaceChildren();
    for (const agent of projectManagedAgents()) {
      const row = el("div", undefined, "roster-row"), entry = el("button", undefined, "roster-entry"), bot = agentBotIcon(), permission = el("button", rosterActivityLabel(agent), "roster-permission");
      entry.type = permission.type = "button"; entry.dataset.agentId = agent.id;
      bot.style.color = agent.color;
      const agentIdentity = el("span", undefined, "roster-agent"), identity = el("span", undefined, "roster-identity");
      identity.append(el("span", agentDisplayLabel(agent.name, agent.model), "roster-entry-name"));
      agentIdentity.append(bot, identity); entry.append(agentIdentity, el("span", agent.model, "roster-entry-model"));
      entry.setAttribute("aria-label", `Select ${agentDisplayLabel(agent.name, agent.model)} · ${agent.id} · ${agent.model}. Focus its live Herdr pane if available.`);
      setTooltip(entry, `${agentDisplayLabel(agent.name, agent.model)} · ${agent.id} · ${agent.model}. Select to focus its live Herdr pane; double-click to edit.`);
      permission.dataset.agentId = agent.id; permission.dataset.paused = String(Boolean(agent.paused)); permission.setAttribute("aria-label", `${agentDisplayLabel(agent.name, agent.model)}: ${rosterActivityLabel(agent)}. ${agent.paused ? "Permit" : "Pause"} agent`);
      entry.disabled = S.busy || S.uncertain; permission.disabled = S.busy || S.uncertain || Boolean(S.pick || S.drag);
      entry.setAttribute("aria-pressed", String(!S.rosterNativeId && S.rosterDraft?.id === agent.id));
      entry.addEventListener("click", attempt(() => { if (scope === focusScope() && root.contains(entry)) chooseAgentOwner(`managed:${agent.id}`, true); }, "roster-message"));
      entry.addEventListener("dblclick", attempt(() => { if (projectId === S.selectedProjectId && epoch === S.projectEpoch) openAgentEditor(agent.id); }, "roster-message"));
      permission.addEventListener("click", attempt(async () => {
        if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
        await controlAgentPlayback(agent.id);
      }, "roster-message"));
      row.append(entry, permission); root.append(row);
    }
    for (const agent of natives) {
      const row = el("div", undefined, "roster-row"), entry = el("button", undefined, "roster-entry"), bot = agentBotIcon();
      entry.type = "button"; entry.dataset.agentId = agent.id; entry.dataset.nativeAgent = "true";
      const agentIdentity = el("span", undefined, "roster-agent"), identity = el("span", undefined, "roster-identity");
      identity.append(el("span", agentDisplayLabel(agent.name || "Native agent", agent.model), "roster-entry-name"));
      agentIdentity.append(bot, identity); entry.append(agentIdentity, el("span", nativeRosterModel(agent), "roster-entry-model"));
      entry.setAttribute("aria-label", `Select native agent ${agentDisplayLabel(agent.name || agent.id, agent.model)} · ${agent.id} · Tab ${agent.tabId} · ${nativeRosterModel(agent)}. ${nativeRosterHelp(agent)}`);
      setTooltip(entry, `${agent.id} · Tab ${agent.tabId} · ${nativeRosterHelp(agent)}`);
      entry.setAttribute("aria-pressed", String(S.rosterNativeId === agent.id));
      const occupied = agent.liveAgent.occupancy_id;
      const currentRow = () => scope === focusScope() && root.contains(entry)
        && projectNativeAgents().some((latest) => latest.id === agent.id && latest.liveAgent.occupancy_id === occupied);
      entry.addEventListener("click", attempt(() => { if (currentRow()) chooseAgentOwner(`native:${agent.id}`, true); }, "roster-message"));
      if (!nativeRosterEditReason(agent)) entry.addEventListener("dblclick", attempt(() => { if (currentRow()) openAgentEditor(agent.id, true); }, "roster-message"));
      const status = el("span", nativeRosterStatus(agent), "roster-native-status");
      setTooltip(status, agent.observation ? "Activity from the last observed project task, not live work." : "This agent is in the current workspace. Its model and activity are unknown.");
      row.append(entry, status); root.append(row);
    }
    if (!root.children.length) root.append(el("p", "No agents yet.", "muted"));
    if (focused) [...root.querySelectorAll("button")].find((button) => button.dataset.agentId === focused.id && (button.dataset.nativeAgent === "true") === focused.native && button.classList.contains("roster-permission") === focused.permission)?.focus({ preventScroll: true });
    renderRosterDetails(natives);
    if (inspection && $("context-dialog").open) syncContextInspector();
  };
  const showRosterOverview = () => {
    if (S.busy) return;
    retainEditor("roster");
    setMenuTitle("roster-heading", "agents", "Agents"); $("roster-overview").hidden = false; $("roster-actions").hidden = false; $("roster-form").hidden = true;
    $("roster-dialog").classList.toggle("agent-editor", false); $("roster-close").hidden = true;
    const renamed = $("roster-dialog").classList.contains("rename-only");
    $("roster-dialog").classList.remove("rename-only");
    clearPointerPopup($("roster-dialog"));
    if (renamed) $("roster-dialog").close();
    rosterOptions(); rosterControls(); parallelismControls(); agentLimitControls();
    void refreshRosterHierarchy().catch(() => {});
  };
  const openAgentEditor = (id = "", native = false) => {
    if (!native && !id && (projectAgentLimit() === null || projectManagedAgents().length >= projectAgentLimit())) throw new Error("Agent capacity reached or unavailable. Review capacity in Agents.");
    if (native) {
      const agent = projectNativeAgents().find((entry) => entry.id === id);
      const reason = nativeRosterEditReason(agent, S.rosterNativeId === id ? S.rosterDraft : null);
      if (reason) throw new Error(reason);
      selectNativeRoster(id);
      if (S.rosterDraft.nativeReadback || S.uncertain) throw new Error("The previous change is unconfirmed. Refresh the workspace’s agent list before reopening this editor.");
    } else editRoster(id);
    delete S.rosterDraft.renameTarget;
    setMenuTitle("roster-heading", native || id ? "edit" : "new", native ? "Edit Native Agent" : id ? "Edit Agent" : "New Agent");
    $("roster-overview").hidden = true; $("roster-actions").hidden = true; $("roster-form").hidden = false; $("roster-dialog").classList.toggle("agent-editor", true); $("roster-close").hidden = false;
    $("roster-name").focus();
    $("roster-dialog").classList.remove("rename-only");
    clearPointerPopup($("roster-dialog"));
    rosterControls();
  };
  const rosterPastels = ["#89b4fa", "#cba6f7", "#f5c2e7", "#f38ba8", "#fab387", "#f9e2af", "#a6e3a1", "#94e2d5", "#89dceb", "#b4befe"];
  const cycleColor = (prefix,direction) => {
    const field=$(prefix), index=rosterPastels.indexOf(field.value.toLowerCase());
    field.value=rosterPastels[index<0 ? direction<0 ? rosterPastels.length-1 : 0 : (index+direction+rosterPastels.length)%rosterPastels.length];
    $(`${prefix}-picker`).value=field.value;
  };
  const cycleRosterColor = direction => {
    if (!S.busy && !S.uncertain && !S.rosterNativeId) cycleColor("roster-color",direction);
  };
  const rosterControls = () => {
    const native = Boolean(S.rosterNativeId), renameOnly = $("roster-dialog").classList.contains("rename-only"), id = native ? S.rosterNativeId : S.rosterDraft?.id, locked = S.busy || S.uncertain, agent = selectedRosterAgent(), missing = Boolean(id && !agent);
    const nativeReason = native ? nativeRosterEditReason(agent, S.rosterDraft) : "";
    for (const field of document.querySelectorAll("#roster-form input, #roster-form select")) field.disabled = S.busy || native || renameOnly;
    for (const button of document.querySelectorAll("#roster-form button")) button.disabled = S.busy;
    $("roster-name").disabled = S.busy || Boolean(native && nativeReason);
    // HTML maxlength counts UTF-16 units; native validation counts Unicode characters.
    $("roster-name").maxLength = native ? 1024 : 200;
    $("roster-name").dataset.menuLabelLimit = native ? "512" : "100";
    menuFieldLabel($("roster-name"), "Name", "Required");
    $("roster-model").closest("label").hidden = native;
    $("roster-color-label").hidden = $("roster-color-row").hidden = native;
    if (renameOnly) {
      $("roster-model").closest("label").hidden = true;
      $("roster-color-label").hidden = $("roster-color-row").hidden = true;
    }
    for (const button of $("roster-color-row").querySelectorAll("button")) button.disabled = S.busy || native;
    $("roster-save").disabled = !S.rosterDraft || locked || !bindingReady() || missing || Boolean(nativeReason) || (!native && !id && (projectAgentLimit() === null || projectManagedAgents().length >= projectAgentLimit()));
    $("roster-delete").disabled = locked || !id || missing || Boolean(native && nativeRosterDeleteReason(agent, S.rosterDraft));
    $("roster-delete").hidden = !id;
    $("roster-save").textContent = native || id ? "Save" : "Add";
    $("roster-playback").hidden = native || !id;
    $("roster-playback").disabled = native || locked || Boolean(S.pick || S.drag) || !agent;
    $("roster-playback").textContent = agent?.paused ? "Play agent" : "Pause agent";
    if (renameOnly) $("roster-delete").hidden = $("roster-playback").hidden = true;
    const firstAction = $(renameOnly ? "roster-save" : "roster-cancel");
    if (firstAction.parentElement.firstChild !== firstAction) firstAction.parentElement.prepend(firstAction);
    $("roster-details-toggle").disabled = !contextOwner(agent);
    $("roster-edit-selected").disabled = locked || !agent || Boolean(nativeReason);
    $("roster-delete-selected").disabled = $("roster-delete").disabled;
    $("roster-pause-selected").disabled = $("roster-playback").disabled;
    $("roster-pause-selected").hidden = native;
    $("roster-pause-selected").textContent = agent?.paused ? "Play agent" : "Pause agent";
    $("roster-close-footer").disabled = S.busy;
    $("roster-playback-status").textContent = native ? nativeReason || nativeRosterHelp(agent) : missing ? "Agent unavailable. Refresh." : "";
    setMenuHint("parallelism-keys", menuMoveHint);
    setMenuHint("agent-limit-keys", menuMoveHint);
    setMenuHint("roster-editor-keys", native ? [
      ["key", "↑↓←→"], ["text", " Focus nearest control · "], ["key", "Enter"],
      ["text", " Activate · "], ["key", "Ctrl/Cmd+S"], ["text", " Save name · "], ["key", "Esc"], ["text", " Close"],
    ] : [
      ...menuMoveHint, ["text", " · "], ["key", "Ctrl/Cmd+S"], ["text", " Save · "],
      ["key", "Alt"], ["text", "+"], ["key", "←"], ["text", "/"], ["key", "→"],
      ["text", " Color · "], ["key", "Esc"], ["text", " Close"],
    ]);
    setMenuHint("roster-keyboard-help", [
      ["key", "N"], ["text", " New · "], ["key", "E"], ["text", " Edit · "],
      ["key", "D"], ["text", "/"], ["key", "Delete"], ["text", " Delete immediately · "], ["key", "C"], ["text", " Context · "],
      ["key", "Space"], ["text", " Play/Pause agent · "], ["key", "Esc"], ["text", " Close"],
    ]);
    for (const button of $("roster-list").querySelectorAll("button")) button.disabled = locked || Boolean(S.pick || S.drag);
    $("roster-refresh").disabled = S.busy; $("roster-discovery-refresh").disabled = S.busy; $("roster-close").disabled = S.busy;
    agentLimitControls();
  };
  const selectNativeRoster = (id, acceptTarget = true) => {
    if (S.busy) return;
    const agent = projectNativeAgents().find((entry) => entry.id === id);
    if (!agent) throw new Error("This native agent is no longer available in the current workspace. Refresh the roster.");
    retainEditor("roster");
    S.rosterNativeId = id;
    const key = `${S.selectedProjectId}:roster:native:${id}`;
    if (!restoreEditor("roster", key)) {
      S.rosterDraft = { id, native: true };
      $("roster-form").reset(); $("roster-name").value = agent.name || "";
      $("roster-model").replaceChildren();
    }
    // Only an intentional selection accepts a new target. Passive refreshes
    // must not authorize deletion of a changed pane or workspace.
    if (!S.rosterDraft.nativeReadback && acceptTarget) {
      const binding = projectBinding();
      if (S.rosterDraft.target?.expected_occupancy_id !== agent.liveAgent.occupancy_id) $("roster-name").value = agent.name || "";
      Object.assign(S.rosterDraft, { target: nativeRosterTarget(agent), endpoint: binding.endpoint, incarnation: binding.server_incarnation });
    }
    rosterOptions(); rosterControls(); $("roster-details").open = true;
    message(nativeRosterHelp(agent), false, "roster-message");
  };
  const editRoster = (id = "") => {
    if (S.busy) return;
    // Retain each agent's unsaved fields independently when changing selection.
    if (S.rosterDraft) retainEditor("roster");
    const agent = projectManagedAgents().find((entry) => entry.id === id);
    if (id && !agent) { rosterOptions(); throw new Error("This named agent is no longer available in the current project. Refresh the roster."); }
    S.rosterNativeId = "";
    const key = `${S.selectedProjectId}:roster:${id || "new"}`;
    const restored = restoreEditor("roster", key);
    if (!restored) {
      S.rosterDraft = { id };
      $("roster-form").reset();
      $("roster-name").value = agent?.name || "";
      $("roster-color").value = agent?.color || "#89b4fa"; $("roster-color-picker").value = $("roster-color").value;
      message("", false, "roster-message");
    }
    modelOptions($("roster-model"), restored ? $("roster-model").value : agent?.model);
    rosterOptions(); rosterControls();
    if ($("roster-dialog").open && !$("roster-form").hidden) $("roster-name").focus();
  };
  const openRoster = () => {
    if (!S.projectLoaded) throw new Error("Wait for the workspace tasks to load before editing the roster.");
    syncRosterOwner(S.agentFilter);
    $("roster-details").open = false;
    showRosterOverview(); $("roster-dialog").showModal();
    if (!focusSelectedRosterRow()) $("roster-new").focus();
  };
  const mutateNativeRoster = async (method) => {
    const draft = S.rosterDraft, id = S.rosterNativeId, agent = projectNativeAgents().find((entry) => entry.id === id);
    const statusId = $("roster-dialog").open ? "roster-message" : "message";
    if (!draft?.native || draft.id !== id) throw new Error("Select the native agent you want to edit.");
    const reason = method === "DELETE" ? nativeRosterDeleteReason(agent, draft) : nativeRosterEditReason(agent, draft);
    if (reason) throw new Error(reason);
    const name = $("roster-name").value;
    if (method === "PUT") {
      if (S.rosterDraft?.renameTarget) exactRenameName(name, 512);
      else if (!name || name.trim() !== name || [...name].length > 512 || /[\u0000-\u001f\u007f-\u009f]/.test(name)) throw new Error("Native agent name must contain 1–512 characters with no leading/trailing whitespace or control characters. The name is saved exactly as entered.");
    }
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch, target = { ...draft.target };
    const query = method === "DELETE" ? `?${new URLSearchParams(target)}` : "";
    retainEditor("roster");
    try {
      await mutate(`/api/hierarchy/agents/${encodeURIComponent(id)}${query}`, method, method === "PUT" ? { ...target, name } : undefined, (hierarchy) => {
        if (!Array.isArray(hierarchy?.agents) || !Array.isArray(hierarchy.workspaces) || !Array.isArray(hierarchy.tabs)
          || !hierarchy.workspaces.some((workspace) => workspace.id === target.workspace_id && workspace.endpoint === draft.endpoint && workspace.server_incarnation === draft.incarnation)) throw new Error("Trackr couldn’t confirm the workspace’s agent list.");
        const live = hierarchy.agents.find((entry) => entry.id === id);
        if (method === "PUT" ? !live || live.pane_id !== id || live.workspace_id !== target.workspace_id || live.tab_id !== target.tab_id || live.name !== name || live.occupancy_id !== target.expected_occupancy_id || live.native_mutable !== true : live) throw new Error("Trackr couldn’t confirm the change to the selected Herdr pane.");
        S.hierarchy = hierarchy; S.hierarchyAvailable = true;
        ++agentFocus.revision; agentFocus.readScope = focusScope();
        discardEditor("roster");
      }, statusId);
    } catch (error) {
      if (!error.rejected) draft.nativeReadback = true;
      if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
      if (!error.rejected) {
        retainEditor("roster");
        await refreshRosterHierarchy().catch(() => {});
      }
      if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
      rosterOptions(); rosterControls();
      throw new Error(`${error.rejected ? "Native change rejected" : "Native outcome unknown"}: ${error.message}. Your name draft is unchanged.${error.rejected ? " Refresh and check the agent’s identity before editing again." : " Trackr requested the latest agent list. Return to Agents and select Refresh before making another change. No retry was made."}`);
    }
    if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
    if (method === "PUT") selectNativeRoster(id);
    else { S.rosterNativeId = ""; editRoster(); }
    showRosterOverview();
    const refreshed = await refresh();
    if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
    message(`${method === "PUT" ? "Native agent renamed without restarting its session or making it a managed owner." : "Confirmed that the selected Herdr pane is gone and removed it from the roster. Task results and saved session history are intact."}${refreshed ? "" : " The change was confirmed, but the refresh failed. Refresh before making another change. Don’t repeat this one."}`, !refreshed, statusId);
  };
  const saveRoster = async () => {
    const renameTarget = S.rosterDraft?.renameTarget;
    if (renameTarget) requireContextTarget(renameTarget, "rename");
    if (S.rosterNativeId) return mutateNativeRoster("PUT");
    const draft = S.rosterDraft; if (!draft) return;
    if (!draft.id && (projectAgentLimit() === null || projectManagedAgents().length >= projectAgentLimit())) throw new Error("Agent capacity reached or unavailable. Review capacity before adding an agent.");
    const agent = projectManagedAgents().find((entry) => entry.id === draft.id);
    const name = renameTarget ? exactRenameName($("roster-name").value, 100) : $("roster-name").value.trim(), color = renameTarget ? agent.color : $("roster-color").value;
    if (!name || [...name].length > 100 || /[\u0000-\u001f\u007f-\u009f]/.test(name)) throw new Error("Agent name must contain 1–100 characters with no control characters.");
    if (!/^#[0-9a-f]{6}$/.test(color)) throw new Error("Color must be lowercase #rrggbb, such as #89b4fa.");
    if (draft.id && !agent) throw new Error("This named agent is no longer available. Refresh before saving; your draft is retained.");
    const body = { name, color, model: renameTarget ? agent.model : requireModel($("roster-model").value) };
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    const savedAgent = await mutate(draft.id ? `/api/managed-agents/${encodeURIComponent(draft.id)}` : "/api/managed-agents", draft.id ? "PUT" : "POST", body, (agent) => {
      if (!agent?.id || (draft.id && agent.id !== draft.id) || agent.project_id !== projectId || agent.name !== name || agent.color !== color || agent.model !== body.model) throw new Error("Trackr couldn’t confirm the selected agent and model. Your draft is unchanged. Refresh to check the result.");
      upsert(S.managedAgents, agent);
      for (const task of S.tasks) if (task.agent_id === agent.id) task.assigned_agent = agent;
      discardEditor("roster");
    }, "roster-message");
    if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
    editRoster(savedAgent.id);
    if (!draft.id) message("Created a named agent in this Herdr workspace. It’s idle. No tasks or playback started.", false, "roster-message");
    else message("Agent saved.", false, "roster-message");
    showRosterOverview();
    await refresh();
  };
  const controlRosterPlayback = async () => {
    if (S.rosterNativeId) throw new Error("Playback controls here apply only to named managed agents, not native agents.");
    return controlAgentPlayback(S.rosterDraft?.id);
  };
  const controlAgentPlayback = async (id) => {
    const draft = S.rosterDraft, agent = projectManagedAgents().find((entry) => entry.id === id);
    if (!agent) throw new Error("Select an available named agent to control playback.");
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch, playing = Boolean(agent.paused);
    try {
      await mutate(`/api/managed-agents/${encodeURIComponent(id)}/playback`, "POST", { playing }, (updated) => {
        upsert(S.managedAgents, updated);
        for (const task of S.tasks) if (task.agent_id === updated.id) task.assigned_agent = updated;
        rosterOptions(); rosterControls();
        if (S.taskDraft) { taskManagedAgentOptions(); taskAssignmentControls(); }
      }, "roster-message");
      if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
      if (S.rosterDraft === draft) message(`${playing ? "Agent permitted" : "Agent paused"} · ${id}. Unsaved fields retained.`, false, "roster-message");
      await refresh();
    } catch (error) {
      if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch || S.rosterDraft !== draft) return;
      throw error;
    }
  };
  const deleteRoster = async () => {
    if (S.rosterNativeId) return mutateNativeRoster("DELETE");
    const id = S.rosterDraft?.id, agent = projectManagedAgents().find((entry) => entry.id === id);
    if (!agent) throw new Error("Select an available named agent to delete.");
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    const statusId = $("roster-dialog").open ? "roster-message" : "message";
    await mutate(`/api/managed-agents/${encodeURIComponent(id)}`, "DELETE", undefined, () => {
      S.managedAgents = S.managedAgents.filter((entry) => entry.id !== id); discardEditor("roster");
    }, statusId);
    if (projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
    editRoster(); showRosterOverview();
    message("Named agent deleted. No tasks were deleted.", false, statusId); await refresh();
  };
  const taskMenuLabels = () => {
    const orchestrate = Boolean(S.taskDraft?.orchestrate);
    for (const [id, text, requirement] of [
      ["task-title", "Title", "Required"],
      ["task-description", "Description", "Optional"],
      ["task-model", "Model Selection"],
      ["task-tab", orchestrate ? "Tab Selection" : "Tab", "Required"],
      ["task-agent", orchestrate ? "Ask User Target Agent" : "Agent", "Required"],
      ["usage-policy", "Planning Subagent Usage"],
    ]) menuFieldLabel($(id), text, requirement);
  };
  const taskFields = () => {
    const draft = S.taskDraft; if (!draft) return; const kind = $("task-kind").value;
    $("task-kind").closest("label").hidden = true; $("task-kinds").hidden = draft.orchestrate;
    for (const button of $("task-kinds").children) button.setAttribute("aria-pressed", String(button.dataset.taskKind === kind));
    $("task-mode-help").hidden = draft.orchestrate;
    $("task-mode-label").hidden = draft.orchestrate;
    $("task-mode-help").textContent = {
      standard: "Run once, optionally with a Todo checklist or OMP subagents.",
      agentic_loop: "Repeat until the end condition is met.",
      prompt_user_to_complete_task: "Wait for a person to complete the work.",
      ask_user: "Ask through the selected workspace agent.",
    }[kind];
    $("task-dialog").dataset.taskKind = !draft.orchestrate ? kind : "";
    $("task-dialog").dataset.orchestrate = String(draft.orchestrate);
    taskMenuLabels();
    $("orchestrate-goals-field").hidden = !draft.orchestrate;
    for (const id of ["task-title", "task-description"]) $(id).closest("label").hidden = draft.orchestrate;
    $("task-title").required = !draft.orchestrate;
    taskImages.hidden = draft.orchestrate;
    taskTriggerFields.hidden = draft.orchestrate;
    updateTriggerPreview();
    taskTriggerSelect.disabled = S.busy || activeTaskIds().includes(draft.original?.id);
    $("loop-fields").hidden = kind !== "agentic_loop" || draft.orchestrate;
    $("standard-plan-fields").hidden = kind !== "standard" || draft.orchestrate;
    $("todo-definition-plan").hidden = $("standard-plan-mode").value !== "todo_list";
    $("subagent-definition-plan").hidden = $("standard-plan-mode").value !== "subagents";
    $("dialog-target-fields").hidden = !(kind === "ask_user" || draft.orchestrate);
    $("task-model").closest("label").hidden = !draft.orchestrate && ["prompt_user_to_complete_task", "ask_user"].includes(kind);
    taskAssignmentControls();
    renderTaskPrerequisites();
    $("orchestrate-fields").hidden = !draft.orchestrate;
    $("loop-poll-row").hidden = $("loop-pattern").value !== "monitor"; $("loop-verify-fields").hidden = $("loop-pattern").value !== "verify_repair"; $("loop-fallback-fields").hidden = $("loop-pattern").value !== "escalation_fallback";
    taskAgentHelp.textContent = !draft.orchestrate && ["prompt_user_to_complete_task", "ask_user"].includes(kind)
        ? "Ask User contacts only the agent you select in this workspace. It won’t create an agent."
        : !draft.orchestrate && !draft.original ? "Select a named agent to create executable work in this project." : "";
    taskImageComposer.render();
  };
  const todoDefinitionRows = () => [...$("todo-definition-phases").children];
  const todoDefinitionItems = (phase) => [...phase.querySelector(".todo-definition-items").children];
  const todoDefinitionCounts = () => {
    const phases = todoDefinitionRows(), count = phases.reduce((total, phase) => total + todoDefinitionItems(phase).length, 0);
    $("todo-definition-counts").textContent = `${phases.length}/${TODO_LIMITS.phases} phases · ${count}/${TODO_LIMITS.items} items. Each phase needs at least one item. Remove all phases to leave the plan empty.`;
    const locked = S.busy || S.uncertain;
    $("todo-phase-add").disabled = locked || phases.length >= TODO_LIMITS.phases || count >= TODO_LIMITS.items;
    phases.forEach((phase, index) => {
      phase.querySelector('[data-heading="phase"]').textContent = `Phase ${index + 1}`;
      phase.querySelector('[data-action="add-item"]').disabled = locked || count >= TODO_LIMITS.items;
      const items = todoDefinitionItems(phase);
      items.forEach((item, itemIndex) => { item.querySelector('[data-heading="item"]').textContent = `Item ${itemIndex + 1}`; });
      for (const rows of [[phase], items]) for (const row of rows) {
        row.querySelector(':scope > .button-row [data-action="up"]').disabled = locked || !row.previousElementSibling;
        row.querySelector(':scope > .button-row [data-action="down"]').disabled = locked || !row.nextElementSibling;
        row.querySelector(':scope > .button-row [data-action="remove"]').disabled = locked;
      }
    });
  };
  const todoDefinitionActions = (row, label, fallback) => {
    const actions = el("div", undefined, "button-row");
    for (const [name, text] of [["up", `Move ${label} up`], ["down", `Move ${label} down`], ["remove", `Remove ${label}`]]) {
      const button = el("button", text); button.type = "button"; button.dataset.action = name;
      button.addEventListener("click", () => {
        let focus = row.querySelector("summary");
        if (name === "up" && row.previousElementSibling) row.previousElementSibling.before(row);
        else if (name === "down" && row.nextElementSibling) row.nextElementSibling.after(row);
        else if (name === "remove") {
          const next = row.nextElementSibling || row.previousElementSibling;
          focus = next?.querySelector("summary") || fallback; row.remove();
        }
        todoDefinitionCounts();
        focus.focus();
      });
      actions.append(button);
    }
    return actions;
  };
  const todoDefinitionText = (root, label, name, value, limit, scalars = false) => {
    const input = el("textarea"); input.dataset.field = name; input.value = value;
    // Textareas normalize CRLF for display; unchanged loaded text must still round-trip exactly.
    todoOriginalText.set(input, { value, rendered: input.value });
    const meter = el("p", undefined, "muted todo-definition-meter"); meter.id = `todo-meter-${crypto.randomUUID()}`;
    input.setAttribute("aria-describedby", meter.id); field(root, label, input); root.append(meter);
    const measure = () => {
      const value = todoDefinitionValue(input), normalized = value.trim();
      const length = scalars ? [...value].length : todoEncoder.encode(normalized).length;
      const invalid = length > limit || !normalized || (!scalars && value.includes("\0"));
      menuFieldLabel(input, label, "Required", [length, limit, scalars ? null : "UTF-8 bytes"]);
      meter.textContent = invalid ? `Enter nonempty${scalars ? "" : ", NUL-free"} text within the limit.` : "";
      meter.classList.toggle("warning", invalid); input.setAttribute("aria-invalid", String(invalid));
    };
    input.addEventListener("input", measure); measure(); return input;
  };
  const todoDefinitionItem = (container, item = null, open = !item) => {
    const row = el("details", undefined, "todo-definition-item"); row.dataset.itemId = item ? item.id : crypto.randomUUID(); row.open = open;
    const heading = el("summary", "Item"); heading.dataset.heading = "item"; row.append(heading);
    row.append(el("p", `Authored item ID ${row.dataset.itemId}`, "todo-item-identity"));
    const content = todoDefinitionText(row, "Full checklist content", "content", item?.content ?? "", TODO_LIMITS.contentBytes);
    const assigned = el("input"); assigned.type = "checkbox"; assigned.dataset.field = "assigned"; assigned.checked = Boolean(item?.execution);
    const toggle = el("label", undefined, "todo-execution-toggle"); toggle.append(assigned, document.createTextNode("Assign this item to a specialist")); row.append(toggle);
    row.append(el("p", "By default, the root agent runs the full item. Select this option to choose a specialist and model instead.", "muted"));
    const execution = el("fieldset"); execution.id = `todo-execution-${row.dataset.itemId}`; execution.hidden = !assigned.checked;
    execution.append(el("legend", "Optional execution assignment"));
    execution.append(el("p", "Clearing this option keeps your draft settings but saves execution: null, so the root OMP agent runs the item. When selected, only the chosen specialist and model run it. Items run in phase and item order. OMP must confirm each start and completion.", "muted"));
    assigned.setAttribute("aria-controls", execution.id); assigned.setAttribute("aria-expanded", String(assigned.checked));
    todoDefinitionText(execution, "Execution instructions", "instructions", item?.execution?.instructions ?? "", TODO_LIMITS.instructions, true);
    const agent = el("select"); agent.dataset.field = "agent";
    for (const value of ["scout", "sonic", "task", "reviewer", "security_reviewer"]) agent.add(new Option(value.replaceAll("_", " "), value));
    agent.value = item?.execution?.agent ?? "task"; field(execution, "Specialist role (Required)", agent);
    const model = el("select"); model.dataset.field = "model"; modelOptions(model, item?.execution?.model ?? ""); field(execution, "Model Selection (Required)", model);
    assigned.addEventListener("change", () => { execution.hidden = !assigned.checked; assigned.setAttribute("aria-expanded", String(assigned.checked)); });
    row.append(execution, todoDefinitionActions(row, "item", container.parentElement.querySelector('[data-action="add-item"]')));
    container.append(row); return content;
  };
  const todoDefinitionPhase = (phase = null) => {
    const row = el("details", undefined, "todo-definition-phase"); row.dataset.phaseId = phase ? phase.id : crypto.randomUUID(); row.open = !phase;
    const heading = el("summary", "Phase"); heading.dataset.heading = "phase"; row.append(heading);
    row.append(el("p", `Authored phase ID ${row.dataset.phaseId}`, "todo-phase-identity"));
    const title = todoDefinitionText(row, "Phase title", "title", phase?.title ?? "", TODO_LIMITS.titleBytes);
    const container = el("div", undefined, "todo-definition-items"), add = el("button", "Add item"); add.type = "button"; add.dataset.action = "add-item";
    row.append(container, add, todoDefinitionActions(row, "phase", $("todo-phase-add"))); $("todo-definition-phases").append(row);
    add.addEventListener("click", () => {
      if (todoDefinitionRows().reduce((count, entry) => count + todoDefinitionItems(entry).length, 0) >= TODO_LIMITS.items) return;
      const content = todoDefinitionItem(container); todoDefinitionCounts(); content.focus();
    });
    for (const item of phase ? phase.items : [null]) todoDefinitionItem(container, item);
    return title;
  };
  const todoDefinitionPayload = () => {
    const rows = todoDefinitionRows(), titles = new Set(), contents = new Set(), identities = new Set(); let count = 0;
    const fail = (input, text) => {
      for (let parent = input.parentElement; parent; parent = parent.parentElement) if (parent.tagName === "DETAILS") parent.open = true;
      input.focus(); throw new Error(text);
    };
    const identity = (row, key) => {
      const id = row.dataset[key];
      if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id) || /^0{8}-0{4}-0{4}-0{4}-0{12}$/.test(id) || identities.has(id.toLowerCase())) fail(row.querySelector("summary"), "Use a unique, nonzero UUID for each phase and item. No IDs were replaced.");
      identities.add(id.toLowerCase()); return id;
    };
    const text = (row, name, label, limit, unique = null, scalars = false) => {
      const input = row.querySelector(`[data-field="${name}"]`), value = todoDefinitionValue(input), normalized = value.trim();
      if (!normalized || (!scalars && value.includes("\0")) || (scalars ? [...value].length : todoEncoder.encode(normalized).length) > limit) fail(input, `${label} must be nonempty${scalars ? "" : ", NUL-free"} and at most ${limit} ${scalars ? "Unicode characters including outer whitespace" : "UTF-8 bytes"}. Full draft retained.`);
      if (unique?.has(normalized)) fail(input, `${label} must be unique across the plan after trimming leading and trailing whitespace. OMP uses the full text to identify it.`);
      unique?.add(normalized); return value;
    };
    if (rows.length > TODO_LIMITS.phases) throw new Error(`Use at most ${TODO_LIMITS.phases} phases.`);
    const phases = rows.map((phase) => {
      const items = todoDefinitionItems(phase);
      if (!items.length) fail(phase.querySelector('[data-action="add-item"]'), "Add at least one item to this phase or remove the phase.");
      count += items.length;
      if (count > TODO_LIMITS.items) fail(phase.querySelector("summary"), `Use at most ${TODO_LIMITS.items} items across the plan.`);
      return {
        id: identity(phase, "phaseId"), title: text(phase, "title", "Phase title", TODO_LIMITS.titleBytes, titles),
        items: items.map((item) => {
          let execution = null;
          if (item.querySelector('[data-field="assigned"]').checked) {
            const instructions = text(item, "instructions", "Execution instructions", TODO_LIMITS.instructions, null, true);
            const agent = item.querySelector('[data-field="agent"]').value, model = item.querySelector('[data-field="model"]');
            if (!agent) fail(item.querySelector('[data-field="agent"]'), "Select a specialist role.");
            try { requireModel(model.value); } catch (error) { fail(model, error.message); }
            execution = { instructions, agent, model: model.value };
          }
          return { id: identity(item, "itemId"), content: text(item, "content", "Item content", TODO_LIMITS.contentBytes, contents), execution };
        }),
      };
    });
    const config = { type: "todo_list", phases };
    if (todoEncoder.encode(JSON.stringify(config)).length > TODO_LIMITS.configBytes) throw new Error("The Todo plan exceeds 1 MiB. Your full draft is still available. Shorten or remove content before saving.");
    return config;
  };
  const subagentDefinitionControls = () => {
    const count = $("subagent-definition-rows").children.length;
    $("subagent-add").disabled = Boolean(S.busy || S.uncertain || count >= 16);
    $("subagent-add").textContent = `Add child · ${count}/16`;
  };
  const subagentDefinitionRow = (child = null) => {
    const root = $("subagent-definition-rows"), row = el("fieldset");
    row.append(el("legend", "Child assignment"));
    const name = el("input"), role = el("input"), task = el("textarea");
    name.maxLength = 32; role.maxLength = 64; name.spellcheck = role.spellcheck = false;
    name.dataset.field = "name"; role.dataset.field = "agent"; task.dataset.field = "task";
    name.value = child?.name ?? ""; role.value = child?.agent ?? ""; task.value = child?.task ?? "";
    todoOriginalText.set(task, { value: child?.task ?? "", rendered: task.value });
    field(row, "Child name", name); field(row, "Native agent role", role); field(row, "Task instructions", task);
    const remove = el("button", "Remove child"); remove.type = "button";
    remove.addEventListener("click", () => {
      const next = row.nextElementSibling || row.previousElementSibling;
      row.remove(); subagentDefinitionControls(); (next?.querySelector("input") || $("subagent-add")).focus();
    });
    row.append(remove); root.append(row); subagentDefinitionControls(); return name;
  };
  const validatedSubagentPlan = (config) => {
    if (Object.keys(config).some((key) => key !== "type" && key !== "agents")) throw new Error("Unsupported subagent plan fields. The draft was not changed.");
    if (!Array.isArray(config.agents) || !config.agents.length || config.agents.length > 16) throw new Error("A subagent plan requires 1–16 children. Choose Ordinary task to remove the entire plan.");
    const names = new Set();
    const agents = config.agents.map((child, index) => {
      const label = `Child ${index + 1}`;
      if (!child || typeof child !== "object" || Object.keys(child).some((key) => !["name", "agent", "task"].includes(key))) throw new Error(`${label}: expected only name, agent and task.`);
      const { name, agent } = child;
      if (typeof name !== "string" || !/^[A-Za-z][A-Za-z0-9]{0,31}$/.test(name)) throw new Error(`${label}: use an ASCII name of 1–32 letters or digits, starting with a letter.`);
      if (names.has(name)) throw new Error(`${label}: duplicate child name ${name}. Names are case-sensitive.`);
      names.add(name);
      if (typeof agent !== "string" || !/^[a-zA-Z0-9_-]{1,64}$/.test(agent)) throw new Error(`${label}: enter the exact native agent role (1–64 ASCII letters, digits, underscores or hyphens).`);
      const task = typeof child.task === "string" ? child.task.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, "") : "";
      if (!task || [...task].length > 5000) throw new Error(`${label}: task instructions must contain 1–5,000 characters after trimming.`);
      return { name, agent, task };
    });
    return { type: "subagents", agents };
  };
  const standardPlanPayload = () => {
    switch ($("standard-plan-mode").value) {
      case "none": return null;
      case "todo_list": return todoDefinitionPayload();
      case "subagents": return validatedSubagentPlan({ type: "subagents", agents: [...$("subagent-definition-rows").children].map((row) => ({
        name: row.querySelector('[data-field="name"]').value, agent: row.querySelector('[data-field="agent"]').value,
        task: todoDefinitionValue(row.querySelector('[data-field="task"]')),
      })) });
      default: throw new Error("Select a supported Standard task plan. No configuration was replaced.");
    }
  };
  const taskPrerequisiteControls = () => {
    const draft = S.taskDraft, ids = draft?.prerequisiteIds || [];
    const locked = !draft || draft.orchestrate || draft.projectId !== S.selectedProjectId || S.busy || S.uncertain || isNativeTask(draft.original);
    for (const input of $("task-prerequisite-choices").querySelectorAll("input")) input.disabled = Boolean(locked) || (!input.checked && ids.length >= 64);
  };
  const renderTaskPrerequisites = () => {
    const draft = S.taskDraft, root = $("task-prerequisite-choices");
    $("task-prerequisites").hidden = !draft || draft.orchestrate;
    if ($("task-prerequisites").hidden || draft.projectId !== S.selectedProjectId) return;
    const ids = draft.prerequisiteIds, chosen = new Set(ids);
    const candidates = S.tasks.filter((task) => task.id !== draft.original?.id && !isNativeTask(task));
    const choices = [...candidates.map((task) => task.id), ...ids.filter((id) => !candidates.some((task) => task.id === id))];
    const focus = root.contains(document.activeElement) ? document.activeElement.dataset.prerequisiteId : null, scroll = root.scrollTop;
    const projectEpoch = S.projectEpoch;
    root.replaceChildren();
    taskPrerequisiteLabel.textContent = menuLabel("Explicit prerequisites", "Optional", [ids.length, 64]);
    for (const id of choices) {
      const available = candidates.some((task) => task.id === id), row = el("label", undefined, "prerequisite-choice"), input = el("input");
      input.type = "checkbox"; input.value = id; input.checked = chosen.has(id); input.dataset.prerequisiteId = id;
      row.append(input, el("span", available ? prerequisiteIdentity(id) : `Unavailable selection · ${id} · uncheck to remove`)); root.append(row);
      input.addEventListener("change", () => {
        if (input.disabled || S.taskDraft !== draft || draft.projectId !== S.selectedProjectId || projectEpoch !== S.projectEpoch) return;
        const had = draft.prerequisiteIds.includes(id);
        if (input.checked === had || (input.checked && draft.prerequisiteIds.length >= 64)) return;
        if (input.checked) draft.prerequisiteIds.push(id);
        else draft.prerequisiteIds = draft.prerequisiteIds.filter((entry) => entry !== id);
        draft.prerequisitesEdited = true;
        renderTaskPrerequisites();
      });
    }
    if (!choices.length) root.append(el("p", "No other ordinary tasks in this project.", "muted"));
    taskPrerequisiteControls();
    if (focus) [...root.querySelectorAll("input")].find((input) => input.dataset.prerequisiteId === focus)?.focus({ preventScroll: true });
    root.scrollTop = scroll;
  };
  const taskPrerequisitePayload = () => {
    const draft = S.taskDraft;
    if (!draft || draft.projectId !== S.selectedProjectId) throw new Error("This task draft belongs to another project. Reopen its project before saving.");
    if (draft.orchestrate) return {};
    if (draft.original && !draft.prerequisitesEdited) return {};
    const ids = draft.prerequisiteIds;
    if (!Array.isArray(ids) || ids.length > 64 || ids.some((id) => typeof id !== "string") || new Set(ids).size !== ids.length) throw new Error("Select at most 64 unique prerequisite task IDs. The draft has not been changed.");
    return { prerequisite_ids: [...ids] };
  };
  const taskImageControls = () => {
    const draft = S.taskDraft;
    $("task-save").disabled ||= Boolean(draft?.imagesReading);
    taskImageComposer.render();
  };
  const openTask = (item = null, orchestrate = false) => {
    if (!S.projectLoaded) throw new Error("Wait for the workspace tasks to load before choosing the default model.");
    requireManagedTask(item?.task);
    if (item?.task) requireManagedTask(S.tasks.find((task) => task.id === item.id));
    if (item?.task?.execution_state === "running") throw new Error("Running tasks cannot be edited.");
    const task = item?.task;
    if ((task?.task_kind ?? "standard") === "standard" && task?.task_config != null && !["todo_list", "subagents"].includes(task.task_config.type)) throw new Error("Unsupported Standard task configuration. The saved plan was not replaced.");
    if (task?.task_config?.type === "subagents") validatedSubagentPlan(task.task_config);
    if (task?.prerequisite_ids !== undefined && !Array.isArray(task.prerequisite_ids)) throw new Error("The saved prerequisite_ids field must be an array. Refresh this task. Your draft is unchanged.");
    if (task) { S.agentFilter = taskAgentKey(item.task); S.selected = `task:${item.task.id}`; S.selectedEdge = ""; render(); centerAgentLane(); captureProjectNavigation(); }
    retainEditor("task");
    const defaultAgent = !task && !orchestrate && S.agentFilter?.startsWith("managed:") ? S.agentFilter.slice("managed:".length) : "";
    if (defaultAgent && !projectManagedAgents().some((agent) => agent.id === defaultAgent)) throw new Error("The selected named agent is unavailable. Select an available agent before creating a task.");
    const key = `${S.selectedProjectId}:task:${orchestrate ? "orchestrate" : "ordinary"}:${task?.id || `new:${defaultAgent}`}`;
    if (restoreEditor("task", key)) {
      if (S.taskDraft.contentConflict && confirm("Discard this stale draft and open the latest saved description and attachments?")) {
        discardEditor("task"); editorKeys.task = key;
      } else {
        taskImageComposer.initialize(); taskManagedAgentOptions(); hierarchyOptions(); taskFields(); todoDefinitionCounts(); controls(); $("task-dialog").showModal(); taskImageComposer.render();
        if (orchestrate) return loadOrchestrationGoals(S.taskDraft);
        return;
      }
    }
    S.taskDraft = { orchestrate, projectId: S.selectedProjectId, preferredAgent: task?.agent_id || defaultAgent, preserveExistingOwnership: Boolean(task && !task.agent_id && ["standard", "agentic_loop"].includes(task.task_kind || "standard")), prerequisiteIds: [...(task?.prerequisite_ids === undefined ? [] : task.prerequisite_ids)], original: task, images: [...(task?.images || [])], imagesReading: false };
    $("task-form").reset(); $("task-message").textContent = ""; $("task-magic").hidden = true;
    setMenuTitle("task-heading", orchestrate ? "orchestrate" : item ? "edit" : "new", orchestrate ? "Orchestrate Task Queue" : item ? "Edit Task" : "New Task");
    $("task-save").textContent = orchestrate ? "Generate task list" : item ? "Save" : "Create Task";
    $("task-title").value = task?.title || ""; $("task-description").value = task?.description || "";
    taskImageComposer.initialize();
    $("task-kind").value = task?.task_kind || "standard";
    taskTriggerSelect.value = task?.trigger_mode || "fifo";
    modelOptions($("task-model"), task?.model ?? S.defaultModel ?? (!task ? S.models[0]?.selector : null)); modelOptions($("loop-model"), task?.task_config?.fallback_model);
    taskManagedAgentOptions(task?.agent_id || defaultAgent);
    const config = task?.task_config;
    $("standard-plan-mode").value = (task?.task_kind ?? "standard") === "standard" ? config?.type ?? "none" : "none";
    $("subagent-definition-rows").replaceChildren();
    if (config?.type === "subagents") for (const child of config.agents) subagentDefinitionRow(child);
    if (config?.type === "agentic_loop") { for (const [id, key] of [["loop-pattern", "loop_pattern"], ["loop-end", "end_condition"], ["loop-time", "time_limit_minutes"], ["loop-iterations", "max_iterations"], ["loop-poll", "poll_interval_seconds"], ["loop-command", "verification_command"], ["loop-timeout", "verification_timeout_seconds"], ["loop-agent", "fallback_agent"], ["loop-escalate", "escalate_after_iterations"]]) if (config[key] != null) $(id).value = config[key]; }
    $("todo-definition-phases").replaceChildren(); for (const phase of config?.type === "todo_list" ? config.phases : []) todoDefinitionPhase(phase); todoDefinitionCounts();
    hierarchyOptions(config?.tab_id || "", config?.agent_id || "");
    taskFields(); S.taskDraft.modelAtOpen = $("task-model").value;
    controls(); $("task-dialog").showModal(); taskImageComposer.render();
    if (orchestrate) return loadOrchestrationGoals(S.taskDraft);
  };
  const taskPayload = () => {
    const kind = $("task-kind").value; let config = null;
    const draft = S.taskDraft, original = draft.original;
    const kindChanged = !original || kind !== (original.task_kind || "standard");
    const currentOwner = $("task-managed-agent").value || null;
    if (!original && !["prompt_user_to_complete_task", "ask_user"].includes(kind) && !currentOwner) {
      throw new Error("Select a named agent; create one in Agents if the roster is empty.");
    }
    if (kind === "agentic_loop") {
      const pattern = $("loop-pattern").value;
      config = { type: kind, loop_pattern: pattern, end_condition: $("loop-end").value, time_limit_minutes: number("loop-time", 5, 1440), max_iterations: number("loop-iterations", 1, 100), poll_interval_seconds: null, verification_command: null, verification_timeout_seconds: null, fallback_agent: null, fallback_model: null, escalate_after_iterations: null };
      if (pattern === "monitor") config.poll_interval_seconds = number("loop-poll", 5, 3600);
      if (pattern === "verify_repair") { config.verification_command = $("loop-command").value; config.verification_timeout_seconds = number("loop-timeout", 5, 300); }
      if (pattern === "escalation_fallback") { config.fallback_agent = $("loop-agent").value; config.fallback_model = requireModel($("loop-model").value); config.escalate_after_iterations = number("loop-escalate", 1, config.max_iterations - 1); }
    }
    if (kind === "standard") config = standardPlanPayload();
    if (kind === "ask_user") {
      const bound = original?.task_config;
      config = bound?.type === kind && bound.tab_id === $("task-tab").value && bound.agent_id === $("task-agent").value
        ? bound : { type: kind, ...dialogTarget() };
    }
    let assignment = {};
    if (kindChanged || currentOwner !== (original.agent_id || null)) assignment = taskAssignmentPayload(kind);
    else if (!currentOwner && !["prompt_user_to_complete_task", "ask_user"].includes(kind) && $("task-model").value !== draft.modelAtOpen) {
      assignment = { model: $("task-model").value || null };
    }
    requireProjectBinding();
    const triggerMode = taskTriggerSelect.value;
    if (!TASK_TRIGGER_MODES.some((mode) => mode.value === triggerMode)) throw new Error("Choose one of the four entry and exit policies.");
    const body = { title: $("task-title").value, ...taskImageComposer.payload(), ...assignment, ...taskPrerequisitePayload() };
    if (original) {
      const savedImages = original.images ?? [];
      if (savedImages.length === body.images.length && savedImages.every((image, i) => {
        const next = body.images[i];
        return image.type === next.type && image.mimeType === next.mimeType && image.data === next.data;
      })) delete body.images;
    }
    if (kindChanged) body.task_kind = kind;
    if (kindChanged || canonical(config) !== canonical(original.task_config ?? null)) body.task_config = config;
    if (!original || triggerMode !== (original.trigger_mode || "fifo")) body.trigger_mode = triggerMode;
    return body;
  };
  const dialogTarget = () => { const workspace = requireProjectBinding().workspace_id; const agent = projectLiveAgents().find((a) => a.id === $("task-agent").value && a.tab_id === $("task-tab").value); if (!agent || !S.hierarchy.tabs.some((tab) => tab.id === agent.tab_id && tab.workspace_id === workspace)) throw new Error("Select an available tab and agent in this project’s workspace."); return { tab_id: agent.tab_id, agent_id: agent.id, agent_name: agent.name }; };
  const taskContentSha256 = async ({ description, images = [] }) => {
    const encoder = new TextEncoder();
    const sha = async (bytes) => new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
    const concat = (parts) => {
      const bytes = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
      let offset = 0;
      for (const part of parts) { bytes.set(part, offset); offset += part.length; }
      return bytes;
    };
    const attachments = [];
    for (const image of images) {
      attachments.push(encoder.encode(`${image.type}\x00${image.mimeType}\x00`), await sha(encoder.encode(image.data)));
    }
    const parts = [Uint8Array.of(description == null ? 0 : 1)];
    if (description != null) parts.push(await sha(encoder.encode(description)));
    parts.push(await sha(concat(attachments)));
    return [...await sha(concat(parts))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  };
  const saveTask = async () => {
    const draft = S.taskDraft; if (!draft) return;
    if (draft.projectId !== S.selectedProjectId) throw new Error("This task draft belongs to another project. Reopen its project before saving.");
    if (draft.contentConflict) throw new Error("Description or attachments changed. Close, refresh the board, and reopen this task to review the saved content.");
    if (draft.imagesReading) throw new Error("Wait for image files to finish loading before saving.");
    if (draft.orchestrate && draft.images.length) throw new Error("Orchestration can’t save images. Remove the image markers or create a task instead. No images were discarded.");
    requireManagedTask(draft.original); requireManagedTask(S.tasks.find((task) => task.id === draft.original?.id));
    if (draft.orchestrate) {
      const preferences = {}; for (const kind of ["agentic_loop", "prompt_user_to_complete_task", "ask_user"]) preferences[kind] = number("preference-" + kind, 0, 5);
      requireProjectBinding();
      if (!orchestrationGoalsAvailable(draft) || !goalsFieldState(draft.goalsEditor, "orchestrate-goals")) throw new Error("Current workspace goals are unavailable or invalid. No orchestration was submitted.");
      const body = { goals: goalsFieldText(draft.goalsEditor, $("orchestrate-goals-text")), expected_goals_revision: draft.goalsEditor.record.revision, model: requireModel($("task-model").value), usage_policy: $("usage-policy").value, task_type_preferences: preferences, ask_user_target: preferences.ask_user === 1 ? null : dialogTarget() };
      $("task-magic").hidden = false; message("Generating tasks for the project queue… This form will stay open until the orchestrator responds.", false, "task-message");
      try { await mutate("/api/task-lists", "POST", body, (result) => { for (const task of result.tasks) upsert(S.tasks, task); clearSelection(); discardEditor("task"); $("task-dialog").close(); }, "task-message"); }
      catch (error) {
        if (error.code === "project_conflict" && draft === S.taskDraft) {
          draft.goalsEditor.blocked = true; orchestrationGoalsControls();
          await refreshGoalsReview(draft);
          throw new Error(`${error.message} Close and reopen Orchestrate to load the current workspace goals.`);
        }
        throw error;
      } finally { $("task-magic").hidden = true; }
      return;
    }
    if (draft.savingMediaGuard) return;
    const body = taskPayload();
    if (draft.original) {
      const epoch = S.projectEpoch;
      draft.savingMediaGuard = true;
      try { body.expected_content_sha256 = await taskContentSha256(draft.original); }
      finally { draft.savingMediaGuard = false; }
      if (draft !== S.taskDraft || epoch !== S.projectEpoch) return;
    }
    try {
      await mutate(draft.original ? `/api/tasks/${draft.original.id}` : "/api/tasks", draft.original ? "PATCH" : "POST", body, (task) => { upsert(S.tasks, task); clearSelection(); S.selected = refKey({ kind: "task", task_id: task.id }); discardEditor("task"); $("task-dialog").close(); }, "task-message");
    } catch (error) {
      if (error.code === "task_content_conflict") draft.contentConflict = true;
      throw error;
    }
  };
  const field = (root, label, input) => { const l = el("label", label); l.append(input); root.append(l); prepareMenuFieldLabel(input); prepareMultiline(input); return input; };
  const canonical = (value) => JSON.stringify(value, (_, v) => v && typeof v === "object" && !Array.isArray(v) ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, v[k]])) : v);
  const codeKind = () => S.connectionDraft?.enabled.some((kind) => ["pre_coded", "linked_code"].includes(kind)) || false;
  const scalarKey = (value) => `${typeof value}:${JSON.stringify(value)}`;
  const linkedReturn = (input, index) => {
    let value;
    try { value = JSON.parse(input.value); } catch { throw new Error(`Destination ${index + 1} needs a JSON scalar return value, such as true, 1 or "ready".`); }
    if (!["boolean", "number", "string"].includes(typeof value) || (typeof value === "number" && !Number.isFinite(value))) throw new Error(`Destination ${index + 1}: use a boolean, finite number or quoted string, not an array, object or null.`);
    if (typeof value === "number" && Number.isInteger(value) && !Number.isSafeInteger(value)) throw new Error("This browser cannot preserve integer returns outside ±9007199254740991. No rounded mapping will be saved.");
    return value;
  };
  const labelEncoder = new TextEncoder();
  const connectionLabel = (value, label) => { const normalized = value.trim(); if (value && (!normalized || normalized.includes("\0") || labelEncoder.encode(normalized).length > 1000)) throw new Error(`${label} must be nonblank, contain no NUL, and fit within 1000 UTF-8 bytes.`); return normalized || null; };
  const connectionConfig = () => {
    const draft = S.connectionDraft;
    if (!draft.defaultsReady) throw new Error(draft.defaultsError || "Loading connection defaults…");
    const available = items(), source = available.find((item) => sameRef(item.ref, draft.source));
    if (!source) throw new Error("The connection source is no longer available in the project.");
    const rows = [...$("connection-options").children];
    const opts = rows.map((row, index) => {
      const target = available.find((item) => refKey(item.ref) === row.querySelector("select").value);
      if (!target) throw new Error(`Destination ${index + 1}: choose an available target.`);
      if (sameRef(target.ref, draft.source)) throw new Error("A connection cannot target its own source.");
      return { id: row.dataset.optionId, target: target.ref, label: connectionLabel(row.querySelector('[data-field="label"]').value, `Destination ${index + 1} label`) || `${source.title}->${target.title}` };
    });
    if (!opts.length || opts.length > MAX_CONNECTIONS_PER_SIDE) throw new Error("Choose 1–5 destinations. If an older connection has more than five, remove the extras. Trackr won’t remove any automatically.");
    if (new Set(opts.map((option) => refKey(option.target))).size !== opts.length) throw new Error("Each destination may appear only once. Remove or retarget the repeated destination.");
    assertDegrees(connectionDegrees([...S.connections.filter((connection) => connection.id !== draft.id), { configuration: { source: draft.source, options: opts } }]));
    requireProjectBinding();
    const shared = { source: draft.source, normal_label: connectionLabel($("connection-normal-label").value, "Normal continuation label"), options: opts, max_traversals: draft.maxTraversals, timeout_seconds: draft.timeoutSeconds };
    const single = (kind) => {
      const human = kind === "human", generated = kind === "pre_coded", linked = kind === "linked_code";
      const mode = human ? conditionField(kind, "report-mode").value : "written", criteriaNeeded = generated || kind === "llm_judge";
      const description = conditionField(kind, "description").value;
      if (description.includes("\0") || labelEncoder.encode(description).length > 16000 || human && !description.trim()) throw new Error(`${kind}: instructions must contain no NUL, fit within 16000 UTF-8 bytes, and be nonblank for Human.`);
      const conditionRows = [...conditionField(kind, "options").children];
      const input = (id, field) => conditionRows.find((row) => row.dataset.optionId === id).querySelector(`[data-field="${field}"]`);
      const options = criteriaNeeded ? opts.map((option, index) => {
        const condition = input(option.id, "condition").value.trim();
        if (!condition || condition.includes("\0") || labelEncoder.encode(condition).length > 16000) throw new Error(`${kind}: Destination ${index + 1} needs a NUL-free routing condition of 1–16000 UTF-8 bytes.`);
        return { ...option, condition };
      }) : opts;
      let code = null;
      if (generated || linked) {
        const directory = conditionField(kind, "directory").value.trim(), path = conditionField(kind, "file-path").value.trim();
        if (generated && !directory) throw new Error("Choose a code directory for the generated source.");
        if (linked && !path) throw new Error("Enter the path to an existing code file on the server. Save links its source and won’t create a missing file.");
        const values = generated ? opts.map((_, index) => index + 1) : opts.map((option, index) => linkedReturn(input(option.id, "return-value"), index));
        if (new Set(values.map(scalarKey)).size !== values.length) throw new Error("Each destination needs a distinct return value. true and 1 are different values.");
        const mappings = opts.map((option, index) => ({ value: values[index], choice: option.id }));
        if (generated) mappings.unshift({ value: 0, choice: "normal" });
        else for (const value of draft.conditions[kind].normalReturns) {
          if (!values.some((existing) => scalarKey(existing) === scalarKey(value))) { values.push(value); mappings.push({ value, choice: "normal" }); }
        }
        code = { language: conditionField(kind, "language").value, entrypoint: "program", directory: generated ? directory : draft.conditions[kind].linkedDirectory, file: generated ? null : { path, sha256: "" }, repair_from: null, returns: generated ? [0, ...values] : values, mappings };
      }
      return { ...shared, kind, description, model: criteriaNeeded || mode === "generated" ? requireModel(conditionField(kind, "model").value) : null, human_message_mode: mode, options, code };
    };
    if (draft.enabled.length < 2) return single(draft.enabled[0] || "unconditional");
    const operator = draft.combination;
    if (!["and", "or"].includes(operator)) throw new Error("Choose AND or OR for the enabled conditions.");
    const conditions = CONNECTION_KINDS.filter((kind) => draft.enabled.includes(kind)).map((kind) => {
      const { description, model, human_message_mode, code, options } = single(kind);
      return { kind, description, model, human_message_mode, code, criteria: Object.fromEntries(options.filter((option) => option.condition !== undefined).map((option) => [option.id, option.condition])) };
    });
    return { ...shared, kind: "composite", description: "", model: null, human_message_mode: "written", code: null, composition: { operator, conditions } };
  };
  const connectionProjection = (configuration, kind) => {
    if (configuration.kind === kind) return configuration;
    const { composition, ...shared } = configuration;
    const selected = composition?.conditions.find((condition) => condition.kind === kind);
    if (!selected) throw new Error(`The ${kind} condition is not enabled.`);
    const { criteria, ...condition } = selected;
    return { ...shared, ...condition, options: shared.options.map((option) => ({ ...option, ...(criteria[option.id] !== undefined ? { condition: criteria[option.id] } : {}) })) };
  };
  const connectionDestinations = () => {
    const selects = [...$("connection-options").querySelectorAll("select")], counts = new Map(), degrees = savedConnectionDegrees(), available = items();
    for (const select of selects) if (select.value) counts.set(select.value, (counts.get(select.value) || 0) + 1);
    const duplicates = [...counts].filter(([, count]) => count > 1).map(([key]) => available.find((item) => refKey(item.ref) === key)?.title || key);
    const sourceCount = (degrees.get(refKey(S.connectionDraft.source))?.outgoing || 0) + selects.length;
    const warnings = duplicates.length ? [`Duplicate destinations: ${duplicates.join(", ")}. Each target is allowed once.`] : [];
    if (sourceCount > MAX_CONNECTIONS_PER_SIDE) warnings.push(`Source has ${sourceCount}/${MAX_CONNECTIONS_PER_SIDE} outgoing authored arrows including this draft.`);
    for (const select of selects) {
      const duplicate = (counts.get(select.value) || 0) > 1, incoming = (degrees.get(select.value)?.incoming || 0) + (counts.get(select.value) || 0), full = incoming > MAX_CONNECTIONS_PER_SIDE;
      for (const option of select.options) {
        if (!option.value) continue;
        const item = available.find((entry) => refKey(entry.ref) === option.value), used = (degrees.get(option.value)?.incoming || 0) + (counts.get(option.value) || 0);
        option.textContent = `${item ? item.title + " · " + item.id.slice(0, 10) : option.value + " — unavailable"}${isNativeTask(item?.task) ? " · observed prompt (replay copy)" : ""} · ${used}/${MAX_CONNECTIONS_PER_SIDE} incoming${used >= MAX_CONNECTIONS_PER_SIDE ? " (full)" : ""}`;
        option.disabled = !item || (option.value !== select.value && (counts.has(option.value) || used >= MAX_CONNECTIONS_PER_SIDE));
      }
      const invalid = duplicate || full;
      select.setCustomValidity(duplicate ? "This destination is already used by another choice." : full ? "This destination would have more than five incoming arrows. Choose another target or change an existing route." : "");
      select.setAttribute("aria-invalid", String(invalid)); select.closest(".option-row").classList.toggle("duplicate-destination", invalid);
      if (full) warnings.push(`${available.find((item) => refKey(item.ref) === select.value)?.title || select.value}: ${incoming}/${MAX_CONNECTIONS_PER_SIDE} incoming authored arrows.`);
    }
    $("connection-degree-summary").textContent = `Source: ${sourceCount}/${MAX_CONNECTIONS_PER_SIDE} outgoing · each destination allows ${MAX_CONNECTIONS_PER_SIDE} incoming. FIFO links do not count.`;
    $("connection-destination-warning").hidden = !warnings.length;
    message(warnings.length ? `${warnings.join(" ")} All choices are still here. Remove or change the affected destinations before saving. History is unchanged.` : "", true, "connection-destination-warning");
    return sourceCount < MAX_CONNECTIONS_PER_SIDE && available.some((item) => !sameRef(item.ref, S.connectionDraft.source) && !counts.has(refKey(item.ref)) && (degrees.get(refKey(item.ref))?.incoming || 0) < MAX_CONNECTIONS_PER_SIDE);
  };
  const connectionOption = (option) => {
    const row = el("div", undefined, "option-row"); row.dataset.optionId = option.id;
    const heading = el("div", undefined, "section-heading"), title = el("h3"); title.dataset.destinationHeading = "";
    const remove = el("button", "Remove", "remove-destination"); remove.type = "button";
    remove.addEventListener("click", () => {
      row.remove();
      for (const kind of CONNECTION_SECTIONS) for (const child of [...conditionField(kind, "options").children]) if (child.dataset.optionId === option.id) child.remove();
      invalidateGeneration();
    }); heading.append(title, remove); row.append(heading);
    const select = el("select"); select.required = true; select.dataset.field = "destination"; select.setAttribute("aria-describedby", "connection-degree-summary connection-destination-warning");
    options(select, items().filter((i) => !sameRef(i.ref, S.connectionDraft.source)).map((i) => [refKey(i.ref), `${titleFor(i.ref)} · ${i.id.slice(0, 10)}`]), option.target ? refKey(option.target) : "", "Choose a destination");
    if (option.target && ![...select.options].some((o) => o.value === refKey(option.target))) { select.add(new Option(`${titleFor(option.target)} — unavailable`, refKey(option.target))); select.value = refKey(option.target); }
    field(row, "Task", select); menuSelector(select);
    const label = el("input"); label.dataset.field = "label"; label.value = option.label || ""; label.maxLength = 1000; label.placeholder = "Use the source and destination names"; field(row, "Choice label (optional)", label);
    for (const kind of ["linked_code", "pre_coded", "llm_judge"]) {
      const config = S.connectionDraft.conditions[kind].configuration;
      const conditionRow = el("div", undefined, "condition-option"); conditionRow.dataset.optionId = option.id;
      const input = el(kind === "linked_code" ? "input" : "textarea");
      if (kind === "linked_code") {
        input.dataset.field = "return-value"; input.spellcheck = false; input.placeholder = 'true, 1 or "ready"';
        const returns = (config?.code?.mappings || []).filter((mapping) => mapping.choice === option.id).map((mapping) => mapping.value);
        input.value = returns.length === 1 ? JSON.stringify(returns[0]) : returns.length ? JSON.stringify(returns) : "";
        if (returns.length > 1) { const warning = el("p", "Choose one return value for this destination before saving. The previous values stay in history.", "warning"); warning.dataset.returnWarning = ""; conditionRow.append(warning); }
      } else {
        input.dataset.field = "condition"; input.maxLength = 16000; input.placeholder = "Route here when the completed source shows…";
        input.value = config?.criteria?.[option.id] ?? config?.options?.find((choice) => choice.id === option.id)?.condition ?? "";
      }
      field(conditionRow, "Destination", input);
      conditionField(kind, "options").append(conditionRow);
    }
    $("connection-options").append(row);
  };
  const codeExtension = (language) => ({ python: "py", javascript: "js", typescript: "ts", rust: "rs", c: "c", cpp: "cpp", go: "go", ruby: "rb", php: "php", perl: "pl", shell: "sh", lua: "lua", r: "r" })[language];
  const updateDefaultFile = (kind) => {
    const d = S.connectionDraft; if (!d?.defaultDirectory) return;
    const retained = d.conditions[kind], input = conditionField(kind, "file-path");
    const path = `${d.defaultDirectory}/connection.${codeExtension(conditionField(kind, "language").value)}`;
    if (!input.value || input.value === retained.defaultFile) input.value = path;
    retained.defaultFile = path;
  };
  const switchConnectionKind = (value) => {
    const d = S.connectionDraft;
    if (!d || S.busy || S.uncertain || d.generation?.status === "running") return;
    d.enabled = d.enabled.includes(value) ? d.enabled.filter((kind) => kind !== value) : [...d.enabled, value];
    invalidateGeneration();
  };
  const loadConnectionDefaults = async (d) => {
    d.defaultsError = ""; connectionControls();
    try {
      const defaults = await request("/api/connection-defaults");
      if (S.connectionDraft !== d) return;
      if (typeof defaults.code_directory !== "string" || !defaults.code_directory.startsWith("/") || !Number.isInteger(defaults.max_traversals) || defaults.max_traversals < 1 || defaults.max_traversals > 1000 || !Number.isInteger(defaults.timeout_seconds) || defaults.timeout_seconds < 1 || defaults.timeout_seconds > 1000) throw new Error("The server returned invalid connection defaults.");
      d.defaultDirectory = `${defaults.code_directory.replace(/\/+$/, "")}/${d.draftId}`;
      d.maxTraversals ??= defaults.max_traversals; d.timeoutSeconds ??= defaults.timeout_seconds;
      for (const kind of CONNECTION_SECTIONS) {
        if (!conditionField(kind, "directory").value) conditionField(kind, "directory").value = d.defaultDirectory;
        updateDefaultFile(kind);
      }
      d.defaultsReady = true;
    } catch (error) { if (S.connectionDraft === d) { d.defaultsError = `Connection defaults unavailable: ${error.message}. Refresh to load them again. Your draft is unchanged.`; message(d.defaultsError, true, "connection-message"); } }
    finally { if (S.connectionDraft === d) connectionControls(); }
  };
  const openConnection = (source, target = null, connection = null, configuration = null, titleIcon = "connect") => {
    const existing = connection || S.connections.find((c) => sameRef(c.configuration.source, source)); const config = configuration || existing?.configuration;
    clearTimeout(S.generationTimer);
    retainEditor("connection");
    const key = `${S.selectedProjectId}:connection:${refKey(source)}${configuration ? ":recovered" : ""}`;
    if (!configuration && restoreEditor("connection", key)) {
      const retained = S.connectionDraft;
      if (target && ![...$("connection-options").querySelectorAll("select")].some((select) => select.value === refKey(target))) connectionOption({ id: crypto.randomUUID(), target });
      $("connection-delete").hidden = !retained.id; connectionFields(); $("connection-dialog").showModal();
      if (retained.generation?.status === "running") { retained.saveIntent = ""; void pollGeneration(); }
      return retained.defaultsReady ? Promise.resolve() : loadConnectionDefaults(retained);
    }
    editorKeys.connection = key;
    const enabled = config?.kind === "composite" ? config.composition.conditions.map((condition) => condition.kind) : config?.kind === "unconditional" ? [] : [config?.kind || "human"];
    const d = S.connectionDraft = { id: existing?.id || null, revision: existing?.revision ?? null, draftId: crypto.randomUUID(), source: clone(source), enabled, combination: config?.composition?.operator || "and", conditions: {}, generation: null, generationKey: "", generationInputKey: "", saveIntent: "", pollEpoch: 0, pollingError: false, defaultsReady: false, defaultsError: "", defaultDirectory: "", maxTraversals: config?.max_traversals, timeoutSeconds: config?.timeout_seconds };
    $("connection-form").reset(); $("connection-message").textContent = ""; setMenuTitle("connection-heading", titleIcon, "Connection"); $("connection-source").textContent = `${titleFor(source)}${existing ? ` · revision ${existing.revision}` : ""}`;
    $("connection-normal-label").value = config?.normal_label || "";
    const sourceTask = S.tasks.find((task) => task.id === source.task_id);
    for (const kind of CONNECTION_SECTIONS) {
      const saved = config?.kind === "composite" ? config.composition.conditions.find((condition) => condition.kind === kind) : config?.kind === kind ? config : null;
      d.conditions[kind] = { configuration: saved, normalReturns: (saved?.code?.mappings || []).filter((mapping) => mapping.choice === "normal").map((mapping) => clone(mapping.value)), linkedDirectory: saved?.code?.directory || null, defaultFile: "" };
      conditionField(kind, "description").value = saved?.description || "";
      conditionField(kind, "report-mode").value = saved?.human_message_mode || "written";
      modelOptions(conditionField(kind, "model"), saved?.model || sourceTask?.model || "");
      conditionField(kind, "language").value = saved?.code?.language || "python";
      conditionField(kind, "directory").value = saved?.code?.directory || "";
      conditionField(kind, "file-path").value = saved?.code?.file?.path || "";
      conditionField(kind, "options").replaceChildren();
    }
    $("connection-options").replaceChildren(); for (const option of config?.options || []) connectionOption(clone(option));
    if (target && !config?.options.some((option) => sameRef(option.target, target))) connectionOption({ id: crypto.randomUUID(), target });
    if (!config && !target) connectionOption({ id: crypto.randomUUID(), target: null });
    $("connection-delete").hidden = !existing; connectionFields(); $("connection-dialog").showModal();
    return loadConnectionDefaults(d);
  };
  const connectionFields = () => {
    const d = S.connectionDraft; if (!d) return;
    for (const button of document.querySelectorAll("[data-connection-kind]")) {
      const active = d.enabled.includes(button.dataset.connectionKind);
      button.setAttribute("aria-pressed", String(active));
      button.setAttribute("aria-controls", `connection-condition-${button.dataset.connectionKind}`);
    }
    $("connection-dialog").dataset.kind = d.enabled.length > 1 ? "composite" : d.enabled[0] || "unconditional";
    for (const button of $("connection-combination").children) button.setAttribute("aria-pressed", String(button.dataset.connectionCombination === d.combination));
    $("connection-combination-row").hidden = d.enabled.length < 2;
    $("connection-combination-help").textContent = !d.enabled.length
      ? "With no conditions, all destinations can run after the source finishes if prerequisites, entry rules and playback allow. Saving won’t start work."
      : d.enabled.length === 1 ? "The active condition selects one destination or normal continuation. Add another condition to combine choices with AND or OR."
      : d.combination === "and" ? "AND: every active condition must select the destination. Human choice comes first. Each condition has its own timeout."
      : "OR: any active condition can select the destination. Human choice comes first. Each condition has its own timeout.";
    $("connection-authority").hidden = !codeKind();
    for (const kind of CONNECTION_SECTIONS) {
      const human = kind === "human", generated = kind === "pre_coded", linked = kind === "linked_code", criteria = generated || kind === "llm_judge";
      const report = human && conditionField(kind, "report-mode").value === "generated";
      $(`connection-condition-${kind}`).hidden = kind === "unconditional" ? d.enabled.length !== 0 : !d.enabled.includes(kind);
      conditionField(kind, "report-row").hidden = !human; conditionField(kind, "report-help").hidden = !human;
      conditionField(kind, "description").required = human && d.enabled.includes(kind);
      const descriptionTitle = human ? report ? "Report-generation instructions" : "Message shown when the source finishes" : generated ? "Code-generation instructions" : kind === "llm_judge" ? "Judge instructions" : "Connection description";
      menuFieldLabel(conditionField(kind, "description"), descriptionTitle, human ? "Required" : "Optional");
      conditionField(kind, "description").placeholder = human ? "Evidence the human should consider before choosing a destination." : "Additional saved instructions for this condition.";
      conditionField(kind, "model-row").hidden = !(criteria || report);
      conditionField(kind, "code-fields").hidden = !(generated || linked);
      conditionField(kind, "directory-row").hidden = !generated; conditionField(kind, "file-row").hidden = !linked;
      conditionField(kind, "report-help").textContent = report ? "The selected model prepares a report. A person then chooses a destination or none. The model can’t answer for them." : "Show the message as written and wait for a person to choose. No model is called.";
      conditionField(kind, "code-help").textContent = generated ? "Generate & Save creates code from these criteria in order. Editing the connection doesn’t run the code." : "Save reads and links the existing file on the server. Each destination needs a distinct scalar return value. Unrecognized values and runtime errors select no destination.";
      for (const [index, row] of [...conditionField(kind, "options").children].entries()) {
        const input = row.querySelector("input, textarea");
        menuFieldLabel(input, `Destination ${index + 1} · ${linked ? "return value (JSON scalar)" : "routing condition"}`, "Required");
        input.required = d.enabled.includes(kind);
        const warning = row.querySelector("[data-return-warning]"); if (warning) warning.hidden = !input.value.trim().startsWith("[");
      }
    }
    $("connection-routing-help").textContent = !d.enabled.length ? "With no conditions, all destinations can run after the parent finishes. Prerequisites, pauses and entry rules still apply." : d.enabled.length > 1 ? "Each condition selects one destination or none. AND requires all conditions to agree. OR accepts any selection. Human choice comes first, and each condition has its own timeout. Each destination’s prerequisites, entry rules and playback settings still apply." : "One condition chooses a destination or continues the queue normally. Judge and generated code use the first match in destination order.";
    for (const [index, row] of [...$("connection-options").children].entries()) {
      row.querySelector("[data-destination-heading]").textContent = `Destination ${index + 1}`;
      row.querySelector(".remove-destination").setAttribute("aria-label", `Remove destination ${index + 1}`);
    }
    connectionControls();
  };
  const invalidateGeneration = () => {
    const d = S.connectionDraft; if (!d || d.generation?.status === "running" || S.busy) return;
    d.saveIntent = ""; connectionFields();
  };
  const replayConnection = (configuration) => Boolean(nativeRef(configuration?.source) || configuration?.options?.some((option) => nativeRef(option.target)));
  const draftReplayConnection = () => Boolean(nativeRef(S.connectionDraft?.source) || [...$("connection-options").querySelectorAll("select")].some((select) => items().some((item) => refKey(item.ref) === select.value && nativeRef(item.ref))));
  const connectionControls = () => {
    const d = S.connectionDraft; if (!d) return;
    const generating = d.generation?.status === "running", lock = S.busy || S.uncertain || generating; let validation = "";
    const availableDestination = connectionDestinations();
    try { connectionConfig(); } catch (error) { validation = error.message; }
    message(validation, Boolean(validation), "connection-validation"); $("connection-validation").hidden = !validation;
    for (const control of document.querySelectorAll("#connection-form input, #connection-form textarea, #connection-form select, #connection-form button")) control.disabled = lock || Boolean(control.closest("[hidden]"));
    $("connection-delete").disabled ||= nativeRef(d.source) || Boolean(S.connections.find((connection) => connection.id === d.id)?.configuration.options.some((option) => nativeRef(option.target)));
    for (const button of document.querySelectorAll('#connection-dialog [data-close]')) button.disabled = S.busy || generating;
    $("connection-add-option").textContent = `Add destination · ${$("connection-options").children.length}/${MAX_CONNECTIONS_PER_SIDE}`;
    $("connection-add-option").disabled = lock || !availableDestination || $("connection-options").children.length >= MAX_CONNECTIONS_PER_SIDE;
    const recoverable = S.generations.filter((generation) => d.generationKey ? canonical(authoredConfiguration(generation.configuration)) === d.generationKey : d.generationInputKey && canonical(authoredConfiguration(generation.configuration)) === d.generationInputKey);
    options($("generation-select"), recoverable.map((generation) => [generation.id, `${generation.status} · ${generation.id}`]), d.generation?.id, "Select the generation receipt you requested");
    $("generation-select").closest("label").hidden = !S.uncertain && !d.pollingError;
    $("connection-magic").hidden = !generating;
    $("connection-generation-controls").hidden = !d.generation && !S.uncertain && !d.defaultsError && !d.pollingError;
    $("generation-refresh").hidden = !d.generation; $("generation-refresh").disabled = S.busy || !d.generation;
    $("generation-cancel").hidden = !generating; $("generation-cancel").disabled = S.busy || S.uncertain || !generating;
    $("connection-reconcile").hidden = !S.uncertain && !d.pollingError && !d.defaultsError;
    $("connection-reconcile").disabled = S.busy; $("connection-discovery-refresh").disabled = S.busy || generating;
    const replay = draftReplayConnection();
    $("connection-replay-help").hidden = !replay;
    $("connection-save").textContent = generating ? d.saveIntent ? "Generating & saving…" : "Generating…" : replay ? "Create replay connection" : d.enabled.includes("pre_coded") ? "Generate & Save" : "Save";
    $("connection-save").disabled = lock || Boolean(validation);
  };
  const acceptGeneration = (value) => {
    const d = S.connectionDraft; if (!d) return;
    if ((d.generation && d.generation.id !== value.id) || (d.generationKey && canonical(authoredConfiguration(value.configuration)) !== d.generationKey) || !sameRef(value.configuration?.source, d.source) || value.configuration?.kind !== "pre_coded") throw new Error("Generation receipt does not belong to this draft. Nothing was saved.");
    if (value.status === "succeeded" && (!value.code?.trim() || !value.code_sha256)) throw new Error("Trackr couldn’t verify the generated code and its checksum. Nothing was saved.");
    d.generation = value; d.generationKey = canonical(authoredConfiguration(value.configuration)); d.pollingError = false; upsert(S.generations, value);
    if (!["running", "succeeded"].includes(value.status)) { d.saveIntent = ""; message(`Generation ${value.status}: ${value.error || "No source saved."} Nothing was activated.`, true, "connection-message"); }
    connectionControls();
  };
  const persistConnection = async (d, configuration) => {
    if (S.connectionDraft !== d || S.uncertain) throw new Error("This save no longer matches the current draft or its status is unknown. Refresh and review the draft before saving.");
    let generationId = null;
    if (d.enabled.includes("pre_coded")) {
      if (d.generation?.status !== "succeeded" || !d.generation.code?.trim() || !d.generation.code_sha256 || canonical(connectionProjection(configuration, "pre_coded")) !== d.generationInputKey) throw new Error("The generated source no longer matches this draft. Generate again before saving.");
      generationId = d.generation.id;
      if (configuration.kind === "composite") configuration.composition.conditions.find((condition) => condition.kind === "pre_coded").code = d.generation.configuration.code;
      else configuration = d.generation.configuration;
    }
    d.saveIntent = "";
    const body = { expected_revision: d.revision, configuration, generation_id: generationId, approve_code: codeKind() };
    if (replayConnection(configuration)) body.replay_native_tasks = true;
    await mutate(d.id ? `/api/connections/${d.id}` : "/api/connections", d.id ? "PUT" : "POST", body, (connection) => {
      upsert(S.connections, connection); clearSelection(); S.selectedEdge = connection.id; clearTimeout(S.generationTimer); ++d.pollEpoch; discardEditor("connection"); $("connection-dialog").close();
    }, "connection-message");
    await refresh();
  };
  const finishGeneratedSave = async (d) => {
    if (S.connectionDraft !== d || !d.saveIntent || S.uncertain || d.generation?.status !== "succeeded") return;
    const configuration = connectionConfig();
    if (canonical(configuration) !== d.saveIntent) { d.saveIntent = ""; throw new Error("The draft changed while generating. Nothing was saved; review it and choose Generate & Save again."); }
    await persistConnection(d, configuration);
  };
  const pollGeneration = async () => {
    const d = S.connectionDraft, id = d?.generation?.id; if (!id) return;
    const projectId = S.selectedProjectId, projectEpoch = S.projectEpoch;
    clearTimeout(S.generationTimer); const epoch = ++d.pollEpoch;
    try {
      const value = await request(`/api/connection-generations/${id}`, {}, projectId);
      if (S.connectionDraft !== d || d.pollEpoch !== epoch || S.selectedProjectId !== projectId || S.projectEpoch !== projectEpoch) return;
      acceptGeneration(value);
      if (value.status === "running") S.generationTimer = setTimeout(pollGeneration, 1500);
      else if (d.saveIntent) await finishGeneratedSave(d);
      else if (value.status === "succeeded") message("Code generated. Trackr didn’t retry the save. Review the draft, then choose Generate & Save to save this code.", false, "connection-message");
    } catch (error) {
      if (S.connectionDraft === d && d.pollEpoch === epoch && S.selectedProjectId === projectId && S.projectEpoch === projectEpoch) { d.saveIntent = ""; d.pollingError = true; message(`${error.message} No change was retried. Choose Refresh generation status to check the result. You’ll need to save separately.`, true, "connection-message"); connectionControls(); }
    }
  };
  const saveConnection = async () => {
    const d = S.connectionDraft;
    if (!d || S.busy || S.uncertain || d.generation?.status === "running") throw new Error("Finish the current operation or check its outcome before saving.");
    const configuration = connectionConfig(), key = canonical(configuration);
    if (!d.enabled.includes("pre_coded")) return persistConnection(d, configuration);
    const projection = connectionProjection(configuration, "pre_coded"), projectionKey = canonical(projection);
    if (d.generation?.status === "succeeded" && d.generationInputKey === projectionKey) return persistConnection(d, configuration);
    d.generation = null; d.generationKey = ""; d.generationInputKey = projectionKey; d.saveIntent = key;
    try {
      await mutate("/api/connection-generations", "POST", { configuration: projection }, (value) => { if (S.connectionDraft === d) acceptGeneration(value); }, "connection-message");
      if (S.connectionDraft !== d) return;
      if (d.generation?.status === "running") { message("Generating code and saving this draft… The code won’t run during editing.", false, "connection-message"); S.generationTimer = setTimeout(pollGeneration, 1000); }
      else if (d.generation?.status === "succeeded") await finishGeneratedSave(d);
      else message(`Generation ${d.generation?.status || "failed"}: ${d.generation?.error || "No source saved."} Nothing was activated.`, true, "connection-message");
    } catch (error) { d.saveIntent = ""; d.pollingError = true; connectionControls(); throw error; }
  };
  // Shared popup for workspace tabs, graph owners and inspector categories.
  let contextTarget = null, workspaceRenameTarget = null, contextDeleteTarget = null, contextReturnFocus = null, contextOrigin = null;
  let workspaceGoalsEditor = null;
  const pointerPopups = new Map();
  const popupOrigin = (event, fallback = contextOrigin) => {
    if (event && (event.type === "contextmenu" || event.detail > 0) && Number.isFinite(event.clientX) && Number.isFinite(event.clientY)) return { x: event.clientX, y: event.clientY };
    return fallback;
  };
  const positionPointerPopup = (dialog) => {
    const origin = pointerPopups.get(dialog);
    if (!origin || !dialog.open) return;
    dialog.style.left = `${Math.max(0, Math.min(origin.x, innerWidth - dialog.offsetWidth))}px`;
    dialog.style.top = `${Math.max(0, Math.min(origin.y, innerHeight - dialog.offsetHeight))}px`;
  };
  const clearPointerPopup = (dialog) => {
    if (!pointerPopups.has(dialog)) return;
    pointerPopups.delete(dialog);
    dialog.classList.remove("pointer-popup");
    dialog.style.removeProperty("left"); dialog.style.removeProperty("top");
  };
  const showPointerPopup = (dialog, origin) => {
    if (origin) { pointerPopups.set(dialog, origin); dialog.classList.add("pointer-popup"); }
    else clearPointerPopup(dialog);
    dialog.showModal();
    positionPointerPopup(dialog);
  };
  const resizePointerPopups = () => { for (const dialog of pointerPopups.keys()) positionPointerPopup(dialog); };
  window.addEventListener("resize", resizePointerPopups);
  window.visualViewport?.addEventListener("resize", resizePointerPopups);
  const exactRenameName = (name, limit) => {
    if (!name || [...name].length > limit || /^\p{White_Space}|\p{White_Space}$/u.test(name) || /[\p{Cc}\p{Cs}]/u.test(name)) {
      throw new Error(`Name must contain 1–${limit} Unicode characters, with no leading/trailing whitespace or control characters. Nothing is trimmed or truncated.`);
    }
    return name;
  };
  const categoryActionLabel = (action, category) => action==="new" ? "New Subcategory"
    : `${action==="edit" ? "Edit" : "Delete"} ${category.parent ? "Subcategory" : "Category"}`;
  const requireContextTarget = (target, action) => {
    if (target?.kind==="category") {
      const {s,row}=target;
      if (inspection!==s || !s.id || !validateContextOwner(s) || row!==s.selected || !s.groups.includes(row)) throw new Error("Reopen the menu on a current category.");
      if (action==="new" && s.categories.length>=32) throw new Error("Category limit reached.");
      if (action==="delete" && row.category===s.uncategorized) throw new Error("Uncategorized cannot be deleted.");
      return row;
    }
    if (!target || target.scope !== focusScope()) throw new Error("Workspace identity changed. Reopen the menu for the workspace or agent you want.");
    if (S.busy || S.uncertain || S.pick || S.drag) throw new Error("Finish the current operation or select Refresh to check its outcome first.");
    if (target.kind === "workspace") {
      const project = selectedProject(), draft = projectDraft(project);
      if (!project || project.id !== target.id || project.name !== target.name || !draft || draft.pending || projectStorageError || projectDrafts.create.pending) throw new Error("Workspace changed or has an unresolved operation. Review its status before trying again.");
      return project;
    }
    if (!S.projectLoaded) throw new Error("Wait for this workspace to load.");
    if (target.kind === "native") {
      const agent = projectNativeAgents().find((entry) => entry.id === target.id);
      const reason = action === "delete" ? nativeRosterDeleteReason(agent, target) : nativeRosterEditReason(agent, target);
      if (reason) throw new Error(reason);
      return agent;
    }
    const agent = projectManagedAgents().find((entry) => entry.id === target.id);
    if (!agent || agent.name !== target.name) throw new Error("This agent changed or is no longer available. Reopen its lane menu. Trackr won’t select a different agent.");
    if (action === "rename" && !bindingReady()) throw new Error("Refresh the workspace binding before renaming.");
    return agent;
  };
  const showContextMenu = (event, target) => {
    event.preventDefault(); event.stopPropagation();
    const category=target.kind==="category";
    if (category ? !$("context-dialog").open || $("owner-context-menu").open || $("context-public-dialog").open : document.querySelector("dialog[open]")) return;
    contextTarget = target;
    contextOrigin=popupOrigin(event,null);
    if (!contextOrigin && event.type==="keydown") {
      const rect=event.currentTarget.getBoundingClientRect();
      contextOrigin={x:rect.left,y:rect.bottom};
    }
    contextReturnFocus = category ? target.row.button : event.currentTarget;
    const menu = $("owner-context-menu");
    menu.setAttribute("aria-label",category ? `${target.row.category.parent ? "Subcategory" : "Category"} actions` : "Workspace or agent actions");
    for (const action of ["new", "rename", "delete", "goals"]) {
      const button = $(`owner-context-${action}`);
      button.hidden = action === "new" && !category || action === "goals" && target.kind !== "workspace";
      if (button.hidden) { button.disabled=true; continue; }
      if (category) button.textContent = categoryActionLabel(action === "rename" ? "edit" : action, target.row.category);
      else if (action !== "goals") button.textContent = action === "rename" ? "Rename" : "Delete";
      try { requireContextTarget(target, action); button.disabled = false; button.title = ""; }
      catch (error) { button.disabled = true; button.title = error.message; }
    }
    showPointerPopup(menu, contextOrigin);
    (menu.querySelector("button:not(:disabled)") || menu).focus();
  };
  const openWorkspaceMenu = (event, id) => {
    if (event.type === "keydown" && (event.repeat || !(event.key === "ContextMenu" || event.shiftKey && event.key === "F10"))) return;
    event.preventDefault();
    if (S.busy || S.pick || S.drag || isProvisionalProject(id) || document.querySelector("dialog[open]")) return;
    void selectProject(id);
    const project = selectedProject();
    if (project?.id === id) showContextMenu(event, { kind: "workspace", id, name: project.name, scope: focusScope() });
  };
  const openLaneMenu = (event, lane) => {
    const control = event.target?.closest("button, input, select, textarea, a");
    if (control && control !== event.currentTarget) return;
    event.preventDefault(); event.stopPropagation();
    if (lane.projectId !== S.selectedProjectId || lane.epoch !== S.projectEpoch || !lane.id) return;
    const live = projectBoardAgents().find((entry) => entry.key === lane.key);
    if (!live || live.nativeIdentity !== lane.nativeIdentity) return;
    const native = lane.key.startsWith("native:");
    const agent = native ? projectNativeAgents().find((entry) => entry.id === lane.id) : null;
    if (native && !agent) return;
    const binding = projectBinding();
    showContextMenu(event, { kind: native ? "native" : "managed", id: lane.id, name: live.name, scope: focusScope(),
      ...(native ? { target: nativeRosterTarget(agent), endpoint: binding.endpoint, incarnation: binding.server_incarnation } : {}) });
  };
  const newContextSubcategory = event => {
    const target=contextTarget;
    if (target?.kind!=="category") return;
    const row=requireContextTarget(target,"new"), origin=popupOrigin(event);
    let parent=row.category;
    while (parent.parent) parent=parent.parent;
    $("owner-context-menu").close();
    openCategoryForm("new",target.s,row,parent,origin);
  };
  const renameContextOwner = (event) => {
    const target = contextTarget, owner = requireContextTarget(target, "rename"), origin = popupOrigin(event);
    $("owner-context-menu").close();
    if (target.kind==="category") return openCategoryForm("edit",target.s,owner,null,origin);
    if (target.kind === "workspace") {
      workspaceRenameTarget = target;
      $("workspace-rename-name").value = owner.name;
      message("", false, "workspace-rename-message");
      showPointerPopup($("workspace-rename-dialog"), origin); $("workspace-rename-name").focus(); $("workspace-rename-name").select();
    } else {
      openAgentEditor(target.id, target.kind === "native");
      S.rosterDraft.renameTarget = target;
      $("roster-name").value = owner.name;
      $("roster-dialog").classList.add("rename-only");
      setMenuTitle("roster-heading", "edit", "Rename Agent");
      rosterControls();
      showPointerPopup($("roster-dialog"), origin); $("roster-name").focus(); $("roster-name").select();
    }
  };
  const workspaceGoalsCurrent = (editor) => editor && workspaceGoalsEditor === editor && $("workspace-goals-dialog").open
    && editor.target.id === S.selectedProjectId && editor.epoch === S.projectEpoch;
  const currentGoalsReview = () => {
    const review = S.goalsReview;
    return review && review.id === S.selectedProjectId && review.epoch === S.projectEpoch && review.decision_required ? review : null;
  };
  const openGoalsReview = async () => {
    const review = currentGoalsReview();
    if (!review || $("workspace-goals-dialog").open) return;
    const project = selectedProject(), target = { kind: "workspace", id: project.id, name: project.name, scope: focusScope() };
    requireContextTarget(target, "goals");
    review.shown = true;
    return openWorkspaceGoalsEditor(target, null, review);
  };
  const maybeShowGoalsReview = async () => {
    const review = currentGoalsReview();
    if (!review || review.shown || interventions.opening || !canAutoOpenDecision()) return;
    try { await openGoalsReview(); }
    catch (error) { message(error.message, true); }
  };
  const refreshGoalsReview = async (orchestrateDraft = null) => {
    const id = S.selectedProjectId, epoch = S.projectEpoch;
    if (!id || isProvisionalProject(id)) return;
    if (!orchestrateDraft && S.goalsReviewRead?.id === id && S.goalsReviewRead.epoch === epoch) return;
    const read = { id, epoch }; S.goalsReviewRead = read;
    const current = () => S.goalsReviewRead === read && id === S.selectedProjectId && epoch === S.projectEpoch;
    try {
      const result = await request(`/api/projects/${id}/goals/review`, {}, "");
      if (!current()) return;
      if (!Number.isSafeInteger(result?.revision) || result.revision < 0 || typeof result.decision_required !== "boolean" || !(result.reason === null || typeof result.reason === "string")) throw new Error("Invalid goals review response.");
      const previous = currentGoalsReview();
      S.goalsReview = { ...result, id, epoch, shown: previous?.revision === result.revision && previous.shown };
      S.goalsReviewError = "";
      const editor = workspaceGoalsEditor;
      if (editor?.review && workspaceGoalsCurrent(editor) && !editor.saving && !editor.blocked && (!result.decision_required || result.revision !== editor.review.revision)) {
        editor.blocked = true; workspaceGoalsControls();
        message("This decision changed. Copy any draft you want to keep, then close it and review the current workspace.", true, "workspace-goals-message");
      }
      renderInterventions();
      const submitted = orchestrateDraft && S.taskDraft === orchestrateDraft && $("task-dialog").open && !document.hidden && S.userPresence?.mode === "active";
      if (submitted) await openGoalsReview(); else await maybeShowGoalsReview();
    } catch (error) {
      if (current()) {
        S.goalsReviewError = `Workspace goals review unavailable: ${error.message}`;
        S.goalsReview = null;
        if (workspaceGoalsEditor?.review && workspaceGoalsCurrent(workspaceGoalsEditor) && !workspaceGoalsEditor.saving && !workspaceGoalsEditor.blocked) {
          workspaceGoalsEditor.blocked = true; workspaceGoalsControls();
          message(`${S.goalsReviewError}. Close and reopen to review the current goals.`, true, "workspace-goals-message");
        }
        renderInterventions();
      }
    } finally { if (S.goalsReviewRead === read) S.goalsReviewRead = null; }
  };
  const loadCompletionCheck = async (root, projectId, current, authorize, changed) => {
    root.hidden = true;
    root.replaceChildren();
    const path = `/api/projects/${projectId}/completion-check`;
    const digest = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
    const validate = record => {
      if (record?.project_id !== projectId || !Number.isSafeInteger(record.goals_revision) || record.goals_revision < 0
        || !["unconfigured", "awaiting_candidate", "pending", "passed", "failed", "inconclusive", "stale"].includes(record.status)
        || !(record.candidate_sha256 === null || digest(record.candidate_sha256))
        || !(record.findings === null || typeof record.findings === "string")
        || (record.status !== "unconfigured" && (typeof record.checker_id !== "string" || typeof record.criteria !== "string"))) {
        throw new Error("Invalid completion check response.");
      }
      return record;
    };
    const heading = el("strong", "Completion check"), details = el("div", "", "check-details");
    const label = el("label", "Candidate SHA-256"), input = el("input");
    input.autocomplete = "off"; input.spellcheck = false;
    input.placeholder = "64 lowercase hexadecimal characters";
    label.append(input);
    const submit = el("button", "Submit candidate"), reload = el("button", "Reload check"), actions = el("div", "", "button-row");
    submit.type = reload.type = "button"; actions.append(submit, reload);
    const feedback = el("p"); feedback.setAttribute("role", "status");
    root.append(heading, details, label, actions, feedback);
    let snapshot = null, busy = false;
    const controls = () => {
      input.disabled = busy || !snapshot || snapshot.status === "unconfigured";
      submit.disabled = input.disabled || !digest(input.value) || input.value === snapshot?.candidate_sha256;
      reload.disabled = busy;
    };
    const show = record => {
      snapshot = record;
      root.hidden = record.status === "unconfigured";
      if (root.hidden) return;
      details.textContent = `Checker: ${record.checker_id}\nGoals revision: ${record.goals_revision} (read-only)\nCriteria: ${record.criteria}\nSubmitted SHA-256: ${record.candidate_sha256 ?? "None"}\nVerdict: ${record.status}\nFindings: ${record.findings ?? "None"}`;
      details.tabIndex = 0;
      input.value = record.candidate_sha256 ?? "";
      input.setAttribute("aria-invalid", "false");
    };
    const update = async write => {
      if (!current() || busy || (write && (!snapshot || submit.disabled || !digest(input.value)))) return;
      if (!write && snapshot && input.value !== (snapshot.candidate_sha256 ?? "")
          && !confirm("Discard the candidate draft and reload the current completion check?")) return;
      busy = true; controls(); feedback.textContent = ""; feedback.className = "";
      changed(true, write);
      try {
        let next;
        if (write) {
          authorize();
          const candidate = input.value;
          next = validate(await send(`${path}/candidate`, "PUT", {
            expected_goals_revision: snapshot.goals_revision, expected_candidate_sha256: snapshot.candidate_sha256, candidate_sha256: candidate,
          }, ""));
          if (next.candidate_sha256 !== candidate || next.goals_revision !== snapshot.goals_revision
            || next.checker_id !== snapshot.checker_id || next.criteria !== snapshot.criteria) throw new Error("The server did not confirm this submission.");
        } else next = validate(await request(path, {}, ""));
        if (current()) { show(next); if (write) feedback.textContent = "Candidate submitted."; }
      } catch (error) {
        if (current()) {
          details.textContent = "Current verdict unavailable.";
          snapshot = null; root.hidden = false;
          feedback.textContent = `${write ? "Candidate submission not confirmed" : "Could not load completion check"}: ${error.message} Reload the check before submitting.`;
          feedback.className = "failure";
        }
      } finally {
        busy = false;
        if (current()) { controls(); changed(snapshot?.status !== "unconfigured", false); }
      }
    };
    input.addEventListener("input", () => {
      controls();
      const invalid = input.value !== "" && !digest(input.value);
      input.setAttribute("aria-invalid", String(invalid));
      feedback.textContent = invalid ? "Enter exactly 64 lowercase hexadecimal characters." : "";
      feedback.className = invalid ? "failure" : "";
    });
    input.addEventListener("keydown", event => {
      if (event.key === "Enter" || ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s")) {
        event.preventDefault(); event.stopPropagation(); void update(true);
      }
    });
    submit.addEventListener("click", () => update(true));
    reload.addEventListener("click", () => update(false));
    await update(false);
  };
  const GOALS_LIMIT = 10000;
  const goalsFieldText = (editor, field) => editor?.record && field.value === editor.displayed ? editor.record.goals : field.value;
  const goalsFieldState = (editor, prefix) => {
    const field = $(`${prefix}-text`), text = goalsFieldText(editor, field), count = [...text].length;
    const error = count > GOALS_LIMIT ? `Workspace goals exceed the ${GOALS_LIMIT} character limit.` : /\p{Cs}/u.test(text) ? "Workspace goals contain an unpaired Unicode surrogate." : "";
    const validation = $(`${prefix}-validation`);
    validation.hidden = !error;
    if (validation.textContent !== error) validation.textContent = error;
    field.setAttribute("aria-invalid", String(Boolean(error)));
    const counter = $(`${prefix}-count`), caption = `${count}/${GOALS_LIMIT}`;
    if (counter.textContent !== caption) counter.textContent = caption;
    return !error;
  };
  const validWorkspaceGoals = (record) => typeof record?.goals === "string" && Number.isSafeInteger(record.revision) && record.revision >= 0;
  const loadGoalsField = async (id, editor, field, current, revision) => {
    const record = await request(`/api/projects/${id}/goals`, {}, "");
    if (!current()) return false;
    if (!validWorkspaceGoals(record)) throw new Error("Invalid goals response.");
    if (revision !== undefined && revision !== record.revision) throw new Error("The reviewed goals have changed.");
    const retained = editor.retained;
    if (retained && field.value !== retained.displayed && !confirm("Replace your unsaved Orchestrate goals with the currently saved workspace goals?")) {
      if (record.revision !== retained.record.revision || record.goals !== retained.record.goals) throw new Error("Your draft was retained, but the saved goals have changed. Review the latest goals before submitting.");
      editor.record = record; editor.displayed = retained.displayed; delete editor.retained;
      return true;
    }
    // HTML textareas normalize CR/CRLF. Keep the exact persisted string until edited.
    field.value = record.goals; editor.displayed = field.value; editor.record = record;
    delete editor.retained;
    return true;
  };
  const orchestrationGoalsAvailable = (draft) => {
    const editor = draft.goalsEditor;
    return editor?.record && !editor.blocked && !editor.checkSubmitting && (!editor.goalsLocked || $("orchestrate-goals-text").value === editor.displayed)
      && draft === S.taskDraft && draft.projectId === S.selectedProjectId && editor.epoch === S.projectEpoch && $("task-dialog").open;
  };
  const orchestrationGoalsControls = () => {
    const draft = S.taskDraft, editor = draft?.goalsEditor;
    $("orchestrate-goals-text").readOnly = !editor?.record || Boolean(editor.blocked || editor.goalsLocked);
    const valid = goalsFieldState(editor, "orchestrate-goals");
    $("task-save").disabled ||= !valid || !draft || !orchestrationGoalsAvailable(draft);
  };
  const loadOrchestrationGoals = async (draft) => {
    const prior = draft.goalsEditor, field = $("orchestrate-goals-text");
    const editor = { epoch: S.projectEpoch, retained: prior?.record ? prior : prior?.retained };
    draft.goalsEditor = editor;
    if (!editor.retained) field.value = "";
    const current = () => S.taskDraft === draft && draft.goalsEditor === editor && draft.projectId === S.selectedProjectId && editor.epoch === S.projectEpoch && $("task-dialog").open;
    void loadCompletionCheck($("orchestrate-completion"), draft.projectId, current, () => {
      if (S.busy || S.uncertain) throw new Error("Another operation is unresolved.");
      requireProjectBinding();
    }, (locked, writing) => { editor.goalsLocked = locked; editor.checkSubmitting = writing; controls(); });
    controls(); message("", false, "task-message");
    try {
      if (await loadGoalsField(draft.projectId, editor, field, current)) controls();
    } catch (error) {
      if (current()) message(`Could not load workspace goals: ${error.message} Cancel and reopen to try again.`, true, "task-message");
    }
  };
  $("orchestrate-goals-text").addEventListener("input", controls);
  // Match the server's substantive-rewrite comparison without altering the submitted text.
  const comparableGoals = text => Array.from(text.replace(/\p{White_Space}/gu, ""), c => c.toLowerCase()).join("");
  const workspaceGoalsControls = () => {
    const editor = workspaceGoalsEditor, field = $("workspace-goals-text");
    const choosing = Boolean(editor?.review && !editor.rewriting), valid = goalsFieldState(editor, "workspace-goals");
    const locked = !editor?.record || editor.saving || editor.blocked || editor.goalsLocked;
    field.readOnly = !editor?.record || editor.saving || editor.goalsLocked || choosing;
    $("workspace-goals-dialog").dataset.choosing = String(choosing);
    $("workspace-goals-close").hidden = !choosing; $("workspace-goals-close").disabled = Boolean(editor?.saving || editor?.checkSubmitting);
    $("workspace-goals-cancel").hidden = choosing;
    field.hidden = choosing; $("workspace-goals-label").hidden = choosing;
    $("workspace-goals-save").hidden = choosing;
    const rewrite = editor?.rewriting && editor.record && comparableGoals(goalsFieldText(editor, field));
    $("workspace-goals-save").disabled = locked || choosing || !valid || Boolean(editor?.rewriting && (!rewrite || rewrite === editor.originalComparison));
    for (const id of ["workspace-goals-rewrite", "workspace-goals-autofill"]) {
      $(id).hidden = !choosing; $(id).disabled = locked || !choosing;
    }
    $("workspace-goals-cancel").disabled = Boolean(editor?.saving || editor?.checkSubmitting);
  };
  const openWorkspaceGoalsEditor = async (target, origin, review = null) => {
    requireContextTarget(target, "goals");
    const editor = { target, epoch: S.projectEpoch, review, record: null, saving: false, blocked: false };
    workspaceGoalsEditor = editor;
    const field = $("workspace-goals-text"), dialog = $("workspace-goals-dialog");
    setMenuTitle("workspace-goals-heading", review ? "decisions" : "goals", review ? "Workspace Goals Decision" : "Set Workspace Goals");
    dialog.dataset.review = String(Boolean(review));
    $("workspace-goals-reason").hidden = !review;
    $("workspace-goals-reason").textContent = review ? `${target.name} is paused. ${review.reason || "The workspace goals need review."}\n\nRewrite the goals or auto-fill them from the task graph.` : "";
    field.value = ""; workspaceGoalsControls(); message("", false, "workspace-goals-message");
    showPointerPopup(dialog, origin); (review ? $("workspace-goals-close") : field).focus();
    void loadCompletionCheck($("workspace-completion"), target.id, () => workspaceGoalsCurrent(editor), () => {
      if (S.busy || S.uncertain || editor.saving) throw new Error("Another operation is unresolved.");
      requireContextTarget(target, "goals");
    }, (locked, writing) => { editor.goalsLocked = locked; editor.checkSubmitting = writing; workspaceGoalsControls(); });
    try {
      if (await loadGoalsField(target.id, editor, field, () => workspaceGoalsCurrent(editor), review?.revision)) {
        if (review) editor.originalComparison = comparableGoals(editor.record.goals);
        workspaceGoalsControls();
        if (review && !$("workspace-goals-rewrite").disabled) $("workspace-goals-rewrite").focus();
      }
    } catch (error) {
      if (workspaceGoalsCurrent(editor)) message(`Could not load goals: ${error.message} Cancel and reopen to try again.`, true, "workspace-goals-message");
    }
  };
  const openWorkspaceGoals = async (event) => {
    const target = contextTarget;
    if (target?.kind !== "workspace") return;
    requireContextTarget(target, "goals");
    const origin = popupOrigin(event); $("owner-context-menu").close();
    return openWorkspaceGoalsEditor(target, origin);
  };
  const saveWorkspaceGoals = async (autoFill = false) => {
    const editor = workspaceGoalsEditor;
    if (!workspaceGoalsCurrent(editor)) return;
    workspaceGoalsControls();
    if ($(autoFill ? "workspace-goals-autofill" : "workspace-goals-save").disabled) return;
    requireContextTarget(editor.target, "goals");
    const goals = autoFill ? "" : goalsFieldText(editor, $("workspace-goals-text")), expected_revision = editor.record.revision;
    editor.saving = true; workspaceGoalsControls();
    message("", false, "workspace-goals-message");
    try {
      const record = await send(`/api/projects/${editor.target.id}/goals`, "PUT", { goals, expected_revision }, "");
      if (!workspaceGoalsCurrent(editor)) return;
      if (!validWorkspaceGoals(record) || record.goals !== goals || record.revision <= expected_revision) throw new Error("The server did not confirm these goals.");
      $("workspace-goals-dialog").close();
      if (editor.review) {
        S.goalsReviewRead = null; S.goalsReview = null;
        renderInterventions(); void refreshGoalsReview();
      }
    } catch (error) {
      if (!workspaceGoalsCurrent(editor)) return;
      editor.blocked = true;
      message(`${error.rejected ? "Save rejected" : "Save not confirmed"}: ${error.message} Copy any text you want to keep, then cancel and reopen to read the current goals.`, true, "workspace-goals-message");
    } finally {
      editor.saving = false;
      if (workspaceGoalsCurrent(editor)) workspaceGoalsControls();
    }
  };
  $("owner-context-goals").addEventListener("click", attempt(openWorkspaceGoals));
  $("workspace-goals-form").addEventListener("submit", attempt(() => saveWorkspaceGoals(), "workspace-goals-message"));
  $("workspace-goals-autofill").addEventListener("click", attempt(() => saveWorkspaceGoals(true), "workspace-goals-message"));
  $("workspace-goals-rewrite").addEventListener("click", () => {
    if (!workspaceGoalsCurrent(workspaceGoalsEditor) || $("workspace-goals-rewrite").disabled) return;
    workspaceGoalsEditor.rewriting = true; workspaceGoalsControls(); $("workspace-goals-text").focus();
  });
  $("workspace-goals-text").addEventListener("input", workspaceGoalsControls);
  const deleteContextOwner = async (event) => {
    const target = contextTarget, owner = requireContextTarget(target, "delete"), origin = popupOrigin(event);
    $("owner-context-menu").close();
    if (target.kind==="category") return openCategoryForm("delete",target.s,owner,null,origin);
    contextDeleteTarget = target;
    $("owner-delete-copy").textContent = target.kind === "workspace" ? projectDeletePrompt(owner) : `Delete "${owner.name}"? This removes the selected agent and stops its active work. Task results and saved sessions stay intact.`;
    message("", false, "owner-delete-message");
    showPointerPopup($("owner-delete-dialog"), origin);
    $("owner-delete-cancel").focus();
  };
  const confirmContextDelete = async () => {
    const target = contextDeleteTarget;
    requireContextTarget(target, "delete");
    $("owner-delete-confirm").disabled = true;
    try {
      if (target.kind === "workspace") await deleteProject(undefined, target);
      else {
        if (target.kind === "native") selectNativeRoster(target.id);
        else editRoster(target.id);
        await deleteRoster();
      }
      if (!S.uncertain) closeDialog("owner-delete-dialog");
      else message("Deletion outcome unknown. Refresh the status before making another change.", true, "owner-delete-message");
    } finally { $("owner-delete-confirm").disabled = false; }
  };
  const saveWorkspaceRename = async () => {
    const target = workspaceRenameTarget, project = requireContextTarget(target, "rename");
    const name = exactRenameName($("workspace-rename-name").value, 100), draft = projectDraft(project);
    draft.name = name; persistProjectDrafts();
    await renameProject();
    if (workspaceRenameTarget !== target || target.id !== S.selectedProjectId) return;
    if (!draft.pending && !draft.error) $("workspace-rename-dialog").close();
    else message(draft.message, true, "workspace-rename-message");
  };
  $("owner-context-new").addEventListener("click", attempt(newContextSubcategory));
  $("owner-context-rename").addEventListener("click", attempt(renameContextOwner));
  $("owner-context-delete").addEventListener("click", attempt(deleteContextOwner));
  $("workspace-rename-form").addEventListener("submit", attempt(saveWorkspaceRename, "workspace-rename-message"));
  $("owner-delete-form").addEventListener("submit", attempt(confirmContextDelete, "owner-delete-message"));
  $("owner-context-menu").addEventListener("keydown", (event) => {
    if (event.key.toLowerCase() === "g" && !event.altKey && !event.ctrlKey && !event.metaKey && !event.isComposing && !$("owner-context-goals").hidden) {
      event.preventDefault(); if (!event.repeat) $("owner-context-goals").click(); return;
    }
    if (!["Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const buttons = [...$("owner-context-menu").querySelectorAll("button")].filter((button) => !button.disabled && !button.hidden);
    const next = event.key === "Home" ? 0 : buttons.length - 1;
    buttons[next]?.focus();
  });
  for (const id of ["owner-context-menu", "workspace-rename-dialog", "workspace-goals-dialog", "owner-delete-dialog", "roster-dialog"]) {
    $(id).addEventListener("click", (event) => {
      if (id === "roster-dialog" && !$(id).classList.contains("rename-only")) return;
      const rect = $(id).getBoundingClientRect();
      if (event.target === $(id) && (event.clientX < rect.left || event.clientX > rect.right || event.clientY < rect.top || event.clientY > rect.bottom)) closeDialog(id);
    });
    $(id).addEventListener("close", () => {
      if (id==="owner-context-menu" && !$(id).open && contextTarget?.kind==="category") {
        const returnFocus=contextReturnFocus;
        if (!$("context-public-dialog").open && $("context-dialog").open && returnFocus?.isConnected) returnFocus.focus({preventScroll:true});
        contextTarget=null; contextReturnFocus=null;
        clearPointerPopup($(id)); return;
      }
      if (!$(id).open) clearPointerPopup($(id));
      if (id === "workspace-goals-dialog" && !$(id).open) workspaceGoalsEditor = null;
      if (id === "owner-delete-dialog" && !$(id).open) contextDeleteTarget = null;
      if (!contextReturnFocus) return;
      requestAnimationFrame(() => {
        if (document.querySelector("dialog[open]")) return;
        (contextReturnFocus?.isConnected ? contextReturnFocus : $("board")).focus({ preventScroll: true });
        contextReturnFocus = null;
      });
    });
  }
  const closeDialog = (id) => {
    if (S.busy) return;
    if (id === "workspace-goals-dialog" && (workspaceGoalsEditor?.saving || workspaceGoalsEditor?.checkSubmitting)) return;
    if (id === "task-dialog" && S.taskDraft?.goalsEditor?.checkSubmitting) return;
    if (id === "context-dialog") { $("context-close").click(); return; }
    if (id === "owner-delete-dialog") contextDeleteTarget = null;
    clearPointerPopup($(id));
    const renameOnly = id === "roster-dialog" && $("roster-dialog").classList.contains("rename-only");
    if (renameOnly) delete S.rosterDraft?.renameTarget;
    if (id === "connection-dialog" && S.connectionDraft?.generation?.status === "running") { message("Cancel generation or wait for it to finish before closing.", true, "connection-message"); return; }
    if (id === "intervention-dialog") {
      saveInterventionDraft(); ++interventions.epoch;
      // Dismiss the currently known batch, not future request identities.
      for (const entry of interventions.pending) interventions.dismissed.add(entry.key);
    }
    if (["task-dialog", "connection-dialog", "roster-dialog"].includes(id)) retainEditor(id.split("-")[0]);
    $(id).close(); if (id === "connection-dialog") { clearTimeout(S.generationTimer); S.connectionDraft = null; }
    if (renameOnly) { $("roster-dialog").classList.remove("rename-only"); rosterControls(); }
    if (id === "intervention-dialog") renderInterventions();
  };
  const deleteSelected = async () => {
    const connection = selectedConnection();
    if (connection) {
      if (!confirm("Delete this saved connection group and disable future routing for its source? Receipts remain in history.")) return;
      await mutate(`/api/connections/${connection.id}`, "DELETE", undefined, () => { S.connections = S.connections.filter((entry) => entry.id !== connection.id); clearSelection(); });
      await refresh(); return;
    }
    const item = selected(); if (!item) return;
    if (!isNativeTask(item.task) && !confirm(`Delete “${item.title}”? Trackr cancels pending routing decisions for this task without answering them or following a route. Their history is kept. Cancelling those decisions pauses ordinary playback until you press Play. Deletion waits for related routing cleanup and won’t proceed if cleanup is incomplete or unconfirmed. If this task is running on a shared agent, deletion is blocked before anything is cancelled. Finish or stop the run first. If no other task uses the agent, Trackr cancels the active run before deleting the task. Shared agents and unrelated work are unaffected.`)) return;
    await mutate(`/api/tasks/${item.id}`, "DELETE", undefined, () => { S.tasks = S.tasks.filter((t) => t.id !== item.id); clearSelection(); });
    await refresh();
  };
  const editSelected = () => {
    if (S.busy || S.uncertain || S.pick) return;
    const connection = selectedConnection();
    if (connection) { openConnection(connection.configuration.source, null, connection, null, "edit"); return; }
    const item = selected(); if (item && item.task?.execution_state !== "running") openTask(item);
  };
  new ResizeObserver(() => fitProjectTabs()).observe($("project-tabs"));
  new ResizeObserver(() => { if (S.geometry && !S.pick && !S.drag) renderBoard(); }).observe($("board"));
  window.addEventListener("resize", () => { if (S.geometry && !S.pick && !S.drag) renderBoard(); });
  $("project-tabs").addEventListener("scroll", updateProjectTabFades, { passive: true });
  $("project-tabs").addEventListener("pointerdown", () => stopProjectTabMotion());
  $("project-tabs").addEventListener("wheel", (event) => {
    const strip = $("project-tabs");
    if (event.ctrlKey || strip.scrollWidth <= strip.clientWidth) return;
    const delta = Math.abs(event.deltaX) > Math.abs(event.deltaY) ? event.deltaX : event.deltaY;
    if (!delta) return;
    event.preventDefault();
    animateProjectTabs(delta * .5 * (event.deltaMode === WheelEvent.DOM_DELTA_LINE ? 24 : event.deltaMode === WheelEvent.DOM_DELTA_PAGE ? strip.clientWidth : 1));
  }, { passive: false });
  $("project-tabs").addEventListener("keydown", (event) => {
    if (!["Home", "End"].includes(event.key)) return;
    stopProjectTabMotion();
    const tabs = [...$("project-tabs").children], next = event.key === "Home" ? 0 : tabs.length - 1;
    if (tabs[next]) { event.preventDefault(); tabs[next].focus(); }
  });
  $("project-tab").addEventListener("click", () => setProjectOpen(!S.projectOpen, true));
  $("project-close").addEventListener("click", () => setProjectOpen(false, true));
  for (const id of ["project-add", "project-create", "project-create-replay"]) $(id).addEventListener("click", projectAttempt(createProject, true));
  $("project-rename-name").addEventListener("input", projectAttempt(() => { const draft = projectDraft(); if (draft && !draft.pending) { draft.name = $("project-rename-name").value; persistProjectDrafts(); } }));
  $("project-rename").addEventListener("submit", projectAttempt(renameProject));
  $("project-delete").addEventListener("click", attempt(deleteProject, "project-message"));
  $("project-reconnect").addEventListener("click", attempt(reconnectProject, "project-message"));
  $("project-operation-replay").addEventListener("click", projectAttempt(() => { const draft = projectDraft(); if (draft?.pending) return performProjectOperation(draft, draft.pending); }));
  $("project-status-refresh").addEventListener("click", attempt(() => refresh(true, true), "project-message"));
  $("project-save").addEventListener("click", saveProject);
  $("project-load").addEventListener("click", openProjectFiles);
  $("project-load-form").addEventListener("submit", attempt(loadProjectFile, "project-load-message"));
  $("project-save-list-refresh").addEventListener("click", listProjectFiles);
  $("project-load-cancel").addEventListener("click", () => { if (!projectFiles.loading) $("project-load-dialog").close(); });
  $("project-load-dialog").addEventListener("cancel", (event) => { if (projectFiles.loading) event.preventDefault(); });
  $("project-load-dialog").addEventListener("close", () => { ++projectFiles.epoch; projectFiles.listing = false; projectFiles.filename = ""; projectFileControls(); });
  $("project-archives").addEventListener("toggle", () => { if ($("project-archives").open) void refreshProjectHistory(); });
  $("project-history-refresh").addEventListener("click", refreshProjectHistory);
  $("board").addEventListener("click", (event) => { if (S.pick || event.target.closest("button, .edge-hit")) return; clearSelection(); $("board").focus({ preventScroll: true }); render(); if (!S.uncertain) message("Select a task, node or saved connection to edit it."); });
  bindSegments($("view-control"), (view) => { if (!S.pick) { S.view = view; render(); centerAgentLane(); } });
  $("agent-filter").addEventListener("change", () => setAgentFilter($("agent-filter").value));
  $("agent-filter-prev").addEventListener("click", () => cycleAgentFilter(-1));
  $("agent-filter-next").addEventListener("click", () => cycleAgentFilter(1));
  $("board").addEventListener("scroll", extendGraphWorkspace, { passive: true });
  bindSegments($("presence-control"), async (mode, button) => {
    if (mode === S.userPresence?.mode) return;
    ++interventions.readEpoch; interventions.reading = false;
    const focused = document.activeElement === button;
    await mutate("/api/presence", "PUT", { mode }, acceptPresence).catch((error) => message(error.message, true));
    // The pending write natively disables its button. Restore only that lost
    // focus, never the committed mode in place of a user's later navigation.
    if (focused && document.activeElement === document.body && !button.disabled && !document.querySelector("dialog[open]")) button.focus({ preventScroll: true });
  });
  $("refresh").addEventListener("click", () => refresh(true));
  $("screenshot-take").addEventListener("click", attempt(() => screenshotAction("take")));
  $("screenshot-prompt").addEventListener("click", attempt(() => screenshotAction("prompt")));
  $("screenshot-clear").addEventListener("click", attempt(() => screenshotAction("clear")));
  $("refresh").addEventListener("click", () => refreshScreenshots());
  $("connect").addEventListener("click", attempt(() => { if (S.pick) cancelPick(); else { if (S.busy || S.uncertain || S.drag || items().length < 2) return; S.selectedEdge = ""; render(); S.pick = { source: null }; $("board-help").textContent = "Choose a source and destination. For observed prompts, Trackr creates managed replay copies only when you submit. Original sessions stay unchanged. Use the arrow keys to move focus and Enter to select. Press Escape to cancel without saving."; syncPick(); const cards = [...document.querySelectorAll(".node-card")]; (cards.find((card) => card.dataset.ref === S.selected) || cards[0])?.focus({ preventScroll: true }); } }));
  $("new-task").addEventListener("click", attempt(() => openTask()));
  $("edit-task").addEventListener("click", attempt(editSelected));
  $("orchestrate").addEventListener("click", attempt(() => openTask(null, true)));
  $("delete-task").addEventListener("click", attempt(deleteSelected));
  $("duplicate-task").addEventListener("click", attempt(async () => {
    const item = selected(); if (!item?.task) return;
    await mutate(`/api/tasks/${item.id}/duplicate`, "POST", {}, (task) => { upsert(S.tasks, task); clearSelection(); S.selected = refKey({ kind: "task", task_id: task.id }); });
  }));
  $("task-status").addEventListener("change", controls);
  $("set-status").addEventListener("click", attempt(() => {
    if (requiresConnectionEntry(selected()?.task) && $("task-status").value === "doing") throw new Error(connectionOnlyHelp);
    return mutate(`/api/tasks/${selected().id}/status`, "PATCH", { status: $("task-status").value }, (t) => upsert(S.tasks, t));
  }));
  $("play").addEventListener("click", attempt(() => controlProjectPlayback($("play"))));
  $("roster-project-playback").addEventListener("click", attempt(() => controlProjectPlayback($("roster-project-playback"), "roster-message"), "roster-message"));
  const setBoardZoom = (zoom, anchor = null) => {
    if (S.drag) return;
    const board = $("board"), previous = S.zoom;
    S.zoom = Math.min(1.6, Math.max(S.view === "dag" ? .5 : .375, zoom));
    renderBoard();
    if (anchor) { board.scrollLeft = anchor.x * S.zoom / previous - anchor.left; board.scrollTop = anchor.y * S.zoom / previous - anchor.top; }
    extendGraphWorkspace(); positionAgentLabels();
  };
  for (const [id, change] of [["zoom-out", -.15], ["zoom-in", .15], ["zoom-reset", 0]]) $(id).addEventListener("click", () => setBoardZoom(change ? S.zoom + change : 1));
  const toggleGraphDirection = () => {
    if (S.view !== "dag" || S.pick || S.drag || document.querySelector("dialog[open]")) return;
    S.graphDirection = graphHorizontal() ? "top_to_bottom" : "left_to_right";
    S.hover = null; S.geometry = null; S.boardKey = "";
    for (const ghost of visibleAfkGhosts()) ghost.priorPositions = {};
    renderBoard();
    $("board-help").textContent = boardHelp();
    const board = $("board"), p = S.geometry?.positions.get(S.selected);
    if (p) {
      board.scrollLeft = (p.x + p.width / 2) * S.zoom - board.clientWidth / 2;
      board.scrollTop = (p.y + p.height / 2) * S.zoom - board.clientHeight / 2;
      positionAgentLabels();
    } else centerAgentLane();
    captureProjectNavigation();
  };
  $("graph-direction").addEventListener("click", toggleGraphDirection);
  $("board").addEventListener("wheel", (event) => {
    if (S.view !== "dag" || S.drag || event.shiftKey || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
    const textScroll = event.target.closest(".todo-graph-item, .todo-graph-phase-title, .kanban-todos, .loop-condition");
    if (textScroll && textScroll.scrollHeight > textScroll.clientHeight) return;
    event.preventDefault();
    const board = $("board"), rect = board.getBoundingClientRect(), left = event.clientX - rect.left - board.clientLeft, top = event.clientY - rect.top - board.clientTop;
    const delta = event.deltaY * (event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? board.clientHeight : 1);
    setBoardZoom(S.zoom * Math.exp(-Math.max(-200, Math.min(200, delta)) * .0015), { x: board.scrollLeft + left, y: board.scrollTop + top, left, top });
  }, { passive: false });
  document.addEventListener("keydown", (event) => {
    if (event.defaultPrevented || document.querySelector("dialog[open]")) return;
    const screenshotKey = event.key.toLowerCase();
    if (["z", "x", "c"].includes(screenshotKey) && !event.repeat && !event.isComposing && event.altKey && event.shiftKey && !event.ctrlKey && !event.metaKey && !S.projectOpen
      && !document.activeElement?.closest("input, textarea, select, [contenteditable]")) {
      event.preventDefault();
      const button = $({ z: "screenshot-take", x: "screenshot-prompt", c: "screenshot-clear" }[screenshotKey]);
      if (!button.disabled) button.click();
      return;
    }
    if (event.key === "F2") { event.preventDefault(); setProjectOpen(!S.projectOpen, true); return; }
    if (S.projectOpen && event.key === "Escape") { event.preventDefault(); setProjectOpen(false, true); return; }
    const focused = document.activeElement;
    if (S.laneSelection && event.key === "Escape" && focused === $("board")) {
      event.preventDefault(); S.laneSelection = null; renderBoard(); return;
    }
    if (event.key.toLowerCase() === "u" && event.shiftKey && !event.repeat && !event.isComposing && !event.altKey && !event.ctrlKey && !event.metaKey
      && !S.projectOpen && !focused?.closest('input, textarea, select, [contenteditable], button:not(.node-card), summary, [role="tab"]')) {
      event.preventDefault();
      const button = $(S.view === "dag" ? "graph-cleanup" : "done-cleanup");
      if (button && !button.disabled) button.click();
      return;
    }
    if (event.key.toLowerCase() === "b" && !event.repeat && !event.altKey && !event.ctrlKey && !event.metaKey && !event.isComposing && !S.projectOpen
      && !S.drag
      && !focused?.closest('input, textarea, select, [contenteditable], button:not(.node-card), summary, [role="tab"]')) {
      event.preventDefault(); cycleAgentFilter(event.shiftKey ? -1 : 1); $("board").focus({ preventScroll: true }); return;
    }
    if (event.key.toLowerCase() === "g" && !event.repeat && !event.altKey && !event.ctrlKey && !event.metaKey && !S.projectOpen
      && S.view === "dag" && !S.pick && !S.drag
      && !focused?.closest('input, textarea, select, [contenteditable], button:not(.node-card), summary, [role="tab"]')) {
      event.preventDefault(); toggleGraphDirection(); return;
    }
    if (S.projectOpen && focused?.matches(".project-entry")) {
      if (["Home", "End"].includes(event.key)) {
        const entries = [...$("project-list").querySelectorAll(".project-entry")];
        const next = event.key === "Home" ? 0 : entries.length - 1;
        if (entries.length) { event.preventDefault(); entries[next]?.focus(); } return;
      }
    }
    if (event.key === "Escape" && S.pick) { event.preventDefault(); cancelPick(); return; }
    if (focused?.closest(".checklist-disclosure, .loop-branch-label")) return;
    const checklist = focused?.closest(".todo-graph-item");
    if (checklist) {
      if (checklist.scrollHeight > checklist.clientHeight && ["PageUp", "PageDown"].includes(event.key)) {
        const down = event.key === "PageDown", remaining = checklist.scrollHeight - checklist.clientHeight - checklist.scrollTop;
        if (down ? remaining > 1 : checklist.scrollTop > 0) {
          event.preventDefault(); checklist.scrollTop += (down ? 1 : -1) * checklist.clientHeight; return;
        }
      }
      const owner = checklist.dataset.ownerRef, children = [...S.geometry.todoGroups.get(owner).querySelectorAll(".todo-graph-item")];
      if (event.key === "Home" || event.key === "End") {
        event.preventDefault(); (event.key === "Home" ? children[0] : children.at(-1))?.focus(); return;
      }
      if (event.key === "Escape") {
        event.preventDefault(); [...S.geometry.canvas.querySelectorAll(".node-card")].find((node) => node.dataset.ref === owner)?.focus(); return;
      }
      if (event.key.toLowerCase() === "e") {
        event.preventDefault(); checklist.click(); return;
      }
      return;
    }
    const card = focused?.closest(".node-card");
    if (event.key.toLowerCase() === "e" && !event.altKey && !event.ctrlKey && !event.metaKey && !focused?.closest("input, textarea, select, [contenteditable]")) { event.preventDefault(); $("edit-task").click(); return; }
    if (!["Home", "End"].includes(event.key)) return;
    if (focused?.closest("#edge-list")) {
      const chips = [...$("edge-list").querySelectorAll(".edge-chip")];
      const next = event.key === "Home" ? 0 : chips.length - 1;
      event.preventDefault(); chips[next]?.focus(); return;
    }
    if (!card && focused !== $("board") && !S.pick) return;
    const cards = [...document.querySelectorAll(".node-card")]; if (!cards.length) return;
    event.preventDefault(); (event.key === "Home" ? cards[0] : cards.at(-1))?.focus();
  });
  for (const b of document.querySelectorAll("[data-close]")) b.addEventListener("click", () => closeDialog(b.dataset.close));
  for (const d of document.querySelectorAll("dialog")) d.addEventListener("cancel", (event) => { event.preventDefault(); closeDialog(d.id); });
  $("task-form").addEventListener("submit", attempt(saveTask, "task-message"));
  $("agents").addEventListener("click", attempt(openRoster));
  $("parallelism-limit").addEventListener("input", editParallelism);
  $("parallelism-form").addEventListener("submit", attempt(saveParallelism, "parallelism-message"));
  $("parallelism-refresh").addEventListener("click", attempt(refreshParallelism, "parallelism-message"));
  $("parallelism-less").addEventListener("click", attempt(() => stepLimit("parallelism", -1), "parallelism-message"));
  $("parallelism-more").addEventListener("click", attempt(() => stepLimit("parallelism", 1), "parallelism-message"));
  $("agent-limit").addEventListener("input", editAgentLimit);
  $("agent-limit-form").addEventListener("submit", attempt(saveAgentLimit, "agent-limit-message"));
  $("agent-limit-less").addEventListener("click", attempt(() => stepLimit("capacity", -1), "agent-limit-message"));
  $("agent-limit-more").addEventListener("click", attempt(() => stepLimit("capacity", 1), "agent-limit-message"));
  $("roster-new").addEventListener("click", attempt(() => openAgentEditor(), "roster-message"));
  $("roster-cancel").addEventListener("click", () => {
    if ($("roster-dialog").classList.contains("rename-only")) closeDialog("roster-dialog");
    else showRosterOverview();
  });
  $("roster-edit-selected").addEventListener("click", attempt(() => { if (S.rosterNativeId) openAgentEditor(S.rosterNativeId, true); else if (S.rosterDraft?.id) openAgentEditor(S.rosterDraft.id); }, "roster-message"));
  $("roster-delete-selected").addEventListener("click", attempt(deleteRoster, "roster-message"));
  $("roster-pause-selected").addEventListener("click", attempt(controlRosterPlayback, "roster-message"));
  const contextGroups = ["System Prompt", "Instruction Files", "Skills", "Built-in Tools", "Custom Tools", "User Messages", "Assistant Messages", "Private Reasoning", "Tool Calls", "Tool Output", "Auto-Compact Buffer", "Free Space"];
  const contextIcons = ["document","duplicate","connect","edit","orchestrate","message","person","hidden","layers","cube","refresh","empty"];
  const contextSymbols = ["▤","▧","‹/›","⚒","◇","◌","✧","⊘","▱","⬡","⟳","□"];
  const contextCategoryIcon = c => contextIcons[c.id] && c.symbol===contextSymbols[c.id]
    ? menuActionIcon(contextIcons[c.id]) : el("span",c.symbol,"context-custom-symbol");
  const styleContextCategory = (node,c) => {
    node.dataset.group=String(c.id); node.style.setProperty("--context-segment",c.color || "");
  };
  const ownerSelect=$("context-owner"), ownerField=$("context-owner-field");
  menuSelector(ownerSelect);
  const contextOwnerOptions = () => {
    const binding=projectBinding();
    return [
      ...projectManagedAgents().map(a=>({id:a.id,name:a.name,color:a.color,key:`managed:${a.id}`})),
      ...projectNativeAgents().filter(a=>binding && nativeContextEligible(a)).map(a=>({
        id:a.id,name:a.name || a.id,native:true,color:agentLaneColor(a.id),
        key:json(["native",binding.endpoint,binding.server_incarnation,binding.durable_id,a.id,nativeRosterTarget(a)]),
      })),
    ];
  };
  ownerSelect.addEventListener("change",()=>{
    const previous=inspection;
    if (!previous || previous.pinned || !validateContextOwner(previous)) return;
    const next=contextOwnerOptions().find(a=>a.key===ownerSelect.value);
    if (!next || S.busy || S.uncertain || S.pick || S.drag || next.key===previous.ownerKey) {
      ownerSelect.value=previous.ownerKey; return;
    }
    if(!discardBeforeLeaving(previous)){ownerSelect.value=previous.ownerKey;return;}
    // Selecting an inspection target is local; never send a pane-focus request.
    closeContextQuery(); inspection=null;
    if (next.native) selectNativeRoster(next.id); else editRoster(next.id);
    if (contextOwner()?.id!==next.id) { closeContextSnapshot(); return; }
    ownerSelect.focus({preventScroll:true});
    openContext();
  });
  for (const [keys, label] of [
    [["↑","↓","←","→"],"Focus nearest control"], [["Tab","Shift+Tab"],"Focus"],
    [["Enter"],"Activate"], [["Shift+Enter"],"Expand view"], [["C"],"Copy raw"], [["V"],"Copy formatted"],
    [["<",">","Shift+←","Shift+→"],"Adjust focused selector"],
    [["Ctrl+F"],"Find"], [["G"],"Go to line"], [["Esc"],"Exit full view / close"],
  ]) {
    const hint = el("span");
    setMenuHint(hint, [...keys.map(key => ["key",key]), ["text",` ${label}`]]);
    $("context-keys").append(hint);
  }
  let inspection = null;
  const contextOwner = (agent = selectedRosterAgent()) => {
    if (!S.rosterNativeId) return agent;
    const draft=S.rosterDraft, binding=projectBinding();
    if (!nativeContextEligible(agent) || !draft?.native || draft.id!==S.rosterNativeId ||
        !binding || draft.endpoint!==binding.endpoint || draft.incarnation!==binding.server_incarnation ||
        json(nativeRosterTarget(agent))!==json(draft.target)) return;
    return agent;
  };
  const nativeContextTaskMatches = (live,t,binding) => {
    const src=t.native_source;
    return binding?.endpoint && binding.durable_id && live?.occupancy_id && src && !src.agent_deleted && src.occupancy_id===live.occupancy_id && src.endpoint===binding.endpoint && src.workspace_durable_id===binding.durable_id && src.agent_id===live.id && src.agent_id===live.pane_id && src.tab_id===live.tab_id && !["archived","offline"].includes(src.activity);
  };
  const managedContextOwnerId = t => {
    const id=t.agent_id || t.assigned_agent?.id;
    return !t.native_source && (!t.assigned_agent || t.assigned_agent.id===id && t.assigned_agent.project_id===t.project_id) ? id : null;
  };
  const contextOwnerTasks = a => {
    const binding=projectBinding();
    return S.tasks.filter(t=>{
      if(t.project_id!==S.selectedProjectId)return false;
      if(!a.liveAgent)return a.id && managedContextOwnerId(t)===a.id;
      return nativeContextTaskMatches(a.liveAgent,t,binding);
    });
  };
  const openContext = () => {
    const a=contextOwner();
    if (!a) return;
    const owned=contextOwnerTasks(a), t=(!S.rosterNativeId && owned.findLast(t=>t.execution_state==="running")) || owned.at(-1);
    showTaskSnapshot(a,t,false);
  };
  const taskScope=t=>t.native_source
    ? json(["native",t.native_source.endpoint,t.native_source.workspace_durable_id,t.native_source.tab_id,t.native_source.agent_id,t.native_source.occupancy_id,t.native_source.session_id,t.native_source.prompt_id])
    : json(["managed",managedContextOwnerId(t)]);
  $("task-inspect-context").onclick=()=>{
    const t=selected()?.task;
    if (!t || t.project_id!==S.selectedProjectId || workspaceContextUnavailable()) return;
    let owner;
    if (t.native_source) {
      const binding=projectBinding(), live=projectLiveAgents().find(a=>nativeContextTaskMatches(a,t,binding));
      if (live) owner={...(projectDisplayOwner(live) || {id:live.id,name:live.name,color:agentLaneColor(live.id)}),liveAgent:live};
    } else if (t.agent_id || t.assigned_agent?.id) owner=taskAgentLane(t);
    showTaskSnapshot(owner || {id:t.native_source?.agent_id ?? t.agent_id,name:t.native_source?.agent_name ?? t.assigned_agent?.name ?? t.agent_id ?? "Unassigned"},t,true);
  };
  // The browser can inspect only these already-published fields. Find uses the
  // same projection; it never enumerates arbitrary task properties or fetches.
  const publicContextEntries = t => {
    const phases=t?.native_source?.todo?.phases;
    return [[5,"Task title",!t?.native_source && t?.title], [5,"Task request",t?.description],
      [9,"Published checklist",Array.isArray(phases) && phases.length && JSON.stringify(phases,null,2),"todo","json"], [6,"Task result",t?.execution_output]]
      .filter(([, ,raw]) => typeof raw==="string" && raw.trim()).map(([group,label,raw,tool,format]) => ({group,label,raw,tool,format}));
  };
  const showTaskSnapshot = (a,t,pinned) => {
    const entries=publicContextEntries(t), encoder=new TextEncoder();
    for (const entry of entries) entry.tokens=Math.ceil(encoder.encode(entry.raw).length/4);
    inspection = {project:S.selectedProjectId, epoch:S.projectEpoch, owner:a.id, occupancy:a.liveAgent?.occupancy_id, agent:a.name, pinned, scope:t && taskScope(t),
      title:t?.title, task:t?.native_source ? `Last observed: ${t.title}` : t?.title, id:t?.id, entries};
    inspection.liveScope=a.liveAgent ? focusScope() : null;
    inspection.ownerColor=a.color || (a.liveAgent ? agentLaneColor(a.id) : "");
    if (!validateContextOwner(inspection)) return;
    presentContext(inspection);
    if (!$("context-query-row").hidden && $("context-query").dataset.mode==="f") refreshContextFind(inspection);
    if (!$("context-dialog").open) { $("context-dialog").showModal(); inspection.focusRow?.button.focus(); }
  };
  const contextList = (target, pairs) => {
    const summary = target === "context-strip";
    const rows=pairs.map(([key, value, icon]) => {
      const group=el("div"), dd=el("dd");
      dd.tabIndex=0; dd.setAttribute("aria-label",`${key}: ${value}`);
      if (icon) dd.append(menuActionIcon(icon));
      dd.toggleAttribute("data-unknown", value==="—" || value==="Unavailable"); dd.title=String(value);
      dd.append(el("span",String(value))); group.append(el("dt",summary ? `${key}:` : key),dd); return group;
    });
    if (summary) {
      while (ownerField.nextElementSibling) ownerField.nextElementSibling.remove();
      $(target).append(...rows);
    } else $(target).replaceChildren(...rows);
  };
  const validateContextOwner = snapshot => {
    if(snapshot!==inspection)return false;
    if (snapshot.project===S.selectedProjectId && snapshot.epoch===S.projectEpoch) {
      const current=snapshot.id && S.tasks.find(t=>t.id===snapshot.id && t.project_id===snapshot.project);
      if (!snapshot.id || (current && taskScope(current)===snapshot.scope)) {
        if (snapshot.pinned && selected()?.task?.id===snapshot.id && !workspaceContextUnavailable()) return true;
        const owner=!snapshot.pinned && contextOwner();
        if(owner && owner.id===snapshot.owner && owner.liveAgent?.occupancy_id===snapshot.occupancy &&
           (!owner.liveAgent || snapshot.liveScope===focusScope() && (!current || nativeContextTaskMatches(owner.liveAgent,current,projectBinding())))) return true;
      }
    }
    closeContextSnapshot();
    return false;
  };
  const syncContextInspector = () => {
    const s=inspection;
    if (!s || !validateContextOwner(s)) return;
    if (!s.pinned) renderContextStrip(s);
    if (s.find) refreshContextFind(s);
  };
  // Presentation input only. The public task snapshot does not report a window.
  // Partial coverage must not be normalized into a fictitious full window.
  const contextWindowParts = input => {
    const count = n => Number.isSafeInteger(n) && n >= 0;
    if (!input || !count(input.capacity) || !input.capacity || !count(input.reserved) ||
        !Array.isArray(input.occupied) || input.occupied.length !== contextGroups.length-2) return null;
    let used=0;
    for (const n of input.occupied) { if (!count(n)) return null; used+=n; }
    if (used > input.capacity-input.reserved) return null;
    const free=input.capacity-input.reserved-used;
    return {capacity:input.capacity,used,free,counts:[...input.occupied,input.reserved,free]};
  };
  const contextCount = new Intl.NumberFormat();
  const contextShare = (n,capacity) => {
    if (n == null || !capacity) return "—";
    const pct=n/capacity*100;
    return pct>0 && pct<.1 ? "<0.1%" : `${Number(pct.toFixed(1))}%`;
  };
  const renderContextComposition = (usage,categories) => {
    const bar=$("context-bar"), legend=$("context-legend");
    bar.replaceChildren(); legend.replaceChildren();
    bar.toggleAttribute("data-empty",!usage);
    if (!usage) { bar.textContent="Window usage unavailable"; return; }
    usage.counts.forEach((n,g)=>{
      if (!n) return;
      const category=categories[g], share=contextShare(n,usage.capacity), label=`${category.name} (${share})`;
      const segment=el("span",undefined,"context-segment"), key=el("span",label);
      key.tabIndex=0;
      styleContextCategory(segment,category); styleContextCategory(key,category);
      segment.style.width=`${n/usage.capacity*100}%`;
      segment.title=label; segment.setAttribute("aria-hidden","true");
      segment.append(el("span",share,"context-segment-label")); bar.append(segment); legend.append(key);
    });
  };
  const contextRows = s => {
    const make=(category,label,parent=null,entry=null)=>({category,label,parent,entry,items:[],children:[],tokens:null});
    const groups=s.categories.map(c=>make(c,c.name)), chronological=[], tools=new Map();
    const roots=new Map(groups.map(row=>[row.category,row]));
    for (const group of groups) {
      group.isCategory=true; group.directTokens=0;
      if (group.category.parent) {
        group.parent=roots.get(group.category.parent);
        group.parent.children.push(group);
      }
    }
    const include=(row,e)=>{ row.items.push(e); row.tokens=(row.tokens ?? 0)+e.tokens; };
    for (const e of s.entries) {
      const group=roots.get(s.entryCategories.get(e)); let parent=group;
      group.directTokens+=e.tokens;
      for (let ancestor=group;ancestor;ancestor=ancestor.parent) include(ancestor,e);
      if (e.tool) {
        const key=`${group.category.id}/${e.tool}`;
        if (!tools.has(key)) { const tool=make(group.category,e.tool,group); group.children.push(tool); tools.set(key,tool); }
        parent=tools.get(key); include(parent,e);
      }
      const leaf=make(group.category,e.label,parent,e);
      include(leaf,e); parent.children.push(leaf); chronological.push(leaf);
    }
    // Keep every definition in s.categories for Move. The breakdown and Find
    // share only evidenced groups, explicit custom groups, and their ancestors.
    const visible=new Set();
    for (const group of groups) {
      if (!group.items.length && !group.category.custom && !(s.usage?.counts[group.category.id]>0)) continue;
      for (let row=group;row && !visible.has(row);row=row.parent) visible.add(row);
    }
    for (const group of visible) group.children=group.children.filter(row=>!row.isCategory || visible.has(row));
    return {groups:groups.filter(row=>visible.has(row)),chronological};
  };
  const contextRowMetric = (row,usage) => {
    const actual=!row.parent && usage && row.category.id<contextGroups.length, n=actual ? usage.counts[row.category.id] : row.tokens;
    const prefix=!actual && n!=null ? "~" : "";
    return {count:n==null ? "—" : prefix+contextCount.format(n), share:usage && n!=null ? prefix+contextShare(n,usage.capacity) : "—"};
  };
  const contextBranchKey = row => row.isCategory ? String(row.category.id) : `${row.category.id}/${row.label}`;
  const updateContextComposition = s => {
    const counts=s.groups.map(g=>g.directTokens), visible=counts.reduce((a,b)=>a+b,0);
    $("context-composition-heading").textContent=!s.usage && visible ? `Captured text composition · ${contextCount.format(visible)} estimated tokens · Window utilization unavailable` : "Context Composition · model window";
    // Report a provider window by its original buckets; local organization only changes captured text.
    if (s.usage) renderContextComposition(s.usage,contextGroups.map((name,id)=>({id,name})));
    else renderContextComposition(visible ? {capacity:visible,counts} : null,s.groups.map(row=>row.category));
  };
  const renderContextStrip = (s) => {
    const owners=s.pinned ? [{id:s.owner,name:s.agent,color:s.ownerColor,key:"task"}] : contextOwnerOptions();
    const choices=s.pinned ? [] : contextOwnerTasks(contextOwner());
    const key=json([owners,choices.map(({id,title})=>[id,id===s.id?s.title:title])]);
    if (s.stripKey===key) return;
    s.stripKey=key;
    s.ownerKey=s.pinned ? "task" : owners.find(a=>a.id===s.owner && Boolean(a.native)===Boolean(S.rosterNativeId))?.key;
    ownerSelect.disabled=s.pinned;
    const names=new Map();
    for (const {name} of owners) names.set(name,(names.get(name) || 0)+1);
    ownerSelect.replaceChildren(...owners.map(a=>{
      const label=names.get(a.name)>1 ? `${a.name} · ${a.native ? "Native" : "Managed"} ${a.id}` : a.name;
      const option=new Option(label,a.key,false,a.key===s.ownerKey);
      option.style.color=a.color || ""; return option;
    }));
    ownerSelect.style.color=owners.find(a=>a.key===s.ownerKey)?.color || "";
    const strip=$("context-strip");
    const focusIndex=[...strip.children].findIndex(field=>field.contains(document.activeElement));
    const usage=s.usage, stat=key=>usage ? contextCount.format(usage[key]) : "Unavailable";
    contextList("context-strip",[["Task",s.task || "Unavailable","calendar"],
      ["Context used",stat("used"),"layers"],["Until compaction",stat("free"),"fastForward"],["Capacity",stat("capacity"),"database"]]);
    if (choices.length>1 || choices.length && !s.id) {
      const field=ownerField.nextElementSibling, select=el("select");
      field.querySelector("dt").id="context-task-label";
      select.setAttribute("aria-labelledby","context-task-label");
      const options=choices.map(t=>new Option(t.id===s.id ? s.title : t.title,t.id,false,t.id===s.id));
      if (!s.id) {
        const unavailable=new Option("Unavailable","",false,true);
        unavailable.disabled=true; options.unshift(unavailable);
      }
      select.replaceChildren(...options);
      const cell=field.querySelector("dd"); cell.removeAttribute("tabindex"); cell.removeAttribute("aria-label");
      cell.replaceChildren(select); menuSelector(select);
      select.onchange=()=>{
        if (!validateContextOwner(s)) return;
        const a=contextOwner(), task=a && contextOwnerTasks(a).find(t=>t.id===select.value);
        if (!task || task.id===s.id || !discardBeforeLeaving(s)) { select.value=s.id || ""; return; }
        showTaskSnapshot(a,task,false);
      };
    }
    if (focusIndex>0) {
      const field=strip.children[focusIndex];
      (field?.querySelector("select") || field?.querySelector("dd") || ownerSelect).focus({preventScroll:true});
    }
  };
  const presentContext = (s,windowInput=null) => {
    s.usage=contextWindowParts(windowInput);
    $("context-dialog").toggleAttribute("data-unknown-capacity", !s.usage);
    s.categories=contextGroups.map((name,id)=>({id,name,symbol:contextSymbols[id]}));
    s.entryCategories=new Map(s.entries.map(e=>[e,s.categories[e.group]]));
    if (s.id) {
      s.uncategorized={id:contextGroups.length,name:"Uncategorized",symbol:"◇",color:"var(--muted)"};
      s.categories.push(s.uncategorized);
    }
    s.nextCategory=s.categories.length;
    Object.assign(s,contextRows(s));
    s.selected=s.groups.find(row=>row.category.id===9 && row.items.length)
      || s.chronological.find(row=>row.label==="Task request") || s.groups[0];
    s.expanded=new Set(); s.chrono=false; s.tab=1; s.wrap=true;
    const expand=row=>{if(row.children.length){s.expanded.add(contextBranchKey(row));row.children.forEach(expand);}};
    s.groups.forEach(expand);
    $("context-order-chronological").disabled=!s.entries.length;
    renderContextStrip(s);
    updateContextComposition(s); buildContextTree(s); renderContextSelection(s);
    $("context-notice").textContent = s.id
      ? "This is a public task snapshot. To read live tool definitions or edit private references, open Agents → Context in the terminal UI with an authorized owner."
      : "No public task snapshot is available for this agent. To read live tool definitions or edit private references, open Agents → Context in the terminal UI with an authorized owner.";
  };
  const contextFocusRow = (s,row,focus=false) => {
    if (s.focusRow?.button) s.focusRow.button.tabIndex=-1;
    s.focusRow=row;
    if (row) { row.button.tabIndex=0; if (focus) row.button.focus(); }
  };
  const contextBranchVisibility = s => {
    s.visibleRows=[];
    for (const row of s.rows) {
      row.element.hidden=!s.chrono && !!row.parent && (row.parent.element.hidden || !s.expanded.has(contextBranchKey(row.parent)));
      row.disclosure?.setAttribute("aria-expanded",String(s.expanded.has(contextBranchKey(row))));
      if(!row.element.hidden) s.visibleRows.push(row);
    }
    let next=s.rows.includes(s.focusRow) ? s.focusRow : s.selected;
    while (next && (!s.rows.includes(next) || next.element.hidden)) next=next.parent;
    contextFocusRow(s,next || s.rows.find(row=>!row.element.hidden));
  };
  const toggleContextBranch = (s,row,open) => {
    if (!s.chrono && row.children.length && validateContextOwner(s)) {
      if (open) s.expanded.add(contextBranchKey(row)); else s.expanded.delete(contextBranchKey(row));
      contextFocusRow(s,row); contextBranchVisibility(s);
      if (document.activeElement!==row.disclosure) row.button.focus({preventScroll:true});
    }
  };
  const selectContextRow = (s,row) => {
    if (!validateContextOwner(s)) return;
    contextFocusRow(s,row,true);
    if (s.selected===row) return;
    s.selected?.button?.setAttribute("aria-pressed","false"); s.selected=row;
    row.button.setAttribute("aria-pressed","true"); renderContextSelection(s);
  };
  const buildContextTree = s => {
    const tree=$("context-tree"), fragment=document.createDocumentFragment();
    s.rows=[];
    const add=(row,depth,continues=false)=>{
      const wrapper=el("div",undefined,"context-row"), button=el("button",undefined,"context-row-button");
      row.element=wrapper; row.button=button; row.disclosure=null; s.rows.push(row);
      styleContextCategory(wrapper,row.category); wrapper.style.setProperty("--depth",String(depth));
      wrapper.toggleAttribute("data-child",depth>0); wrapper.toggleAttribute("data-continues",depth>0 && continues);
      button.type="button"; button.tabIndex=-1; button.setAttribute("aria-pressed",String(row===s.selected));
      const identity=el("span",undefined,"context-row-identity"), name=el("span",row.label,"context-name");
      name.title=row.label; identity.append(row.entry ? menuActionIcon("document") : contextCategoryIcon(row.category),name);
      const metric=contextRowMetric(row,s.usage);
      button.append(identity,el("span",metric.count),el("span",metric.share));
      wrapper.append(button); fragment.append(wrapper);
      button.onclick=()=>selectContextRow(s,row);
      button.onfocus=()=>contextFocusRow(s,row);
      const openCategoryMenu=e=>{
        if (!row.isCategory || !s.id || !validateContextOwner(s)) return;
        selectContextRow(s,row);
        showContextMenu(e,{kind:"category",s,row});
      };
      if (row.isCategory && s.id) wrapper.oncontextmenu=openCategoryMenu;
      if (!s.chrono && row.children.length) {
        const toggle=el("button",undefined,"context-disclosure");
        toggle.type="button"; toggle.tabIndex=-1; toggle.setAttribute("aria-label",`Expand or collapse ${row.label}`);
        toggle.onclick=()=>toggleContextBranch(s,row,!s.expanded.has(contextBranchKey(row))); wrapper.append(toggle); row.disclosure=toggle;
      }
      button.onkeydown=e=>{
        if (e.key==="ContextMenu" || e.shiftKey && e.key==="F10") { openCategoryMenu(e); return; }
        if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
        if (e.key==="Delete" && !e.repeat) {
          e.preventDefault(); selectContextRow(s,row); $("context-tree-delete").click(); return;
        }
        if (e.key==="Home" || e.key==="End") {
          e.preventDefault(); contextFocusRow(s,e.key==="Home" ? s.visibleRows[0] : s.visibleRows.at(-1),true);
        }
      };
      if (row.disclosure) row.disclosure.onkeydown=button.onkeydown;
      if (!s.chrono) row.children.forEach((child,i)=>add(child,depth+1,i<row.children.length-1));
    };
    (s.chrono ? s.chronological : s.groups.filter(row=>!row.parent)).forEach(row=>add(row,0));
    tree.replaceChildren(fragment); contextBranchVisibility(s);
    const active=s.chrono ? "context-order-chronological" : "context-order-breakdown";
    for (const tab of $("context-order").children) markFooterTab(tab,tab.id===active);
    $("context-tree-panel").setAttribute("aria-labelledby",active);
  };
  const contextStats = (s,row) => {
    const {items}=row, n=items.length, metric=contextRowMetric(row,s.usage);
    const estimate=value=>`~${contextCount.format(value)}`;
    return [["Tokens",metric.count],["% of capacity",metric.share],["Shown items",n],
      ["Avg. size",n?estimate(Math.floor(row.tokens/n)):"N/A"],["Largest",n?estimate(items.reduce((m,e)=>Math.max(m,e.tokens),0)):"N/A"],["Pinned",[10,11].includes(row.category.id)?"N/A":"Unavailable"],["Compactable",[10,11].includes(row.category.id)?"N/A":"Unavailable"]];
  };
  const contextMetadata = (s,row) => {
    const pairs=[["Category",row.category.name],["Agent",s.agent],["Task",s.task],["Task ID",s.id]];
    const entry=row.items.length===1 ? row.items[0] : null;
    if (entry) pairs.push(["Entry",entry.label],["Tool",entry.tool],["Format",entry.format]);
    pairs.push(["Source","Public task snapshot"],...contextStats(s,row));
    if (row.items.length) pairs.push(["Token estimate","UTF-8 bytes ÷ 4, rounded up per item; not provider usage"]);
    return pairs.filter(([,value])=>value!=null);
  };
  const contextRaw = row => row.items.length===1 ? row.items[0].raw : row.items.map(e=>e.raw).join("\n\n");
  const contextEmpty = row => row.category.id===7 ? "Private reasoning is not collected." : "No content available in this task snapshot.";
  const contextBlockSelector = "p, pre, h4, h5, h6, li, blockquote, dt, dd";
  const editableBlockSelector = `${contextBlockSelector}, .context-editable`;
  const highlightContextCode = (pre,text,json=false) => {
    // Lexical presentation only: content is never evaluated or interpreted as HTML.
    const pattern=json ? /"(?:\\.|[^"\\])*"(?=\s*:)|"(?:\\.|[^"\\])*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?|\b(?:true|false|null)\b/g :
      /\/\/[^\n]*|#[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\\n])*`|\b(?:const|let|var|function|class|return|if|else|for|while|async|await|import|from|def|fn|struct|impl|pub|use|match|true|false|null|None|self|export|try|catch|throw)\b|\b\d+(?:\.\d+)?\b/g;
    let start=0;
    for (const token of text.matchAll(pattern)) {
      const word=token[0], end=token.index+word.length;
      if (token.index>start) pre.append(text.slice(start,token.index));
      const kind=/^[/#]/.test(word) ? "comment" : /^["'`]/.test(word) ? json && /^\s*:/.test(text.slice(end,end+16)) ? "key" : "string" : /^[-\d]/.test(word) ? "number" : "word";
      pre.append(el("span",word,`context-code-${kind}`)); start=end;
    }
    if(start<text.length) pre.append(text.slice(start));
  };
  const contextCodeBlock = (text,lang) => {
    const pre=el("pre");
    if (lang==="json") {
      try { text=JSON.stringify(JSON.parse(text),null,2); } catch { /* Preserve incomplete JSON as received. */ }
      highlightContextCode(pre,text,true);
    } else if (/^(?:sh|bash|zsh|shell|console|terminal|text|plaintext)$/i.test(lang)) pre.textContent=text;
    else highlightContextCode(pre,text);
    return pre;
  };
  const contextInline = (node,text) => {
    let start=0;
    for (const m of text.matchAll(/`([^`\n]+)`|\*\*([^*\n]+)\*\*|\*([^*\n]+)\*/g)) {
      node.append(text.slice(start,m.index),el(m[1] ? "code" : m[2] ? "strong" : "em",m[1] || m[2] || m[3]));
      start=m.index+m[0].length;
    }
    node.append(text.slice(start)); return node;
  };
  const contextMarkdown = (article,text) => {
    const lines=text.split(/\r?\n/); let prose=[], list=null;
    const flush=()=>{ if(prose.length) article.append(contextInline(el("p"),prose.join(" "))); prose=[]; list=null; };
    for (let i=0;i<lines.length;i++) {
      const line=lines[i], fence=/^\s*(`{3,}|~{3,})([\w+-]*)\s*$/.exec(line);
      const heading=/^(#{1,6})\s+(.+)/.exec(line), item=/^\s*([-*+]|\d+[.)])\s+(.+)/.exec(line);
      if (fence) {
        flush(); const first=++i; while(i<lines.length && !(lines[i].trim().startsWith(fence[1]) && !lines[i].trim().replaceAll(fence[1][0],""))) i++;
        article.append(contextCodeBlock(lines.slice(first,i).join("\n"),fence[2] || "text"));
      } else if (heading) { flush(); article.append(contextInline(el(`h${Math.min(6,3+heading[1].length)}`),heading[2])); }
      else if (item) {
        const tag=/^\d/.test(item[1]) ? "ol" : "ul";
        if (list?.localName!==tag) { flush(); list=el(tag); article.append(list); }
        list.append(contextInline(el("li"),item[2]));
      } else if (/^>\s?/.test(line)) { flush(); article.append(contextInline(el("blockquote"),line.replace(/^>\s?/,""))); }
      else if (!line.trim()) flush();
      else { if(list) flush(); prose.push(line.trim()); }
    }
    flush();
  };
  const formattedContext = row => {
    const fragment=document.createDocumentFragment();
    for (const entry of row.items) {
      const article=el("article"), text=entry.raw;
      if (row.items.length>1) article.append(el("h4",entry.label));
      let format=entry.format;
      if (!format && /^\s*(?:\[|\{)/.test(text)) { try { JSON.parse(text); format="json"; } catch { /* Could be prose. */ } }
      if (!format && /^(?:#!.*\b(?:ba|z)?sh\b|\$ \S)/.test(text)) format="shell";
      if (!format && /^(?:#{1,6}\s|[-*+]\s|\d+\.\s|>\s|```|~~~)/m.test(text)) format="markdown";
      if (!format && /^(?:(?:export )?(?:async )?function\s+\w+\s*\(|(?:pub )?fn\s+\w+\s*\(|(?:async )?def\s+\w+\s*\(|(?:const|let)\s+\w+\s*=|class\s+\w+\s*[{: (]|(?:import\s+\w+\s+from|from\s+\S+\s+import)\s|use\s+\w+::|#include\s*[<"])/m.test(text)) format="source";
      if (!format && /\*\*[^*\n]+\*\*|`[^`\n]+`/.test(text)) format="markdown";
      if (format==="markdown") contextMarkdown(article,text);
      else if (format && format!=="plain") article.append(contextCodeBlock(text,format));
      else article.append(el("p",text,"context-plain"));
      fragment.append(article);
    }
    return fragment;
  };
  // Only the selected inspector owns these public drafts. Never write into source entries.
  // Measure the actual soft-wrapped ranges, never the character count. A wide
  // glyph or a soft continuation must not acquire an extra logical number.
  let gutterFrame=0;
  const alignWrappedGutter=()=>{
    if(gutterFrame) return;
    gutterFrame=requestAnimationFrame(()=>{
      gutterFrame=0;
      const paper=$("context-paper");
      if(!inspection || paper.dataset.view!=="raw" || paper.dataset.wrap!=="on") return;
      const doc=$("context-document"), gutter=$("context-line-numbers"), range=document.createRange();
      const nodes=document.createTreeWalker(doc,NodeFilter.SHOW_TEXT), tops=[];
      let start=true;
      for(let node=nodes.nextNode();node;node=nodes.nextNode()){
        for(let i=0;i<node.length;){
          if(start){range.setStart(node,i);range.setEnd(node,i+1);tops.push(range.getBoundingClientRect().top);}
          const newline=node.data.indexOf("\n",i);
          start=newline!==-1;
          if(!start)break;
          i=newline+1;
        }
      }
      const labels=tops.map((top,i)=>{
        const label=el("span",String(i+1));
        if(i+1<tops.length)label.style.setProperty("--line-height",`${tops[i+1]-top}px`);
        return label;
      });
      if(start)labels.push(el("span",String(labels.length+1)));
      gutter.replaceChildren(...labels);
    });
  };
  new ResizeObserver(alignWrappedGutter).observe($("context-document"));
  const paperCopies=new WeakMap();
  const paperCopiesFor=s=>{
    if(!paperCopies.has(s)) paperCopies.set(s,new Map());
    return paperCopies.get(s);
  };
  const renderWritablePaper=(s,row,doc,gutter)=>{
    const drafts=paperCopiesFor(s), raw=s.tab===1;
    const values=()=>row.items.map(source=>drafts.get(source)?.pending??drafts.get(source)?.saved??source.raw);
    const number=()=>{if(raw){const count=values().join("\n\n").split("\n").length;
      gutter.textContent=Array.from({length:count},(_,i)=>i+1).join("\n"); alignWrappedGutter();}};
    const nodes=[];
    for(const source of row.items){
      const d=drafts.get(source)??{saved:source.raw}; drafts.set(source,d);
      if(nodes.length && raw)nodes.push(document.createTextNode("\n\n"));
      if(!raw && row.items.length>1)nodes.push(el("h4",source.label));
      const body=el("span",undefined,"context-editable"), value=d.pending??d.saved;
      body.setAttribute("contenteditable","plaintext-only");body.setAttribute("role","textbox");
      body.setAttribute("aria-multiline","true");body.setAttribute("aria-label",source.label);
      body.dataset.entry=String(s.entries.indexOf(source));
      if(raw) body.textContent=value;
      else if(source.format==="json" || source.format==="source") highlightContextCode(body,value,source.format==="json");
      else {
        // Keep source delimiters as text: styling must not rewrite editable Markdown.
        let start=0;
        for(const token of value.matchAll(/^#{1,6} .+$|\*\*[^*\n]+\*\*|`[^`\n]+`|\*[^*\n]+\*/gm)){
          body.append(value.slice(start,token.index),el(token[0][0]==="`"?"code":token[0][0]==="#"||token[0].startsWith("**")?"strong":"em",token[0]));
          start=token.index+token[0].length;
        }
        body.append(value.slice(start));
      }
      const valid=()=>inspection===s&&validateContextOwner(s);
      const notice=msg=>{$("context-notice").textContent=msg;};
      body.onfocus=()=>{if(valid())notice("Working text · Ctrl+S saves · original unchanged");};
      body.oninput=()=>{if(valid()){
        d.pending=body.innerText; number(); notice("Unsaved working text · Ctrl+S saves");
        if(s.find)refreshContextFind(s,true);
      }};
      body.onkeydown=e=>{
        e.stopPropagation();if(!valid())return;
        if(e.key==="F8"){
          e.preventDefault();if(!e.repeat)$("context-wrap").click();return;
        }
        if((e.ctrlKey||e.metaKey)&&e.key.toLowerCase()==="s"){
          e.preventDefault();d.saved=d.pending??d.saved;delete d.pending;notice("Saved in this inspector only. Original unchanged.");
        }else if(e.key==="Escape"){
          e.preventDefault();if(d.pending===undefined||confirm("Discard unsaved changes to this entry?")){
            body.textContent=d.saved;delete d.pending;number();$("context-paper").focus();
            if(s.find)refreshContextFind(s,true);
          }
        }
      };
      if(raw)body.ondblclick=e=>{
        const selection=window.getSelection();
        if(!selection?.rangeCount || !body.contains(selection.anchorNode))return;
        e.preventDefault();selection.collapseToStart();
        selection.modify("move","backward","paragraphboundary");
        selection.modify("extend","forward","paragraphboundary");
        const line=selection.getRangeAt(0), limits=document.createRange();
        limits.selectNodeContents(body);
        if(line.compareBoundaryPoints(Range.START_TO_START,limits)<0)line.setStart(limits.startContainer,limits.startOffset);
        if(line.compareBoundaryPoints(Range.END_TO_END,limits)>0)line.setEnd(limits.endContainer,limits.endOffset);
      };
      nodes.push(body);
    }
    doc.replaceChildren(...nodes);number();
  };
  const renderContextDocument = s => {
    $("context-notice").textContent="";
    const row=s.selected, paper=$("context-paper"), doc=$("context-document"), gutter=$("context-line-numbers");
    // The checklist category, tool and sole response often share one document.
    // Moving between them must not rebuild a large body or reset its scroll.
    const contentKey=s.tab!==2 && row?.items.length===1 ? row.items[0] : row;
    if (s.documentTab===s.tab && s.documentKey===contentKey) return;
    s.documentTab=s.tab; s.documentKey=contentKey;
    const raw=s.tab===1 && row?.items.length>0;
    paper.dataset.view=raw ? "raw" : s.tab===2 ? "metadata" : "formatted";
    paper.dataset.wrap=s.wrap && s.tab!==2?"on":"off";
    $("context-wrap").disabled=s.tab===2;
    $("context-wrap").setAttribute("aria-pressed",String(s.wrap && s.tab!==2));
    gutter.hidden=!raw; gutter.textContent="";
    if (!row) doc.replaceChildren(el("p","No disclosed context for this selection.","context-empty"));
    else if (s.tab===2) {
      const list=el("dl");
      for (const [key,value] of contextMetadata(s,row)) list.append(el("dt",key),el("dd",String(value)));
      doc.replaceChildren(list);
    } else if (!row.items.length) doc.replaceChildren(el("p",contextEmpty(row),"context-empty"));
    else if(s.id) renderWritablePaper(s,row,doc,gutter);
    else if (raw) {
      const content=contextRaw(row), numbers=["1"];
      doc.textContent=content;
      for(let i=content.indexOf("\n");i>=0;i=content.indexOf("\n",i+1)) numbers.push(String(numbers.length+1));
      gutter.textContent=numbers.join("\n");
    } else doc.replaceChildren(formattedContext(row));
    alignWrappedGutter();
    for (const button of $("context-tabs").children) {
      const active=Number(button.dataset.segment)===s.tab;
      markFooterTab(button,active);
    }
    paper.scrollTop=paper.scrollLeft=0;
  };
  const renderContextSelection = s => {
    const row=s.selected, n=row?.items.length || 0;
    const category=$("context-category"), crumb=$("context-crumb");
    contextList("context-source",[["Type",s.id?"Public task snapshot":"Unavailable"],["Task",s.task||"Unavailable"]]);
    $("context-copy").disabled=$("context-copy-formatted").disabled=!n;
    $("context-tree-new").disabled=!s.id || s.categories.length>=32;
    $("context-tree-edit").hidden=Boolean(row?.entry); $("context-tree-move").hidden=!row?.entry;
    $("context-tree-edit").disabled=!s.id || !row?.isCategory;
    $("context-tree-move").disabled=!s.id || !row?.entry;
    $("context-tree-delete").disabled=!s.id || !row?.isCategory || row.category===s.uncategorized;
    if (!row) {
      for (const node of [category,crumb,$("context-stats"),$("context-properties")]) node.replaceChildren();
      renderContextDocument(s); return;
    }
    styleContextCategory(category,row.category); styleContextCategory(crumb,row.category);
    category.replaceChildren(contextCategoryIcon(row.category),el("span",row.label,"context-name"));
    const stats=contextStats(s,row);
    contextList("context-stats",[stats[0],...stats.slice(2,5)]);
    contextList("context-properties",[stats[1],...stats.slice(5)]);
    const path=[], identity=el("span",undefined,"context-crumb-name");
    const displayed=n===1 && !row.entry ? s.chronological.find(leaf=>leaf.entry===row.items[0]) : row;
    for(let current=displayed;current;current=current.parent) path.unshift(current.label);
    const pathText=el("span",path.join("  /  "),"context-path"); pathText.title=pathText.textContent;
    identity.append(contextCategoryIcon(row.category),pathText);
    const docMetric=contextRowMetric(displayed,s.usage);
    crumb.replaceChildren(identity,el("small",`${docMetric.count} tokens · ${docMetric.share} of capacity`));
    renderContextDocument(s);
  };
  const copyContext = async tab => {
    const s=inspection;
    if(!s || !validateContextOwner(s) || !s.selected?.items.length)return;
    const drafts=paperCopies.get(s);
    const visible={items:s.selected.items.map(source=>({...source,raw:drafts?.get(source)?.pending??drafts?.get(source)?.saved??source.raw}))};
    let text;
    if (tab!==0) text=contextRaw(visible);
    else if (s.id) {
      // Editable formatting preserves source delimiters; copy those same
      // characters regardless of which reader tab is currently mounted.
      text=visible.items.map(entry=>visible.items.length===1 ? entry.raw : `${entry.label}\n${entry.raw}`).join("\n");
    } else {
      const display=formattedContext(visible);
      text=Array.from(display.querySelectorAll(contextBlockSelector),block=>block.innerText??block.textContent).join("\n");
    }
    try {await navigator.clipboard.writeText(text); if(inspection===s) $("context-notice").textContent="Copied";}
    catch {if(inspection===s) $("context-notice").textContent="Clipboard unavailable";}
  };
  const contextExpanded = expanded => {
    $("context-dialog").classList.toggle("context-expanded",expanded);
    if(expanded) $("context-paper").focus(); else inspection?.focusRow?.button.focus();
  };
  const closeContextSnapshot = () => {
    const dialog=$("context-dialog");
    if (contextTarget?.kind==="category" && $("owner-context-menu").open) $("owner-context-menu").close();
    if ($("context-public-dialog").open) $("context-public-dialog").close();
    if (dialog.open) dialog.close();
    closeContextQuery(); inspection=null; $("context-dialog").classList.remove("context-expanded");
    while (ownerField.nextElementSibling) ownerField.nextElementSibling.remove();
    ownerSelect.replaceChildren();
    for(const id of ["context-tree","context-stats","context-source","context-properties","context-document","context-line-numbers","context-category","context-crumb","context-bar","context-legend","context-notice"]) $(id).replaceChildren();
  };
  // The form overlays the inspector. Grouping belongs to this snapshot, never
  // the task, the server, or a second tree with its own selection.
  let openCategoryForm;
  {
    const box=$("context-public-dialog"), form=$("context-public-form");
    const name=$("context-public-name"), symbol=$("context-public-symbol"), target=$("context-public-target");
    const confirmation=$("context-public-confirm"), submit=$("context-public-submit");
    const color=$("context-public-color"), picker=$("context-public-color-picker");
    const nextColor = categories => {
      const used=new Set(categories.map(c=>c.color));
      for (const brightness of [100,88,76,64]) {
        const available=rosterPastels.map(hex=>"#"+hex.slice(1).match(/../g).map(channel=>
          Math.floor(parseInt(channel,16)*brightness/100).toString(16).padStart(2,"0")).join("")).find(ink=>!used.has(ink));
        if (available) return available;
      }
      return rosterPastels[0];
    };
    symbol.replaceChildren(...contextSymbols.map(value=>new Option(value,value)));
    menuSelector(symbol); menuSelector(target);
    let operation=null;
    openCategoryForm=(kind,s,row,parent=null,origin=null,returnFocus=row?.button)=>{
        const c=row?.category, naming=kind==="new" || kind==="edit";
        operation={s,row,kind,parent,returnFocus};
        setMenuTitle("context-public-heading", null, kind==="move" ? "Move Entry" : kind==="new" && !parent ? "New Category" : categoryActionLabel(kind,c));
        name.closest("label").hidden=symbol.closest("label").hidden=!naming;
        name.required=naming; name.setCustomValidity("");
        name.value=kind==="edit" ? c.name : ""; symbol.value=kind==="edit" ? c.symbol : "◇";
        $("context-public-appearance").hidden=!naming;
        color.disabled=!naming;
        if (naming) color.value=picker.value=kind==="edit" ? getComputedStyle(row.element).getPropertyValue("--context-segment").trim() : nextColor(s.categories);
        target.closest("label").hidden=kind!=="move";
        if (kind==="move") {
          target.replaceChildren(...s.categories.map(cat=>new Option(`${cat.symbol} ${cat.name}`,String(cat.id))));
          target.value=String(c.id);
        }
        confirmation.hidden=kind!=="delete";
        if (kind==="delete") {
          const count=row.items.filter(e=>s.entryCategories.get(e)===c).length;
          confirmation.textContent=`Delete “${c.name}”? This moves ${count} direct ${count===1?"entry":"entries"} to “${s.uncategorized.name}”. Child categories move up one level. Text and original history are kept.`;
        }
        submit.textContent=kind==="delete" ? "Delete" : "Save";
        showPointerPopup(box,origin);
        (naming ? name : kind==="move" ? target : form.querySelector("[data-close]")).focus();
    };
    for (const kind of ["new","edit","move","delete"]) {
      const button=$(`context-tree-${kind}`);
      button.onclick=()=>{
        const s=inspection;
        if (s?.id && !button.disabled && validateContextOwner(s)) openCategoryForm(kind,s,s.selected,null,null,button);
      };
    }
    name.oninput=()=>name.setCustomValidity("");
    form.onkeydown=e=>{if((e.ctrlKey||e.metaKey)&&e.key.toLowerCase()==="s"){e.preventDefault();if(!e.repeat)form.requestSubmit();}};
    form.onsubmit=e=>{
      e.preventDefault(); if (!box.open || !operation) return;
      const {s,row,kind,parent}=operation;
      if (inspection!==s || !s.id || !validateContextOwner(s) || s.selected!==row || (row ? !s.categories.includes(row.category) : kind!=="new")
        || (parent && (!s.categories.includes(parent) || parent.parent))) { box.close(); return; }
      let category=row?.category;
      if (kind==="move") {
        category=s.categories.find(c=>String(c.id)===target.value);
        if (!category) return;
        s.entryCategories.set(row.entry,category);
      } else if (kind==="delete") {
        if (category===s.uncategorized) return;
        for (const source of row.items) if (s.entryCategories.get(source)===category) s.entryCategories.set(source,s.uncategorized);
        for (const child of s.categories) if (child.parent===category) child.parent=category.parent;
        s.expanded.delete(contextBranchKey(row));
        s.categories.splice(s.categories.indexOf(category),1);
        category=category.parent || s.uncategorized;
      } else {
        if (!name.value.trim() || name.value!==name.value.trim() || new TextEncoder().encode(name.value).length>128) {
          name.setCustomValidity("Enter a name of up to 128 UTF-8 bytes, without surrounding spaces."); name.reportValidity(); return;
        }
        if (kind==="new") {
          if (s.categories.length>=32) return;
          category={id:s.nextCategory++,custom:true};
          if (parent) {
            category.parent=parent;
            // Keep the flat category order in preorder so promotion retains sibling order.
            const last=s.categories.findLastIndex(c=>{
              for (let ancestor=c;ancestor;ancestor=ancestor.parent) if (ancestor===parent) return true;
              return false;
            });
            s.categories.splice(last+1,0,category);
          } else s.categories.push(category);
        }
        Object.assign(category,{name:name.value,symbol:symbol.value,color:color.value.toLowerCase()});
      }
      Object.assign(s,contextRows(s));
      // Categories are visible only in Breakdown; moved entries are also
      // selectable in Chronological view. Preserve the active reader tab.
      if (kind!=="move") s.chrono=false;
      s.selected=(kind==="move" ? s.chronological.find(r=>r.entry===row.entry) : s.groups.find(r=>r.category===category)) || s.groups[0];
      for (let branch=s.selected?.parent;branch;branch=branch.parent) {
        if (branch.children.length) s.expanded.add(contextBranchKey(branch));
      }
      s.focusRow=s.selected;
      operation=null;
      box.close();
      updateContextComposition(s); buildContextTree(s); renderContextSelection(s);
      if(s.find)refreshContextFind(s,true);
      (s.selected?.button || $("context-tree-new")).focus();
    };
    box.addEventListener("close",()=>{
      if (box.open) return;
      clearPointerPopup(box);
      const returnFocus=operation?.returnFocus;
      operation=null; form.reset(); target.replaceChildren(); confirmation.textContent="";
      if ($("context-dialog").open && returnFocus?.isConnected && !returnFocus.disabled) returnFocus.focus({preventScroll:true});
    });
  }
  $("context-wrap").onclick=()=>{
    const s=inspection;
    if(!s || s.tab===2 || !validateContextOwner(s))return;
    s.wrap=!s.wrap;
    $("context-paper").dataset.wrap=s.wrap?"on":"off";
    $("context-wrap").setAttribute("aria-pressed",String(s.wrap));
    if(s.wrap)alignWrappedGutter();
    else {
      const gutter=$("context-line-numbers");
      if(gutter.children.length)gutter.textContent=Array.from(gutter.children,n=>n.textContent).join("\n");
    }
  };
  const discardBeforeLeaving=s=>{
    for(const copy of paperCopies.get(s)?.values()||[]) if(copy.pending!==undefined)
      return confirm("Discard unsaved local edits? The original task stays unchanged.");
    return true;
  };
  $("context-close").onclick=()=>{if(discardBeforeLeaving(inspection))closeContextSnapshot();};
  const selectContextOrder = (tab,focus) => {
    const s=inspection;
    if (!s || tab.disabled || !validateContextOwner(s)) return;
    const chrono=tab.id==="context-order-chronological";
    if (s.chrono!==chrono) {
      const previous=s.selected;
      s.chrono=chrono;
      if (chrono && !previous.entry) s.selected=s.chronological.find(row=>row.entry===previous.items[0]) || s.chronological[0];
      if (!chrono) for (let parent=s.selected.parent;parent;parent=parent.parent) s.expanded.add(contextBranchKey(parent));
      s.focusRow=s.selected; buildContextTree(s);
      if (previous!==s.selected) renderContextSelection(s);
    }
    if (focus) tab.focus();
  };
  bindFooterTabs($("context-order"),selectContextOrder);
  bindFooterTabs($("context-tabs"),(tab,focus)=>{
    const s=inspection;
    if (!s || !validateContextOwner(s)) return;
    const index=Number(tab.dataset.segment);
    if (index!==s.tab) { s.tab=index; renderContextDocument(s); }
    if (focus) tab.focus();
  });
  // G is deliberately local to the reader, unlike agent-wide Find.
  const locateContextLine = query => {
    if (!/^[1-9]\d*$/.test(query)) return null;
    const doc=$("context-document"), paper=$("context-paper");
    const blocks=paper.dataset.view==="raw" ? [doc] : doc.querySelectorAll(editableBlockSelector);
    let number=0;
    for (const block of blocks) {
      const text=block.textContent;
      for (let start=0;start<=text.length;) {
        const nl=text.indexOf("\n",start);
        number++;
        if (number===Number(query)) {
          const walker=document.createTreeWalker(block,NodeFilter.SHOW_TEXT); let offset=start;
          for(let node=walker.nextNode();node;node=walker.nextNode()) {
            if (offset<node.length || offset===node.length && start===text.length) {
              const range=document.createRange(); range.setStart(node,offset); range.setEnd(node,Math.min(node.length,offset+1));
              const rect=range.getBoundingClientRect(), frame=paper.getBoundingClientRect();
              paper.scrollTop+=rect.top-frame.top-paper.clientTop;
              if (rect.left<frame.left || rect.right>frame.right) paper.scrollLeft+=rect.left-frame.left-paper.clientLeft;
              break;
            }
            offset-=node.length;
          }
          return number;
        }
        if(nl<0) break; start=nl+1;
      }
    }
    return null;
  };
  // Searching from a task inspector stays pinned, even if its owner is live.
  // Only the roster's agent inspector may enumerate that owner's other tasks.
  const contextFindTasks = s => s.pinned ? [selected().task].filter(Boolean) : contextOwnerTasks(contextOwner());
  const collectContextFind = (s,tasks,query) => {
    const find={query,tasks,docs:[],index:0,total:0};
    if (!query) return find;
    // Match the original string, not its lowercased copy (case conversion can
    // change offsets). Only the literal query participates in the expression.
    const pattern=new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g,"\\$&"),"giu");
    const defaults=contextGroups.map((name,id)=>({id,name}));
    const seenCategories=new Set();
    const drafts=paperCopies.get(s);
    for (const task of tasks) {
      const active=task.id===s.id, entries=active ? s.entries : publicContextEntries(task);
      const categories=active ? s.groups.map(row=>row.category) : new Set(entries.map(e=>defaults[e.group]));
      const title=active ? s.title : task?.title;
      const pathFor=category=>{
        const path=[]; for(let c=category;c;c=c.parent)path.unshift(c.name);
        return path.join(" / ");
      };
      const add=(key,path,text)=>{
        if (!text) return;
        const ranges=[];
        for (const hit of text.matchAll(pattern)) ranges.push(hit.index,hit.index+hit[0].length);
        if (!ranges.length) return;
        find.docs.push({task:task?.id,key,path:[title,path].filter(Boolean).join(" / "),text,ranges,first:find.total});
        find.total+=ranges.length/2;
      };
      for (const c of categories) {
        const key=`category:${c.id}`, path=pathFor(c), identity=JSON.stringify([key,path]);
        if (!seenCategories.has(identity)) { seenCategories.add(identity); add(key,path,c.name); }
      }
      if (task.native_source) add("title","Task title",title);
      add("id","Task ID",task.id);
      const tools=new Set();
      for (const entry of entries) {
        const c=active ? s.entryCategories.get(entry) : defaults[entry.group];
        let path=pathFor(c);
        if (entry.tool) {
          const key=`tool:${c.id}:${entry.tool}`; path+=` / ${entry.tool}`;
          if (!tools.has(key)) { tools.add(key); add(key,path,entry.tool); }
        }
        path+=` / ${entry.label}`;
        add(`label:${entry.label}`,path,entry.label);
        const draft=active && drafts?.get(entry);
        const text=draft?.pending ?? draft?.saved ?? entry.raw;
        add(`body:${entry.label}`,path,text);
        if(entry.format)add(`format:${entry.label}`,`${path} / Format`,entry.format);
        if (entry.label==="Task title" && text!==title) add("title","Task title",title);
      }
    }
    return find;
  };
  const drawContextFind = find => {
    const result=$("context-find-result"), passage=$("context-find-passage");
    const doc=find.docs.findLast(d=>d.first<=find.index);
    $("context-find-count").textContent=`${doc ? find.index+1 : 0}/${find.total}`;
    $("context-find-prev").disabled=$("context-find-next").disabled=!doc;
    result.hidden=!doc;
    $("context-find-path").textContent=doc?.path || ""; passage.replaceChildren();
    if (!doc) return;
    // A read-only passage can cross task/branch boundaries without touching
    // editable DOM, clipboard, current selection, collapse state or drafts.
    const {text,ranges}=doc, current=(find.index-doc.first)*2;
    let start=Math.max(0,ranges[current]-80), end=Math.min(text.length,ranges[current+1]+80);
    if (/[\uDC00-\uDFFF]/.test(text.charAt(start))) start--;
    if (/[\uDC00-\uDFFF]/.test(text.charAt(end))) end++;
    let i=current;
    while(i>=2 && ranges[i-1]>start)i-=2;
    let pos=start, active;
    if(start)passage.append(document.createTextNode("…"));
    for(;i<ranges.length && ranges[i]<end;i+=2){
      const left=Math.max(start,ranges[i]), right=Math.min(end,ranges[i+1]);
      if(left>pos)passage.append(document.createTextNode(text.slice(pos,left)));
      const mark=el("mark",text.slice(left,right));
      if(i===current){ active=mark; mark.setAttribute("aria-current","true"); }
      passage.append(mark); pos=right;
    }
    passage.append(document.createTextNode(text.slice(pos,end)+(end<text.length?"…":"")));
    active.scrollIntoView({block:"nearest",inline:"nearest"});
  };
  const refreshContextFind = (s,force=false,step=0) => {
    if (!s || !validateContextOwner(s)) return;
    const tasks=contextFindTasks(s), query=$("context-query").value, old=s.find;
    if (force || !old || old.query!==query || old.tasks.length!==tasks.length || tasks.some((t,i)=>t!==old.tasks[i])) {
      const find=collectContextFind(s,tasks,query);
      const prev=old?.query===query && old.docs.findLast(d=>d.first<=old.index);
      if (prev) {
        const doc=find.docs.find(d=>d.key===prev.key && d.task===prev.task);
        const offset=prev.ranges[(old.index-prev.first)*2];
        const i=doc?.ranges.findIndex((at,i)=>i%2===0 && at===offset);
        if(i>=0)find.index=doc.first+i/2;
      }
      s.find=find;
    } else if(!step) return;
    if(s.find.total)s.find.index=(s.find.index+step+s.find.total)%s.find.total;
    drawContextFind(s.find);
  };
  const closeContextQuery = () => {
    if(inspection)delete inspection.find;
    $("context-query-row").hidden=true; $("context-query").value="";
    $("context-find-count").textContent="0/0";
    $("context-find-prev").disabled=$("context-find-next").disabled=true;
    $("context-find-result").hidden=true;
    $("context-find-path").replaceChildren(); $("context-find-passage").replaceChildren();
  };
  const openContextQuery = mode => {
    const input=$("context-query"), finding=mode==="f";
    if($("context-query-row").hidden || input.dataset.mode!==mode)closeContextQuery();
    input.dataset.mode=mode; $("context-query-row").hidden=false;
    $("context-query-label").textContent=finding ? "⌕ Find:" : "Jump to line";
    $("context-find-nav").hidden=!finding;
    if(finding)refreshContextFind(inspection);
    input.focus(); input.select();
  };
  $("context-query").oninput=()=>{if(inspection?.find)refreshContextFind(inspection);};
  for(const [id,step] of [["context-find-prev",-1],["context-find-next",1]]) $(id).onclick=()=>{
    if(!inspection?.find)return;
    refreshContextFind(inspection,false,step);
  };
  // Capture before a writable paper handles its own editing keys. Do not
  // intercept Ctrl+F outside this dialog, including in stacked category forms.
  $("context-dialog").addEventListener("keydown",e=>{
    if(e.defaultPrevented || e.isComposing || e.metaKey || e.altKey || !inspection || !$("context-dialog").open)return;
    const open=e.ctrlKey && !e.shiftKey && e.key.toLowerCase()==="f";
    const close=!e.ctrlKey && e.key==="Escape" && inspection.find;
    if(!open && !close)return;
    if(!validateContextOwner(inspection))return;
    e.preventDefault(); e.stopPropagation();
    if(open)openContextQuery("f"); else {closeContextQuery(); $("context-paper").focus();}
  },true);
  $("context-copy").onclick=()=>copyContext(1);
  $("context-copy-formatted").onclick=()=>copyContext(0);
  $("context-dialog").addEventListener("keydown",e=>{
    if(e.defaultPrevented || e.isComposing || e.ctrlKey || e.metaKey || e.altKey || !inspection || !validateContextOwner(inspection))return;
    if(e.key==="F8" && e.target!==$("context-query") && inspection.tab!==2){e.preventDefault();if(!e.repeat)$("context-wrap").click();return;}
    const paper=$("context-paper"), query=$("context-query");
    if(inspection.find && e.key==="Enter" && $("context-find-nav").contains(e.target)){
      e.preventDefault(); refreshContextFind(inspection,false,e.shiftKey || e.target===$("context-find-prev") ? -1 : 1);return;
    }
    if(e.target===query){
      if(e.key!=="Enter" && e.key!=="Escape")return;
      e.preventDefault();
      if(e.key==="Enter" && inspection.find){refreshContextFind(inspection,false,e.shiftKey?-1:1);return;}
      const number=e.key==="Enter" ? locateContextLine(query.value) : null;
      closeContextQuery();paper.focus();
      if(e.key==="Enter")$("context-notice").textContent=number==null ? "No matching line" : `Line ${number}`;
      return;
    }
    if(e.key.toLowerCase()==="g"){e.preventDefault();openContextQuery("g");return;}
    if(e.key==="Escape"){e.preventDefault();if($("context-dialog").classList.contains("context-expanded"))contextExpanded(false);else $("context-close").click();}
    else if(e.key.toLowerCase()==="c"||e.key.toLowerCase()==="v"){e.preventDefault();$(e.key.toLowerCase()==="c"?"context-copy":"context-copy-formatted").click();}
    else if(e.shiftKey&&e.key==="Enter"){e.preventDefault();contextExpanded(true);}
  });
  $("roster-details-toggle").addEventListener("click",openContext);
  $("roster-dialog").addEventListener("keydown", (event) => {
    if (event.defaultPrevented || event.isComposing || S.busy) return;
    const editing = !$("roster-form").hidden;
    if (editing && (event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
      event.preventDefault(); $("roster-form").requestSubmit(); return;
    }
    if (editing && !$("roster-dialog").classList.contains("rename-only") && event.altKey && ["ArrowLeft", "ArrowRight"].includes(event.key)) {
      event.preventDefault(); cycleRosterColor(event.key === "ArrowLeft" ? -1 : 1); return;
    }
    if (event.ctrlKey || event.metaKey || event.altKey || event.target.closest("input, textarea, select")) return;
    if (editing) return;
    if (event.key.toLowerCase() === "c") {
      event.preventDefault();
      if (!event.repeat) $("roster-details-toggle").click();
      return;
    }
    if (event.key === " " && event.target.closest("button, summary")) return;
    const actions = { n: "roster-new", e: "roster-edit-selected", d: "roster-delete-selected", delete: "roster-delete-selected", " ": "roster-pause-selected" };
    const action = actions[event.key.toLowerCase()];
    if (action) {
      event.preventDefault();
      if (action === "roster-delete-selected" && (event.repeat || event.key === "Delete" && event.shiftKey)) return;
      $(action).click();
    }
  });
  for (const [prefix,cycle] of [["roster-color",cycleRosterColor],["context-public-color",direction=>cycleColor("context-public-color",direction)]]) {
    const field=$(prefix), picker=$(`${prefix}-picker`), prev=$(`${prefix}-prev`), next=$(`${prefix}-next`);
    bindMenuSelector(prev.parentElement,prev,prev.nextElementSibling,next);
    prev.onclick=()=>cycle(-1); next.onclick=()=>cycle(1);
    picker.oninput=()=>{field.value=picker.value;};
    field.oninput=()=>{if (/^#[0-9a-f]{6}$/i.test(field.value)) picker.value=field.value;};
  }
  $("roster-form").addEventListener("submit", attempt(saveRoster, "roster-message"));
  $("roster-selection").addEventListener("change", attempt(() => { const value = $("roster-selection").value; if (value) chooseAgentOwner(value.startsWith("native:") ? value : `managed:${value}`, true); else editRoster(); }, "roster-message"));
  $("roster-delete").addEventListener("click", attempt(deleteRoster, "roster-message"));
  $("roster-playback").addEventListener("click", attempt(controlRosterPlayback, "roster-message"));
  $("roster-refresh").addEventListener("click", attempt(async () => {
    const projectId = S.selectedProjectId, epoch = S.projectEpoch;
    const [refreshed, hierarchyRead] = await Promise.all([refresh(true), refreshRosterHierarchy().catch(() => false)]);
    if (projectId !== S.selectedProjectId || epoch !== S.projectEpoch) return;
    if (refreshed && hierarchyRead && S.rosterDraft?.native) {
      S.rosterDraft.nativeReadback = false;
      retainEditor("roster"); rosterOptions(); rosterControls();
    }
    const draft = agentLimitDraft();
    if (draft && refreshed) { draft.message = "Agent limit refreshed. Review your draft before saving."; draft.error = false; agentLimitControls(); }
    message(refreshed && hierarchyRead ? "Workspace and roster refreshed. Your draft is unchanged. Reselect the native agent to accept its updated identity checks." : "Refresh failed. Your previous roster and draft are still available. Native agents can’t be changed until the workspace roster refreshes successfully. Check the workspace status for details.", !refreshed || !hierarchyRead, "roster-message");
  }, "roster-message"));
  $("roster-discovery-refresh").addEventListener("click", discover);
  $("task-managed-agent").addEventListener("change", taskAssignmentControls);
  for (const id of ["task-kind", "loop-pattern"]) $(id).addEventListener("change", taskFields);
  $("standard-plan-mode").addEventListener("change", () => {
    if ($("standard-plan-mode").value === "subagents" && !$("subagent-definition-rows").children.length) subagentDefinitionRow();
    taskFields();
  });
  $("subagent-add").addEventListener("click", () => { if (!$("subagent-add").disabled) subagentDefinitionRow().focus(); });
  $("task-tab").addEventListener("change", () => hierarchyOptions($("task-tab").value, ""));
  $("todo-phase-add").addEventListener("click", () => { if ($("todo-phase-add").disabled) return; const title = todoDefinitionPhase(); todoDefinitionCounts(); title.focus(); });
  for (const id of ["discovery-refresh", "connection-discovery-refresh"]) $(id).addEventListener("click", discover);
  for (const kind of ["agentic_loop", "prompt_user_to_complete_task", "ask_user"]) {
    const select = el("select"); select.id = "preference-" + kind;
    for (const [value, label] of ["Default", "Disabled", "Rare", "Sometimes", "Often", "Strongly Favor"].entries()) select.add(new Option(`${label} (${value + 1}/6)`, String(value)));
    field($("task-preferences"), kinds[kind], select); menuSelector(select);
    const help = el("p", "Default lets the Orchestrator decide.", "muted");
    select.closest("label").after(help);
    select.addEventListener("change", () => {
      help.textContent = ["Let the Orchestrator decide.", "Never generate this task type.", "Use only when essential.", "Use when helpful.", "Prefer when appropriate.", "Strongly favor when appropriate."][Number(select.value)];
    });
  }
  const planningUsageHelp = $("orchestrate-fields").querySelector(":scope > p");
  planningUsageHelp.textContent = "Default lets the Orchestrator decide; preferences do not limit task counts.";
  $("usage-policy").closest("label").after(planningUsageHelp);
  $("task-title").addEventListener("input", taskMenuLabels);
  $("task-description").addEventListener("input", taskMenuLabels);
  $("human-form").addEventListener("submit", attempt(() => submitHuman($("human-response").value)));
  $("decision-select").addEventListener("change", () => { bindDecision(S.decisions.find((decision) => decision.id === $("decision-select").value)); $("decision-evidence").value = ""; renderDecisions(); controls(); });
  $("decision-choice").addEventListener("change", () => {
    const question = currentDecisionQuestion();
    if (question) interventions.drafts.set(question.id, { ...interventions.drafts.get(question.id), choice: $("decision-choice").value });
    renderDecisions(); controls();
  }); $("decision-evidence").addEventListener("input", controls);
  $("decision-form").addEventListener("submit", attempt(() => submitDecision($("decision-choice").value)));
  $("decisions").addEventListener("click", attempt(() => currentGoalsReview() && !interventions.pending.length ? openGoalsReview() : openInterventions()));
  $("intervention-workspace-goals").addEventListener("click", attempt(openGoalsReview, "intervention-message"));
  $("intervention-selector").addEventListener("click", attempt((event) => {
    const button = event.target.closest("button[data-intervention-key]");
    if (button) return openInterventions(button.dataset.interventionKey);
  }, "intervention-message"));
  $("intervention-dialog").addEventListener("focusin", (event) => {
    if (event.target.matches(interventionOptionSelector)) revealInterventionOption(event.target);
  });
  $("intervention-dialog").addEventListener("keydown", (event) => {
    if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.isComposing) return;
    if (event.key === "Enter" && event.target.matches("input") && interventionEditable(event.target)) event.preventDefault();
  });
  $("intervention-dialog").addEventListener("wheel", (event) => {
    if (event.defaultPrevented || event.ctrlKey || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY) || interventionEditable(event.target)) return;
    // Keep source/preview and recovery scrolling independent of answers.
    if (event.target.closest("pre, #intervention-info, .intervention-details, .intervention-content-heading")) return;
    if (navigateInterventionOptions(event.target, Math.sign(event.deltaY))) event.preventDefault();
  }, { passive: false });
  $("intervention-response").addEventListener("input", () => { saveInterventionDraft(); interventionControls(); });
  $("intervention-response").addEventListener("input", interventionNoteLabel);
  bindFooterTabs(document.querySelector("#inspector .inspector-tabs"),(tab,focus)=>selectInspectorTab(tab.dataset.inspectorTab,focus));
  $("open-todos").addEventListener("click", () => { selectInspectorTab("todos", true); $("inspector").scrollIntoView({ block: "start" }); });
  $("selected-todo-open").addEventListener("click", () => { const item = selected(), projection = taskTodoProjection(item); if (projection) inspectTaskTodo(item, projection); });
  $("todo-refresh").addEventListener("click", () => { void refreshTodos(true); });
  $("todo-source").addEventListener("change", todoAttempt("binding", () => {
    const state = todoState(); if (!state) return;
    state.sourceId = $("todo-source").value;
    if (state.sourceId && !state.bindingDrafts.has(state.sourceId)) {
      state.bindingDrafts.set(state.sourceId, { capability: "observe", guards: null, bindingId: null, pending: null, terminal: false, message: "", error: false });
      reviewTodoBinding(state);
    }
  }));
  $("todo-capability").addEventListener("change", todoAttempt("binding", () => {
    const draft = todoBindingDraft(todoState()); if (!draft || todoUnresolved(draft)) return;
    draft.capability = $("todo-capability").value;
  }));
  $("todo-bind-review").addEventListener("click", todoAttempt("binding", () => reviewTodoBinding(todoState())));
  $("todo-bind-form").addEventListener("submit", todoAttempt("binding", () => submitTodoBinding()));
  $("todo-unbind").addEventListener("click", todoAttempt("binding", () => submitTodoBinding(true)));
  $("todo-bind-replay").addEventListener("click", todoAttempt("binding", () => {
    const state = todoState(), draft = todoBindingDraft(state);
    if (todoUnresolved(draft)) return performTodoRequest(state, draft, draft.pending, "binding");
  }));
  $("todo-list-scope").addEventListener("change", () => { const state = todoState(); if (state) { state.scope = $("todo-list-scope").value; renderTodos(); } });
  $("todo-list").addEventListener("change", () => {
    const state = todoState(); if (!state) return;
    selectTodoList(state, $("todo-list").value);
    renderTodos(); void refreshTodos(true);
  });
  $("todo-operation").addEventListener("input", () => { const draft = todoListDraft(todoState()); if (draft) draft.text = $("todo-operation").value; todoControls(); });
  $("todo-operation-review").addEventListener("click", todoAttempt("transition", () => reviewTodoList(todoState())));
  $("todo-operation-form").addEventListener("submit", todoAttempt("transition", submitTodoOperation));
  $("todo-operation-replay").addEventListener("click", todoAttempt("transition", () => {
    const state = todoState(), draft = todoListDraft(state);
    if (todoUnresolved(draft)) return performTodoRequest(state, draft, draft.pending, "transition");
  }));
  $("todo-history-refresh").addEventListener("click", () => { void readTodoHistory(); });
  $("todo-history-more").addEventListener("click", () => { void readTodoHistory(true); });
  $("todo-operation-help").textContent = [
    'For task and phase, use the full native label, not a position or Trackr UUID. You can’t edit an item if its label matches more than one item.',
    '{"op":"init","list":[{"phase":"Verify","items":["Run smoke"]}]}',
    '{"op":"init","phase":"Verify","items":["Run smoke"]}',
    '{"op":"append","phase":"Verify","items":["Inspect receipt"]}',
    '{"op":"start","task":"Run smoke"}',
    '{"op":"done","task":"Run smoke"}',
    '{"op":"drop","task":"Run smoke"}',
    '{"op":"block","task":"Run smoke","reason":"Awaiting prerequisite"}',
    '{"op":"unblock","task":"Run smoke"}',
    '{"op":"rm","task":"Run smoke"}',
    'init replaces the native list. All strings are sent exactly as authored; JSON drafts are not trimmed or converted.',
  ].join("\n");
  $("inspector-edit").addEventListener("click", () => $("edit-task").click());
  $("inspector-connect").addEventListener("click", () => $("connect").click());
  $("activity-filter").addEventListener("change", renderTaskActivity);
  $("human-response").addEventListener("input", () => {
    const binding = currentHuman();
    if (binding) interventions.drafts.set(binding.questionId, { ...interventions.drafts.get(binding.questionId), response: $("human-response").value });
  });
  $("intervention-choice").addEventListener("change", () => {
    saveInterventionDraft();
    if (S.decisionDraft?.questionId === interventions.selected?.key) $("decision-choice").value = interventionChoice();
    renderInterventions(); renderDecisions(); controls();
  });
  $("intervention-refresh").addEventListener("click", () => { void refreshQuestions(true); });
  $("intervention-inspect").addEventListener("click", attempt(async () => {
    saveInterventionDraft();
    const selectedEntry = liveIntervention();
    if (!selectedEntry?.projectId || selectedEntry.kind === "omp") throw new Error("This question has no inspectable Trackr source.");
    const id = selectedEntry.key, draft = interventions.drafts.get(id) || {};
    closeDialog("intervention-dialog");
    if (selectedEntry.projectId !== S.selectedProjectId) await selectProject(selectedEntry.projectId);
    if (selectedEntry.projectId !== S.selectedProjectId) throw new Error("The source project could not be opened.");
    const question = pendingQuestion(id);
    if (!question) throw new Error("This question changed while opening its source. Nothing was sent.");
    const entry = questionEntry(question), source = question.source;
    let target;
    if (entry.kind === "routing") {
      if (!entry.decision) throw new Error("The source decision is not in the current project snapshot. Refresh before inspecting.");
      S.selected = refKey(entry.decision.source); bindDecision(entry.decision, draft.choice || "");
      target = $("decision-form");
    } else {
      S.selected = refKey({ kind: "task", task_id: source.task_id });
      S.humanDraft = { questionId: id, taskId: source.task_id, attemptId: source.attempt_id, projectId: question.project_id, projectEpoch: S.projectEpoch };
      $("human-response").value = draft.response ?? ""; target = $("human-form");
    }
    if (S.selected.startsWith("task:")) revealTaskResult(S.selected.slice(5));
    render();
    for (let parent = target.parentElement; parent; parent = parent.parentElement) if (parent.tagName === "DETAILS") parent.open = true;
    target.scrollIntoView({ block: "center" }); target.querySelector("select, textarea, button")?.focus({ preventScroll: true });
  }));
  $("intervention-form").addEventListener("submit", attempt(async () => {
    saveInterventionDraft();
    const entry = liveIntervention();
    if (!entry) throw new Error("This request is unavailable. Refresh shared questions. Nothing was sent.");
    let answer;
    if (entry.kind === "routing") {
      const choice = interventionChoice();
      if (!entry.question.choices.some((item) => item.id === choice)) throw new Error("Choose one of the options for this decision.");
      answer = { kind: "routing", choice };
    } else if (entry.kind === "prompt_user_to_complete_task") answer = { kind: "prompt_user_to_complete_task", outcome: "finished", response: $("intervention-response").value || null };
    else {
      const results = readAskResults(entry);
      if (!askResultsReady(entry, results)) throw new Error("Each required question needs a selection or your own text before sending. A note alone is not an answer.");
      answer = { kind: "submit", results };
    }
    await submitQuestion(entry.key, answer, "intervention-message");
  }, "intervention-message"));
  $("intervention-later").addEventListener("click", attempt(async () => {
    const entry = liveIntervention();
    if (entry?.question.source.kind === "recovery") { closeDialog("intervention-dialog"); return; }
    if (!["prompt_user_to_complete_task", "omp"].includes(interventions.selected?.kind)) { closeDialog("intervention-dialog"); return; }
    if (!entry) throw new Error("This request is unavailable. Refresh shared questions. Nothing was changed.");
    if (S.busy || interventions.opening) return;
    saveInterventionDraft();
    const projectId = entry.projectId || S.selectedProjectId, projectEpoch = S.projectEpoch;
    S.busy = true; S.reading = false; ++S.readEpoch; controls();
    try {
      const queue = await send("/api/queue", "POST", { playing: false }, projectId);
      if (queue?.playing !== false) throw new Error("The queue pause was not confirmed. Your draft is retained.");
      if (projectId === S.selectedProjectId && projectEpoch === S.projectEpoch) S.queue = queue;
      const snapshot = interventions.snapshots.get(projectId);
      if (snapshot) snapshot.queue = queue;
    } finally { S.busy = false; controls(); }
    if (interventions.selected?.key === entry.key) closeDialog("intervention-dialog");
    render();
  }, "intervention-message"));
  for (const action of ["retry", "cancel"]) $("decision-" + action).addEventListener("click", attempt(async () => {
    const d = currentDecision(); if (!d) throw new Error("Select a decision receipt.");
    const evidence = $("decision-evidence").value.trim(); if (action === "retry" && !evidence) throw new Error("Check what the previous attempt changed and resolve any side effects before retrying.");
    if (action === "cancel" && !confirm("Cancel this decision without choosing normal continuation or following a route? The queue will stay paused. Press Play separately to continue the ordinary queue. You can’t retry the cancellation.")) return;
    await mutate(`/api/connection-decisions/${d.id}/control`, "POST", { action, evidence: evidence || null }, (result) => upsert(S.decisions, result)); await refresh();
  }));
  const editorKindButtons = (container, choices, attribute, activate) => {
    container.replaceChildren();
    for (const [value, label] of choices) {
      const button = el("button"); button.append(el("span", label, "control-label")); button.type = "button"; button.setAttribute(attribute, value); button.setAttribute("aria-pressed", "false");
      button.addEventListener("click", () => { if (!button.disabled) activate(value); });
      container.append(button);
    }
    container.addEventListener("keydown", (event) => {
      if (!["Home", "End"].includes(event.key)) return;
      const buttons = [...container.children].filter(button => !button.disabled);
      const next = event.key === "Home" ? 0 : buttons.length - 1;
      event.preventDefault(); if (!buttons[next]?.disabled) buttons[next].focus();
    });
  };
  const taskKinds = el("div", undefined, "kind-tabs"); taskKinds.id = "task-kinds"; taskKinds.setAttribute("role", "group"); taskKinds.setAttribute("aria-label", "Task kind"); $("task-kind").closest("label").after(taskKinds);
  const taskModeLabel = el("p", "Task Mode:", "menu-label-row"); taskModeLabel.id = "task-mode-label"; taskKinds.before(taskModeLabel); taskKinds.setAttribute("aria-labelledby", taskModeLabel.id);
  editorKindButtons(taskKinds, [...$("task-kind").options].map((option) => [option.value, option.textContent]), "data-task-kind", (value) => { $("task-kind").value = value; taskFields(); });
  const taskModeHelp = el("p", "", "muted"); taskModeHelp.id = "task-mode-help"; taskKinds.after(taskModeHelp);
  editorKindButtons($("connection-kinds"), [...$("connection-kinds").children].map((button) => [button.dataset.connectionKind, button.textContent]), "data-connection-kind", switchConnectionKind);
  editorKindButtons($("connection-combination"), [["and", "AND"], ["or", "OR"]], "data-connection-combination", (value) => {
    const draft = S.connectionDraft;
    if (!draft || S.busy || S.uncertain || draft.generation?.status === "running" || draft.combination === value) return;
    draft.combination = value; invalidateGeneration();
  });
  for (const eventName of ["input", "change"]) $("connection-form").addEventListener(eventName, (event) => {
    if (event.target.id === "generation-select") return;
    if (event.target.dataset.conditionField === "language") updateDefaultFile(event.target.closest("[data-condition-kind]").dataset.conditionKind);
    invalidateGeneration();
  });
  $("connection-add-option").addEventListener("click", () => { connectionOption({ id: crypto.randomUUID(), target: null }); invalidateGeneration(); });
  $("connection-form").addEventListener("submit", attempt(saveConnection, "connection-message"));
  $("generation-refresh").addEventListener("click", pollGeneration);
  $("generation-cancel").addEventListener("click", attempt(async () => { clearTimeout(S.generationTimer); const d = S.connectionDraft, id = d?.generation?.id; if (id) { d.saveIntent = ""; ++d.pollEpoch; await mutate(`/api/connection-generations/${id}/cancel`, "POST", {}, acceptGeneration, "connection-message"); } }, "connection-message"));
  $("connection-delete").addEventListener("click", attempt(async () => { const id = S.connectionDraft?.id; if (!id || !confirm("Disable future routing for this source? Receipts remain in history.")) return; await mutate(`/api/connections/${id}`, "DELETE", undefined, () => { S.connections = S.connections.filter((c) => c.id !== id); S.selectedEdge = ""; discardEditor("connection"); $("connection-dialog").close(); }, "connection-message"); await refresh(); }, "connection-message"));
  const generationSelect = el("select"); generationSelect.id = "generation-select";
  field($("connection-generation-controls"), "Recover a generation after an unconfirmed response", generationSelect);
  generationSelect.addEventListener("change", attempt(async () => {
    const d = S.connectionDraft, generation = S.generations.find((item) => item.id === generationSelect.value);
    if (!generation || canonical(authoredConfiguration(generation.configuration)) !== (d.generationKey || d.generationInputKey)) throw new Error("Select the receipt that matches the requested configuration.");
    d.saveIntent = ""; acceptGeneration(generation); await pollGeneration();
  }, "connection-message"));
  const reconcile = el("button", "Refresh persisted state"); reconcile.id = "connection-reconcile"; reconcile.type = "button";
  reconcile.addEventListener("click", async () => { const d = S.connectionDraft; if (d) d.saveIntent = ""; await refresh(true); if (S.connectionDraft === d && d && !d.defaultsReady) await loadConnectionDefaults(d); }); $("connection-generation-controls").append(reconcile);
  render();
  void refreshQuestions();
  void refreshScreenshots();
  document.addEventListener("visibilitychange", () => { if (!document.hidden) void refreshQuestions(); });
  for (const input of document.querySelectorAll("label input, label textarea, label select")) {
    if (["task-title", "task-description", "task-model", "task-tab", "task-agent", "usage-policy"].includes(input.id) || input.dataset.conditionField === "description") continue;
    prepareMenuFieldLabel(input);
  }
  prepareMultilineTree(document.body);
  multilineObserver.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ["readonly", "disabled", "hidden", "inert", "open", "data-kind", "data-ask-entry", "data-ask-question", "data-ask-mode"] });
  const footerActions = [
    ["project-tab", "Projects", "F2"], ["edit-task", "Edit", "E"], ["agent-filter-next", "Next agent", "B"], ["graph-direction", "Rotate", "G"],
  ];
  for (const [id, label, key] of footerActions) {
    const button = document.querySelector(`[data-main-action="${id}"]`), source = $(id);
    setMenuHint(button, [["key", key], ["text", ` ${label}`]]);
    button.setAttribute("aria-keyshortcuts", key);
    button.addEventListener("click", () => { if (!button.disabled) source.click(); });
    const sync = () => { button.disabled = source.disabled || Boolean(source.closest("[hidden]")); };
    new MutationObserver(sync).observe(source.closest("#agent-filter-control") || source, { attributes: true, subtree: true, attributeFilter: ["disabled", "hidden"] }); sync();
  }
  for (const [id, label, key] of [
    ["screenshot-take", "Screenshot", "Alt+Shift+Z"],
    ["screenshot-prompt", "Prompt with screenshots", "Alt+Shift+X"],
    ["screenshot-clear", "Clear screenshots", "Alt+Shift+C"],
  ]) setMenuHint(id, [["key", key], ["text", ` ${label}`]]);
  setMenuHint("main-keyboard-help", [
    ["key", "F2"], ["text", " Projects · "], ["key", "E"], ["text", " Edit selected task/connection · "],
    ["key", "B"], ["text", "/"], ["key", "Shift+B"], ["text", " Next/previous agent · "],
    ["key", "Shift+U"], ["text", " Clean-up: delete all Done tasks in the active project, across owners. Herdr history is unchanged. · "],
    ["key", "G"], ["text", " Rotate ordinary task graph · "], ["key", "Alt+↑/↓"], ["text", " Resize inspector · "],
    ["key", "↑↓←→"], ["text", " Focus nearest control · "], ["key", "Shift+←/→"], ["text", " Adjust selector · "],
    ["key", "Enter"], ["text", " Activate focused control / edit text · "], ["key", "Esc"], ["text", " Cancel connection selection · "],
    ["key", "Ctrl+E"], ["text", " Expand/retract the focused multiline editor · "],
    ["key", "Alt+↑/↓"], ["text", " Resize multiline field · "],
    ["key", "Ctrl/Cmd+S"], ["text", " Save task/connection/agent editor · "],
    ["key", "Alt+Shift+Z"], ["text", " Take screenshot · "], ["key", "Alt+Shift+X"], ["text", " Prompt selected agent with screenshots · "],
    ["key", "Alt+Shift+C"], ["text", " Clear screenshots. Text editing keeps its normal caret, selection and Enter/newline behavior."],
  ]);
  $("inspector-resize").addEventListener("pointerdown", beginInspectorResize);
  document.addEventListener("pointermove", moveInspectorResize, { passive: false });
  document.addEventListener("pointerup", finishInspectorResize);
  document.addEventListener("pointercancel", finishInspectorResize);
  $("inspector-resize").addEventListener("lostpointercapture", finishInspectorResize);
  $("inspector-resize").addEventListener("click", (event) => { event.preventDefault(); event.stopPropagation(); });
  document.addEventListener("keydown", resizeInspectorKey, true);
  document.addEventListener("keydown", (event) => {
    if (!S.inspectorResize) return;
    if (event.key === "Escape") finishInspectorResize();
    event.preventDefault(); event.stopImmediatePropagation();
  }, true);
  window.addEventListener("resize", () => { finishInspectorResize(); layoutInspector(); });
  window.visualViewport?.addEventListener("resize", () => { finishInspectorResize(); layoutInspector(); });
  window.addEventListener("blur", () => finishInspectorResize());
  document.addEventListener("visibilitychange", () => { if (document.hidden) finishInspectorResize(); });
  const inspectorLayoutObserver = new ResizeObserver(() => {
    if (S.inspectorResize && inspectorResizeBlocked()) finishInspectorResize();
    layoutInspector();
  });
  for (const node of document.querySelectorAll("header, .project-tab-row, #project-authority, #project-source-message, .workspace-toolbar, #usage-status, #message, .board-panel > :not(.graph-viewport), .inspector-tabs, .inspector-heading, #main-footer")) inspectorLayoutObserver.observe(node);
  new MutationObserver(() => { if (S.inspectorResize && inspectorResizeBlocked()) finishInspectorResize(); }).observe(document.body, { attributes: true, subtree: true, attributeFilter: ["open"] });
  layoutInspector();
  prepareControlText(document.body);
  controlTextObserver.observe(document.body, { childList: true, characterData: true, subtree: true });
  headerInkStyleObserver.observe(document.body, { attributes: true, subtree: true, attributeFilter: ["class", "hidden", "open"] });
  document.fonts.ready.then(scheduleHeaderInk);
  scheduleHeaderInk();
  window.addEventListener("pagehide", () => {
    projectChanges.stopped = true; interruptProjectChanges(); projectSelection.controller?.abort(); projectSelection.pending = null;
  });
  window.addEventListener("pageshow", () => {
    if (projectChanges.stopped) { projectChanges.stopped = false; void watchProjectChanges(); }
  });
  void watchProjectChanges();
  setInterval(() => {
    if (!document.hidden) { renderUsage(); renderBoard(); renderSelectedTodo(); void refreshQuestions(); }
    if (!document.hidden && !S.busy) void refreshGoalsReview();
    if (!document.hidden && S.selectedProjectId && !isProvisionalProject(S.selectedProjectId)) void refreshRosterHierarchy().catch(() => {});
    if (!document.hidden && !$("inspector-todos").hidden) {
      renderTodos();
      if ($("auto-refresh").checked && !S.busy) void refreshTodos();
    }
    if ($("auto-refresh").checked && !document.hidden && !S.busy && !S.uncertain && !S.pick && !S.drag) {
      refresh();
      void refreshProjectActivity(S.projects, S.projectEpoch);
    }
  }, 4000);
})();
