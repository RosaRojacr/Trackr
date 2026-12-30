//! Continuous cubic browser-tab silhouettes, composited back-to-front into SIXEL.
// Coffee, keyboard and bot geometry: Lucide, ISC License.
// Copyright (c) 2026 Lucide Icons and Contributors
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
use super::super::{DEFAULT_BACKGROUND, Tab};
use super::{Canvas, Fonts, Palette, TerminalPalette, cell_colors, edge_text, rgb};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier},
};

const SAMPLES: i32 = 4;
const STROKE_RADIUS: f64 = 0.65;
const TAB_TOP_CELLS: f64 = 0.30;
const TAB_BASELINE_CELLS: f64 = 2.35;
// Preserve the selected tab's open-bottom transition, never soften its crown,
// shoulders, or outline. All other edges use only the 4x coverage masks.
const BOTTOM_WEIGHTS: [f32; 7] = [
    1.0 / 64.0,
    6.0 / 64.0,
    15.0 / 64.0,
    20.0 / 64.0,
    15.0 / 64.0,
    6.0 / 64.0,
    1.0 / 64.0,
];
const BOTTOM_RADIUS: i32 = 3;
// Bound retained geometry independently of the current viewport and tab count.
const GEOMETRY_CACHE_BYTES: usize = 4 * 1024 * 1024;
const GEOMETRY_CACHE_ENTRIES: usize = 16;
type Point = (f64, f64);

#[derive(Clone, Copy)]
struct HeaderPixel {
    // Premultiplied fill color/alpha. Outline subpixels form a separate union,
    // never an additive stack at a shoulder, adjacent tab, or baseline junction.
    color: [f32; 4],
    outline: u16,
}

