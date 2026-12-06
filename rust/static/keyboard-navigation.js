// Spatial keyboard targets are measured on demand: layout, dialog content and
// graph zoom can all change between successive keypresses.
const TrackrNavigation = (() => {
  const controls = "button, input, select, textarea, summary, a[href], [contenteditable='true'], [contenteditable='plaintext-only'], [tabindex]";
  const bounds = ({ left, top, width, height }) => ({ left, top, right: left + width, bottom: top + height });
  const area = r => r.right > r.left && r.bottom > r.top;
  const union = (a, b) => ({ left: Math.min(a.left, b.left), top: Math.min(a.top, b.top), right: Math.max(a.right, b.right), bottom: Math.max(a.bottom, b.bottom) });
  const stops = (root, origin) => {
    const items = [], clips = new Map();
    // An item hidden behind a different scroll pane isn't a neighbor. Within
    // the current pane allow the next off-screen item to be revealed by focus.
    const clipFor = node => {
      if (!node || !node.ownerDocument?.defaultView) return null;
      if (clips.has(node)) return clips.get(node);
      const parent = node === root ? null : clipFor(node.parentElement), style = node.ownerDocument.defaultView.getComputedStyle(node);
      const x = /^(auto|scroll|hidden|clip)$/.test(style.overflowX), y = /^(auto|scroll|hidden|clip)$/.test(style.overflowY);
      let clip = parent;
      if (x || y) {
        const r = bounds(node.getBoundingClientRect());
        clip = { node, x, y, r, scrollX: /^(auto|scroll)$/.test(style.overflowX), scrollY: /^(auto|scroll)$/.test(style.overflowY), parent };
      }
      clips.set(node, clip); return clip;
    };
    for (const control of root.querySelectorAll(controls)) {
      if (control.matches(":disabled, [aria-disabled='true'], input[type='hidden'], .selector-previous, .selector-next") || control.closest("[hidden], [inert], [aria-hidden='true'], .sr-only, .task-drag-ghost, .lane-drag-ghost")) continue;
      if (control.tabIndex < 0 && !control.matches("button, input, select, textarea, [contenteditable='true'], [contenteditable='plaintext-only']")) continue;
      if (!control.getClientRects().length || (control.checkVisibility && !control.checkVisibility({ visibilityProperty: true, opacityProperty: true }))) continue;
      const label = control.matches("input[type='checkbox'], input[type='radio']") && control.closest("label");
      let rect = bounds((label || control).getBoundingClientRect());
      if (!area(rect)) continue;
      if (control.classList.contains("selector-value")) {
        // Only the selector pieces: a nearby Save is a separate stop even when
        // it shares a layout wrapper with the value and arrow buttons.
        for (const piece of control.parentElement.querySelectorAll(".selector-previous, .selector-next")) {
          const r = bounds(piece.getBoundingClientRect());
          if (area(r)) rect = union(rect, r);
        }
      }
      let clipped = false, offscreen = false;
      for (let clip = clipFor(control.parentElement); clip; clip = clip.parent) {
        const {r, x, y} = clip;
        const visible = { left: x ? Math.max(rect.left, r.left) : rect.left, right: x ? Math.min(rect.right, r.right) : rect.right,
          top: y ? Math.max(rect.top, r.top) : rect.top, bottom: y ? Math.min(rect.bottom, r.bottom) : rect.bottom };
        if (area(visible)) rect = visible;
        else if (!clip.node.contains(origin) || (visible.right <= visible.left && !clip.scrollX) || (visible.bottom <= visible.top && !clip.scrollY)) {
          clipped = true; break;
        } else offscreen = true;
      }
      if (clipped) continue;
      const view = control.ownerDocument?.documentElement;
      if (view && (rect.right <= 0 || rect.bottom <= 0 || rect.left >= view.clientWidth || rect.top >= view.clientHeight)) offscreen = true;
      items.push({ control, rect, offscreen });
    }
    return items;
  };
  const nearest = (items, current, key) => {
    if (!current) return items.find(item => !item.offscreen) || items[0];
    const a = current.rect, horizontal = key === 'ArrowLeft' || key === 'ArrowRight';
    const sign = key === 'ArrowLeft' || key === 'ArrowUp' ? -1 : 1;
    let best, distance = Infinity, aligned = false, centers = Infinity;
    for (const item of items) {
      if (item === current || item.control.contains(current.control) || (best && !best.offscreen && item.offscreen)) continue;
      const b = item.rect, dx = b.left + b.right - a.left - a.right, dy = b.top + b.bottom - a.top - a.bottom;
      if ((horizontal ? dx : dy) * sign <= 0) continue;
      const gapX = Math.max(a.left, b.left) - Math.min(a.right, b.right), gapY = Math.max(a.top, b.top) - Math.min(a.bottom, b.bottom);
      if (horizontal ? gapX < 0 && gapY >= 0 : gapY < 0 && gapX >= 0) continue;
      const d = Math.max(0, gapX) ** 2 + Math.max(0, gapY) ** 2, beam = (horizontal ? gapY : gapX) < 0, c = dx * dx + dy * dy;
      if ((best?.offscreen && !item.offscreen) || d < distance || (d === distance && (beam > aligned || (beam === aligned && c < centers)))) {
        best = item; distance = d; aligned = beam; centers = c;
      }
    }
    return best;
  };
  return { stops, nearest };
})();
