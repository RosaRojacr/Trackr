//! A captured lane has one opaque, already shaped sprite. The ordinary frame is
//! its backing store; save only the pixels directly under the current sprite.
//! Higher chrome (including transparent native-text slots) stays above it.
use super::{Canvas, GraphRaster, GraphTransform, Metrics, Palette, Rect, Scene, TerminalPalette,
    graph_ink, paint_graph_frame_stroke, transform_group};
use std::io::{self, Write};

type Bounds = (i32, i32, i32, i32);
const BASE: u16 = 1 << 15; // image indices are 0..=256

#[derive(Default)]
pub(super) struct LaneSprite {
    pub(super) bounds: Bounds,
    pub(super) clip: Bounds,
    pub(super) pixels: Vec<u16>,
}

pub(super) struct LaneDrag {
    pub(super) sprite: LaneSprite,
    pub(super) strength: u16,
    output: Rect,
    metrics: Metrics,
    frame: Option<(Rect, [u8; 3])>,
    offset: (i32, i32),
    under: Vec<u16>,
    protected: Vec<u64>,
}

impl LaneDrag {
    /// Only cache a single moving layer followed by ordinary replacement layers.
    /// A future backdrop-dependent AA layer must take the normal composition path.
    pub(super) fn layer<'a>(scenes: &[&'a Scene], groups: &[(GraphTransform, Rect, bool)]) -> Option<&'a Scene> {
        let mut layer = None;
        for &group in groups {
            for &scene in scenes.iter().filter(|s| transform_group(s) == group) {
                if layer.is_some() && (scene.graph_grid || scene.graph_frame.is_some()
                    || !scene.graph_disclosures.is_empty() || !scene.graph_lane_headers.is_empty()) {
                    return None;
                }
                let mut selected = scene.graph_lane_headers.iter().filter(|h| h.selected_offset.is_some());
                if selected.next().is_some() {
                    if selected.next().is_some() { return None; }
                    layer = Some(scene);
                }
            }
        }
        layer
    }

    pub(super) fn new(scene: &Scene, output: Rect, metrics: Metrics, terminal: &TerminalPalette) -> Self {
        Self {
            sprite: LaneSprite::default(), strength: 0, output, metrics,
            frame: scene.graph_frame.filter(|_| scene.overlay).map(|r| (r, graph_ink([83, 76, 96], scene, terminal))),
            offset: scene.graph_lane_headers.iter().find_map(|h| h.selected_offset).unwrap(),
            under: Vec::new(), protected: Vec::new(),
        }
    }

    pub(super) fn mark_base(pixels: &mut [u16]) {
        for p in pixels { *p |= BASE; }
    }

    pub(super) fn finish_base(&mut self, pixels: &mut [u16], palette: &mut Palette, terminal: &TerminalPalette) {
        self.protected.reserve(pixels.len().div_ceil(64));
        for chunk in pixels.chunks_mut(64) {
            let mut mask = 0;
            for (bit, p) in chunk.iter_mut().enumerate() {
                mask |= u64::from(*p & BASE == 0) << bit;
                *p &= !BASE;
            }
            self.protected.push(mask);
        }
        self.draw(pixels, palette, terminal);
    }

    fn stride(&self) -> usize { usize::from(self.output.width) * self.metrics.width as usize }

    fn origin(&self) -> (i32, i32) {
        (self.sprite.bounds.0 + self.offset.0 * self.metrics.width,
         self.sprite.bounds.1 + self.offset.1 * self.metrics.height)
    }

    fn visible(&self) -> Bounds {
        let (x, y) = self.origin();
        let (l, t, r, b) = self.sprite.bounds;
        let (cl, ct, cr, cb) = self.sprite.clip;
        (x.max(cl), y.max(ct), (x + (r - l)).min(cr), (y + (b - t)).min(cb))
    }

    fn cells(&self, (l, t, r, b): Bounds) -> Rect {
        if l >= r || t >= b { return Rect::default(); }
        let (cw, ch) = (self.metrics.width, self.metrics.height);
        let x = l / cw;
        let y = t / ch;
        Rect::new(self.output.x + x as u16, self.output.y + y as u16,
            ((r + cw - 1) / cw - x) as u16, ((b + ch - 1) / ch - y) as u16)
    }

    fn restore(&self, pixels: &mut [u16]) -> bool {
        let (l, t, r, b) = self.visible();
        if l >= r || t >= b { return true; }
        let width = (r - l) as usize;
        let stride = self.stride();
        for (y, src) in (t..b).zip(self.under.chunks_exact(width)) {
            let p = y as usize * stride + l as usize;
            let target = &mut pixels[p..p + width];
            // Transparent SIXEL cannot erase existing ink to expose native
            // text. Ordinary lane strips are opaque; if a different backdrop
            // needs actual erasure, let Ratatui restore it with a full frame.
            if src.contains(&0) && src.iter().zip(&*target).any(|(&base, &ink)| base == 0 && ink != 0) {
                return false;
            }
            target.copy_from_slice(src);
        }
        true
    }

    fn draw(&mut self, pixels: &mut [u16], palette: &mut Palette, terminal: &TerminalPalette) {
        let bounds @ (l, t, r, b) = self.visible();
        self.under.clear();
        if l >= r || t >= b { return; }
        let (x, y) = self.origin();
        let stride = self.stride();
        let source_width = (self.sprite.bounds.2 - self.sprite.bounds.0) as usize;
        let width = (r - l) as usize;
        self.under.reserve(width * (b - t) as usize);
        for py in t..b {
            let p = py as usize * stride + l as usize;
            let src = (py - y) as usize * source_width + (l - x) as usize;
            let target = &mut pixels[p..p + width];
            self.under.extend_from_slice(target);
            target.copy_from_slice(&self.sprite.pixels[src..src + width]);
        }
        if let Some((frame, stroke)) = self.frame {
            paint_graph_frame_stroke(frame, &mut Canvas {
                width: stride as i32, height: (pixels.len() / stride) as i32, pixels,
                density: 1, metrics: self.metrics, origin: (i32::from(self.output.x), i32::from(self.output.y)),
                source_rows: None, radius: 0, clip: bounds,
            }, palette, stroke, terminal);
        }
        // Restore only set foreground bits, not the entire bounding rectangles
        // of rounded buttons (the graph shows through their corners).
        for (py, under) in (t..b).zip(self.under.chunks_exact(width)) {
            let start = py as usize * stride + l as usize;
            let end = start + width;
            for word in start / 64..end.div_ceil(64) {
                let base = word * 64;
                let mut bits = self.protected[word] & (u64::MAX << start.saturating_sub(base));
                let count = end - base;
                if count < 64 { bits &= (1u64 << count) - 1; }
                while bits != 0 {
                    let index = base + bits.trailing_zeros() as usize;
                    pixels[index] = under[index - start];
                    bits &= bits - 1;
                }
            }
        }
    }
}