impl Default for HeaderPixel {
    fn default() -> Self {
        Self {
            color: [0.0; 4],
            outline: 0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct TabCoverage {
    fill: u16,
    outline: u16,
    travel: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GeometryKey {
    width: i32,
    cell_width: i32,
    cell_height: i32,
    active: bool,
}

struct TabGeometry {
    key: GeometryKey,
    coverage: Vec<TabCoverage>,
    blend_extent: f64,
}

#[derive(Clone, Copy)]
struct TabLayer {
    left: i32,
    right: i32,
    offset: usize,
    origin: i32,
    width: i32,
    baseline: i32,
    blend_extent: f64,
    visible_feet: [bool; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlMaskKind {
    Icon(super::super::IconKind, bool),
    Button {
        compact: bool,
        rounded_left: bool,
        rounded_right: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ControlGeometryKey {
    kind: ControlMaskKind,
    width: i32,
    height: i32,
    cell_width: i32,
    cell_height: i32,
    density: i32,
}

const CONTROL_CACHE_BYTES: usize = 256 * 1024;
const CONTROL_CACHE_ENTRIES: usize = 32;

// Retain one stationary strip, before palette quantization. A camera pan
// can change the graph palette without changing the tabs. Nonempty backdrops
// and moving tabs still go through the compositor.
#[derive(PartialEq)]
struct StripGeometry {
    size: (i32, i32),
    origin: (i32, i32),
    metrics: super::super::Metrics,
    baseline: Color,
    exclusion: Rect,
    terminal: TerminalPalette,
}

struct StationaryStrip {
    geometry: StripGeometry,
    tabs: Vec<Tab>,
    cells: Vec<super::super::TabEdgeCell>,
    spans: Vec<(i32, i32, i32, [f32; 3])>,
}

impl StationaryStrip {
    fn emit(&self, canvas: &mut Canvas<'_>, palette: &mut Palette) {
        palette.prepare_header_colors(self.spans.iter().map(|span| span.3));
        for &(y, start, end, target) in &self.spans {
            let color = palette.quantized(target);
            canvas.span(start, end, y, color);
        }
    }
}

#[derive(Default)]
pub(super) struct TabRaster {
    fill: Vec<u16>,
    stroke: Vec<u16>,
    path: Vec<Point>,
    path_distances: Vec<f64>,
    geometry_cache: Vec<TabGeometry>,
    geometry_bytes: usize,
    geometry_scratch: Vec<TabCoverage>,
    coverage: Vec<TabCoverage>,
    layers: Vec<TabLayer>,
    owners: Vec<usize>,
    header: Vec<HeaderPixel>,
    composite: Vec<[f32; 4]>,
    text: Vec<[f32; 4]>,
    control_masks: Vec<(ControlGeometryKey, Vec<[u8; 2]>)>,
    control_mask_bytes: usize,
    stationary: Option<StationaryStrip>,
}

fn cubic(a: Point, b: Point, c: Point, d: Point, t: f64) -> Point {
    let u = 1.0 - t;
    (
        u.powi(3) * a.0 + 3.0 * u * u * t * b.0 + 3.0 * u * t * t * c.0 + t.powi(3) * d.0,
        u.powi(3) * a.1 + 3.0 * u * u * t * b.1 + 3.0 * u * t * t * c.1 + t.powi(3) * d.1,
    )
}

// Signed physical travel: negative on the outward rail, positive on the
// shoulder. Both halves have the same length and meet at exactly half ink.
fn junction_mix(travel: f64, extent: f64) -> f32 {
    let t = (0.5 + travel / (2.0 * extent)).clamp(0.0, 1.0);
    (t * t * (3.0 - 2.0 * t)) as f32
}

fn blend(base: [u8; 3], ink: [u8; 3], coverage: u32) -> [u8; 3] {
    std::array::from_fn(|i| {
        ((u32::from(base[i]) * (16 - coverage) + u32::from(ink[i]) * coverage + 8) / 16) as u8
    })
}

pub(super) fn reserve_gradient_colors(
    palette: &mut Palette,
    terminal: &TerminalPalette,
    tabs: &[Tab],
    baseline: Option<Color>,
) {
    let base = terminal[DEFAULT_BACKGROUND];
    if let Some(baseline) = baseline {
        palette.reserve_gradient(base, rgb(baseline, terminal));
    }
    for tab in tabs {
        let fill = rgb(tab.background, terminal);
        let border = rgb(tab.border, terminal);
        palette.reserve_gradient(base, fill);
        palette.reserve_gradient(base, border);
        palette.reserve_gradient(fill, border);
        if let Some(baseline) = baseline {
            palette.reserve_gradient(rgb(baseline, terminal), border);
        }
    }
}

pub(super) fn excluded(canvas: &Canvas<'_>, x: i32, y: i32, rect: Rect) -> bool {
    !rect.is_empty()
        && x >= (i32::from(rect.x) - canvas.origin.0) * canvas.metrics.width
        && x < (i32::from(rect.right()) - canvas.origin.0) * canvas.metrics.width
        && y >= (i32::from(rect.y) - canvas.origin.1) * canvas.metrics.height
        && y < (i32::from(rect.bottom()) - canvas.origin.1) * canvas.metrics.height
}

fn background(
    canvas: &Canvas<'_>,
    palette: &Palette,
    terminal: &TerminalPalette,
    x: i32,
    y: i32,
) -> [u8; 3] {
    let density = canvas.density;
    let index = canvas.pixels[((y * density + density / 2) * canvas.width * density
        + x * density
        + density / 2) as usize];
    if index == 0 {
        terminal[DEFAULT_BACKGROUND]
    } else {
        palette.decoded(index)
    }
}

impl TabRaster {
    fn retain_control_mask(&mut self, key: ControlGeometryKey, mask: Vec<[u8; 2]>) {
        let bytes = mask.capacity() * std::mem::size_of::<[u8; 2]>();
        while !self.control_masks.is_empty()
            && (self.control_masks.len() >= CONTROL_CACHE_ENTRIES
                || self.control_mask_bytes + bytes > CONTROL_CACHE_BYTES)
        {
            let (_, old) = self.control_masks.remove(0);
            self.control_mask_bytes -= old.capacity() * std::mem::size_of::<[u8; 2]>();
        }
        if bytes <= CONTROL_CACHE_BYTES {
            self.control_mask_bytes += bytes;
            self.control_masks.push((key, mask));
        }
    }

    pub(super) fn paint(
        &mut self,
        canvas: &mut Canvas<'_>,
        palette: &mut Palette,
        terminal: &TerminalPalette,
        tabs: &[Tab],
        cells: &[super::super::TabEdgeCell],
        fonts: &mut Fonts,
        baseline: Color,
        exclusion: Rect,
    ) {
        debug_assert_eq!(canvas.density, 1);
        let base_y = (f64::from(canvas.metrics.height) * TAB_BASELINE_CELLS).round() as i32;
        let height = tabs
            .iter()
            .map(|tab| {
                (i32::from(tab.rect.y) - canvas.origin.1) * canvas.metrics.height + base_y + 2
            })
            .max()
            .unwrap_or(base_y + 2)
            .saturating_add(BOTTOM_RADIUS)
            .min(canvas.height);
        if canvas.width <= 0 || height <= 0 {
            return;
        }
        let length = canvas.width as usize * height as usize;
        let geometry = StripGeometry {
            size: (canvas.width, height), origin: canvas.origin, metrics: canvas.metrics,
            baseline, exclusion, terminal: *terminal,
        };
        let reusable = tabs.len() <= 64 && cells.len() <= 512 && tabs.iter().all(|t| t.motion.is_none())
            && canvas.pixels[..length].chunks(64).all(|chunk| {
                chunk == [0; 64] || (chunk.len() < 64 && chunk.iter().all(|&ink| ink == 0))
            });
        if reusable && let Some(strip) = &self.stationary
            && strip.geometry == geometry && strip.tabs == tabs && strip.cells == cells
        {
            strip.emit(canvas, palette);
            return;
        }
        self.header.resize(length, HeaderPixel::default());
        self.composite.resize(length, [0.0; 4]);
        self.composite.fill([0.0; 4]);
        self.text.resize(length, [0.0; 4]);
        self.owners.resize(length, 0);
        self.owners.fill(0);
        self.layers.clear();
        self.coverage.clear();
        // Establish ownership from clipped 4x geometry, never filtered alpha.
        // Even one covered subpixel reserves the output pixel for the later
        // silhouette: antialiasing and fades blend with the backdrop, not hidden
        // tab ink. Retain each layer's coverage rather than rasterizing it twice.
        for tab in tabs {
            self.tab(canvas, tab, height);
        }
        for (index, layer) in self.layers.iter_mut().enumerate() {
            for (side, x) in [layer.origin, layer.origin + layer.width - 1]
                .into_iter()
                .enumerate()
            {
                layer.visible_feet[side] = (layer.left..layer.right).contains(&x)
                    && (0..height).contains(&layer.baseline)
                    && !excluded(canvas, x, layer.baseline, exclusion)
                    && self.owners[(layer.baseline * canvas.width + x) as usize] == index + 1;
            }
        }
        for (tab_index, tab) in tabs.iter().enumerate() {
            let layer = self.layers[tab_index];
            let left = layer.left;
            let right = layer.right;
            if left == right {
                continue;
            }
            // Every layer read, including the vertical bottom filter, stays
            // inside this strip. Clear all its rows, including hidden samples.
            for y in 0..height {
                let start = (y * canvas.width + left) as usize;
                let end = (y * canvas.width + right) as usize;
                self.header[start..end].fill(HeaderPixel::default());
                self.text[start..end].fill([0.0; 4]);
            }
            let fill = rgb(tab.background, terminal);
            let ink = rgb(tab.border, terminal);
            let rail_ink = rgb(baseline, terminal);
            // Discard hidden fill, outline, and glyph pixels before compositing
            // or filtering the selected tab's bottom transition.
            for y in 0..height {
                for x in left..right {
                    let index = (y * canvas.width + x) as usize;
                    if self.owners[index] != tab_index + 1 {
                        continue;
                    }
                    let coverage =
                        self.coverage[layer.offset + (y * (right - left) + x - left) as usize];
                    let alpha = coverage.fill.count_ones() as f32 / 16.0;
                    self.header[index] = HeaderPixel {
                        color: [
                            f32::from(fill[0]) * alpha,
                            f32::from(fill[1]) * alpha,
                            f32::from(fill[2]) * alpha,
                            alpha,
                        ],
                        outline: coverage.outline,
                    };
                }
            }
            for cell in cells.iter().filter(|cell| cell.tab == tab_index) {
                if cell.cell.symbol().trim().is_empty()
                    || cell.cell.modifier.contains(Modifier::HIDDEN)
                {
                    continue;
                }
                let (foreground, _) = cell_colors(&cell.cell, terminal);
                let bitmap = fonts.edge_text.glyph(
                    &mut fonts.system,
                    &mut fonts.swash,
                    cell.cell.symbol(),
                    canvas.metrics,
                    cell.cell.modifier,
                );
                let label_origin = tab.motion.map_or(0, |motion| motion.label_origin_x);
                let pixel_offset = tab.motion.map_or(0, |motion| motion.pixel_offset_x);
                let cell_x = (i32::from(cell.x) + label_origin - canvas.origin.0)
                    * canvas.metrics.width
                    + pixel_offset;
                let cell_y = (i32::from(cell.y) - canvas.origin.1) * canvas.metrics.height;
                for y in 0..bitmap.height.min(canvas.metrics.height as usize) {
                    let py = cell_y + y as i32;
                    if !(0..height).contains(&py) {
                        continue;
                    }
                    for x in 0..bitmap
                        .width
                        .min(usize::from(cell.width) * canvas.metrics.width as usize)
                    {
                        let px = cell_x + x as i32;
                        if !(left..right).contains(&px)
                            || self.owners[(py * canvas.width + px) as usize] != tab_index + 1
                            || self.coverage
                                [layer.offset + (py * (right - left) + px - left) as usize]
                                .fill
                                == 0
                        {
                            continue;
                        }
                        let (ink, alpha) = match bitmap.pixels[y * bitmap.width + x] {
                            edge_text::GlyphPixel::Mask(alpha) => (foreground, alpha),
                            edge_text::GlyphPixel::Color([r, g, b, alpha]) => ([r, g, b], alpha),
                        };
                        let alpha = f32::from(alpha) / 255.0;
                        self.text[(py * canvas.width + px) as usize] = [
                            f32::from(ink[0]) * alpha,
                            f32::from(ink[1]) * alpha,
                            f32::from(ink[2]) * alpha,
                            alpha,
                        ];
                    }
                }
            }
            let bottom = (i32::from(tab.rect.y) - canvas.origin.1) * canvas.metrics.height + base_y;
            let transition_top = bottom + (0.5 + STROKE_RADIUS).floor() as i32 - BOTTOM_RADIUS;
            for y in 0..height {
                let screen_y = y + canvas.origin.1 * canvas.metrics.height;
                let opacity_at = tab.opacity_row(screen_y, canvas.metrics);
                for x in left..right {
                    let screen_x = x + canvas.origin.0 * canvas.metrics.width;
                    // A later tab remains the owner even at zero fade opacity.
                    // The clip is already part of these geometric masks.
                    let index = (y * canvas.width + x) as usize;
                    if self.owners[index] != tab_index + 1 {
                        continue;
                    }
                    let opacity = opacity_at(screen_x);
                    if opacity <= 0.0 {
                        continue;
                    }
                    let pixel = &self.header[index];
                    let mut color = pixel.color;
                    if tab.active && y >= transition_top {
                        color = [0.0; 4];
                        for (offset, weight) in BOTTOM_WEIGHTS.iter().enumerate() {
                            let sy = y + offset as i32 - BOTTOM_RADIUS;
                            if (0..height).contains(&sy) {
                                let sample = self.header[(sy * canvas.width + x) as usize].color;
                                for channel in 0..4 {
                                    color[channel] += sample[channel] * weight;
                                }
                            }
                        }
                    }
                    let alpha = pixel.outline.count_ones() as f32 / 16.0;
                    if pixel.outline != 0 {
                        let coverage =
                            self.coverage[layer.offset + (y * (right - left) + x - left) as usize];
                        let side = usize::from(x - layer.origin >= layer.width / 2);
                        let mix = if layer.visible_feet[side] {
                            junction_mix(f64::from(coverage.travel), layer.blend_extent)
                        } else {
                            1.0
                        };
                        for channel in 0..3 {
                            let border = f32::from(rail_ink[channel])
                                + (f32::from(ink[channel]) - f32::from(rail_ink[channel])) * mix;
                            color[channel] = color[channel] * (1.0 - alpha) + border * alpha;
                        }
                        color[3] += (1.0 - color[3]) * alpha;
                    }
                    let text = self.text[index];
                    for channel in 0..3 {
                        color[channel] = color[channel] * (1.0 - text[3]) + text[channel];
                    }
                    color[3] += (1.0 - color[3]) * text[3];
                    let target = &mut self.composite[index];
                    for channel in 0..4 {
                        target[channel] =
                            color[channel] * opacity + target[channel] * (1.0 - color[3] * opacity);
                    }
                }
            }
        }
        // The rail remains a single opaque row, except immediately before a
        // selected viewport cut. Its color, not its coverage, meets each visible
        // foot. Later silhouettes exclude earlier feet even at zero opacity.
        let y = base_y;
        if (0..height).contains(&y) {
            let rail = rgb(baseline, terminal).map(f32::from);
            for x in 0..canvas.width {
                let index = (y * canvas.width + x) as usize;
                let owner = self.owners[index];
                if owner.checked_sub(1).is_some_and(|owner| tabs[owner].active)
                    || excluded(canvas, x, y, exclusion)
                {
                    continue;
                }
                let mut color = rail;
                let mut opacity = 1.0;
                for (tab_index, layer) in self.layers.iter().enumerate() {
                    if layer.baseline != y || owner > tab_index + 1 {
                        continue;
                    }
                    let tab = &tabs[tab_index];
                    for (side, foot) in [layer.origin, layer.origin + layer.width]
                        .into_iter()
                        .enumerate()
                    {
                        let travel = if side == 0 {
                            f64::from(foot) - (f64::from(x) + 0.5)
                        } else {
                            f64::from(x) + 0.5 - f64::from(foot)
                        };
                        let travel = if !tab.active && owner == tab_index + 1 {
                            travel.abs()
                        } else {
                            travel
                        };
                        if layer.visible_feet[side] && (0.0..layer.blend_extent).contains(&travel) {
                            let mix = junction_mix(-travel, layer.blend_extent);
                            let ink = rgb(tab.border, terminal);
                            color = std::array::from_fn(|channel| {
                                rail[channel] + (f32::from(ink[channel]) - rail[channel]) * mix
                            });
                        }
                    }
                    if tab.active && layer.left < layer.right {
                        for side in 0..2 {
                            let edge = if side == 0 { layer.left } else { layer.right };
                            let sample = edge - side as i32;
                            if self.owners[(y * canvas.width + sample) as usize] != tab_index + 1
                                || (side == 1 && !layer.visible_feet[1])
                            {
                                continue;
                            }
                            let distance = if side == 0 {
                                f64::from(edge) - (f64::from(x) + 0.5)
                            } else {
                                f64::from(x) + 0.5 - f64::from(edge)
                            };
                            if (0.0..layer.blend_extent).contains(&distance) {
                                let endpoint = if side == 0 && layer.left > layer.origin {
                                    0.0
                                } else {
                                    tab.opacity_row(
                                        y + canvas.origin.1 * canvas.metrics.height,
                                        canvas.metrics,
                                    )(
                                        sample + canvas.origin.0 * canvas.metrics.width
                                    )
                                };
                                let t = (distance / layer.blend_extent) as f32;
                                opacity = endpoint + (1.0 - endpoint) * t * t * (3.0 - 2.0 * t);
                            }
                        }
                    }
                }
                // '+' restores the interior rail but must not paint over its
                // own antialiased foot with an abrupt inactive-color endpoint.
                if let Some(tab_index) = owner.checked_sub(1) {
                    let layer = self.layers[tab_index];
                    let coverage = self.coverage
                        [layer.offset + (y * (layer.right - layer.left) + x - layer.left) as usize];
                    let alpha = coverage.outline.count_ones() as f32 / 16.0;
                    if alpha > 0.0 {
                        let side = usize::from(x - layer.origin >= layer.width / 2);
                        let mix = if layer.visible_feet[side] {
                            junction_mix(f64::from(coverage.travel), layer.blend_extent)
                        } else {
                            1.0
                        };
                        let ink = rgb(tabs[tab_index].border, terminal);
                        for channel in 0..3 {
                            let border =
                                rail[channel] + (f32::from(ink[channel]) - rail[channel]) * mix;
                            color[channel] = color[channel] * (1.0 - alpha) + border * alpha;
                        }
                    }
                }
                self.composite[index] = [
                    color[0] * opacity,
                    color[1] * opacity,
                    color[2] * opacity,
                    opacity,
                ];
            }
        }
        // Only the baseline spans the window. Elsewhere neither tab ink nor its
        // vertical filter can leave the clipped horizontal span of the layers.
        let width = canvas.width;
        let (left, right) = self.layers.iter().filter(|l| l.left < l.right)
            .fold((width, 0), |(a, b), l| (a.min(l.left), b.max(l.right)));
        let columns = |y| if y == base_y { 0..width } else { left.min(right)..right };
        // Resolve native cutouts and the real backdrop before fitting the
        // header palette. Only colors which can actually be emitted participate.
        for y in 0..height {
            for x in columns(y) {
                let index = (y * canvas.width + x) as usize;
                if self.composite[index][3] <= 0.0 {
                    continue;
                }
                let native = self.owners[index].checked_sub(1).is_some_and(|owner| {
                    tabs[owner].motion.is_none()
                        && excluded(canvas, x, y, tabs[owner].label)
                        && !cells.iter().any(|cell| {
                            cell.tab == owner
                                && excluded(canvas, x, y, Rect::new(cell.x, cell.y, cell.width, 1))
                        })
                });
                if excluded(canvas, x, y, exclusion) || native {
                    self.composite[index] = [0.0; 4];
                    continue;
                }
                let color = &mut self.composite[index];
                let under = background(canvas, palette, terminal, x, y);
                for channel in 0..3 {
                    color[channel] += f32::from(under[channel]) * (1.0 - color[3]);
                }
                color[3] = 1.0;
            }
        }
        if reusable {
            let mut spans = self.stationary.take().map_or_else(Vec::new, |s| s.spans);
            spans.clear();
            'rows: for y in 0..height {
                let range = columns(y);
                let row = &self.composite[(y * width) as usize..][..width as usize];
                let mut x = range.start;
                while x < range.end {
                    let [r, g, b, a] = row[x as usize];
                    let start = x;
                    x += 1;
                    if a <= 0.0 { continue; }
                    while x < range.end && row[x as usize] == row[start as usize] { x += 1; }
                    if spans.len() == 8192 { break 'rows; }
                    spans.push((y, start, x, [r, g, b]));
                }
            }
            if spans.len() < 8192 {
                let strip = StationaryStrip { geometry, tabs: tabs.to_vec(), cells: cells.to_vec(), spans };
                strip.emit(canvas, palette);
                self.stationary = Some(strip);
                return;
            }
        }
        palette.prepare_header_colors(
            self.composite
                .chunks_exact(width as usize)
                .enumerate()
                .flat_map(|(y, row)| {
                    let r = columns(y as i32);
                    &row[r.start as usize..r.end as usize]
                })
                .filter(|color| color[3] > 0.0)
                .map(|color| [color[0], color[1], color[2]]),
        );
        // Palette fitting is finished: identical input bits keep the same
        // index throughout this emission pass, including across transparent gaps.
        let mut previous = None;
        for y in 0..height {
            for x in columns(y) {
                let color = self.composite[(y * canvas.width + x) as usize];
                if color[3] > 0.0 {
                    let target = [color[0], color[1], color[2]];
                    let key = target.map(f32::to_bits);
                    let index = match previous {
                        Some((old, index)) if old == key => index,
                        _ => {
                            let index = palette.quantized(target);
                            previous = Some((key, index));
                            index
                        }
                    };
                    canvas.pixel(x, y, index);
                }
            }
        }
    }

    fn tab(&mut self, canvas: &Canvas<'_>, tab: &Tab, header_height: i32) {
        let width = i32::from(tab.rect.width) * canvas.metrics.width;
        // The rail is one full pixel row; cubic endpoints meet its center.
        let bottom = (f64::from(canvas.metrics.height) * TAB_BASELINE_CELLS).round() + 0.5;
        let height = (bottom + STROKE_RADIUS).ceil() as i32;
        let origin_x = (i32::from(tab.rect.x) + tab.offset_x - canvas.origin.0)
            * canvas.metrics.width
            + tab.motion.map_or(0, |motion| motion.pixel_offset_x);
        let left = origin_x
            .max((i32::from(tab.clip.x) - canvas.origin.0) * canvas.metrics.width)
            .clamp(0, canvas.width);
        let right = (origin_x + width)
            .min((i32::from(tab.clip.right()) - canvas.origin.0) * canvas.metrics.width)
            .clamp(left, canvas.width);
        let layer = TabLayer {
            left,
            right,
            offset: self.coverage.len(),
            origin: origin_x,
            width,
            baseline: (i32::from(tab.rect.y) - canvas.origin.1) * canvas.metrics.height
                + bottom.floor() as i32,
            blend_extent: 1.0,
            visible_feet: [false; 2],
        };
        self.layers.push(layer);
        self.coverage.resize(
            layer.offset + ((right - left) * header_height) as usize,
            TabCoverage::default(),
        );
        if width <= 0 || height <= 0 || left == right {
            return;
        }
        let origin_y = (i32::from(tab.rect.y) - canvas.origin.1) * canvas.metrics.height;
        let key = GeometryKey {
            width,
            cell_width: canvas.metrics.width,
            cell_height: canvas.metrics.height,
            active: tab.active,
        };
        let (cached, blend_extent) = self.geometry(key, height, bottom);
        self.layers.last_mut().unwrap().blend_extent = blend_extent;
        let geometry = match cached {
            Some(index) => &self.geometry_cache[index].coverage,
            None => &self.geometry_scratch,
        };
        // Clip before ownership so hidden geometry cannot supply transition ink.
        // Project every tab's baseline footprint through the bottom-transition
        // rows: an inactive '+' occludes a lower selected fade without emitting
        // a fade of its own.
        let clip_top = (i32::from(tab.clip.y) - canvas.origin.1) * canvas.metrics.height;
        let clip_bottom = (i32::from(tab.clip.bottom()) - canvas.origin.1) * canvas.metrics.height;
        for px in layer.left.max(origin_x)..layer.right.min(origin_x + width) {
            let x = px - origin_x;
            for py in origin_y.max(clip_top).max(0)
                ..(origin_y + height + BOTTOM_RADIUS)
                    .min(clip_bottom)
                    .min(header_height)
            {
                let y = py - origin_y;
                let coverage = if y < height {
                    geometry[(y * width + x) as usize]
                } else {
                    TabCoverage::default()
                };
                self.coverage
                    [layer.offset + (py * (layer.right - layer.left) + px - layer.left) as usize] =
                    coverage;
                if coverage.fill != 0 || coverage.outline != 0 || y >= bottom.floor() as i32 {
                    self.owners[(py * canvas.width + px) as usize] = self.layers.len();
                }
            }
        }
        // Oversized tabs use scratch for this draw, never expand the cache.
        if cached.is_none() {
            self.geometry_scratch = Vec::new();
        }
    }

    fn geometry(&mut self, key: GeometryKey, height: i32, bottom: f64) -> (Option<usize>, f64) {
        if let Some(index) = self
            .geometry_cache
            .iter()
            .position(|geometry| geometry.key == key)
        {
            return (Some(index), self.geometry_cache[index].blend_extent);
        }
        let width = key.width;
        let length = (width * height) as usize;
        let bytes = length * std::mem::size_of::<TabCoverage>();
        // Recycle evicted storage on misses; charge actual vector capacity,
        // rather than length, to keep the retained payload within the budget.
        while bytes <= GEOMETRY_CACHE_BYTES
            && !self.geometry_cache.is_empty()
            && (self.geometry_cache.len() >= GEOMETRY_CACHE_ENTRIES
                || self.geometry_bytes + bytes > GEOMETRY_CACHE_BYTES)
        {
            let evicted = self.geometry_cache.remove(0);
            self.geometry_bytes -= evicted.coverage.capacity() * std::mem::size_of::<TabCoverage>();
            if evicted.coverage.capacity() > self.geometry_scratch.capacity() {
                self.geometry_scratch = evicted.coverage;
            }
        }
        self.geometry_scratch.clear();
        self.geometry_scratch.reserve_exact(length);
        self.geometry_scratch.resize(length, TabCoverage::default());
        let top = f64::from(key.cell_height) * TAB_TOP_CELLS;
        // The antialiased outline may occupy the baseline row, never a row
        // below it. Keep the selected fill's separate bottom transition intact.
        let stroke_bottom = bottom.floor() as i32 + 1;
        let right = f64::from(width);
        let shoulder = (f64::from(key.cell_width) * 3.0).min(right / 2.0);
        self.path.clear();
        // Tangents are horizontal at crown and baseline; the cubic itself
        // supplies the shoulder, without separate diagonal or border fragments.
        for step in 0..=48 {
            self.path.push(cubic(
                (0.0, bottom),
                (shoulder * 0.5, bottom),
                (shoulder * 0.4, top),
                (shoulder, top),
                f64::from(step) / 48.0,
            ));
        }
        for step in 0..=48 {
            self.path.push(cubic(
                (right - shoulder, top),
                (right - shoulder * 0.4, top),
                (right - shoulder * 0.5, bottom),
                (right, bottom),
                f64::from(step) / 48.0,
            ));
        }
        self.path_distances.clear();
        self.path_distances.push(0.0);
        for edge in self.path.windows(2) {
            let distance = (edge[1].0 - edge[0].0).hypot(edge[1].1 - edge[0].1);
            self.path_distances
                .push(self.path_distances.last().copied().unwrap() + distance);
        }
        let blend_extent = self.path_distances[48] / 3.0;
        let length = (width * height) as usize;
        self.fill.resize(length, 0);
        self.fill.fill(0);
        self.stroke.resize(length, 0);
        self.stroke.fill(0);
        // Convex horizontal scanlines fill the closed silhouette at 4x coverage.
        for sy in 0..height * SAMPLES {
            let y = (f64::from(sy) + 0.5) / f64::from(SAMPLES);
            let fill_bottom = bottom + if key.active { STROKE_RADIUS } else { 0.0 };
            if y < top || y > fill_bottom {
                continue;
            }
            // The selected tab replaces the baseline through its open edge.
            // Extend only the fill by the existing stroke radius; its vertical
            // bottom transition is separate from the crisp shoulder coverage.
            let mut left = if y >= bottom { 0.0 } else { f64::INFINITY };
            let mut right = if y >= bottom {
                f64::from(width)
            } else {
                f64::NEG_INFINITY
            };
            for edge in self.path.windows(2) {
                let (a, b) = (edge[0], edge[1]);
                if (a.1 <= y && y < b.1) || (b.1 <= y && y < a.1) {
                    let x = a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1);
                    left = left.min(x);
                    right = right.max(x);
                }
            }
            if !left.is_finite() {
                continue;
            }
            let start = ((left * f64::from(SAMPLES) - 0.5).ceil() as i32).max(0);
            let end = ((right * f64::from(SAMPLES) - 0.5).ceil() as i32).min(width * SAMPLES);
            for sx in start..end {
                self.fill[((sy / SAMPLES) * width + sx / SAMPLES) as usize] |=
                    1 << ((sy % SAMPLES) * SAMPLES + sx % SAMPLES);
            }
        }
        // Stroke the same path as one union of subpixel coverage masks. Segment
        // joins cannot leave holes or accumulate a darker seam.
        for edge in self.path.windows(2) {
            let (a, b) = (edge[0], edge[1]);
            let dx = b.0 - a.0;
            let dy = b.1 - a.1;
            let length_squared = dx * dx + dy * dy;
            if length_squared < 1e-12 {
                continue;
            }
            let left = ((a.0.min(b.0) - STROKE_RADIUS).floor() as i32).max(0);
            let right = ((a.0.max(b.0) + STROKE_RADIUS).ceil() as i32).min(width);
            let top = ((a.1.min(b.1) - STROKE_RADIUS).floor() as i32).max(0);
            let bottom = ((a.1.max(b.1) + STROKE_RADIUS).ceil() as i32).min(stroke_bottom);
            for sy in top * SAMPLES..bottom * SAMPLES {
                for sx in left * SAMPLES..right * SAMPLES {
                    let x = (f64::from(sx) + 0.5) / f64::from(SAMPLES);
                    let y = (f64::from(sy) + 0.5) / f64::from(SAMPLES);
                    let t = (((x - a.0) * dx + (y - a.1) * dy) / length_squared).clamp(0.0, 1.0);
                    if (x - a.0 - t * dx).powi(2) + (y - a.1 - t * dy).powi(2)
                        <= STROKE_RADIUS.powi(2)
                    {
                        self.stroke[((sy / SAMPLES) * width + sx / SAMPLES) as usize] |=
                            1 << ((sy % SAMPLES) * SAMPLES + sx % SAMPLES);
                    }
                }
            }
        }

        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) as usize;
                let fill = self.fill[index];
                let outline = self.stroke[index];
                let mut travel = 0.0;
                if outline != 0 {
                    let point = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                    let mut closest = f64::INFINITY;
                    for (edge_index, edge) in self.path.windows(2).enumerate() {
                        let (a, b) = (edge[0], edge[1]);
                        let dx = b.0 - a.0;
                        let dy = b.1 - a.1;
                        let length_squared = dx * dx + dy * dy;
                        if length_squared < 1e-12 {
                            continue;
                        }
                        let t = (((point.0 - a.0) * dx + (point.1 - a.1) * dy) / length_squared)
                            .clamp(0.0, 1.0);
                        let distance =
                            (point.0 - a.0 - t * dx).powi(2) + (point.1 - a.1 - t * dy).powi(2);
                        if distance < closest {
                            closest = distance;
                            let along = self.path_distances[edge_index]
                                + t * (self.path_distances[edge_index + 1]
                                    - self.path_distances[edge_index]);
                            travel = along.min(self.path_distances.last().unwrap() - along) as f32;
                        }
                    }
                }

                self.geometry_scratch[index] = TabCoverage {
                    fill,
                    outline,
                    travel,
                };
            }
        }
        let bytes = self.geometry_scratch.capacity() * std::mem::size_of::<TabCoverage>();
        if bytes > GEOMETRY_CACHE_BYTES {
            return (None, blend_extent);
        }
        while self.geometry_bytes + bytes > GEOMETRY_CACHE_BYTES {
            let evicted = self.geometry_cache.remove(0);
            self.geometry_bytes -= evicted.coverage.capacity() * std::mem::size_of::<TabCoverage>();
        }
        self.geometry_bytes += bytes;
        let index = self.geometry_cache.len();
        self.geometry_cache.push(TabGeometry {
            key,
            coverage: std::mem::take(&mut self.geometry_scratch),
            blend_extent,
        });
        (Some(index), blend_extent)
    }
}

/// Header segments share the tabs' pixel baseline, avoiding font-dependent boxes.
/// Label cutouts preserve the same terminal-native font and animation as the footer.
pub(super) fn paint_buttons(
    raster: &mut TabRaster,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    buttons: &[super::super::HeaderButton],
    exclusion: Rect,
) {
    for button in buttons {
        let [dx, dy, right, bottom] = button.pixel_edges;
        let width = i32::from(button.rect.width) * canvas.metrics.width + right - dx;
        let height = i32::from(button.rect.height) * canvas.metrics.height + bottom - dy;
        if width <= 0 || height <= 0 { continue; }
        let ox = (i32::from(button.rect.x) - canvas.origin.0) * canvas.metrics.width + dx;
        let oy = (i32::from(button.rect.y) - canvas.origin.1) * canvas.metrics.height + dy;
        if ox >= canvas.width || oy >= canvas.height || ox + width <= 0 || oy + height <= 0 {
            continue;
        }
        let compact = button.rect.height == 1;
        let left = if compact {
            1.0
        } else {
            f64::from(canvas.metrics.width) / 2.0
        };
        let right = f64::from(width) - left;
        let top = if compact {
            1.0
        } else {
            f64::from(canvas.metrics.height) * 0.5
        };
        let bottom = f64::from(height) - top;
        let center_x = (left + right) / 2.0;
        let center_y = (top + bottom) / 2.0;
        let half_width = (right - left) / 2.0;
        let half_height = (bottom - top) / 2.0;
        let radius = 4.0_f64.min(half_width).min(half_height);
        let fill = if button.background == Color::Reset {
            terminal[DEFAULT_BACKGROUND]
        } else {
            rgb(button.background, terminal)
        };
        let stroke = rgb(button.border, terminal);
        let key = ControlGeometryKey {
            kind: ControlMaskKind::Button {
                compact,
                rounded_left: button.rounded_left,
                rounded_right: button.rounded_right,
            },
            width,
            height,
            cell_width: canvas.metrics.width,
            cell_height: canvas.metrics.height,
            density: 1,
        };
        let cached = raster.control_masks.iter().position(|(old, _)| *old == key);
        let mut fresh = (width as usize)
            .checked_mul(height as usize)
            .filter(|&size| cached.is_none() && size <= CONTROL_CACHE_BYTES / 2)
            .map(Vec::with_capacity);
        // Resolve solid inks lazily, at their first visible full-coverage
        // pixel, so clipping and row-major palette allocation stay unchanged.
        let mut fill_ink = None;
        let mut stroke_ink = None;
        // Between the rounded ends, samples more than one pixel inside
        // every straight edge are entirely fill. Native label and overlay
        // cutouts split that scanline into at most three visible spans.
        let middle = ((left + radius + 1.0).ceil() as i32).max(3)
            ..((right - radius - 1.0).floor() as i32).min(width - 3);
        let cutout = |rect: Rect| (
            (i32::from(rect.x) - canvas.origin.0) * canvas.metrics.width,
            (i32::from(rect.right()) - canvas.origin.0) * canvas.metrics.width,
            (i32::from(rect.y) - canvas.origin.1) * canvas.metrics.height,
            (i32::from(rect.bottom()) - canvas.origin.1) * canvas.metrics.height,
        );
        let label = cutout(button.label);
        let overlay = cutout(exclusion);
        for y in 0..height {
            if f64::from(y + 1) < top - STROKE_RADIUS || f64::from(y) > bottom + STROKE_RADIUS {
                if let Some(mask) = &mut fresh { mask.resize(mask.len() + width as usize, [0, 0]); }
                continue;
            }
            let solid = f64::from(y) >= top + 1.0 && f64::from(y + 1) <= bottom - 1.0;
            let mut cursor = 0;
            while cursor < width {
                let x = cursor;
                cursor += 1;
                if solid && x == middle.start && x < middle.end {
                    cursor = middle.end;
                    if let Some(mask) = &mut fresh { mask.resize(mask.len() + (cursor - x) as usize, [16, 0]); }
                    let py = oy + y;
                    if py >= canvas.clip.1.max(0) && py < canvas.clip.3.min(canvas.height) {
                        let mut start = (ox + x).max(canvas.clip.0.max(0));
                        let end = (ox + cursor).min(canvas.clip.2.min(canvas.width));
                        let mut holes = [overlay, label];
                        if button.center_contents || (compact && !(3..height - 3).contains(&y)) {
                            holes[1] = (0, 0, 0, 0);
                        }
                        holes.sort_unstable_by_key(|h| h.0);
                        for (left, right, top, bottom) in holes.into_iter().chain([(end, end, py, py + 1)]) {
                            if py < top || py >= bottom || right <= start { continue; }
                            let stop = left.min(end);
                            if start < stop {
                                let ink = *fill_ink.get_or_insert_with(|| palette.index(fill, false));
                                let d = canvas.density;
                                for sy in py * d..(py + 1) * d { canvas.span(start * d, stop * d, sy, ink); }
                            }
                            start = start.max(right);
                        }
                    }
                    continue;
                }
                let px = ox + x;
                let py = oy + y;
                let clipped = !(0..canvas.width).contains(&px)
                    || !(0..canvas.height).contains(&py)
                    || px < canvas.clip.0
                    || px >= canvas.clip.2
                    || py < canvas.clip.1
                    || py >= canvas.clip.3
                    || (!button.center_contents
                        && excluded(canvas, px, py, button.label)
                        && (!compact || (x >= 3 && x < width - 3 && y >= 3 && y < height - 3)))
                    || excluded(canvas, px, py, exclusion);
                if clipped && fresh.is_none() {
                    continue;
                }
                let mut fill_coverage = 0;
                let mut stroke_coverage = 0;
                if let Some(index) = cached {
                    let mask = raster.control_masks[index].1[(y * width + x) as usize];
                    fill_coverage = u32::from(mask[0]);
                    stroke_coverage = u32::from(mask[1]);
                } else {
                    for sy in 0..SAMPLES {
                        for sx in 0..SAMPLES {
                            let fx = f64::from(x) + (f64::from(sx) + 0.5) / f64::from(SAMPLES);
                            let fy = f64::from(y) + (f64::from(sy) + 0.5) / f64::from(SAMPLES);
                            let round = if fx < center_x {
                                button.rounded_left
                            } else {
                                button.rounded_right
                            };
                            let r = if round { radius } else { 0.0 };
                            let dx = (fx - center_x).abs() - half_width + r;
                            let dy = (fy - center_y).abs() - half_height + r;
                            // Only corners need a hypotenuse. On straight sides
                            // and inside the rectangle, the exact distance is max.
                            let distance = if dx <= 0.0 || dy <= 0.0 {
                                dx.max(dy)
                            } else {
                                dx.hypot(dy)
                            } - r;
                            if distance.abs() <= STROKE_RADIUS {
                                stroke_coverage += 1;
                            } else if distance < 0.0 {
                                fill_coverage += 1;
                            }
                        }
                    }
                    if let Some(mask) = &mut fresh {
                        // Cache geometry before label/viewport exclusions so
                        // moving or uncovering a control cannot reuse a hole.
                        mask.push([fill_coverage as u8, stroke_coverage as u8]);
                    }
                }
                if clipped || (fill_coverage == 0 && stroke_coverage == 0) {
                    continue;
                }
                let color = if fill_coverage == 16 {
                    *fill_ink.get_or_insert_with(|| palette.index(fill, false))
                } else if stroke_coverage == 16 {
                    *stroke_ink.get_or_insert_with(|| palette.index(stroke, false))
                } else {
                    let under = background(canvas, palette, terminal, px, py);
                    let color = std::array::from_fn(|i| {
                        ((u32::from(under[i]) * (16 - fill_coverage - stroke_coverage)
                            + u32::from(fill[i]) * fill_coverage
                            + u32::from(stroke[i]) * stroke_coverage
                            + 8)
                            / 16) as u8
                    });
                    palette.index(color, false)
                };
                canvas.stamp(px, py, color);
            }
        }
        if let Some(mask) = fresh {
            raster.retain_control_mask(key, mask);
        }
    }
}

/// Small outline controls are vectors, not font glyphs or private-use symbols.
pub(super) fn paint_icons(
    raster: &mut TabRaster,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    icons: &[super::super::Icon],
    exclusion: Rect,
) {
    use super::super::IconKind;
    for icon in icons {
        let segments: &[(f64, f64, f64, f64)] = match icon.kind {
            // Lucide coffee and keyboard geometry, in the same vector renderer
            // as the existing header icons. Curved corners are sampled below.
            IconKind::Bot | IconKind::BotCompact => &[
                (12.0 / 24.0, 8.0 / 24.0, 12.0 / 24.0, 4.0 / 24.0),
                (12.0 / 24.0, 4.0 / 24.0, 8.0 / 24.0, 4.0 / 24.0),
                (6.0 / 24.0, 8.0 / 24.0, 18.0 / 24.0, 8.0 / 24.0),
                (20.0 / 24.0, 10.0 / 24.0, 20.0 / 24.0, 18.0 / 24.0),
                (18.0 / 24.0, 20.0 / 24.0, 6.0 / 24.0, 20.0 / 24.0),
                (4.0 / 24.0, 18.0 / 24.0, 4.0 / 24.0, 10.0 / 24.0),
                (2.0 / 24.0, 12.0 / 24.0, 2.0 / 24.0, 16.0 / 24.0),
                (22.0 / 24.0, 12.0 / 24.0, 22.0 / 24.0, 16.0 / 24.0),
                (9.0 / 24.0, 13.0 / 24.0, 9.0 / 24.0, 15.0 / 24.0),
                (15.0 / 24.0, 13.0 / 24.0, 15.0 / 24.0, 15.0 / 24.0),
            ],
            IconKind::Coffee => &[
                (10.0 / 24.0, 2.0 / 24.0, 10.0 / 24.0, 4.0 / 24.0),
                (14.0 / 24.0, 2.0 / 24.0, 14.0 / 24.0, 4.0 / 24.0),
                (6.0 / 24.0, 2.0 / 24.0, 6.0 / 24.0, 4.0 / 24.0),
                (4.0 / 24.0, 8.0 / 24.0, 18.0 / 24.0, 8.0 / 24.0),
                (17.0 / 24.0, 9.0 / 24.0, 17.0 / 24.0, 17.0 / 24.0),
                (13.0 / 24.0, 21.0 / 24.0, 7.0 / 24.0, 21.0 / 24.0),
                (3.0 / 24.0, 17.0 / 24.0, 3.0 / 24.0, 9.0 / 24.0),
                (18.0 / 24.0, 16.0 / 24.0, 17.0 / 24.0, 16.0 / 24.0),
            ],
            IconKind::Keyboard => &[
                (10.0 / 24.0, 8.0 / 24.0, 10.01 / 24.0, 8.0 / 24.0),
                (12.0 / 24.0, 12.0 / 24.0, 12.01 / 24.0, 12.0 / 24.0),
                (14.0 / 24.0, 8.0 / 24.0, 14.01 / 24.0, 8.0 / 24.0),
                (16.0 / 24.0, 12.0 / 24.0, 16.01 / 24.0, 12.0 / 24.0),
                (18.0 / 24.0, 8.0 / 24.0, 18.01 / 24.0, 8.0 / 24.0),
                (6.0 / 24.0, 8.0 / 24.0, 6.01 / 24.0, 8.0 / 24.0),
                (8.0 / 24.0, 12.0 / 24.0, 8.01 / 24.0, 12.0 / 24.0),
                (7.0 / 24.0, 16.0 / 24.0, 17.0 / 24.0, 16.0 / 24.0),
                (4.0 / 24.0, 4.0 / 24.0, 20.0 / 24.0, 4.0 / 24.0),
                (22.0 / 24.0, 6.0 / 24.0, 22.0 / 24.0, 18.0 / 24.0),
                (20.0 / 24.0, 20.0 / 24.0, 4.0 / 24.0, 20.0 / 24.0),
                (2.0 / 24.0, 18.0 / 24.0, 2.0 / 24.0, 6.0 / 24.0),
            ],
            IconKind::Calendar => &[
                (0.08, 0.20, 0.92, 0.20), (0.92, 0.20, 0.92, 0.91),
                (0.92, 0.91, 0.08, 0.91), (0.08, 0.91, 0.08, 0.20),
                (0.30, 0.05, 0.30, 0.34), (0.70, 0.05, 0.70, 0.34),
                (0.36, 0.50, 0.64, 0.50), (0.50, 0.50, 0.50, 0.66),
            ],
            IconKind::FastForward => &[
                (0.06, 0.15, 0.49, 0.50), (0.49, 0.50, 0.06, 0.85),
                (0.06, 0.85, 0.06, 0.15), (0.52, 0.15, 0.95, 0.50),
                (0.95, 0.50, 0.52, 0.85), (0.52, 0.85, 0.52, 0.15),
            ],
            IconKind::Database => &[
                (0.10, 0.20, 0.22, 0.09), (0.22, 0.09, 0.50, 0.04),
                (0.50, 0.04, 0.78, 0.09), (0.78, 0.09, 0.90, 0.20),
                (0.90, 0.20, 0.78, 0.32), (0.78, 0.32, 0.50, 0.37),
                (0.50, 0.37, 0.22, 0.32), (0.22, 0.32, 0.10, 0.20),
                (0.10, 0.20, 0.10, 0.80), (0.90, 0.20, 0.90, 0.80),
                (0.10, 0.50, 0.22, 0.61), (0.22, 0.61, 0.50, 0.66),
                (0.50, 0.66, 0.78, 0.61), (0.78, 0.61, 0.90, 0.50),
                (0.10, 0.80, 0.22, 0.91), (0.22, 0.91, 0.50, 0.96),
                (0.50, 0.96, 0.78, 0.91), (0.78, 0.91, 0.90, 0.80),
            ],
            IconKind::ChevronLeft => &[(0.61, 0.26, 0.37, 0.50), (0.37, 0.50, 0.61, 0.74)],
            IconKind::Document => &[
                (0.19, 0.05, 0.60, 0.05), (0.60, 0.05, 0.84, 0.31),
                (0.84, 0.31, 0.84, 0.95), (0.84, 0.95, 0.19, 0.95),
                (0.19, 0.95, 0.19, 0.05), (0.60, 0.05, 0.60, 0.31),
                (0.60, 0.31, 0.84, 0.31), (0.33, 0.54, 0.70, 0.54),
                (0.33, 0.72, 0.63, 0.72),
            ],
            IconKind::Save => &[
                (0.15, 0.12, 0.72, 0.12),
                (0.72, 0.12, 0.88, 0.28),
                (0.88, 0.28, 0.88, 0.88),
                (0.88, 0.88, 0.15, 0.88),
                (0.15, 0.88, 0.15, 0.12),
                (0.32, 0.12, 0.32, 0.40),
                (0.32, 0.40, 0.68, 0.40),
                (0.68, 0.40, 0.68, 0.12),
                (0.32, 0.88, 0.32, 0.62),
                (0.32, 0.62, 0.70, 0.62),
                (0.70, 0.62, 0.70, 0.88),
            ],
            IconKind::Load => &[
                (0.10, 0.32, 0.10, 0.18),
                (0.10, 0.18, 0.38, 0.18),
                (0.38, 0.18, 0.48, 0.32),
                (0.48, 0.32, 0.90, 0.32),
                (0.90, 0.32, 0.78, 0.85),
                (0.78, 0.85, 0.10, 0.85),
                (0.10, 0.85, 0.10, 0.32),
                (0.10, 0.50, 0.86, 0.50),
            ],
            IconKind::Kanban => &[
                (0.12, 0.15, 0.88, 0.15),
                (0.88, 0.15, 0.88, 0.85),
                (0.88, 0.85, 0.12, 0.85),
                (0.12, 0.85, 0.12, 0.15),
                (0.37, 0.15, 0.37, 0.85),
                (0.63, 0.15, 0.63, 0.85),
                (0.21, 0.32, 0.28, 0.32),
                (0.46, 0.48, 0.54, 0.48),
                (0.72, 0.32, 0.79, 0.32),
            ],
            IconKind::Graph => &[
                (0.40, 0.10, 0.60, 0.10),
                (0.60, 0.10, 0.60, 0.32),
                (0.60, 0.32, 0.40, 0.32),
                (0.40, 0.32, 0.40, 0.10),
                (0.50, 0.32, 0.50, 0.50),
                (0.20, 0.50, 0.80, 0.50),
                (0.20, 0.50, 0.20, 0.67),
                (0.80, 0.50, 0.80, 0.67),
                (0.10, 0.67, 0.30, 0.67),
                (0.30, 0.67, 0.30, 0.88),
                (0.30, 0.88, 0.10, 0.88),
                (0.10, 0.88, 0.10, 0.67),
                (0.70, 0.67, 0.90, 0.67),
                (0.90, 0.67, 0.90, 0.88),
                (0.90, 0.88, 0.70, 0.88),
                (0.70, 0.88, 0.70, 0.67),
            ],
            IconKind::TaskLoop => &[(0.86, 0.08, 0.86, 0.34), (0.86, 0.34, 0.60, 0.34)],
            IconKind::TaskPerson => &[
                (0.34, 0.42, 0.28, 0.76),
                (0.28, 0.76, 0.15, 0.91),
                (0.15, 0.91, 0.85, 0.91),
                (0.85, 0.91, 0.72, 0.76),
                (0.72, 0.76, 0.66, 0.42),
                (0.27, 0.42, 0.73, 0.42),
                (0.28, 0.76, 0.72, 0.76),
            ],
            IconKind::TaskMessage => &[
                (0.13, 0.12, 0.87, 0.12),
                (0.87, 0.12, 0.87, 0.72),
                (0.87, 0.72, 0.43, 0.72),
                (0.43, 0.72, 0.13, 0.92),
                (0.13, 0.92, 0.13, 0.12),
                (0.30, 0.33, 0.70, 0.33),
                (0.30, 0.51, 0.61, 0.51),
            ],
            IconKind::New => &[(0.50, 0.16, 0.50, 0.84), (0.16, 0.50, 0.84, 0.50)],
            IconKind::Connect => &[
                (0.12, 0.55, 0.12, 0.78),
                (0.12, 0.78, 0.35, 0.88),
                (0.35, 0.88, 0.58, 0.65),
                (0.58, 0.65, 0.58, 0.42),
                (0.42, 0.58, 0.42, 0.35),
                (0.42, 0.35, 0.65, 0.12),
                (0.65, 0.12, 0.88, 0.22),
                (0.88, 0.22, 0.88, 0.45),
                (0.88, 0.45, 0.65, 0.68),
                (0.12, 0.55, 0.35, 0.32),
                (0.35, 0.65, 0.65, 0.35),
            ],
            IconKind::Edit => &[
                (0.16, 0.84, 0.23, 0.59),
                (0.23, 0.59, 0.68, 0.14),
                (0.68, 0.14, 0.86, 0.32),
                (0.86, 0.32, 0.41, 0.77),
                (0.41, 0.77, 0.16, 0.84),
                (0.58, 0.24, 0.76, 0.42),
                (0.23, 0.59, 0.41, 0.77),
            ],
            IconKind::Layers => &[
                (0.05, 0.29, 0.50, 0.07), (0.50, 0.07, 0.95, 0.29),
                (0.95, 0.29, 0.50, 0.52), (0.50, 0.52, 0.05, 0.29),
                (0.05, 0.51, 0.50, 0.74), (0.50, 0.74, 0.95, 0.51),
                (0.05, 0.73, 0.50, 0.95), (0.50, 0.95, 0.95, 0.73),
            ],
            IconKind::Cube => &[
                (0.08, 0.27, 0.50, 0.06), (0.50, 0.06, 0.92, 0.27),
                (0.92, 0.27, 0.50, 0.49), (0.50, 0.49, 0.08, 0.27),
                (0.08, 0.27, 0.08, 0.72), (0.08, 0.72, 0.50, 0.94),
                (0.50, 0.94, 0.92, 0.72), (0.92, 0.72, 0.92, 0.27),
                (0.50, 0.49, 0.50, 0.94),
            ],
            IconKind::Duplicate => &[
                (0.12, 0.64, 0.12, 0.12),
                (0.12, 0.12, 0.64, 0.12),
                (0.64, 0.12, 0.64, 0.30),
                (0.12, 0.64, 0.30, 0.64),
                (0.34, 0.34, 0.88, 0.34),
                (0.88, 0.34, 0.88, 0.88),
                (0.88, 0.88, 0.34, 0.88),
                (0.34, 0.88, 0.34, 0.34),
            ],
            IconKind::Delete => &[
                (0.14, 0.28, 0.86, 0.28),
                (0.36, 0.28, 0.36, 0.12),
                (0.36, 0.12, 0.64, 0.12),
                (0.64, 0.12, 0.64, 0.28),
                (0.24, 0.28, 0.29, 0.88),
                (0.29, 0.88, 0.71, 0.88),
                (0.71, 0.88, 0.76, 0.28),
                (0.42, 0.43, 0.42, 0.72),
                (0.58, 0.43, 0.58, 0.72),
            ],
            IconKind::Orchestrate => &[
                (0.12, 0.78, 0.62, 0.28),
                (0.62, 0.28, 0.74, 0.40),
                (0.74, 0.40, 0.24, 0.90),
                (0.24, 0.90, 0.12, 0.78),
                (0.51, 0.39, 0.63, 0.51),
                (0.27, 0.09, 0.27, 0.39),
                (0.12, 0.24, 0.42, 0.24),
                (0.81, 0.61, 0.81, 0.87),
                (0.68, 0.74, 0.94, 0.74),
            ],
            IconKind::Refresh => &[
                (0.82, 0.37, 0.68, 0.18),
                (0.68, 0.18, 0.40, 0.14),
                (0.40, 0.14, 0.19, 0.30),
                (0.19, 0.30, 0.14, 0.53),
                (0.14, 0.53, 0.25, 0.76),
                (0.25, 0.76, 0.50, 0.86),
                (0.50, 0.86, 0.75, 0.76),
                (0.75, 0.76, 0.86, 0.56),
                (0.82, 0.13, 0.82, 0.37),
                (0.82, 0.37, 0.58, 0.37),
            ],
            IconKind::Search => &[(0.69, 0.69, 0.88, 0.88)],
            IconKind::Broom => &[
                (0.52, 0.45, 0.86, 0.08), // handle
                (0.38, 0.38, 0.65, 0.60),
                (0.65, 0.60, 0.43, 0.93),
                (0.43, 0.93, 0.08, 0.65),
                (0.08, 0.65, 0.38, 0.38),
                (0.29, 0.47, 0.57, 0.71), // binding and bristles
                (0.34, 0.61, 0.21, 0.75),
                (0.44, 0.69, 0.32, 0.83),
            ],
            // Lucide rotate-cw-square / rotate-ccw-square, in the same
            // 24-unit geometry as Coffee and Keyboard.
            IconKind::RotateClockwise => &[
                (12.0 / 24.0, 5.0 / 24.0, 6.0 / 24.0, 5.0 / 24.0),
                (4.0 / 24.0, 7.0 / 24.0, 4.0 / 24.0, 10.0 / 24.0),
                (9.0 / 24.0, 8.0 / 24.0, 12.0 / 24.0, 5.0 / 24.0),
                (12.0 / 24.0, 5.0 / 24.0, 9.0 / 24.0, 2.0 / 24.0),
                (4.0 / 24.0, 14.0 / 24.0, 4.0 / 24.0, 18.0 / 24.0),
                (6.0 / 24.0, 20.0 / 24.0, 18.0 / 24.0, 20.0 / 24.0),
                (20.0 / 24.0, 18.0 / 24.0, 20.0 / 24.0, 7.0 / 24.0),
                (18.0 / 24.0, 5.0 / 24.0, 16.0 / 24.0, 5.0 / 24.0),
            ],
            IconKind::RotateCounterclockwise => &[
                (20.0 / 24.0, 9.0 / 24.0, 20.0 / 24.0, 7.0 / 24.0),
                (18.0 / 24.0, 5.0 / 24.0, 12.0 / 24.0, 5.0 / 24.0),
                (15.0 / 24.0, 2.0 / 24.0, 12.0 / 24.0, 5.0 / 24.0),
                (12.0 / 24.0, 5.0 / 24.0, 15.0 / 24.0, 8.0 / 24.0),
                (20.0 / 24.0, 13.0 / 24.0, 20.0 / 24.0, 18.0 / 24.0),
                (18.0 / 24.0, 20.0 / 24.0, 6.0 / 24.0, 20.0 / 24.0),
                (4.0 / 24.0, 18.0 / 24.0, 4.0 / 24.0, 7.0 / 24.0),
                (6.0 / 24.0, 5.0 / 24.0, 8.0 / 24.0, 5.0 / 24.0),
            ],
            IconKind::Completion(_)
            | IconKind::Target
            | IconKind::UsagePie(_)
            | IconKind::Radio(_)
            | IconKind::ColorSwatch
            | IconKind::Checkbox(_) => &[],
            IconKind::Decisions => &[(0.50, 0.14, 0.50, 0.60), (0.50, 0.78, 0.50, 0.84)],
            IconKind::Minimize => &[(0.20, 0.70, 0.80, 0.70)],
            IconKind::Maximize => &[
                (0.20, 0.20, 0.80, 0.20),
                (0.80, 0.20, 0.80, 0.80),
                (0.80, 0.80, 0.20, 0.80),
                (0.20, 0.80, 0.20, 0.20),
            ],
            IconKind::Close => &[(0.23, 0.23, 0.77, 0.77), (0.77, 0.23, 0.23, 0.77)],
        };
        // Arc centers/radii use Lucide's 24-unit view box. Signs restrict each
        // circle to its authored quadrant (zero leaves that axis unrestricted).
        let arcs: &[(f64, f64, f64, f64, f64)] = match icon.kind {
            IconKind::Bot | IconKind::BotCompact => &[
                (6.0, 10.0, 2.0, -1.0, -1.0),
                (18.0, 10.0, 2.0, 1.0, -1.0),
                (18.0, 18.0, 2.0, 1.0, 1.0),
                (6.0, 18.0, 2.0, -1.0, 1.0),
            ],
            IconKind::TaskLoop => &[(12.0, 12.0, 9.0, 0.0, 0.0)],
            IconKind::Target => &[
                (12.0, 12.0, 10.0, 0.0, 0.0),
                (12.0, 12.0, 6.0, 0.0, 0.0),
                (12.0, 12.0, 2.0, 0.0, 0.0),
            ],
            IconKind::Search => &[(10.5, 10.5, 7.5, 0.0, 0.0)],
            IconKind::RotateClockwise | IconKind::RotateCounterclockwise => &[
                (6.0, 7.0, 2.0, -1.0, -1.0),
                (18.0, 7.0, 2.0, 1.0, -1.0),
                (6.0, 18.0, 2.0, -1.0, 1.0),
                (18.0, 18.0, 2.0, 1.0, 1.0),
            ],
            IconKind::TaskPerson => &[(12.0, 5.5, 4.0, 0.0, 0.0)],
            IconKind::Coffee => &[
                (16.0, 9.0, 1.0, 1.0, -1.0),
                (13.0, 17.0, 4.0, 1.0, 1.0),
                (7.0, 17.0, 4.0, -1.0, 1.0),
                (4.0, 9.0, 1.0, -1.0, -1.0),
                (18.0, 12.0, 4.0, 1.0, 0.0),
            ],
            IconKind::Keyboard => &[
                (4.0, 6.0, 2.0, -1.0, -1.0),
                (20.0, 6.0, 2.0, 1.0, -1.0),
                (20.0, 18.0, 2.0, 1.0, 1.0),
                (4.0, 18.0, 2.0, -1.0, 1.0),
            ],
            _ => &[],
        };
        let width = i32::from(icon.rect.width) * canvas.metrics.width;
        let height = i32::from(icon.rect.height) * canvas.metrics.height;
        let ox = (i32::from(icon.rect.x) - canvas.origin.0) * canvas.metrics.width;
        let oy = (i32::from(icon.rect.y) - canvas.origin.1) * canvas.metrics.height;
        if ox >= canvas.width || oy >= canvas.height || ox + width <= 0 || oy + height <= 0 {
            continue;
        }
        let ink = rgb(icon.color, terminal);
        let gradient = icon
            .gradient
            .map(|colors| colors.map(|color| rgb(color, terminal)));
        let base = if icon.background == Color::Reset {
            terminal[DEFAULT_BACKGROUND]
        } else {
            rgb(icon.background, terminal)
        };
        let track = blend(base, ink, 4);
        let radius = f64::from(width.min(height)) * 0.39;
        // Canonical headings explicitly request AGENTS sizing within supplied bounds.
        let compact_heading = icon.heading
            || icon.kind == IconKind::BotCompact
            || (matches!(icon.kind, IconKind::New | IconKind::Connect) && icon.rect.height > 1);
        let icon_size = f64::from(
            if icon.heading
                || icon.kind == IconKind::Close
                || (matches!(
                    icon.kind,
                    IconKind::Bot | IconKind::BotCompact | IconKind::New | IconKind::Connect
                ) && icon.rect.height > 1)
            {
                width.min(height)
            } else {
                width.min(height).min(canvas.metrics.width * 2)
            },
        ) * if compact_heading {
            0.64
        } else if matches!(
            icon.kind,
            IconKind::TaskLoop | IconKind::TaskPerson | IconKind::TaskMessage
        ) {
            1.0
        } else {
            0.80
        };
        let inset_x = (f64::from(width) - icon_size) / 2.0;
        let inset_y = (f64::from(height) - icon_size) / 2.0;
        let density = canvas.density;
        let key = ControlGeometryKey {
            kind: ControlMaskKind::Icon(icon.kind, icon.heading),
            width,
            height,
            cell_width: canvas.metrics.width,
            cell_height: canvas.metrics.height,
            density,
        };
        let cached = raster.control_masks.iter().position(|(old, _)| *old == key);
        let mask_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|size| size.checked_mul(density as usize))
            .and_then(|size| size.checked_mul(density as usize));
        let mut fresh = mask_len
            .filter(|&size| cached.is_none() && size <= CONTROL_CACHE_BYTES / 2)
            .map(Vec::with_capacity);
        for y in 0..height * density {
            for x in 0..width * density {
                let mut coverage = 0;
                let mut track_coverage = 0;
                if let Some(index) = cached {
                    let mask = raster.control_masks[index].1[(y * width * density + x) as usize];
                    coverage = u32::from(mask[0]);
                    track_coverage = u32::from(mask[1]);
                } else {
                    for sy in 0..SAMPLES {
                        for sx in 0..SAMPLES {
                            let px = (f64::from(x) + (f64::from(sx) + 0.5) / f64::from(SAMPLES))
                                / f64::from(density);
                            let py = (f64::from(y) + (f64::from(sy) + 0.5) / f64::from(SAMPLES))
                                / f64::from(density);
                            if icon.kind == IconKind::ColorSwatch {
                                let half = f64::from(width.min(height)) / 2.0;
                                let corner = half.min(4.0);
                                let dx = (px - f64::from(width) / 2.0).abs() - half + corner;
                                let dy = (py - f64::from(height) / 2.0).abs() - half + corner;
                                if dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) <= corner {
                                    coverage += 1;
                                }
                                continue;
                            }
                            if let IconKind::Radio(selected) | IconKind::Checkbox(selected) =
                                icon.kind
                            {
                                let dx = px - f64::from(width) / 2.0;
                                let dy = py - f64::from(height) / 2.0;
                                let radius =
                                    f64::from(width.min(height).min(canvas.metrics.height)) * 0.46;
                                let distance = if matches!(icon.kind, IconKind::Checkbox(_)) {
                                    dx.abs().max(dy.abs())
                                } else {
                                    dx.hypot(dy)
                                };
                                if (distance - radius).abs() <= 0.65
                                    || (selected && distance <= radius * 0.55)
                                {
                                    coverage += 1;
                                }
                                continue;
                            }
                            if let IconKind::UsagePie(percent) = icon.kind {
                                let dx = px - f64::from(width) / 2.0;
                                let dy = py - f64::from(height) / 2.0;
                                let distance = dx.hypot(dy);
                                if distance <= radius {
                                    track_coverage += 1;
                                    let angle = dx.atan2(-dy).rem_euclid(std::f64::consts::TAU);
                                    let filled = percent.is_some_and(|percent| {
                                        percent > 0
                                            && angle
                                                < f64::from(percent.min(100)) / 100.0
                                                    * std::f64::consts::TAU
                                    });
                                    // Unknown timing is a crossed circle, never an
                                    // empty/full wedge that implies a known reset.
                                    let unknown = percent.is_none()
                                        && ((distance - radius).abs() <= 1.0
                                            || (dx + dy).abs() <= 0.8);
                                    if filled || unknown {
                                        coverage += 1;
                                    }
                                }
                                continue;
                            }
                            if let IconKind::Completion(percent) = icon.kind {
                                let dx = px - f64::from(width) / 2.0;
                                let dy = py - f64::from(height) / 2.0;
                                if (dx.hypot(dy) - radius).abs() <= 1.0 {
                                    track_coverage += 1;
                                    let angle = dx.atan2(-dy).rem_euclid(std::f64::consts::TAU);
                                    if percent > 0
                                        && angle
                                            < f64::from(percent.min(100)) / 100.0
                                                * std::f64::consts::TAU
                                    {
                                        coverage += 1;
                                    }
                                }
                            } else if segments.iter().any(|&(ax, ay, bx, by)| {
                                let ax = inset_x + ax * icon_size;
                                let ay = inset_y + ay * icon_size;
                                let dx = inset_x + bx * icon_size - ax;
                                let dy = inset_y + by * icon_size - ay;
                                let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy))
                                    .clamp(0.0, 1.0);
                                (px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2)
                                    <= 0.65_f64.powi(2)
                            }) || arcs.iter().any(|&(cx, cy, r, sx, sy)| {
                                let dx = px - inset_x - cx / 24.0 * icon_size;
                                let dy = py - inset_y - cy / 24.0 * icon_size;
                                dx * sx >= 0.0
                                    && dy * sy >= 0.0
                                    && (dx.hypot(dy) - r / 24.0 * icon_size).abs() <= 0.65
                            }) {
                                coverage += 1;
                            }
                        }
                    }
                    if let Some(mask) = &mut fresh {
                        mask.push([coverage as u8, track_coverage as u8]);
                    }
                }
                if excluded(canvas, ox + x / density, oy + y / density, exclusion) {
                    continue;
                }
                if coverage > 0 || track_coverage > 0 {
                    let ink = gradient.map_or(ink, |[left, right]| {
                        let extent = (width * density - 1).max(1) as u32;
                        let position = x as u32;
                        std::array::from_fn(|i| {
                            ((u32::from(left[i]) * (extent - position)
                                + u32::from(right[i]) * position
                                + extent / 2)
                                / extent) as u8
                        })
                    });
                    let color = if track_coverage > 0 {
                        std::array::from_fn(|i| {
                            ((u32::from(base[i]) * (16 - track_coverage)
                                + u32::from(track[i]) * (track_coverage - coverage)
                                + u32::from(ink[i]) * coverage
                                + 8)
                                / 16) as u8
                        })
                    } else {
                        blend(base, ink, coverage)
                    };
                    canvas.pixel(
                        ox * density + x,
                        oy * density + y,
                        palette.index(color, false),
                    );
                }
            }
        }
        if let Some(mask) = fresh {
            raster.retain_control_mask(key, mask);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{Metrics, TabEdgeCell};
    use super::*;
    use ratatui::buffer::Cell;

    const METRICS: Metrics = Metrics {
        width: 9,
        height: 20,
    };
    const WIDTH: usize = 40 * METRICS.width as usize;
    const TERMINAL: TerminalPalette = {
        let mut colors = [[0; 3]; 18];
        colors[DEFAULT_BACKGROUND] = [11, 17, 23];
        colors
    };
    const BASELINE: Color = Color::Rgb(110, 120, 130);

    #[test]
    fn icon_masks_preserve_position_color_clipping_and_geometry_transitions() {
        use super::super::super::{Icon, IconKind};
        fn draw(raster: &mut TabRaster, frame: usize, clipped: bool) -> (Vec<u16>, Vec<[u8; 3]>) {
            let metrics = Metrics {
                width: 9 + (frame % 2) as i32,
                height: 20,
            };
            let density = 1 + (frame % 3 == 2) as i32;
            let mut pixels = vec![0; (80 * 60 * density * density) as usize];
            let mut palette = Palette::default();
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut pixels,
                width: 80,
                height: 60,
                density,
                metrics,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 80, 60),
            };
            let icon = Icon {
                heading: false,
                rect: Rect::new((frame % 3) as u16, 0, 2, 2),
                kind: match frame % 5 {
                    0 => IconKind::Coffee,
                    1 => IconKind::Keyboard,
                    2 => IconKind::UsagePie(Some(frame as u8)),
                    3 => IconKind::Checkbox(frame % 2 == 0),
                    _ => IconKind::Completion(frame as u8),
                },
                color: Color::Rgb(120 + frame as u8, 150, 210),
                background: Color::Rgb(10, 20 + frame as u8, 30),
                gradient: None,
            };
            let exclusion = if clipped {
                Rect::new(1, 0, 1, 1)
            } else {
                Rect::default()
            };
            paint_icons(
                raster,
                &mut canvas,
                &mut palette,
                &TERMINAL,
                &[icon],
                exclusion,
            );
            (pixels, palette.colors)
        }
        let mut reused = TabRaster::default();
        for frame in (0..70).chain((0..70).rev()) {
            for clipped in [true, false, true] {
                let expected = draw(&mut TabRaster::default(), frame, clipped);
                assert_eq!(
                    draw(&mut reused, frame, clipped),
                    expected,
                    "frame {frame}, clipped {clipped}"
                );
            }
            assert!(reused.control_masks.len() <= CONTROL_CACHE_ENTRIES);
            assert!(reused.control_mask_bytes <= CONTROL_CACHE_BYTES);
        }
    }

