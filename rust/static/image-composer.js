/*
 * Browser adaptation of Oh My Pi's prompt/composer-attachments.ts,
 * prompt/attachment-chips.ts, prompt/custom-editor.ts and components/editor.ts.
 * MIT License
 * Copyright (c) 2025 Mario Zechner
 * Copyright (c) 2025-2026 Can Bölük
 * Copyright (c) 2026 Stencil Labs, Inc.
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the "Software"), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */
(() => {
  "use strict";
  const ICON = "🖼", PALETTE = ["#ffb366", "#7dcfff", "#bd93f9", "#69dc9e", "#ff8dbc", "#f0df78"];
  const label = (n) => `${ICON} #${n}`;
  const byteLength = (image) => image.data.length / 4 * 3 - (image.data.endsWith("==") ? 2 : image.data.endsWith("=") ? 1 : 0);
  const mime = (b) => {
    const starts = (bytes, offset = 0) => bytes.every((value, n) => b[offset + n] === value);
    return starts([137, 80, 78, 71, 13, 10, 26, 10]) ? "image/png" : starts([255, 216, 255]) ? "image/jpeg"
      : starts([71, 73, 70, 56, 55, 97]) || starts([71, 73, 70, 56, 57, 97]) ? "image/gif"
      : starts([82, 73, 70, 70]) && starts([87, 69, 66, 80], 8) ? "image/webp" : null;
  };
  // Read only addressed header bytes; skip metadata/payloads without pixel decoding.
  const dimensions = (image) => {
    if (typeof image?.data !== "string" || image.data.length % 4) return null;
    const data = image.data, length = byteLength(image);
    if (!Number.isInteger(length) || length < 12 || length > 10 * 1024 * 1024) return null;
    const value = (c) => c >= 65 && c <= 90 ? c - 65 : c >= 97 && c <= 122 ? c - 71 : c >= 48 && c <= 57 ? c + 4 : c === 43 ? 62 : c === 47 ? 63 : NaN;
    const byte = (i) => {
      if (i < 0 || i >= length) return NaN;
      const part = i % 3, offset = Math.floor(i / 3) * 4 + part, a = value(data.charCodeAt(offset)), b = value(data.charCodeAt(offset + 1));
      if (!Number.isInteger(a) || !Number.isInteger(b)) return NaN;
      return part === 0 ? a << 2 | b >> 4 : part === 1 ? (a & 15) << 4 | b >> 2 : (a & 3) << 6 | b;
    };
    const u16 = (i, le = false) => le ? byte(i) + byte(i + 1) * 256 : byte(i) * 256 + byte(i + 1);
    const u32 = (i, le = false) => le ? u16(i, true) + u16(i + 2, true) * 65536 : u16(i) * 65536 + u16(i + 2);
    const le24 = (i) => byte(i) + byte(i + 1) * 256 + byte(i + 2) * 65536;
    const valid = (width, height) => Number.isSafeInteger(width) && Number.isSafeInteger(height) && width > 0 && height > 0 ? [width, height] : null;
    const starts = (values, offset) => values.every((v, i) => byte(offset + i) === v);
    const header = new Uint8Array(12);
    for (let i = 0; i < header.length; i++) { const b = byte(i); if (!Number.isInteger(b)) return null; header[i] = b; }
    const kind = mime(header);
    if (kind === "image/png" && starts([0, 0, 0, 13, 73, 72, 68, 82], 8)) return valid(u32(16), u32(20));
    if (kind === "image/gif") return valid(u16(6, true), u16(8, true));
    if (kind === "image/jpeg") {
      let i = 2;
      while (i + 3 < length) {
        if (byte(i++) !== 255) return null;
        while (byte(i) === 255) i++;
        const marker = byte(i++);
        if (!Number.isInteger(marker) || marker === 0 || marker === 217 || marker === 218) return null;
        if (marker === 1 || (marker >= 208 && marker <= 216)) continue;
        const size = u16(i);
        if (!Number.isInteger(size) || size < 2 || i + size > length) return null;
        if ([192, 193, 194, 195, 197, 198, 199, 201, 202, 203, 205, 206, 207].includes(marker)) return size >= 8 ? valid(u16(i + 5), u16(i + 3)) : null;
        i += size;
      }
    }
    if (kind === "image/webp") {
      const end = Math.min(length, u32(4, true) + 8);
      for (let i = 12; i + 8 <= end;) {
        const size = u32(i + 4, true), p = i + 8;
        if (!Number.isInteger(size) || p + size > end) return null;
        if (starts([86, 80, 56, 88], i) && size >= 10) return valid(le24(p + 4) + 1, le24(p + 7) + 1);
        if (starts([86, 80, 56, 32], i) && size >= 10 && !(byte(p) & 1) && starts([157, 1, 42], p + 3)) return valid(u16(p + 6, true) & 16383, u16(p + 8, true) & 16383);
        if (starts([86, 80, 56, 76], i) && size >= 5 && byte(p) === 47 && !(byte(p + 4) >> 5)) return valid((byte(p + 1) | (byte(p + 2) & 63) << 8) + 1, ((byte(p + 2) >> 6) | byte(p + 3) << 2 | (byte(p + 4) & 15) << 10) + 1);
        i = p + size + (size & 1);
      }
    }
    return null;
  };
  const ANCHOR = /^(?:\/|~\/|file:\/\/|[A-Za-z]:[\\/]|\\\\)/i;
  const IMAGE_PATH = /\.(?:png|jpe?g|gif|webp|bmp|tiff?|avif|heic|svg)$/i;
  const imagePath = (s) => { try { return IMAGE_PATH.test(/^file:\/\//i.test(s) ? decodeURIComponent(new URL(s).pathname) : s); } catch { return IMAGE_PATH.test(s); } };
  // OMP's every-segment-is-an-explicit-path rule keeps prose containing paths text.
  // Shell quoting belongs to the paste; only normalized file locations reach Rust.
  const pathsFromText = (text) => {
    const trimmed = text.trim(); if (!trimmed) return null;
    let part = "", quote = "", escaped = false; const normalized = [], chars = trimmed[Symbol.iterator]();
    for (const char of chars) {
      if (escaped) { part += char; escaped = false; continue; }
      if (quote === "'") { if (char === "'") quote = ""; else part += char; continue; }
      if (quote === '"') {
        if (char === '"') quote = "";
        else if (char === "\\") { const next = chars.next(); if (next.done) escaped = true; else part += next.value; }
        else part += char;
        continue;
      }
      if (char === "'" || char === '"') { quote = char; continue; }
      if (char === "\\") { escaped = true; continue; }
      if (/\s/.test(char)) { if (part) { normalized.push(part); part = ""; } } else part += char;
    }
    if (part) normalized.push(part);
    if (!quote && !escaped && normalized.length && normalized.every((p) => ANCHOR.test(p) && imagePath(p))) return normalized;
    const whole = trimmed;
    if ((quote || escaped) && ANCHOR.test(whole.replace(/^['"]/, "")) && imagePath(whole.replace(/['"\\]+$/, ""))) throw new Error("Check for an unclosed quote or a trailing escape in the image path. Nothing was inserted.");
    if (/^https?:\/\/\S+$/i.test(trimmed) && imagePath(trimmed)) throw new Error("Trackr can’t import images from web links. Drop or paste an image file or a path on the server.");
    if ((!quote && !escaped && normalized.length && normalized.every((p) => !/\s/.test(p) && imagePath(p) && !ANCHOR.test(p)))
      || (/^\.\.?\//.test(whole) && imagePath(whole)) || ((trimmed[0] === "'" || trimmed[0] === '"') && imagePath(whole) && !ANCHOR.test(whole))) throw new Error("Use an absolute path or ~/ on the server instead of a relative path, or drop the image file here.");
    if (!/[\r\n]/.test(trimmed) && ANCHOR.test(whole) && imagePath(whole)) {
      if (quote || escaped) throw new Error("Check for an unclosed quote or a trailing escape in the image path. Nothing was inserted.");
      if (/(?<!\\)\s(?:\/|~\/|file:\/\/|\.\.?\/|[A-Za-z]:[\\/]|\\\\)/i.test(whole)) throw new Error("Quote or shell-escape each image path separately. Nothing was inserted.");
      return [whole];
    }
    return null;
  };
  const snapshot = (c, input) => ({ text: c.text, atoms: c.atoms.map((a) => ({ ...a })), entries: [...c.entries], nextId: c.nextId, migration: c.migration, selection: [input.selectionStart, input.selectionEnd, input.selectionDirection] });
  const selectionRange = (c, start, end) => {
    for (const a of c.atoms) {
      if (a.start < start && start < a.end) start = a.start;
      if (a.start < end && end < a.end) end = a.end;
    }
    return [start, end];
  };
  const compact = (c, input) => {
    const used = new Set(c.atoms.map((a) => a.id)); c.entries = c.entries.filter((e) => used.has(e.id));
    const numbering = new Map(c.entries.map((e, i) => [e.id, i + 1])), atoms = [], pieces = [];
    let from = 0, length = 0; const changes = [];
    for (const a of c.atoms) {
      const before = c.text.slice(from, a.start), token = label(numbering.get(a.id)); pieces.push(before, token); length += before.length;
      const n = numbering.get(a.id), expansion = a.expansion.replace(/^\[Image #[1-9]\d*/, `[Image #${n}`).replace(/ attachment:\/\/[1-9]\d*$/, ` attachment://${n}`);
      atoms.push({ start: length, end: length + token.length, id: a.id, expansion }); changes.push({ ...a, size: token.length }); length += token.length; from = a.end;
    }
    pieces.push(c.text.slice(from));
    const map = (offset) => { let delta = 0; for (const a of changes) { if (offset < a.start) break; if (offset < a.end) return a.start + delta + Math.min(offset - a.start, a.size); delta += a.size - (a.end - a.start); } return offset + delta; };
    const start = map(input.selectionStart), end = map(input.selectionEnd), direction = input.selectionDirection;
    c.text = pieces.join(""); c.atoms = atoms; if (input.value !== c.text) input.value = c.text; input.setSelectionRange(start, end, direction);
  };
  const expandedText = (c) => {
    const pieces = []; let from = 0;
    for (const a of c.atoms) { pieces.push(c.text.slice(from, a.start), a.expansion); from = a.end; }
    pieces.push(c.text.slice(from)); return pieces.join("");
  };
  const characterCount = (text) => { let count = 0; for (const _ of text) count++; return count; };
  const expandedLength = (c) => {
    let count = characterCount(c.text);
    for (const atom of c.atoms) {
      count += characterCount(atom.expansion) - characterCount(c.text.slice(atom.start, atom.end));
    }
    return count;
  };
  const create = ({ input, band, status, notice, help, getContext, importPaths, onChange, onError }) => {
    let epoch = 0, pending = null, normalizing = false, selectionBias = 0;
    const surface = document.createElement("div"), mirror = document.createElement("div"), ink = document.createElement("div");
    surface.className = "task-description-composer"; mirror.className = "task-description-mirror"; ink.className = "task-description-ink";
    mirror.setAttribute("aria-hidden", "true"); mirror.append(ink); input.before(surface); surface.append(mirror, input);
    const context = () => getContext(), state = () => context().draft?.composer;
    const syncMirrorSize = () => {
      const style = getComputedStyle(input);
      for (const key of ["font", "lineHeight", "letterSpacing", "tabSize", "paddingTop", "paddingRight", "paddingBottom", "paddingLeft", "textIndent", "wordSpacing"]) ink.style[key] = style[key];
      mirror.style.left = `${input.clientLeft}px`; mirror.style.top = `${input.clientTop}px`; mirror.style.width = `${input.clientWidth}px`; mirror.style.height = `${input.clientHeight}px`;
      ink.style.transform = `translate(${-input.scrollLeft}px, ${-input.scrollTop}px)`;
    };
    new ResizeObserver(syncMirrorSize).observe(input);
    const reason = () => {
      const x = context();
      return !x.draft || !x.open ? "Open a task description before attaching images." : x.draft.projectId !== x.projectId ? "Reopen the project this draft belongs to before adding images." : input.disabled || input.matches(":disabled") ? "You can’t edit this description right now. No images were added." : x.native ? "Observed native tasks are read-only. No images were added." : !x.supported ? "This operation does not accept image attachments. Nothing was inserted." : x.busy || x.uncertain ? "Wait for the pending change to finish or check whether it went through before adding images." : x.draft.imagesReading ? "Wait for this import to finish before adding more images." : "";
    };
    const render = () => {
      const x = context(), c = x.draft?.composer, focusedCard = band.contains(document.activeElement) ? document.activeElement.dataset.imageId : null; ink.replaceChildren(); band.replaceChildren();
      surface.classList.toggle("has-image-atoms", Boolean(c?.atoms.length));
      if (c) {
        let from = 0;
        for (const a of c.atoms) {
          ink.append(document.createTextNode(c.text.slice(from, a.start)));
          const token = document.createElement("span"), n = c.entries.findIndex((e) => e.id === a.id) + 1;
          token.className = "task-image-atom"; token.textContent = c.text.slice(a.start, a.end); token.style.setProperty("--attachment-color", PALETTE[(n - 1) % PALETTE.length]);
          token.dataset.selected = String(document.activeElement === input && input.selectionStart < a.end && input.selectionEnd > a.start); ink.append(token); from = a.end;
        }
        ink.append(document.createTextNode(c.text.slice(from) + "\n"));
        c.entries.forEach((entry, index) => {
          const card = document.createElement("button"), title = document.createElement("span"), photo = document.createElement("span"), caption = document.createElement("span");
          const dims = entry.dims ? entry.dims.join("x") : "Dimensions unavailable";
          card.type = "button"; card.className = "task-image-card"; card.style.setProperty("--attachment-color", PALETTE[index % PALETTE.length]);
          card.dataset.imageId = String(entry.id);
          card.setAttribute("aria-label", `Image #${index + 1}, ${dims}. Select the image marker, then press Delete or Backspace to remove the image.`);
          card.disabled = Boolean(reason()); card.dataset.selected = String(document.activeElement === input && c.atoms.some((a) => a.id === entry.id && input.selectionStart < a.end && input.selectionEnd > a.start));
          title.className = "task-image-card-title"; title.textContent = label(index + 1); photo.className = "task-image-card-photo"; photo.textContent = ICON; photo.setAttribute("aria-hidden", "true");
          caption.className = "task-image-card-dimensions"; caption.textContent = dims; card.append(title, photo, caption);
          card.addEventListener("pointerdown", (event) => { if (event.button === 0) event.preventDefault(); });
          card.addEventListener("click", () => { if (card.disabled || state() !== c) return; const a = c.atoms.find((atom) => atom.id === entry.id); if (a) { input.focus({ preventScroll: true }); input.setSelectionRange(a.start, a.end); render(); } }); band.append(card);
        });
      }
      const length = c ? expandedLength(c) : characterCount(input.value);
      input.dataset.imageComposerLength = String(length);
      const tooLong = Boolean(c && input.maxLength >= 0 && length > input.maxLength);
      const validation = tooLong ? `Description exceeds ${input.maxLength} characters after inline image markers expand. Shorten the description before saving.` : "";
      input.setCustomValidity(validation);
      status.textContent = x.draft?.imagesReading ? "Importing images… Wait before saving. Closing or switching away discards this import." : validation;
      notice.hidden = !c?.migration; notice.textContent = c?.migration ? "Some images had no saved position, so their markers are at the end of the description. Save to keep these positions or cancel to leave the task unchanged." : "";
      help.hidden = x.supported;
      help.textContent = x.supported ? "" : "You can’t drop or paste images or image paths here.";
      band.hidden = !c?.entries.length; const readOnly = Boolean(x.draft?.imagesReading || x.native); if (input.readOnly !== readOnly) input.readOnly = readOnly;
      if (focusedCard) [...band.children].find((card) => card.dataset.imageId === focusedCard && !card.disabled)?.focus({ preventScroll: true });
      syncMirrorSize();
    };
    const changed = () => { const x = context(), c = state(); if (c) x.draft.images = c.entries.map((e) => e.image); render(); onChange(); };
    const remember = (c, before) => { c.undo.push(before); if (c.undo.length > 100) c.undo.shift(); c.redo = []; };
    const restore = (c, saved) => {
      for (const key of ["text", "atoms", "entries", "nextId", "migration"]) c[key] = saved[key];
      input.value = c.text; input.setSelectionRange(...saved.selection); changed();
    };
    const undo = (redo) => {
      const c = state(); if (!c || input.disabled || input.readOnly) return;
      const from = redo ? c.redo : c.undo, to = redo ? c.undo : c.redo, saved = from.pop(); if (!saved) return;
      to.push(snapshot(c, input)); restore(c, saved); pending = null;
    };
    const normalizeSelection = () => {
      const c = state(); if (!c || normalizing || document.activeElement !== input) return;
      let start = input.selectionStart, end = input.selectionEnd; const direction = input.selectionDirection;
      if (start === end) { const a = c.atoms.find((atom) => atom.start < start && start < atom.end); if (a) start = end = selectionBias < 0 ? a.start : selectionBias > 0 ? a.end : start - a.start < a.end - start ? a.start : a.end; }
      else [start, end] = selectionRange(c, start, end);
      if (start !== input.selectionStart || end !== input.selectionEnd) { normalizing = true; input.setSelectionRange(start, end, direction); normalizing = false; }
      render();
    };
    input.addEventListener("beforeinput", (event) => {
      const c = state(); if (!c) return;
      if ((event.inputType === "historyUndo" || event.inputType === "historyRedo") && c.everAttached) { event.preventDefault(); undo(event.inputType === "historyRedo"); return; }
      let start = input.selectionStart, end = input.selectionEnd;
      if (start === end && event.inputType.startsWith("delete")) {
        const back = /Backward$/.test(event.inputType), a = c.atoms.find((atom) => back ? atom.start < start && start <= atom.end : atom.start <= start && start < atom.end);
        if (a) { start = a.start; end = a.end; }
      }
      [start, end] = selectionRange(c, start, end); input.setSelectionRange(start, end, input.selectionDirection); pending = { ...snapshot(c, input), inputType: event.inputType };
    });
    input.addEventListener("input", () => {
      const c = state(); if (!c) return;
      const before = pending || snapshot(c, input); pending = null; const next = input.value;
      if (next === c.text) return;
      let start = 0, oldEnd = c.text.length, newEnd = next.length;
      while (start < oldEnd && start < newEnd && c.text[start] === next[start]) start++;
      while (oldEnd > start && newEnd > start && c.text[oldEnd - 1] === next[newEnd - 1]) { oldEnd--; newEnd--; }
      const [selectionStart, selectionEnd] = before.selection, prefix = c.text.slice(0, selectionStart), suffix = c.text.slice(selectionEnd);
      if ((before.inputType?.startsWith("insert") || (before.inputType?.startsWith("delete") && selectionStart !== selectionEnd))
        && next.startsWith(prefix) && next.endsWith(suffix) && next.length >= prefix.length + suffix.length) { start = selectionStart; oldEnd = selectionEnd; newEnd = next.length - suffix.length; }
      const [from, to] = selectionRange(c, start, oldEnd), inserted = next.slice(start, newEnd), delta = inserted.length - (to - from);
      c.atoms = c.atoms.filter((a) => a.end <= from || a.start >= to).map((a) => a.start >= to ? { ...a, start: a.start + delta, end: a.end + delta } : a);
      c.text = c.text.slice(0, from) + inserted + c.text.slice(to); if (c.text !== next) { input.value = c.text; input.setSelectionRange(from + inserted.length, from + inserted.length); }
      remember(c, before); compact(c, input); changed();
    });
    input.addEventListener("keydown", (event) => {
      const c = state(); if (!c || event.isComposing || event.defaultPrevented) return;
      selectionBias = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
      if ((event.ctrlKey || event.metaKey) && !event.altKey && c.everAttached && (event.key.toLowerCase() === "z" || event.key.toLowerCase() === "y")) { event.preventDefault(); undo(event.key.toLowerCase() === "y" || event.shiftKey); return; }
      if (event.metaKey || event.altKey || !["ArrowLeft", "ArrowRight"].includes(event.key)) return;
      const left = event.key === "ArrowLeft", start = input.selectionStart, end = input.selectionEnd, direction = input.selectionDirection;
      if (!event.shiftKey && start !== end) return;
      const caret = event.shiftKey ? direction === "backward" ? start : end : left ? start : end;
      const a = c.atoms.find((atom) => left ? atom.start < caret && caret <= atom.end : atom.start <= caret && caret < atom.end);
      if (!a) return;
      event.preventDefault(); const dest = left ? a.start : a.end;
      if (event.shiftKey) { const anchor = direction === "backward" ? end : start; input.setSelectionRange(Math.min(anchor, dest), Math.max(anchor, dest), dest < anchor ? "backward" : "forward"); }
      else input.setSelectionRange(dest, dest); render();
    });
    input.addEventListener("select", normalizeSelection); input.addEventListener("keyup", () => { normalizeSelection(); selectionBias = 0; }); input.addEventListener("pointerdown", () => { selectionBias = 0; }); input.addEventListener("pointerup", normalizeSelection);
    input.addEventListener("copy", normalizeSelection); input.addEventListener("cut", normalizeSelection);
    input.addEventListener("dragstart", (event) => {
      const c = state(); if (c?.atoms.some((a) => input.selectionStart < a.end && input.selectionEnd > a.start)) { event.preventDefault(); onError(new Error("You can’t drag an image marker. To move the image, delete its marker, then drop or paste the image where you want it.")); }
    });
    input.addEventListener("scroll", syncMirrorSize); input.addEventListener("focus", render);
    input.addEventListener("blur", () => { for (const node of surface.querySelectorAll('[data-selected="true"]')) node.dataset.selected = "false"; for (const node of band.querySelectorAll('[data-selected="true"]')) node.dataset.selected = "false"; });
    document.addEventListener("selectionchange", () => { if (document.activeElement === input) normalizeSelection(); });
    const insertImages = (images, before) => {
      const x = context(), c = state(); remember(c, before); c.everAttached = true;
      const [start, end] = selectionRange(c, input.selectionStart, input.selectionEnd), added = images.map((image) => ({ id: c.nextId++, image, dims: dimensions(image) }));
      const tokens = added.map((_, i) => label(c.entries.length + i + 1)), text = tokens.map((token) => `${token} `).join("");
      c.atoms = c.atoms.filter((a) => a.end <= start || a.start >= end).map((a) => a.start >= end ? { ...a, start: a.start + text.length - (end - start), end: a.end + text.length - (end - start) } : a);
      let cursor = start; added.forEach((entry, i) => { const n = c.entries.length + i + 1; c.atoms.push({ start: cursor, end: cursor + tokens[i].length, id: entry.id, expansion: `[Image #${n}${entry.dims ? `, ${entry.dims.join("x")}` : ""}]` }); cursor += tokens[i].length + 1; });
      c.atoms.sort((a, b) => a.start - b.start); c.entries.push(...added); c.text = c.text.slice(0, start) + text + c.text.slice(end);
      input.value = c.text; input.setSelectionRange(start + text.length, start + text.length); compact(c, input); x.draft.imagesReading = false; changed();
    };
    const attach = async (files, paths) => {
      const unavailable = reason(); if (unavailable) throw new Error(unavailable);
      const x = context(), draft = x.draft, c = state(), ownEpoch = epoch, before = snapshot(c, input), original = input.value;
      const owned = () => { const current = context(); return epoch === ownEpoch && current.draft === draft && current.open && current.projectId === x.projectId && current.projectEpoch === x.projectEpoch; };
      const live = () => { const current = context(); return owned() && current.supported && !current.native && !current.busy && !current.uncertain && !input.disabled && !input.matches(":disabled") && input.value === original; };
      const [start, end] = selectionRange(c, before.selection[0], before.selection[1]), retained = new Set(c.atoms.filter((a) => a.end <= start || a.start >= end).map((a) => a.id));
      const existing = c.entries.filter((entry) => retained.has(entry.id)).map((entry) => entry.image), count = files ? files.length : paths.length;
      if (existing.length + count > 20) throw new Error("You can attach up to 20 images. No images were added.");
      if (files && files.some((f) => !f.size)) throw new Error("An image file is empty. No images were added.");
      if (files && files.some((f) => f.size > 10 * 1024 * 1024)) throw new Error("Each image must be 10 MiB or smaller. No images were added.");
      if (files && existing.reduce((total, image) => total + byteLength(image), 0) + files.reduce((total, file) => total + file.size, 0) > 32 * 1024 * 1024) throw new Error("Image attachments can total up to 32 MiB. No images were added.");
      draft.imagesReading = true; render(); onChange();
      try {
        const images = files ? await Promise.all(files.map(async (file) => {
          const type = mime(new Uint8Array(await file.slice(0, 12).arrayBuffer()));
          if (!type) throw new Error(`${file.name || "Clipboard image"}: PNG, JPEG, GIF or WebP required. No images were added.`);
          const data = await new Promise((resolve, reject) => { const reader = new FileReader(); reader.onload = () => resolve(String(reader.result).split(",")[1]); reader.onerror = reader.onabort = () => reject(new Error("Couldn’t read an image file. No images were added.")); reader.readAsDataURL(file); });
          return { type: "image", data, mimeType: type };
        })) : (await importPaths(paths)).images;
        if (!live()) { if (owned()) throw new Error("The description changed or became unavailable during image import. No images were added."); return; }
        if (!Array.isArray(images) || images.length !== count || images.some((image) => image?.type !== "image" || typeof image.data !== "string" || !image.data || !["image/png", "image/jpeg", "image/gif", "image/webp"].includes(image.mimeType))) throw new Error("Trackr couldn’t verify all the imported images. No images were added.");
        if (images.some((image) => byteLength(image) > 10 * 1024 * 1024)) throw new Error("Each image must be 10 MiB or smaller. No images were added.");
        if ([...existing, ...images].reduce((total, image) => total + byteLength(image), 0) > 32 * 1024 * 1024) throw new Error("Image attachments can total up to 32 MiB. No images were added.");
        input.setSelectionRange(...before.selection); insertImages(images, before);
      } catch (error) { if (owned()) throw error; }
      finally { if (epoch === ownEpoch) { draft.imagesReading = false; if (context().draft === draft) { render(); onChange(); } } }
    };
    const handleTransfer = (event, transfer, drop) => {
      if (!transfer) return;
      const files = [...transfer.files]; if (!files.length) for (const item of transfer.items) { if (item.kind === "file") { const file = item.getAsFile(); if (file) files.push(file); } }
      const text = transfer.getData("text/plain") || (drop ? transfer.getData("text/uri-list").split(/\r?\n/).filter((line) => !line.startsWith("#")).join("\n") : "");
      let paths;
      try { paths = files.length ? null : pathsFromText(text); } catch (error) { event.preventDefault(); onError(error); return; }
      if (!files.length && !paths) return;
      event.preventDefault();
      if (drop && !reason()) input.focus({ preventScroll: true });
      // The browser's drop caret API is contenteditable-only. Preserve the textarea's
      // exact existing caret/selection instead of guessing from pixel coordinates.
      void attach(files.length ? files : null, paths).catch(onError);
    };
    input.addEventListener("paste", (event) => handleTransfer(event, event.clipboardData, false));
    input.addEventListener("drop", (event) => handleTransfer(event, event.dataTransfer, true));
    input.addEventListener("dragover", (event) => { if (event.dataTransfer?.types.includes("Files") || event.dataTransfer?.types.includes("text/uri-list")) { event.preventDefault(); event.dataTransfer.dropEffect = reason() ? "none" : "copy"; } });
    return {
      invalidate() { epoch++; pending = null; const draft = context().draft; if (draft) draft.imagesReading = false; },
      initialize() {
        epoch++; pending = null; const draft = context().draft; if (!draft) return;
        if (draft.composer) { input.value = draft.composer.text; if (draft.composer.selection) input.setSelectionRange(...draft.composer.selection); render(); return; }
        const c = { text: "", atoms: [], entries: draft.images.map((image, i) => ({ id: i + 1, image, dims: dimensions(image) })), nextId: draft.images.length + 1, migration: false, undo: [], redo: [], everAttached: Boolean(draft.images.length) };
        const raw = input.value, used = new Set(); let from = 0;
        for (const match of raw.matchAll(/\[Image #([1-9]\d*)(?:,[^\]\n]*)?\](?: attachment:\/\/\1(?!\d))?/g)) {
          const n = Number(match[1]); if (n > c.entries.length) continue;
          c.text += raw.slice(from, match.index); const token = label(n); c.atoms.push({ start: c.text.length, end: c.text.length + token.length, id: n, expansion: match[0] }); c.text += token; from = match.index + match[0].length; used.add(n);
        }
        c.text += raw.slice(from);
        for (const entry of c.entries) if (!used.has(entry.id)) { c.migration = true; if (c.text) c.text += "\n"; const token = label(entry.id); c.atoms.push({ start: c.text.length, end: c.text.length + token.length, id: entry.id, expansion: `[Image #${entry.id}${entry.dims ? `, ${entry.dims.join("x")}` : ""}]` }); c.text += token; }
        draft.composer = c; input.value = c.text; render();
      },
      retain() { const c = state(); if (c) c.selection = [input.selectionStart, input.selectionEnd, input.selectionDirection]; },
      render,
      payload() {
        const c = state(); if (!c || input.value !== c.text) throw new Error("The image positions no longer match the description. Reopen your draft before saving.");
        compact(c, input); const description = expandedText(c);
        if (input.maxLength >= 0 && expandedLength(c) > input.maxLength) throw new Error(`Description exceeds ${input.maxLength} characters after inline image markers expand.`);
        return { description: description || null, images: c.entries.map((e) => e.image) };
      },
    };
  };
  window.TrackrImageComposer = { create, dimensions, pathsFromText };
})();