impl GraphRaster {
    pub(in super::super) fn set_lane_drag_active(&mut self, active: bool) {
        if self.lane_drag_active != active {
            self.invalidate();
            self.lane_drag_active = active;
        }
    }

    pub(in super::super) fn present_lane_drag(&mut self, output: &mut impl Write, offset: (i32, i32)) -> io::Result<bool> {
        let Some(drag) = &mut self.lane_drag else { return Ok(false); };
        if drag.offset == offset { return Ok(true); }
        let old = drag.cells(drag.visible());
        if !drag.restore(&mut self.pixels) {
            self.invalidate();
            return Ok(false);
        }
        drag.offset = offset;
        drag.draw(&mut self.pixels, &mut self.palette, self.terminal_palette.as_ref().unwrap());
        let new = drag.cells(drag.visible());
        // Full frames must rebuild rather than send the now stale full encoding.
        self.metrics = None;
        if old.is_empty() && new.is_empty() { return Ok(true); }
        let mut damage = [old, new];
        if !old.is_empty() && !new.is_empty() {
            let union = old.union(new);
            let area = |r: Rect| u64::from(r.width) * u64::from(r.height);
            if area(union) <= area(old) + area(new) { damage = [union, Rect::default()]; }
        }
        output.write_all(b"\x1b[?2026h\x1b7")?;
        for rect in damage.into_iter().filter(|r| !r.is_empty()) {
            let cw = drag.metrics.width as usize;
            let ch = drag.metrics.height as usize;
            let width = usize::from(rect.width) * cw;
            let height = usize::from(rect.height) * ch;
            let stride = drag.stride();
            let p = usize::from(rect.y - self.clip.y) * ch * stride + usize::from(rect.x - self.clip.x) * cw;
            let mut used = [false; 257];
            self.encoder.encode_region(&self.pixels[p..], width, height, stride, self.palette.colors.len(),
                &mut self.encoded, |color| used[color] = true);
            write!(output, "\x1b[{};{}H\x1bP7;1;q\"1;1;{};{}", rect.y + 1, rect.x + 1, width, height)?;
            self.palette.write_used_definitions(output, drag.strength, |i| used[i])?;
            output.write_all(&self.encoded)?;
        }
        output.write_all(b"\x1b8\x1b[?2026l")?;
        output.flush()?;
        Ok(true)
    }
}