    #[test]
    fn button_masks_preserve_uncovered_pixels_and_changed_control_geometry() {
        fn draw(
            raster: &mut TabRaster,
            shifted: bool,
            clipped: bool,
            rounded_left: bool,
            rounded_right: bool,
            pixel_offset_y: i32,
        ) -> Vec<Option<[u8; 3]>> {
            let metrics = Metrics {
                width: 9,
                height: 20,
            };
            let mut pixels = vec![0; 90 * 60];
            let mut palette = Palette::default();
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut pixels,
                width: 90,
                height: 60,
                density: 1,
                metrics,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 90, 60),
            };
            let button = super::super::super::HeaderButton {
                pixel_edges: [0, pixel_offset_y, 0, pixel_offset_y],
                rect: Rect::new(u16::from(shifted), 0, 6, 3),
                label: if clipped {
                    Rect::new(1, 1, 4, 1)
                } else {
                    Rect::default()
                },
                background: if shifted {
                    Color::Rgb(90, 80, 160)
                } else {
                    Color::Rgb(170, 60, 50)
                },
                border: Color::Rgb(220, 225, 240),
                rounded_left,
                rounded_right,
                center_contents: false,
            };
            paint_buttons(
                raster,
                &mut canvas,
                &mut palette,
                &TERMINAL,
                &[button],
                if clipped {
                    Rect::new(0, 0, 2, 3)
                } else {
                    Rect::default()
                },
            );
            pixels
                .into_iter()
                .map(|index| (index != 0).then(|| palette.decoded(index)))
                .collect()
        }
        let mut reused = TabRaster::default();
        for (rounded_left, rounded_right) in [(true, true), (false, true), (true, false)] {
            // The first image omits pixels which the next one must uncover.
            for (shifted, clipped) in [(false, true), (true, false), (false, false)] {
                let actual = draw(
                    &mut reused,
                    shifted,
                    clipped,
                    rounded_left,
                    rounded_right,
                    0,
                );
                let expected = draw(
                    &mut TabRaster::default(),
                    shifted,
                    clipped,
                    rounded_left,
                    rounded_right,
                    0,
                );
                assert_eq!(actual, expected);
            }
        }
        let baseline = draw(&mut TabRaster::default(), false, false, true, true, 0);
        let nudged = draw(&mut TabRaster::default(), false, false, true, true, -5);
        assert_eq!(
            baseline[10 * 90 + 27],
            nudged[5 * 90 + 27],
            "five-pixel nudge moves the upper border without resizing it"
        );
        assert_eq!(
            baseline[50 * 90 + 27],
            nudged[45 * 90 + 27],
            "the lower border follows the same pixel translation"
        );
    }

    #[test]
    fn single_row_controls_keep_outline_without_painting_over_native_text() {
        let mut pixels = vec![0; 54 * 20];
        let mut palette = Palette::default();
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width: 54,
            height: 20,
            density: 1,
            metrics: Metrics {
                width: 9,
                height: 20,
            },
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, 54, 20),
        };
        let rect = Rect::new(0, 0, 6, 1);
        paint_buttons(
            &mut TabRaster::default(),
            &mut canvas,
            &mut palette,
            &TERMINAL,
            &[super::super::super::HeaderButton {
                pixel_edges: [0; 4],
                rect,
                label: rect,
                background: Color::Reset,
                border: Color::Rgb(220, 225, 240),
                rounded_left: true,
                rounded_right: true,
                center_contents: false,
            }],
            Rect::default(),
        );
        assert_ne!(pixels[54 + 27], 0, "top outline must remain visible");
        assert_ne!(
            pixels[18 * 54 + 27],
            0,
            "bottom outline must remain visible"
        );
        assert_eq!(
            pixels[10 * 54 + 27],
            0,
            "native label must remain unobscured"
        );
    }

    fn render(
        tabs: &[Tab],
        cells: &[TabEdgeCell],
        fonts: &mut Fonts,
    ) -> (TabRaster, Vec<u16>, Palette) {
        render_at_metrics(tabs, cells, fonts, METRICS)
    }

    fn render_at_metrics(
        tabs: &[Tab],
        cells: &[TabEdgeCell],
        fonts: &mut Fonts,
        metrics: Metrics,
    ) -> (TabRaster, Vec<u16>, Palette) {
        let mut raster = TabRaster::default();
        let (pixels, palette) = render_reusing(&mut raster, tabs, cells, fonts, metrics);
        (raster, pixels, palette)
    }

    fn render_reusing(
        raster: &mut TabRaster,
        tabs: &[Tab],
        cells: &[TabEdgeCell],
        fonts: &mut Fonts,
        metrics: Metrics,
    ) -> (Vec<u16>, Palette) {
        let width = 40 * metrics.width;
        let height = 3 * metrics.height;
        let mut pixels = vec![0; (width * height) as usize];
        let mut palette = Palette::default();
        reserve_gradient_colors(&mut palette, &TERMINAL, tabs, Some(BASELINE));
        palette.finish_gradients();
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width,
            height,
            density: 1,
            metrics,
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, width, height),
        };
        raster.paint(
            &mut canvas,
            &mut palette,
            &TERMINAL,
            tabs,
            cells,
            fonts,
            BASELINE,
            Rect::default(),
        );
        (pixels, palette)
    }

    fn selected() -> Tab {
        Tab {
            motion: None,
            rect: Rect::new(0, 0, 24, 3),
            offset_x: -8,
            clip: Rect::new(4, 0, 36, 3),
            label: Rect::default(),
            active: true,
            fade_left: true,
            background: Color::Rgb(45, 60, 90),
            border: Color::Rgb(110, 150, 220),
        }
    }

    #[test]
    fn moving_labels_translate_with_silhouettes_and_keep_partial_clipped_glyphs() {
        let mut fonts = Fonts::new();
        let mut tab = selected();
        tab.rect.x = 4;
        tab.offset_x = 0;
        tab.active = false;
        tab.fade_left = false;
        tab.clip = Rect::new(0, 0, 40, 3);
        tab.motion = Some(super::super::super::TabMotion {
            pixel_offset_x: -4,
            label_origin_x: 10,
        });
        let cells: Vec<_> = [(0, "W", 1), (3, "界", 2), (6, "e\u{301}", 1)]
            .into_iter()
            .map(|(x, symbol, width)| {
                let mut cell = Cell::default();
                cell.set_symbol(symbol).set_fg(Color::Rgb(255, 240, 0));
                TabEdgeCell {
                    tab: 0,
                    x,
                    y: 1,
                    width,
                    cell,
                }
            })
            .collect();
        let (initial, _, _) = render(std::slice::from_ref(&tab), &cells, &mut fonts);
        tab.motion.as_mut().unwrap().pixel_offset_x = -5;
        let (shifted, _, _) = render(std::slice::from_ref(&tab), &cells, &mut fonts);
        for y in 6..40 {
            for x in 25..270 {
                assert_eq!(
                    shifted.composite[y * WIDTH + x],
                    initial.composite[y * WIDTH + x + 1],
                    "glyphs and silhouettes must share the same one-pixel translation"
                );
            }
        }
        tab.motion.as_mut().unwrap().pixel_offset_x = -4;
        tab.clip = Rect::new(10, 0, 30, 3);
        let (clipped, _, _) = render(std::slice::from_ref(&tab), &cells, &mut fonts);
        let (without_text, _, _) = render(std::slice::from_ref(&tab), &[], &mut fonts);
        assert!(
            (20..40).any(|y| (90..95).any(|x| {
                clipped.composite[y * WIDTH + x] != without_text.composite[y * WIDTH + x]
            })),
            "a partially visible leading glyph must not be discarded at the cell boundary"
        );
        for y in 6..40 {
            for x in 90..270 {
                assert_eq!(
                    clipped.composite[y * WIDTH + x],
                    initial.composite[y * WIDTH + x]
                );
            }
        }
    }

    #[test]
    fn reused_geometry_preserves_cropping_selection_and_metric_transitions() {
        let mut raster = TabRaster::default();
        let mut fonts = Fonts::new();
        let mut tab = selected();
        let mut frames = vec![(tab.clone(), METRICS)];
        tab.offset_x = 4;
        tab.clip = Rect::new(0, 0, 40, 3);
        frames.push((tab.clone(), METRICS));
        tab.active = false;
        frames.push((tab.clone(), METRICS));
        tab.background = Color::Rgb(210, 70, 30);
        tab.border = Color::Rgb(20, 230, 180);
        frames.push((tab.clone(), METRICS));
        tab.rect.width = 18;
        // Same physical width as 24 nine-pixel cells, but different shoulders.
        frames.push((
            tab.clone(),
            Metrics {
                width: 12,
                height: 20,
            },
        ));
        frames.push((
            tab.clone(),
            Metrics {
                width: 12,
                height: 26,
            },
        ));
        tab.active = true;
        tab.clip = Rect::new(7, 1, 10, 1);
        frames.push((tab.clone(), METRICS));
        tab.clip = Rect::new(0, 0, 40, 3);
        frames.push((tab.clone(), METRICS));
        tab.offset_x = 60;
        frames.push((tab.clone(), METRICS));
        tab.offset_x = -3;
        frames.push((tab.clone(), METRICS));
        // Cycle beyond the entry limit, then revisit the original shape.
        for width in 19..37 {
            tab.rect.width = width;
            frames.push((tab.clone(), METRICS));
        }
        frames.push((selected(), METRICS));
        let mut cell = Cell::default();
        cell.set_symbol("W").set_fg(Color::Rgb(255, 240, 0));
        let cells = [TabEdgeCell {
            tab: 0,
            x: 10,
            y: 1,
            width: 1,
            cell,
        }];
        for (frame, (tab, metrics)) in frames.into_iter().enumerate() {
            // Alternate glyph presence to expose stale strip/text samples.
            let cells = if frame % 2 == 0 { &cells[..] } else { &[] };
            let (pixels, _) = render_reusing(
                &mut raster,
                std::slice::from_ref(&tab),
                cells,
                &mut fonts,
                metrics,
            );
            let (fresh, expected, _) = render_at_metrics(&[tab], cells, &mut fonts, metrics);
            assert_eq!(pixels, expected, "cached output changed at frame {frame}");
            assert_eq!(
                raster.composite, fresh.composite,
                "cached geometry or stale filter samples changed frame {frame}"
            );
        }
    }

    #[test]
    fn fading_foreground_discards_hidden_ink_before_filtering() {
        let mut fonts = Fonts::new();
        let foreground = selected();
        let mut lower = foreground.clone();
        lower.rect.width = 30;
        lower.active = false;
        lower.fade_left = false;
        lower.background = Color::Rgb(250, 5, 15);
        lower.border = Color::Rgb(5, 255, 10);
        let cells: Vec<_> = [4, 7, 10, 18]
            .into_iter()
            .map(|x| {
                let mut cell = Cell::default();
                cell.set_symbol("W").set_fg(Color::Rgb(255, 240, 0));
                TabEdgeCell {
                    tab: 0,
                    x,
                    y: 1,
                    width: 1,
                    cell,
                }
            })
            .collect();
        let (front_only, _, _) = render(std::slice::from_ref(&foreground), &[], &mut fonts);
        let (lower_only, _, _) = render(std::slice::from_ref(&lower), &cells, &mut fonts);
        let (layered, _, _) = render(&[lower, foreground], &cells, &mut fonts);
        // Include the zero-opacity cutoff, partial fades, crown stroke, glyph
        // rows, and the selected open-bottom transition.
        // Comparing before palette quantization isolates hidden-ink influence
        // from the additional lower tab's legitimate palette reservations.
        for y in 0..layered.composite.len() / WIDTH {
            for x in 0..100 {
                assert_eq!(
                    layered.composite[y * WIDTH + x],
                    front_only.composite[y * WIDTH + x],
                    "hidden tab ink influenced the foreground or bottom transition at ({x}, {y})"
                );
            }
            for x in 160..201 {
                // The exposed rail now intentionally takes color from the
                // foreground's visible right foot; other lower pixels do not.
                if y == (f64::from(METRICS.height) * TAB_BASELINE_CELLS).round() as usize {
                    continue;
                }
                assert_eq!(
                    layered.composite[y * WIDTH + x],
                    lower_only.composite[y * WIDTH + x],
                    "an exposed lower fill, stroke, or glyph was removed at ({x}, {y})"
                );
            }
        }
        assert_eq!(layered.composite[20 * WIDTH + 36], [0.0; 4]);
        assert_eq!(layered.composite[15 * WIDTH + 160], [250.0, 5.0, 15.0, 1.0]);
        assert_eq!(front_only.composite[15 * WIDTH + 160], [0.0; 4]);
    }

    #[test]
    fn later_plus_keeps_the_opaque_rail_above_a_faded_selection() {
        let mut fonts = Fonts::new();
        let mut foreground = selected();
        foreground.rect.width = 40;
        let plus = Tab {
            motion: None,
            rect: Rect::new(20, 0, 12, 3),
            offset_x: 0,
            active: false,
            fade_left: false,
            background: Color::Rgb(30, 40, 60),
            ..foreground.clone()
        };
        let (_, pixels, mut palette) = render(&[foreground, plus], &[], &mut fonts);
        let rail_y = (f64::from(METRICS.height) * TAB_BASELINE_CELLS).round() as usize;
        let rail = palette.index(rgb(BASELINE, &TERMINAL), false);
        assert_eq!(
            pixels[rail_y * WIDTH + 225],
            rail,
            "selected geometry beneath + must not cut its opaque rail"
        );
        assert_eq!(
            pixels[rail_y * WIDTH + 36],
            0,
            "the visible selection must cut the rail even at zero left-fade opacity"
        );
    }

    #[test]
    fn cubic_feet_join_the_fixed_rail_at_both_cell_sizes() {
        let mut fonts = Fonts::new();
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let rail_y = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize;
            let left = 4 * metrics.width as usize;
            let right = 28 * metrics.width as usize;
            for active in [false, true] {
                let tab = Tab {
                    motion: None,
                    rect: Rect::new(4, 0, 24, 3),
                    offset_x: 0,
                    clip: Rect::new(0, 0, 40, 3),
                    fade_left: false,
                    active,
                    border: BASELINE,
                    ..selected()
                };
                let (raster, pixels, mut palette) =
                    render_at_metrics(&[tab], &[], &mut fonts, metrics);
                let rail = palette.index(rgb(BASELINE, &TERMINAL), false);
                for x in [left, right - 1] {
                    assert_eq!(
                        raster.composite[rail_y * width + x],
                        [110.0, 120.0, 130.0, 1.0],
                        "a cubic endpoint must cover its entire rail pixel at {metrics:?}, active={active}, x={x}"
                    );
                }
                for x in [left - 1, left, right - 1, right] {
                    assert_eq!(
                        pixels[rail_y * width + x],
                        rail,
                        "curve/rail junction contains a gap at {metrics:?}, active={active}, x={x}"
                    );
                }
            }
        }
    }

    #[test]
    fn fill_stays_unfiltered_except_at_the_selected_open_bottom() {
        let mut fonts = Fonts::new();
        let tab = Tab {
            motion: None,
            rect: Rect::new(4, 0, 24, 3),
            offset_x: 0,
            clip: Rect::new(0, 0, 40, 3),
            fade_left: false,
            ..selected()
        };
        let (raster, _, _) = render(&[tab], &[], &mut fonts);
        let center = 16 * METRICS.width as usize;
        let crown = (f64::from(METRICS.height) * TAB_TOP_CELLS) as usize;
        let rail = (f64::from(METRICS.height) * TAB_BASELINE_CELLS).round() as usize;
        assert_eq!(
            raster.composite[(crown - 2) * WIDTH + center],
            [0.0; 4],
            "fill must not cast a halo above the antialiased crown"
        );
        assert_eq!(
            raster.composite[(crown + 1) * WIDTH + center],
            [45.0, 60.0, 90.0, 1.0],
            "fill must not acquire an interior feather band"
        );
        let transition: Vec<_> = (rail - 3..raster.composite.len() / WIDTH)
            .map(|y| (raster.composite[y * WIDTH + center][0] - 11.0) / (45.0 - 11.0))
            .collect();
        assert_eq!(transition[0], 1.0);
        assert!(
            transition.windows(2).all(|alpha| alpha[0] > alpha[1]),
            "the retained selected bottom transition must descend smoothly"
        );
        assert!(transition.last().copied().unwrap() < 0.01);
    }

    #[test]
    fn plus_discards_hidden_selected_pixels_through_the_bottom_transition() {
        let mut fonts = Fonts::new();
        let lower = Tab {
            motion: None,
            rect: Rect::new(0, 0, 40, 3),
            background: Color::Rgb(250, 5, 15),
            border: Color::Rgb(5, 255, 10),
            ..selected()
        };
        let plus = Tab {
            motion: None,
            rect: Rect::new(20, 0, 12, 3),
            offset_x: 0,
            active: false,
            fade_left: false,
            background: Color::Rgb(30, 40, 60),
            ..selected()
        };
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let (plus_only, _, _) =
                render_at_metrics(std::slice::from_ref(&plus), &[], &mut fonts, metrics);
            let (layered, _, _) =
                render_at_metrics(&[lower.clone(), plus.clone()], &[], &mut fonts, metrics);
            for (index, owner) in plus_only.owners.iter().enumerate() {
                if *owner != 0 {
                    assert_eq!(
                        layered.composite[index],
                        plus_only.composite[index],
                        "a hidden selected fill or stroke leaked through + at ({}, {}) for {metrics:?}",
                        index % width,
                        index / width
                    );
                }
            }
            let rail = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize;
            let center = 25 * metrics.width as usize;
            assert_eq!(layered.composite[(rail + 2) * width + center], [0.0; 4]);
        }
    }

    #[test]
    fn bright_feet_share_symmetric_physical_curve_and_rail_transitions() {
        let mut fonts = Fonts::new();
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let rail_y = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize;
            let left = 4 * metrics.width as usize;
            let right = 28 * metrics.width as usize;
            let shoulder = f64::from(metrics.width) * 3.0;
            let top = f64::from(metrics.height) * TAB_TOP_CELLS;
            let bottom = rail_y as f64 + 0.5;
            // Independent fine integration of the actual cubic, not its screen
            // height: non-square cells must retain equal physical travel.
            let mut samples = vec![((0.0, bottom), 0.0)];
            for step in 1..=2048 {
                let point = cubic(
                    (0.0, bottom),
                    (shoulder * 0.5, bottom),
                    (shoulder * 0.4, top),
                    (shoulder, top),
                    f64::from(step) / 2048.0,
                );
                let (previous, distance) = *samples.last().unwrap();
                samples.push((
                    point,
                    distance + (point.0 - previous.0).hypot(point.1 - previous.1),
                ));
            }
            let extent = samples.last().unwrap().1 / 3.0;
            for active in [true, false] {
                let tab = Tab {
                    motion: None,
                    rect: Rect::new(4, 0, 24, 3),
                    offset_x: 0,
                    clip: Rect::new(0, 0, 40, 3),
                    fade_left: false,
                    active,
                    border: Color::Rgb(210, 220, 230),
                    ..selected()
                };
                let mut plain = tab.clone();
                plain.border = BASELINE;
                let (reference, _, _) = render_at_metrics(&[plain], &[], &mut fonts, metrics);
                let (raster, pixels, palette) = render_at_metrics(&[tab], &[], &mut fonts, metrics);
                for side in 0..2 {
                    let join = if side == 0 { left } else { right - 1 };
                    let midpoint = raster.composite[rail_y * width + join][2];
                    assert!(
                        (midpoint - 180.0).abs() < 5.0,
                        "foot must meet rail at half bright ink: {metrics:?}, active={active}, side={side}"
                    );
                    let emitted = f32::from(palette.decoded(pixels[rail_y * width + join])[2]);
                    assert!(
                        (emitted - midpoint).abs() < 8.0,
                        "palette lost junction midpoint"
                    );
                    let mut previous = 0.5;
                    for distance in 0..=extent.ceil() as usize {
                        let x = if side == 0 {
                            left - distance - 1
                        } else {
                            right + distance
                        };
                        let mix = (raster.composite[rail_y * width + x][2] - 130.0) / 100.0;
                        assert!(
                            mix <= previous && previous - mix < 0.06,
                            "rail transition must be continuous and monotone"
                        );
                        previous = mix;
                    }
                    assert!(previous.abs() < 0.001, "rail must recover original color");
                    for fraction in [0.25, 0.5, 0.75, 1.0, 1.25] {
                        let target = extent * fraction;
                        let (point, _) = samples
                            .iter()
                            .min_by(|a, b| (a.1 - target).abs().total_cmp(&(b.1 - target).abs()))
                            .unwrap();
                        let target_x = if side == 0 {
                            left as f64 + point.0
                        } else {
                            right as f64 - point.0
                        };
                        let mut probe = None;
                        for y in (point.1.floor() as usize).saturating_sub(1)
                            ..=(point.1.ceil() as usize).min(rail_y - 1)
                        {
                            for x in target_x.floor() as usize - 1..=target_x.ceil() as usize + 1 {
                                let layer = raster.layers[0];
                                let coverage = raster.coverage[layer.offset
                                    + (y * (layer.right - layer.left) as usize + x
                                        - layer.left as usize)];
                                let alpha = coverage.outline.count_ones() as f32 / 16.0;
                                let distance =
                                    (x as f64 + 0.5 - target_x).hypot(y as f64 + 0.5 - point.1);
                                if alpha >= 0.5
                                    && probe.is_none_or(|(_, _, best): (usize, f32, f64)| {
                                        distance < best
                                    })
                                {
                                    probe = Some((y * width + x, alpha, distance));
                                }
                            }
                        }
                        let (index, alpha, _) = probe.expect("cubic probe must touch the stroke");
                        let curve_mix = (raster.composite[index][2]
                            - reference.composite[index][2])
                            / (100.0 * alpha);
                        let distance = target.round() as usize;
                        let x = if side == 0 {
                            left - distance - 1
                        } else {
                            right + distance
                        };
                        let rail_mix = (raster.composite[rail_y * width + x][2] - 130.0) / 100.0;
                        assert!(
                            (curve_mix + rail_mix - 1.0).abs() < 0.075,
                            "equal arc/rail travel must have complementary brightness: {metrics:?}, active={active}, side={side}, fraction={fraction}, curve={curve_mix}, rail={rail_mix}"
                        );
                    }
                    if !active {
                        let inside = if side == 0 {
                            left + extent.ceil() as usize
                        } else {
                            right - extent.ceil() as usize - 1
                        };
                        assert_eq!(
                            raster.composite[rail_y * width + inside][2],
                            130.0,
                            "+ interior rail must return to its original color"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn left_clipped_selection_fades_only_the_exposed_rail_endpoint() {
        let mut fonts = Fonts::new();
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let y = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize;
            let plus = Tab {
                motion: None,
                rect: Rect::new(20, 0, 12, 3),
                offset_x: 0,
                active: false,
                fade_left: false,
                ..selected()
            };
            let (plus_only, _, _) =
                render_at_metrics(std::slice::from_ref(&plus), &[], &mut fonts, metrics);
            // Scroll through clipped, exactly-at-clip, partly faded physical
            // foot, and fully opaque foot positions without a brightness jump.
            for offset in [-8, 4, 5, 8] {
                let mut tab = selected();
                tab.offset_x = offset;
                let cutoff = offset.max(4) as usize * metrics.width as usize;
                let endpoint = (((offset - 4) * metrics.width) as f32 / 32.0).clamp(0.0, 1.0);
                let (raster, pixels, palette) =
                    render_at_metrics(&[tab, plus.clone()], &[], &mut fonts, metrics);
                assert_eq!(raster.composite[y * width], [110.0, 120.0, 130.0, 1.0]);
                let extent = raster.layers[0].blend_extent.ceil() as usize;
                let transition: Vec<_> = (cutoff - extent..cutoff)
                    .map(|x| raster.composite[y * width + x][2])
                    .collect();
                let expected = 23.0 + (175.0 - 23.0) * endpoint;
                assert!(
                    (transition.last().unwrap() - expected).abs() < 3.0,
                    "rail must meet the physical foot opacity: {metrics:?}, offset={offset}"
                );
                let emitted = f32::from(palette.decoded(pixels[y * width + cutoff - 1])[2]);
                assert!(
                    (emitted - expected).abs() < 6.0,
                    "emitted endpoint must match foot opacity"
                );
                if endpoint == 0.0 {
                    assert!(transition.windows(2).all(|pair| pair[0] > pair[1]));
                    assert_eq!(
                        pixels[y * width + cutoff],
                        0,
                        "fade must not extend rail into selected geometry"
                    );
                } else {
                    assert!(
                        (raster.composite[y * width + cutoff][2] - expected).abs() < 3.0,
                        "scrolling the physical foot into the fade must not introduce a seam"
                    );
                }
                for x in 20 * metrics.width as usize..32 * metrics.width as usize {
                    assert_eq!(
                        raster.composite[y * width + x],
                        plus_only.composite[y * width + x],
                        "clipped selection must not dim + rail"
                    );
                }
            }
        }
    }

    #[test]
    fn outline_ink_stops_at_the_baseline_without_cutting_the_selected_fill() {
        let mut fonts = Fonts::new();
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let below = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize + 1;
            for active in [false, true] {
                let mut tab = Tab {
                    motion: None,
                    rect: Rect::new(4, 0, 24, 3),
                    offset_x: 0,
                    clip: Rect::new(0, 0, 40, 3),
                    fade_left: false,
                    active,
                    border: Color::Rgb(255, 0, 0),
                    ..selected()
                };
                let (first, pixels, palette) =
                    render_at_metrics(std::slice::from_ref(&tab), &[], &mut fonts, metrics);
                tab.border = Color::Rgb(0, 255, 0);
                let (changed, other_pixels, other_palette) =
                    render_at_metrics(&[tab], &[], &mut fonts, metrics);
                for index in below * width..pixels.len() {
                    if active {
                        if index < first.composite.len() {
                            assert_eq!(
                                first.composite[index], changed.composite[index],
                                "outline ink leaked below the baseline"
                            );
                        }
                        let color = |pixels: &[u16], palette: &Palette| match pixels[index] {
                            0 => None,
                            index => Some(palette.decoded(index)),
                        };
                        assert_eq!(
                            color(&pixels, &palette),
                            color(&other_pixels, &other_palette)
                        );
                    } else {
                        assert_eq!(pixels[index], 0, "inactive foot extends below the baseline");
                        assert_eq!(other_pixels[index], 0);
                    }
                }
                if active {
                    let center = below * width + 16 * metrics.width as usize;
                    assert_ne!(
                        pixels[center], 0,
                        "selected bottom fill transition was clipped"
                    );
                }
            }
        }
    }

    #[test]
    fn exiting_selected_tail_meets_the_reappearing_rail_without_a_brightness_step() {
        let mut fonts = Fonts::new();
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let width = 40 * metrics.width as usize;
            let y = (f64::from(metrics.height) * TAB_BASELINE_CELLS).round() as usize;
            let plus = Tab {
                motion: None,
                rect: Rect::new(20, 0, 12, 3),
                offset_x: 0,
                active: false,
                fade_left: false,
                ..selected()
            };
            let (plus_only, _, _) =
                render_at_metrics(std::slice::from_ref(&plus), &[], &mut fonts, metrics);
            for visible_columns in 1..=4 {
                let tab = Tab {
                    motion: None,
                    offset_x: 4 + visible_columns - 24,
                    ..selected()
                };
                let edge = (4 + visible_columns) as usize * metrics.width as usize;
                let (raster, pixels, palette) =
                    render_at_metrics(&[tab, plus.clone()], &[], &mut fonts, metrics);
                let emitted = |x: usize| palette.decoded(pixels[y * width + x]).map(f32::from);
                for channel in 0..3 {
                    assert!(
                        (emitted(edge - 1)[channel] - emitted(edge)[channel]).abs() < 6.0,
                        "faded trailing foot meets an abrupt full-brightness rail"
                    );
                }
                let extent = raster.layers[0].blend_extent.ceil() as usize;
                for x in edge..edge + extent {
                    for channel in 0..3 {
                        assert!(
                            (emitted(x + 1)[channel] - emitted(x)[channel]).abs() < 14.0,
                            "rail recovery must be gradual"
                        );
                    }
                }
                assert_eq!(
                    raster.composite[y * width + edge + extent],
                    [110.0, 120.0, 130.0, 1.0],
                    "rail must regain its original color after the local transition"
                );
                for x in 20 * metrics.width as usize..32 * metrics.width as usize {
                    assert_eq!(
                        raster.composite[y * width + x],
                        plus_only.composite[y * width + x]
                    );
                }
            }
        }
    }

    #[test]
    fn hidden_feet_cannot_tint_visible_junctions_even_under_zero_opacity() {
        let mut fonts = Fonts::new();
        for fade_left in [false, true] {
            let front = Tab {
                motion: None,
                rect: Rect::new(4, 0, 24, 3),
                offset_x: 0,
                active: false,
                fade_left,
                ..selected()
            };
            let mut hidden = front.clone();
            hidden.active = true;
            hidden.background = Color::Rgb(255, 0, 0);
            hidden.border = Color::Rgb(0, 255, 0);
            let (first, _, _) = render(&[hidden.clone(), front.clone()], &[], &mut fonts);
            hidden.background = Color::Rgb(0, 0, 255);
            hidden.border = Color::Rgb(255, 0, 255);
            let (changed, _, _) = render(&[hidden, front], &[], &mut fonts);
            assert_eq!(
                first.composite, changed.composite,
                "a geometrically hidden foot must not influence any visible curve or rail"
            );
        }
    }
}
