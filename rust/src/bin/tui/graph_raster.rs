//! Viewport-bounded DAG rasterization with canonical geometry and resolution-aware glyphs.
use super::{
    BORDER_HALO_RADIUS, Canvas, Cell, DEFAULT_BACKGROUND, Departure, GraphBox, GraphTransform,
    Metrics, Scene, Shape, SixelEncoder, SourceRow, TAB_FADE_PIXELS, TerminalPalette, half_rgb,
    modal_rgb, rgb, shimmer_strength,
};
use super::super::view::MENU_SELECTED_BORDER;
use cosmic_text::{
    Attrs, Buffer as TextBuffer, CacheKey, Family, Font, FontSystem, Metrics as TextMetrics,
    Shaping, Style, SwashCache, SwashContent, Weight, Wrap, fontdb,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use std::{
    collections::HashMap,
    io::{self, Write},
    sync::Arc,
};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[path = "edge_text.rs"]
mod edge_text;
#[path = "sixel_color.rs"]
mod sixel_color;
#[path = "tab_raster.rs"]
mod tab_raster;
#[path = "lane_damage.rs"]
mod lane_damage;
use lane_damage::{LaneDrag, LaneSprite};

const MAX_PIXELS: usize = 32 * 1024 * 1024;
// A 25% view covers four times the source area of the former 50% minimum.
const MAX_SOURCE_PIXELS: usize = 4 * MAX_PIXELS;
// Large minified worlds amortize write tracking over their filter samples.
const SOURCE_ROWS_MIN_PIXELS: usize = 32 * 1024 * 1024;
// At native scale and above, sparse world/chrome layers project from large
// sources. Share write bounds between projection and scratch clearing.
const LARGE_SOURCE_ROWS_MIN_PIXELS: usize = 1024 * 1024;
const SOURCE_ROW_BYTES: usize = 1024 * 1024;
const MAX_RUNS: usize = 2048;
const MAX_GLYPH_BYTES: usize = 16 * 1024 * 1024;

// Amortize scoped thread creation and stripe handoffs over at least 256K pixels.
// Smaller fractional projections retain the exact serial path.
const PARALLEL_MIN_PIXELS: usize = 256 * 1024;
const PARALLEL_BASE_PARTICIPANTS: usize = 4;
const PARALLEL_LARGE_MIN_PIXELS: usize = 4 * 1024 * 1024;
const PARALLEL_MAX_PARTICIPANTS: usize = 8;
// Includes packed samples, row spans, existing X geometry, and palette snapshots.
// Thread stacks and the fixed number of channel/control objects are separate.
const PARALLEL_SCRATCH_BYTES: usize = 2 * 1024 * 1024;
const PARALLEL_LARGE_SCRATCH_BYTES: usize = 4 * 1024 * 1024;
// Preserve std's normal stack request, independent of RUST_MIN_STACK.
// OS guard pages and rounding are additional to this per-worker request.
const PARALLEL_STACK_BYTES: usize = 2 * 1024 * 1024;

#[cfg(test)]
std::thread_local! {
    // A per-caller limit makes partial startup failures deterministic without
    // exhausting process resources or affecting concurrently running tests.
    static PROJECT_WORKER_START_LIMIT: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
    static PROJECT_SCRATCH_LIMIT: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
    static SOURCE_ROW_BYTES_LIMIT: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
    static SOURCE_ROWS_MIN_PIXELS_LIMIT: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
}

#[derive(Clone, PartialEq)]
struct Snapshot {
    clip: Rect,
    fixed_screen: bool,
    output_clip: Option<Rect>,
    transform: Option<GraphTransform>,
    cells: Vec<Cell>,
    buffer: Option<Buffer>,
    graph_grid: bool,
    graph_boxes: Vec<GraphBox>,
    graph_lanes: Vec<super::GraphLane>,
    graph_frame: Option<Rect>,
    graph_lane_headers: Vec<super::GraphLaneHeader>,
    graph_disclosures: Vec<super::GraphDisclosure>,
    graph_dimmed: bool,
    faded_node: Option<Rect>,
    overlay: bool,
    native_overlay: bool,
    tabs: Vec<super::Tab>,
    tab_edge_cells: Vec<super::TabEdgeCell>,
    buttons: Vec<super::HeaderButton>,
    icons: Vec<super::Icon>,
    menu_labels: Vec<super::MenuLabel>,
    tab_baseline: Option<Color>,
    tab_exclusion: Rect,
    scroll_region: Rect,
    native_captions: Rect,
}
// Native text is already painted by Ratatui's cell diff. For a list patch
// compare the paper too: simultaneous changes go through full composition.
fn same_backing(old: &Option<Buffer>, scene: &Scene, scroll: Rect) -> bool {
    let rect = if scroll.is_empty() { scene.native_text } else { scroll };
    if scene.fixed_screen && !rect.is_empty() && (!scroll.is_empty() || rect == scene.tab_exclusion)
        && let (Some(a), Some(b)) = (old, &scene.graph_buffer)
        && a.area == b.area && a.area.intersection(rect) == rect
    {
        let w = usize::from(a.area.width);
        let l = usize::from(rect.x - a.area.x);
        let r = l + usize::from(rect.width);
        return a.content.chunks_exact(w).zip(b.content.chunks_exact(w)).enumerate().all(|(i,(x,y))| {
            if (rect.y..rect.bottom()).contains(&(a.area.y + i as u16)) {
                x[..l] == y[..l] && x[r..] == y[r..]
            } else { x == y }
        });
    }
    old == &scene.graph_buffer
}

fn same_outside<T: PartialEq>(old: &[T], new: &[T], area: Rect, inside: impl Fn(&T) -> bool) -> bool {
    if area.is_empty() { return old == new; }
    old.iter().filter(|v| !inside(v)).eq(new.iter().filter(|v| !inside(v)))
}

impl Snapshot {
    fn matches(&self, scene: &Scene) -> bool {
        self.matches_outside(scene, Rect::default())
    }

    fn matches_outside(&self, scene: &Scene, scroll: Rect) -> bool {
        self.clip == scene.clip
            && self.fixed_screen == scene.fixed_screen
            && self.output_clip == scene.output_clip
            && self.transform == scene.transform
            && self.scroll_region == scene.scroll_region
            && self.native_captions == scene.native_captions
            && same_outside(&self.cells, &scene.cells, scroll, |c| {
                c.halo_radius == 0 && c.x >= i32::from(scroll.x) && c.x < i32::from(scroll.right())
                    && c.y >= i32::from(scroll.y) && c.y < i32::from(scroll.bottom())
            })
            && same_backing(&self.buffer, scene, scroll)
            && self.graph_grid == scene.graph_grid
            && self.graph_boxes == scene.graph_boxes
            && self.graph_lanes == scene.graph_lanes
            && self.graph_frame == scene.graph_frame
            && self.graph_lane_headers == scene.graph_lane_headers
            && self.graph_disclosures == scene.graph_disclosures
            && self.graph_dimmed == scene.graph_dimmed
            && self.faded_node == scene.faded_node
            && self.overlay == scene.overlay
            && self.native_overlay == scene.native_overlay
            && self.tabs == scene.tabs
            && self.tab_edge_cells == scene.tab_edge_cells
            && same_outside(&self.buttons, &scene.buttons, scroll, |b| {
                // A selected row's outline is positioned half a cell down;
                // its label is exactly the row, its bounding box starts one cell above.
                b.rect.x == scroll.x && b.rect.width == scroll.width && b.rect.bottom() <= scroll.bottom()
                    && b.rect.y + 1 >= scroll.y && !b.center_contents && !b.label.is_empty()
                    && b.label.intersection(scroll) == b.label
            })
            && same_outside(&self.icons, &scene.icons, scroll, |i| i.rect.intersection(scroll) == i.rect)
            && same_outside(&self.menu_labels, &scene.menu_labels, scroll, |l| l.rect.intersection(scroll) == l.rect)
            && self.tab_baseline == scene.tab_baseline
            && self.tab_exclusion == scene.tab_exclusion
    }
    fn update(&mut self, scene: &Scene) {
        self.clip = scene.clip;
        self.fixed_screen = scene.fixed_screen;
        self.output_clip = scene.output_clip;
        self.transform = scene.transform;
        self.cells.clone_from(&scene.cells);
        match (&mut self.buffer, &scene.graph_buffer) {
            (Some(old), Some(new)) if old.content.capacity() >= new.content.len() => {
                old.area = new.area;
                old.content.clone_from(&new.content);
            }
            // Growth retains Buffer::clone's exact-sized allocation instead of
            // Vec::clone_from's amortized capacity expansion.
            (old, new) => old.clone_from(new),
        }
        self.graph_grid = scene.graph_grid;
        self.graph_boxes.clone_from(&scene.graph_boxes);
        self.graph_lanes.clone_from(&scene.graph_lanes);
        self.graph_frame = scene.graph_frame;
        self.graph_lane_headers
            .clone_from(&scene.graph_lane_headers);
        self.graph_disclosures.clone_from(&scene.graph_disclosures);
        self.graph_dimmed = scene.graph_dimmed;
        self.faded_node = scene.faded_node;
        self.overlay = scene.overlay;
        self.native_overlay = scene.native_overlay;
        self.tabs.clone_from(&scene.tabs);
        self.tab_edge_cells.clone_from(&scene.tab_edge_cells);
        self.buttons.clone_from(&scene.buttons);
        self.icons.clone_from(&scene.icons);
        self.menu_labels.clone_from(&scene.menu_labels);
        self.tab_baseline = scene.tab_baseline;
        self.tab_exclusion = scene.tab_exclusion;
        self.scroll_region = scene.scroll_region;
        self.native_captions = scene.native_captions;
    }
}

struct HeaderSample {
    target: [f32; 3],
    ramp: Option<usize>,
    definition: sixel_color::Definition,
    primary: bool,
    minimum_error: f32,
    error: f32,
}

#[derive(Default)]
struct NearestInks {
    // Header allocation only replaces ineligible placeholders with ineligible
    // precise definitions. Once full, the graph candidates stay fixed until
    // the next palette build.
    current: bool,
    candidates: Vec<(u16, [u8; 3], [u8; 3])>,
    aliases: Vec<u64>,
}

#[derive(Default)]
struct Palette {
    // Solid and animated contributions remain separate even at filtered edges.
    colors: Vec<[u8; 3]>,
    glow: Vec<[u8; 3]>,
    definitions: Vec<Option<sixel_color::Definition>>,
    indices: HashMap<u64, u16>,
    // Recent mapped colors recur along glyphs, filtered edges and frame
    // strokes. Never cache a color that the bounded indices map rejected.
    recent_indices: [(u64, u16); 32],
    nearest: NearestInks,
    gradients: Vec<([u8; 3], [u8; 3])>,
    gradient_colors: Vec<Vec<u16>>,
    header_colors: Vec<u16>,
    primary_fades: HashMap<[u32; 3], Option<u16>>,
    header_samples: Vec<HeaderSample>,
    header_unique: HashMap<([u32; 3], Option<usize>), ()>,
    header_encodings: HashMap<[u32; 3], sixel_color::Definition>,
    // Exact input bits, not clamped/rounded shades: ramp and endpoint precedence
    // depend on the original color. Filled only after header allocation freezes.
    header_quantized: HashMap<[u32; 3], u16>,
    header_filled: usize,
    header_limit: usize,
    header_prepared: bool,
}
impl Palette {
    fn clear(&mut self) {
        self.colors.clear();
        self.glow.clear();
        self.definitions.clear();
        self.indices.clear();
        self.recent_indices.fill((0, 0));
        self.nearest.current = false;
        self.gradients.clear();
        for shades in &mut self.gradient_colors {
            shades.clear();
        }
        self.header_colors.clear();
        self.primary_fades.clear();
        self.header_samples.clear();
        self.header_unique.clear();
        self.header_quantized.clear();
        self.header_filled = 0;
        self.header_limit = 0;
        self.header_prepared = false;
    }
    fn rgb_percent(color: [u8; 3]) -> [u8; 3] {
        color.map(|c| ((u16::from(c) * 100 + 127) / 255) as u8)
    }

    fn index(&mut self, color: [u8; 3], halo: bool) -> u16 {
        let color = Self::rgb_percent(color);
        self.mixed(
            if halo { [0; 3] } else { color },
            if halo { color } else { [0; 3] },
        )
    }
    /// Header colors have their own bounded, non-animated ramp vocabulary.
    /// Register every ramp before allocating graph/emoji colors.
    fn reserve_gradient(&mut self, from: [u8; 3], to: [u8; 3]) {
        let mut endpoints = (from, to);
        if endpoints.0 > endpoints.1 {
            endpoints = (endpoints.1, endpoints.0);
        }
        if !self.gradients.contains(&endpoints) {
            self.header_quantized.clear();
            self.gradients.push(endpoints);
        }
    }

    fn reserve_fade(&mut self, from: [u8; 3], to: [u8; 3]) {
        self.reserve_gradient(from, to);
        self.header_quantized.clear();
        // Protect only the body colors produced by the physical clip fade,
        // not arbitrary curve/glyph AA colors which happen to share its ramp.
        // Registration spends no slots until a color is actually visible.
        for step in 1..TAB_FADE_PIXELS {
            let opacity = step as f32 / TAB_FADE_PIXELS as f32;
            let target: [f32; 3] = std::array::from_fn(|channel| {
                f32::from(to[channel]) * opacity + f32::from(from[channel]) * (1.0 - opacity)
            });
            self.primary_fades
                .entry(target.map(f32::to_bits))
                .or_insert(None);
        }
    }

    fn finish_gradients(&mut self) {
        self.nearest.current = false;
        const HEADER_COLORS: usize = 192;
        if self.gradient_colors.len() < self.gradients.len() {
            self.gradient_colors
                .resize_with(self.gradients.len(), Vec::new);
        }
        self.header_colors.clear();
        self.header_prepared = false;
        self.header_quantized.clear();
        // Reserve native cutout/fill endpoints before spending any slots on AA.
        // They must not move when the actual composed header is prepared later.
        for ramp in 0..self.gradients.len() {
            let (from, to) = self.gradients[ramp];
            self.gradient_colors[ramp].clear();
            for endpoint in [from, to] {
                let color = Self::percent(endpoint.map(f32::from));
                let index = if self.colors.len() < HEADER_COLORS {
                    self.mixed(color, [0; 3])
                } else {
                    self.nearest_header(endpoint.map(f32::from), None)
                };
                if !self.header_colors.contains(&index) {
                    self.header_colors.push(index);
                }
                if !self.gradient_colors[ramp].contains(&index) {
                    self.gradient_colors[ramp].push(index);
                }
            }
        }
        self.header_filled = self.colors.len();
        self.header_limit = if self.gradients.is_empty() {
            self.header_filled
        } else {
            HEADER_COLORS.max(self.header_filled)
        };
        // These are unregistered, unusable slots, not palette colors. Graph
        // allocation skips them, so preparing the header cannot recolor graph
        // pixels that were already emitted. Keep its existing 64-slot budget.
        let placeholder = self.colors.first().copied().unwrap_or([0; 3]);
        self.colors.resize(self.header_limit, placeholder);
        self.glow.resize(self.header_limit, [0; 3]);
        self.definitions.resize(self.header_limit, None);
    }

    fn percent(color: [f32; 3]) -> [u8; 3] {
        color.map(|value| (value.clamp(0.0, 255.0) * (100.0 / 255.0)).round() as u8)
    }

    /// The nonanimated color a SIXEL decoder actually displays, in 8-bit RGB.
    fn decoded(&self, index: u16) -> [u8; 3] {
        let slot = index as usize - 1;
        if let Some(Some(color)) = self.definitions.get(slot) {
            color.rgb
        } else {
            let [r, g, b] = self.colors[slot];
            [
                (u16::from(r.min(100)) * 255 / 100) as u8,
                (u16::from(g.min(100)) * 255 / 100) as u8,
                (u16::from(b.min(100)) * 255 / 100) as u8,
            ]
        }
    }

    fn endpoint(&self, color: [f32; 3]) -> Option<u16> {
        self.gradients
            .iter()
            .any(|&(from, to)| color == from.map(f32::from) || color == to.map(f32::from))
            .then(|| self.exact_color(Self::percent(color)))
            .flatten()
            .filter(|index| self.header_colors.contains(index))
    }

    fn encode_header(&mut self, target: [f32; 3]) -> sixel_color::Definition {
        let key = target.map(f32::to_bits);
        if let Some(&definition) = self.header_encodings.get(&key) {
            return definition;
        }
        // Retain storage across frames, but never retain an unbounded history of
        // glyph/fade mixtures as tabs scroll or themes change.
        if self.header_encodings.len() == 16384 {
            self.header_encodings.clear();
        }
        let definition = sixel_color::encode(target);
        self.header_encodings.insert(key, definition);
        definition
    }

    /// An exact authored hue family takes precedence over unrelated nearby ink.
    /// Off-ramp colors are real fill × glyph × fade mixtures, not errors to
    /// project onto a purple border or a neutral foreground ramp.
    fn color_ramp(&self, color: [f32; 3]) -> Option<usize> {
        let mut selected = None;
        let mut shortest = f32::INFINITY;
        for (ramp, &(from, to)) in self.gradients.iter().enumerate() {
            let dr = f32::from(to[0]) - f32::from(from[0]);
            let dg = f32::from(to[1]) - f32::from(from[1]);
            let db = f32::from(to[2]) - f32::from(from[2]);
            let length = dr * dr + dg * dg + db * db;
            let fraction = if length == 0.0 {
                0.0
            } else {
                (((color[0] - f32::from(from[0])) * dr
                    + (color[1] - f32::from(from[1])) * dg
                    + (color[2] - f32::from(from[2])) * db)
                    / length)
                    .clamp(0.0, 1.0)
            };
            let er = f32::from(from[0]) + fraction * dr - color[0];
            let eg = f32::from(from[1]) + fraction * dg - color[1];
            let eb = f32::from(from[2]) + fraction * db - color[2];
            let error = er * er + eg * eg + eb * eb;
            if error <= 0.0001 && length < shortest {
                selected = Some(ramp);
                shortest = length;
            }
        }
        selected
    }

    fn header_error(color: [u8; 3], target: [f32; 3], ramp: bool) -> f32 {
        let dr = f32::from(color[0]) - target[0];
        let dg = f32::from(color[1]) - target[1];
        let db = f32::from(color[2]) - target[2];
        let error = dr.abs().max(dg.abs()).max(db.abs());
        if ramp {
            // Contiguous fill/outline fades need denser luminance steps than
            // isolated off-ramp glyph mixtures. Keep the maximum channel error
            // too: brightness alone would admit a wrong purple/neutral hue.
            let luminance = dr * 0.2126 + dg * 0.7152 + db * 0.0722;
            error.max(luminance.abs() * 4.0)
        } else {
            error
        }
    }

    fn nearest_header(&self, target: [f32; 3], ramp: Option<usize>) -> u16 {
        let shades = ramp.map_or(&self.header_colors, |ramp| &self.gradient_colors[ramp]);
        let mut nearest = shades.first().copied().unwrap_or(1);
        let mut best = f32::INFINITY;
        for &index in shades {
            let error = Self::header_error(self.decoded(index), target, ramp.is_some());
            if error < best {
                nearest = index;
                best = error;
            }
        }
        nearest
    }

    fn exact_color(&self, color: [u8; 3]) -> Option<u16> {
        self.indices
            .get(&Self::mixed_key(color, [0; 3]))
            .copied()
            .filter(|&index| {
                self.colors[index as usize - 1] == color && self.glow[index as usize - 1] == [0; 3]
            })
    }

    fn exact_decoded(&self, color: [u8; 3]) -> Option<u16> {
        self.colors.iter().enumerate().find_map(|(slot, _)| {
            let index = slot as u16 + 1;
            ((slot < self.header_filled || slot >= self.header_limit)
                && self.glow[slot] == [0; 3]
                && self.decoded(index) == color)
                .then_some(index)
        })
    }

    /// Spend the reserved slots on visible, fully composed colors, not hidden
    /// silhouettes or unused combinations of every possible AA/fade coverage.
    /// Farthest-shade refinement bounds individual pixel error; counting pixel
    /// frequency would starve the narrow 32px fade behind large flat fills.
    fn prepare_header_colors(&mut self, colors: impl IntoIterator<Item = [f32; 3]>) {
        if self.header_prepared || self.header_limit == 0 {
            return;
        }
        self.header_unique.clear();
        self.header_quantized.clear();
        let mut previous = None;
        for color in colors {
            let key = color.map(f32::to_bits);
            // Raw bits, not clamped RGB: aliases can belong to different ramps.
            // A repeated input already joined the unique set even if the memo is full.
            if previous == Some(key) {
                continue;
            }
            previous = Some(key);
            if self.header_quantized.contains_key(&key) {
                continue;
            }
            let ramp = self.color_ramp(color);
            self.header_unique.insert(
                (color.map(|value| value.clamp(0.0, 255.0).to_bits()), ramp),
                (),
            );
            // Reuse the bounded output memo as an input set while collecting.
            // Excess colors still take the original classification/lookup path.
            if self.header_quantized.len() < 16384 {
                self.header_quantized.insert(key, 0);
            }
        }
        let mut samples = std::mem::take(&mut self.header_samples);
        let mut unique = std::mem::take(&mut self.header_unique);
        samples.clear();
        for ((color, ramp), ()) in unique.drain() {
            let target = color.map(f32::from_bits);
            let definition = if let Some(index) = self.endpoint(target) {
                sixel_color::rgb(self.colors[index as usize - 1])
            } else {
                self.encode_header(target)
            };
            samples.push(HeaderSample {
                target,
                ramp,
                definition,
                primary: self.primary_fades.contains_key(&color),
                minimum_error: Self::header_error(definition.rgb, target, ramp.is_some()),
                error: f32::INFINITY,
            });
        }
        self.header_unique = unique;
        samples.sort_unstable_by_key(|sample| (sample.target.map(f32::to_bits), sample.ramp));
        if samples.is_empty() {
            self.header_samples = samples;
            return;
        }
        // Share only colors with identical decoded RGB, never rounded-percent
        // aliases. A graph fallback alias or a glowing ink is not an exact shade.
        for sample in &samples {
            if let Some(index) = self.exact_decoded(sample.definition.rgb) {
                if sample.primary {
                    self.primary_fades
                        .insert(sample.target.map(f32::to_bits), Some(index));
                }
                if !self.header_colors.contains(&index) {
                    self.header_colors.push(index);
                }
                if let Some(ramp) = sample.ramp {
                    if !self.gradient_colors[ramp].contains(&index) {
                        self.gradient_colors[ramp].push(index);
                    }
                }
            }
        }
        for sample in &mut samples {
            if sample.primary {
                sample.error = if self.primary_fades[&sample.target.map(f32::to_bits)].is_some() {
                    0.0
                } else {
                    f32::INFINITY
                };
                continue;
            }
            let index = self.nearest_header(sample.target, sample.ramp);
            let error =
                Self::header_error(self.decoded(index), sample.target, sample.ramp.is_some());
            // Refine the largest displayed error, not the amount by which its
            // best encoding could improve it. Subtracting codec error would
            // starve harder-to-encode glyph colors with larger visible errors.
            sample.error = if error <= sample.minimum_error {
                0.0
            } else {
                error
            };
        }
        while self.header_filled < self.header_limit {
            let Some(sample) = samples.iter().max_by(|a, b| a.error.total_cmp(&b.error)) else {
                break;
            };
            if sample.error <= 0.00001 {
                break;
            }
            let definition = sample.definition;
            let ramp = sample.ramp;
            let index = if let Some(index) = self.exact_decoded(definition.rgb) {
                index
            } else {
                // Graph contributions remain RGB percentages. Precise header
                // definitions are independent and cannot alias that lookup map.
                self.colors[self.header_filled] = Self::percent(definition.rgb.map(f32::from));
                self.definitions[self.header_filled] = Some(definition);
                self.header_filled += 1;
                self.header_filled as u16
            };
            if !self.header_colors.contains(&index) {
                self.header_colors.push(index);
            }
            if let Some(ramp) = ramp {
                if !self.gradient_colors[ramp].contains(&index) {
                    self.gradient_colors[ramp].push(index);
                }
            }
            for sample in &mut samples {
                let same_shade = sample.definition.rgb == definition.rgb;
                if sample.ramp.is_none() || sample.ramp == ramp || same_shade {
                    if same_shade {
                        if let Some(family) = sample.ramp {
                            if !self.gradient_colors[family].contains(&index) {
                                self.gradient_colors[family].push(index);
                            }
                        }
                        if sample.primary {
                            self.primary_fades
                                .insert(sample.target.map(f32::to_bits), Some(index));
                        }
                        sample.error = 0.0;
                    } else if !sample.primary && sample.error > 0.0 {
                        // Codec error is constant for the sample. Once a sample
                        // reaches that floor, later shades cannot improve it.
                        let error = Self::header_error(
                            definition.rgb,
                            sample.target,
                            sample.ramp.is_some(),
                        );
                        sample.error = if error <= sample.minimum_error {
                            0.0
                        } else {
                            sample.error.min(error)
                        };
                    }
                }
            }
        }
        // A later scene must never rewrite a shade already emitted by this one.
        self.header_prepared = true;
        let mut quantized = std::mem::take(&mut self.header_quantized);
        for (color, index) in &mut quantized {
            *index = self.quantized(color.map(f32::from_bits));
        }
        self.header_quantized = quantized;
        self.header_samples = samples;
    }

    /// Map one final floating-point color to one nonanimated SIXEL shade.
    /// No coordinates, phase, noise, error diffusion, or spatial pattern enter
    /// the decision: equal input colors always produce equal output colors.
    fn quantized(&self, color: [f32; 3]) -> u16 {
        if let Some(&index) = self.header_quantized.get(&color.map(f32::to_bits)) {
            return index;
        }
        if let Some(index) = self.endpoint(color) {
            return index;
        }
        if let Some(&Some(index)) = self.primary_fades.get(&color.map(f32::to_bits)) {
            return index;
        }
        self.nearest_header(
            color.map(|value| value.clamp(0.0, 255.0)),
            self.color_ramp(color),
        )
    }
    fn mixed_key(solid: [u8; 3], glow: [u8; 3]) -> u64 {
        // Each channel owns one byte: equality is exact for all six u8 values.
        u64::from_le_bytes([
            solid[0], solid[1], solid[2], glow[0], glow[1], glow[2], 0, 0,
        ])
    }

    fn mixed(&mut self, solid: [u8; 3], glow: [u8; 3]) -> u16 {
        let key = Self::mixed_key(solid, glow);
        let slot = (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 59) as usize;
        let (old, index) = self.recent_indices[slot];
        if index != 0 && old == key {
            return index;
        }
        if let Some(&index) = self.indices.get(&key) {
            self.recent_indices[slot] = (key, index);
            return index;
        }
        let index = if self.colors.len() == 256 {
            if !self.nearest.current {
                let candidates = self.colors.iter().zip(&self.glow).enumerate()
                    .filter(|(slot, _)| !((self.header_filled..self.header_limit).contains(slot)
                        || self.definitions.get(*slot).copied().flatten().is_some()))
                    .map(|(slot, (&a, &b))| (slot as u16 + 1, a, b));
                if self.nearest.candidates.iter().copied().ne(candidates.clone()) {
                    self.nearest.candidates.clear();
                    self.nearest.candidates.extend(candidates);
                    self.nearest.aliases.fill(0);
                }
                self.nearest.aliases.resize(1024, 0);
                self.nearest.current = true;
            }
            // A matching candidate list permits reuse across frames. Match
            // all 48 color bits; collisions only evict a cached computation.
            let bucket = (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize;
            let cached = self.nearest.aliases[bucket];
            let mut nearest = (cached >> 48) as u16;
            if nearest == 0 || cached & 0xffff_ffff_ffff != key {
                nearest = 1;
                let mut best = i32::MAX;
                for &(index, a, b) in &self.nearest.candidates {
                    let sr = i32::from(a[0]) - i32::from(solid[0]);
                    let sg = i32::from(a[1]) - i32::from(solid[1]);
                    let sb = i32::from(a[2]) - i32::from(solid[2]);
                    let gr = i32::from(b[0]) - i32::from(glow[0]);
                    let gg = i32::from(b[1]) - i32::from(glow[1]);
                    let gb = i32::from(b[2]) - i32::from(glow[2]);
                    let error = sr * sr + sg * sg + sb * sb + gr * gr + gg * gg + gb * gb;
                    if error < best {
                        best = error;
                        nearest = index;
                    }
                }
                self.nearest.aliases[bucket] = key | (u64::from(nearest) << 48);
            }
            nearest
        } else {
            self.colors.push(solid);
            self.glow.push(glow);
            self.definitions.push(None);
            self.colors.len() as u16
        };
        // Packing changes the key, not the existing bounded memoization policy.
        if self.indices.len() < 16384 {
            self.indices.insert(key, index);
            self.recent_indices[slot] = (key, index);
        }
        index
    }

    fn write_definitions(&self, output: &mut impl Write, strength: u16) -> io::Result<()> {
        self.write_used_definitions(output, strength, |_| true)
    }

    fn write_used_definitions(&self, output: &mut impl Write, strength: u16, used: impl Fn(usize) -> bool) -> io::Result<()> {
        for (slot, (&solid, &glow)) in self.colors.iter().zip(&self.glow).enumerate() {
            if !used(slot + 1) {
                continue;
            }
            let (mode, channels) = if let Some(definition) =
                self.definitions.get(slot).copied().flatten()
            {
                (definition.mode, definition.channels)
            } else {
                let color: [u8; 3] = std::array::from_fn(|channel| {
                    solid[channel].saturating_add((u16::from(glow[channel]) * strength / 100) as u8)
                });
                (2, color.map(u16::from))
            };
            write!(
                output,
                "#{};{};{};{};{}",
                super::sixel_register(slot + 1),
                mode,
                channels[0],
                channels[1],
                channels[2]
            )?;
        }
        Ok(())
    }
}

// Ordinary buffer runs keep their already-owned String; lane identities share
// layout storage instead of allocating/copying that String on every pan frame.
#[derive(Hash, PartialEq, Eq)]
enum RunText {
    Owned(String),
    Shared(Arc<str>),
}

impl std::ops::Deref for RunText {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Owned(text) => text,
            Self::Shared(text) => text,
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
struct RunKey {
    text: RunText,
    metrics: Metrics,
    bold: bool,
    italic: bool,
}

fn symbol_grapheme(grapheme: &str) -> bool {
    // Wide emoji, presentation selectors and ZWJ sequences keep the normal
    // emoji fallback path. Single-column Unicode symbols need natural outlines,
    // not the condensed alternatives supplied by many monospace faces.
    grapheme.width() == 1
        && grapheme.chars().any(|character| {
            matches!(
                get_general_category(character),
                GeneralCategory::MathSymbol
                    | GeneralCategory::OtherSymbol
                    | GeneralCategory::CurrencySymbol
                    | GeneralCategory::ModifierSymbol
            )
        })
}
struct Glyph {
    key: CacheKey,
    x: f32,
    y: f32,
    has_advance: bool,
}
struct Fonts {
    system: FontSystem,
    edge_text: edge_text::EdgeText,
    symbol_fonts: Vec<(&'static str, Arc<Font>)>,
    buffer: TextBuffer,
    swash: SwashCache,
    runs: HashMap<RunKey, Vec<Glyph>>,
}
impl Fonts {
    fn new() -> Self {
        let mut system = FontSystem::new();
        // Graph, clipped tabs and menu glyphs share the configured terminal face.
        // Keep the explicit family to preserve natural Unicode symbol fallbacks.
        let edge_text = edge_text::EdgeText::new(&mut system);
        let symbol_fonts = [
            "Noto Sans Symbols 2",
            "Noto Sans Math",
            "Noto Sans Symbols",
            "Segoe UI Symbol",
            "Apple Symbols",
            "Symbola",
            "DejaVu Sans",
        ]
        .into_iter()
        .filter_map(|family| {
            let id = system.db().query(&fontdb::Query {
                families: &[Family::Name(family)],
                ..fontdb::Query::default()
            })?;
            system.get_font(id).map(|font| (family, font))
        })
        .collect();
        let mut buffer = TextBuffer::new(&mut system, TextMetrics::new(16.0, 20.0));
        buffer.set_wrap(&mut system, Wrap::None);
        buffer.set_size(&mut system, None, None);
        Self {
            system,
            edge_text,
            symbol_fonts,
            buffer,
            swash: SwashCache::new(),
            runs: HashMap::new(),
        }
    }
    fn available(&self) -> bool {
        self.system.db().faces().next().is_some()
    }
    fn bound_caches(&mut self) {
        if self.runs.len() >= MAX_RUNS {
            self.runs.clear();
        }
        if self
            .swash
            .image_cache
            .values()
            .flatten()
            .map(|image| image.data.len())
            .sum::<usize>()
            > MAX_GLYPH_BYTES
        {
            self.swash.image_cache.clear();
        }
    }
    fn shape(&mut self, key: &RunKey) -> Vec<Glyph> {
        self.buffer.set_metrics(
            &mut self.system,
            TextMetrics::new(key.metrics.height as f32 * 0.8, key.metrics.height as f32),
        );
        let attrs = Attrs::new()
            .family(Family::Name(self.edge_text.primary_family()))
            .weight(if key.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .style(if key.italic {
                Style::Italic
            } else {
                Style::Normal
            });
        if key.text.graphemes(true).any(symbol_grapheme) {
            let symbol_fonts = &self.symbol_fonts;
            let spans = key.text.graphemes(true).map(|grapheme| {
                let family = symbol_grapheme(grapheme)
                    .then(|| {
                        symbol_fonts
                            .iter()
                            .find(|(_, font)| {
                                grapheme.chars().all(|character| {
                                    font.rustybuzz().glyph_index(character).is_some()
                                })
                            })
                            .map(|(family, _)| *family)
                    })
                    .flatten();
                (
                    grapheme,
                    family.map_or_else(
                        || attrs.clone(),
                        |family| attrs.clone().family(Family::Name(family)),
                    ),
                )
            });
            self.buffer
                .set_rich_text(&mut self.system, spans, &attrs, Shaping::Advanced, None);
        } else {
            self.buffer
                .set_text(&mut self.system, &key.text, &attrs, Shaping::Advanced);
        }
        self.buffer.shape_until_scroll(&mut self.system, false);
        let mut columns = Vec::new();
        let mut column = 0;
        for (start, grapheme) in key.text.grapheme_indices(true) {
            columns.push((start, column));
            column += grapheme.width().max(1) as i32;
        }
        let mut result = Vec::new();
        for run in self.buffer.layout_runs() {
            // Shape the whole styled run (including joins/ligatures), then anchor
            // clusters to their original terminal columns. No wrapping or zoom-
            // dependent shaping occurs. Marks sharing a cluster retain offsets.
            let mut clusters: HashMap<usize, (f32, f32, usize)> = HashMap::new();
            for glyph in run.glyphs {
                clusters
                    .entry(glyph.start)
                    .and_modify(|(left, advance, end)| {
                        *left = left.min(glyph.x);
                        *advance += glyph.w;
                        *end = (*end).max(glyph.end);
                    })
                    .or_insert((glyph.x, glyph.w, glyph.end));
            }
            for glyph in run.glyphs {
                if key.text[glyph.start..glyph.end]
                    .chars()
                    .all(char::is_whitespace)
                {
                    continue;
                }
                let column = columns
                    .partition_point(|(start, _)| *start <= glyph.start)
                    .saturating_sub(1);
                let x = columns.get(column).map_or(0, |(_, column)| *column) * key.metrics.width;
                let (left, advance, end) = clusters[&glyph.start];
                let slots =
                    key.text[glyph.start..end].width().max(1) as f32 * key.metrics.width as f32;
                // Natural fallback symbols may be wider than their terminal
                // allocation. Fit the WHOLE cluster uniformly, including marks,
                // never squeeze one axis or change the following column anchor.
                // Sum intrinsic advances, rather than subtracting absolute
                // positions: cancellation must not give repeated glyphs
                // different fitted sizes and subpixel cache keys.
                let fit = (slots / advance.max(f32::EPSILON)).min(1.0);
                let mut natural = glyph.clone();
                natural.font_size *= fit;
                natural.x =
                    x as f32 + ((slots - advance * fit) * 0.5).max(0.0) + (glyph.x - left) * fit;
                natural.y = glyph.y * fit;
                let physical = natural.physical((0.0, run.line_y), 1.0);
                result.push(Glyph {
                    key: physical.cache_key,
                    x: natural.x + natural.font_size * natural.x_offset,
                    y: natural.y - natural.font_size * natural.y_offset + run.line_y,
                    has_advance: glyph.w > 0.0,
                });
            }
        }
        result
    }
    fn draw_run(
        &mut self,
        key: RunKey,
        canvas: &mut Canvas<'_>,
        origin: (i32, i32),
        foreground: [u8; 3],
        background: [u8; 3],
        faded: bool,
        backdrop: [u8; 3],
        palette: &mut Palette,
    ) {
        let metrics = key.metrics;
        let glyphs = if self.runs.contains_key(&key) {
            self.runs.get(&key).expect("cached run")
        } else {
            if self.runs.len() >= MAX_RUNS {
                self.runs.clear();
            }
            let glyphs = self.shape(&key);
            self.runs.entry(key).or_insert(glyphs)
        };
        let density = canvas.density as f32;
        let mut mask_colors = [0; 8];
        for glyph in glyphs {
            let (cache_key, x, y) = CacheKey::new(
                glyph.key.font_id,
                glyph.key.glyph_id,
                f32::from_bits(glyph.key.font_size_bits) * density,
                (
                    (origin.0 as f32 + glyph.x) * density,
                    ((origin.1 as f32 + glyph.y) * density).trunc(),
                ),
                glyph.key.flags,
            );
            let Some(image) = self.swash.get_image(&mut self.system, cache_key) else {
                // Default-ignorable glyphs (for example the joiner in an emoji
                // cluster) legitimately have neither outline nor advance.
                if !glyph.has_advance {
                    continue;
                }
                // An unavailable outline must be visible, not disappear. Font
                // fallback normally supplies .notdef before this last resort.
                let color = palette.index(foreground, false);
                let x = origin.0 + glyph.x as i32;
                let y = origin.1 + 2;
                canvas.horizontal(x, x + metrics.width - 2, y, color);
                canvas.horizontal(x, x + metrics.width - 2, y + metrics.height - 5, color);
                canvas.vertical(x, y, y + metrics.height - 5, color);
                canvas.vertical(x + metrics.width - 2, y, y + metrics.height - 5, color);
                continue;
            };
            let width = image.placement.width as usize;
            let left = x + image.placement.left;
            let top = y - image.placement.top;
            for y in 0..image.placement.height as usize {
                for x in 0..width {
                    let index = y * width + x;
                    let (ink, alpha) = match image.content {
                        SwashContent::Mask => (foreground, image.data[index]),
                        SwashContent::Color => {
                            let at = index * 4;
                            (
                                if faded {
                                    half_rgb(
                                        [image.data[at], image.data[at + 1], image.data[at + 2]],
                                        backdrop,
                                    )
                                } else {
                                    [image.data[at], image.data[at + 1], image.data[at + 2]]
                                },
                                image.data[at + 3],
                            )
                        }
                        SwashContent::SubpixelMask => {
                            let at = index * 4;
                            (foreground, *image.data[at..at + 3].iter().max().unwrap())
                        }
                    };
                    // Eight coverage levels bound text palette pressure; color
                    // emoji still use their embedded RGB and alpha.
                    let alpha = (u16::from(alpha) * 7 + 127) / 255;
                    if alpha == 0 {
                        continue;
                    }
                    let cached = &mut mask_colors[alpha as usize];
                    let color = if image.content != SwashContent::Color && *cached != 0 {
                        *cached
                    } else {
                        let color = std::array::from_fn(|channel| {
                            ((u16::from(ink[channel]) * alpha
                                + u16::from(background[channel]) * (7 - alpha)
                                + 3)
                                / 7) as u8
                        });
                        let color = palette.index(color, false);
                        if image.content != SwashContent::Color {
                            *cached = color;
                        }
                        color
                    };
                    canvas.pixel(left + x as i32, top + y as i32, color);
                }
            }
        }
    }
}

const SEGMENT_MASK_ENTRIES: usize = 32;
const SEGMENT_MASK_BYTES: usize = 64 * 1024;

struct SegmentMask {
    key: [i32; 5],
    width: usize,
    samples: Vec<u8>,
}

struct SegmentCoverage<'a> {
    mask: &'a SegmentMask,
    x: i32,
    y: i32,
}

impl SegmentCoverage<'_> {
    fn at(&self, x: i32, y: i32) -> u8 {
        self.mask.samples[(y - self.y) as usize * self.mask.width + (x - self.x) as usize]
    }
}

#[derive(Default)]
struct SegmentMasks {
    entries: Vec<SegmentMask>,
    bytes: usize,
}

impl SegmentMasks {
    fn get(
        &mut self,
        density: i32,
        a: (f64, f64),
        b: (f64, f64),
        distance: &impl Fn(f64, f64) -> f64,
    ) -> Option<SegmentCoverage<'_>> {
        // Binary densities preserve exact sample-to-endpoint differences.
        // At density 3, half-grid taps differ by odd multiples of 1/24.
        // The fixed 0.9 stroke has squared cap threshold 466.56 in that
        // grid, separated from every integer squared tap radius. Its minimum
        // distance gap exceeds 4e-4 (straight/endpoint gaps are larger).
        // This coordinate bound keeps rounding far below 2^-20, so membership
        // remains translation-invariant even when sample coordinates round.
        if !matches!(density, 1..=3)
            || (a.0 != b.0 && a.1 != b.1)
            || a == b
            || [a.0, a.1, b.0, b.1].into_iter().any(|value| {
                !value.is_finite()
                    || value.abs() > MAX_SOURCE_PIXELS as f64
                    || (value * 2.0).fract() != 0.0
            })
        {
            return None;
        }
        let left = a.0.min(b.0);
        let top = a.1.min(b.1);
        let base = (left.floor(), top.floor());
        let key = [
            ((a.0 - base.0) * 2.0) as i32,
            ((a.1 - base.1) * 2.0) as i32,
            ((b.0 - base.0) * 2.0) as i32,
            ((b.1 - base.1) * 2.0) as i32,
            density,
        ];
        let d = f64::from(density);
        let x0 = ((left - 1.0) * d).floor() as i32;
        let y0 = ((top - 1.0) * d).floor() as i32;
        if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            return Some(SegmentCoverage {
                mask: &self.entries[index],
                x: x0,
                y: y0,
            });
        }
        let x1 = ((a.0.max(b.0) + 1.0) * d).ceil() as i32;
        let y1 = ((a.1.max(b.1) + 1.0) * d).ceil() as i32;
        let width = usize::try_from(x1 - x0).ok()?;
        let height = usize::try_from(y1 - y0).ok()?;
        let area = width.checked_mul(height)?;
        if area == 0 || area > SEGMENT_MASK_BYTES {
            return None;
        }
        // Reserve before eviction or any output/palette mutation. The entry
        // vector is bounded separately; one construction mask is additional
        // to the retained payload budget until FIFO eviction completes.
        if self.entries.capacity() < SEGMENT_MASK_ENTRIES {
            self.entries
                .try_reserve_exact(SEGMENT_MASK_ENTRIES - self.entries.len())
                .ok()?;
        }
        let mut samples = Vec::new();
        samples.try_reserve_exact(area).ok()?;
        if samples.capacity() > SEGMENT_MASK_BYTES {
            return None;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                samples.push(shape_coverage(distance, x, y, d));
            }
        }
        let bytes = samples.capacity();
        while !self.entries.is_empty()
            && (self.entries.len() >= SEGMENT_MASK_ENTRIES
                || self.bytes + bytes > SEGMENT_MASK_BYTES)
        {
            self.bytes -= self.entries.remove(0).samples.capacity();
        }
        self.bytes += bytes;
        self.entries.push(SegmentMask {
            key,
            width,
            samples,
        });
        Some(SegmentCoverage {
            mask: self.entries.last().unwrap(),
            x: x0,
            y: y0,
        })
    }
}

pub(super) struct GraphRaster {
    fonts: Fonts,
    canonical: Vec<u16>,
    source_rows: Vec<SourceRow>,
    pixels: Vec<u16>,
    palette: Palette,
    encoded: Vec<u8>,
    encoder: SixelEncoder,
    previous: Vec<Snapshot>,
    metrics: Option<Metrics>,
    terminal_palette: Option<TerminalPalette>,
    clip: Rect,
    fixed_extent: Option<(usize, usize)>,
    konsole_truecolor: bool,
    cell_fills: Vec<u8>,
    tabs: tab_raster::TabRaster,
    segment_masks: SegmentMasks,
    lane_header_pixels: Vec<u16>,
    lane_header_icon: Vec<u16>,
    lane_drag_active: bool,
    lane_drag: Option<LaneDrag>,
    scroll_damage: Option<Rect>,
}
impl GraphRaster {
    pub(super) fn new() -> Self {
        Self {
            fonts: Fonts::new(),
            canonical: Vec::new(),
            source_rows: Vec::new(),
            pixels: Vec::new(),
            palette: Palette::default(),
            encoded: Vec::new(),
            encoder: SixelEncoder::default(),
            previous: Vec::new(),
            metrics: None,
            terminal_palette: None,
            clip: Rect::default(),
            fixed_extent: None,
            // Konsole replaces exactly the addressed SIXEL cells when native
            // text is written over them. Do not assume this of other decoders
            // or of an intervening terminal multiplexer.
            konsole_truecolor: std::env::var_os("KONSOLE_VERSION").is_some()
                && matches!(std::env::var("COLORTERM").as_deref(), Ok("truecolor" | "24bit"))
                && std::env::var_os("TMUX").is_none() && std::env::var_os("STY").is_none(),
            cell_fills: Vec::new(),
            tabs: tab_raster::TabRaster::default(),
            segment_masks: SegmentMasks::default(),
            lane_header_pixels: Vec::new(),
            lane_header_icon: Vec::new(),
            lane_drag_active: false,
            lane_drag: None,
            scroll_damage: None,
        }
    }
    pub(super) fn available(&self) -> bool {
        self.fonts.available()
    }
    pub(super) fn invalidate(&mut self) {
        self.metrics = None;
        self.lane_drag = None;
        self.scroll_damage = None;
    }

    pub(super) fn scroll_pending(&self) -> bool { self.scroll_damage.is_some() }

    pub(super) fn retains_editor(&mut self, scene: &Scene, metrics: Metrics, palette: &TerminalPalette) -> bool {
        self.scroll_damage = None;
        let [old] = self.previous.as_slice() else { return false };
        if !scene.enabled || !scene.fixed_screen || scene.tab_exclusion != scene.native_text
            || self.metrics != Some(metrics) || self.terminal_palette.as_ref() != Some(palette)
            || self.fixed_extent != Self::screen_extent(scene, metrics) { return false; }
        if !scene.native_text.is_empty() && old.matches(scene) { return true; }

        // A fixed, opaque cell surface has a one-to-one mapping from the
        // local raster to CUP positions. Never crop a transformed world, a
        // floating layer or a changing page around the scrolling rows.
        let list = scene.scroll_region;
        if list.is_empty() || list.intersects(scene.native_text)
            || list.intersection(scene.native_captions) != list
            || scene.graph_grid || scene.overlay || scene.native_overlay || scene.output_clip.is_some()
            || scene.transform != Some(GraphTransform { viewport: scene.clip, scale: 1.0, offset_x: 0.0, offset_y: 0.0 })
            || !old.matches_outside(scene, list) { return false; }
        // Include the antialiased edges of row outlines and divider strokes.
        let damage = Rect::new(list.x.saturating_sub(1), list.y.saturating_sub(1),
            list.width.saturating_add(2), list.height.saturating_add(2));
        if damage.intersection(scene.native_captions) != damage || damage.intersects(scene.native_text)
            || damage.bottom() >= scene.clip.bottom() { return false; }
        self.scroll_damage = Some(damage);
        true
    }

    fn screen_extent(scene: &Scene, metrics: Metrics) -> Option<(usize, usize)> {
        let grid = scene.physical_clip();
        let tty = crossterm::terminal::window_size().ok()?;
        let (w, h) = (i32::from(tty.width), i32::from(tty.height));
        (grid == Rect::new(0, 0, tty.columns, tty.rows)
            && w / metrics.width == i32::from(grid.width)
            && h / metrics.height == i32::from(grid.height)
            && (w as usize * h as usize) <= MAX_PIXELS)
            .then_some((w as usize, h as usize))
    }

    pub(super) fn paint(
        &mut self,
        output: &mut impl Write,
        scenes: &[&Scene],
        metrics: Metrics,
        terminal_palette: &TerminalPalette,
    ) -> io::Result<bool> {
        // A fixed-screen image may include a trailing partial cell. Only use
        // the PTY's own pixel extent when it agrees with this frame's grid.
        let extent = scenes.iter().find(|s| s.enabled && s.fixed_screen)
            .and_then(|s| Self::screen_extent(s, metrics));
        if self.fixed_extent != extent {
            self.fixed_extent = extent;
            self.invalidate();
        }
        self.render(scenes, metrics, terminal_palette)?;
        if self.clip.is_empty() {
            return Ok(false);
        }
        let strength = shimmer_strength(
            scenes
                .iter()
                .map(|scene| scene.elapsed_ms)
                .max()
                .unwrap_or(0),
        );
        if let Some(drag) = &mut self.lane_drag {
            drag.strength = strength;
        }

        let fixed = scenes.iter().any(|s| s.enabled && s.fixed_screen);
        let pinned = self.clip.x == 0 && self.clip.y == 0 && fixed;
        if pinned {
            output.write_all(b"\x1b[?80h")?;
        }
        let (width, height) = self.fixed_extent.filter(|_| pinned).unwrap_or((
            usize::from(self.clip.width) * metrics.width as usize,
            usize::from(self.clip.height) * metrics.height as usize,
        ));
        write!(
            output,
            "\x1b7\x1b[{};{}H\x1bP7;1;q\"1;1;{};{}",
            self.clip.y + 1,
            self.clip.x + 1,
            width, height
        )?;

        self.palette.write_definitions(output, strength)?;

        output.write_all(&self.encoded)?;
        if pinned { output.write_all(b"\x1b[?80l")?; }
        if fixed {
            output.write_all(&self.cell_fills)?;
            // SIXEL may erase even transparent cells. Restore native ink in
            // z-order, never writing the underlying page over an opaque dialog.
            use ratatui::backend::{Backend, CrosstermBackend};
            let modal = scenes.iter().find(|s| s.enabled && s.native_overlay && !s.clip.is_empty())
                .map_or(Rect::default(), |s| s.physical_clip());
            for s in scenes.iter().filter(|s| s.enabled && (s.fixed_screen || s.native_overlay)) {
                let Some(buffer) = &s.graph_buffer else { continue };
                let area = if s.native_captions.is_empty() { s.native_text } else { s.native_captions }
                    .intersection(buffer.area).intersection(self.clip);
                if area.is_empty() { continue; }
                let cells = (area.y..area.bottom()).flat_map(|y| {
                    let mut next = area.x;
                    (area.x..area.right()).filter_map(move |x| {
                        if x < next { return None; }
                        let c = &buffer[(x,y)];
                        next = x.saturating_add(c.symbol().width().max(1) as u16);
                        if s.fixed_screen && modal.y <= y && y < modal.bottom() && x < modal.right() && next > modal.x {
                            return None;
                        }
                        (c.symbol() != " " || c.modifier.contains(Modifier::REVERSED)
                            || s.native_text.contains((x,y).into())).then_some((x,y,c))
                    })
                });
                CrosstermBackend::new(&mut *output).draw(cells)?;
            }
        }

        output.write_all(b"\x1b8")?;
        Ok(true)
    }

    fn render(
        &mut self,
        scenes: &[&Scene],
        metrics: Metrics,
        terminal_palette: &TerminalPalette,
    ) -> io::Result<()> {
        let active: Vec<_> = scenes
            .iter()
            .copied()
            .filter(|scene| {
                scene.enabled
                    && !scene.physical_clip().is_empty()
                    && (!scene.cells.is_empty()
                        || scene.graph_grid
                        || !scene.graph_boxes.is_empty()
                        || !scene.graph_disclosures.is_empty()
                        || !scene.graph_lane_headers.is_empty()
                        || scene.graph_frame.is_some()
                        || !scene.icons.is_empty()
                        || !scene.menu_labels.is_empty()
                        || !scene.buttons.is_empty()
                        || scene.tab_baseline.is_some()
                        || (scene.transform.is_some() && scene.graph_buffer.is_some()))
            })
            .collect();
        let damage = self.scroll_damage.take().filter(|_| matches!(active.as_slice(), [s] if s.fixed_screen));
        let clip = damage.unwrap_or_else(|| active.iter().map(|s| s.physical_clip())
            .reduce(|a, b| a.union(b)).unwrap_or_default());
        // The snapshot describes the whole retained screen, but the last
        // encoding may contain only a list patch. Never replay it as a page.
        if self.clip == clip && self.metrics == Some(metrics)
            && self.terminal_palette.as_ref() == Some(terminal_palette)
            && self.previous.len() == active.len()
            && self
                .previous
                .iter()
                .zip(&active)
                .all(|(old, scene)| old.matches(scene))
        {
            return Ok(());
        }
        self.lane_drag = None;
        if clip.is_empty() {
            self.clip = clip;
            self.previous.clear();
            self.pixels.clear();
            self.encoded.clear();
            self.cell_fills.clear();
            return Ok(());
        }
        if !self.available() {
            return Err(io::Error::other(
                "Cannot rasterize Graph text: no system fonts available",
            ));
        }

        let (width, height) = dimensions(clip, metrics, MAX_PIXELS)?;
        // Initialize on the first layer: vertical lane tints already supply an
        // entire background row, including its transparent margins.
        let mut clear_base = true;
        self.pixels.resize(width * height, 0);
        self.palette.clear();
        self.fonts.bound_caches();
        // Reserve graph hue families before header ramps and before any AA
        // consumes the finite palette. Fractional projection needs their shades.
        for scene in active.iter().filter(|scene| scene.graph_grid) {
            if let Some(buffer) = &scene.graph_buffer {
                for cell in &buffer.content {
                    if cell.symbol() != " " {
                        let (foreground, background) = cell_colors(cell, terminal_palette);
                        self.palette.reserve_gradient(background, foreground);
                    }
                }
            }
        }
        let graph_gradients = self.palette.gradients.len();
        // Header glyph ramps remain independently budgeted.
        for scene in &active {
            for header in &scene.graph_lane_headers {
                self.palette.reserve_gradient(
                    graph_ink(
                        lane_header_background(header.color, header.selected_offset.is_some(), terminal_palette),
                        scene,
                        terminal_palette,
                    ),
                    graph_ink(rgb(header.color, terminal_palette), scene, terminal_palette),
                );
            }
            for label in &scene.menu_labels {
                let (foreground, background) = menu_label_colors(label, scene, terminal_palette);
                self.palette.reserve_gradient(background, foreground);
                if let Some(colors) = &label.column_colors {
                    for &color in colors.iter() {
                        self.palette.reserve_gradient(
                            background,
                            menu_label_foreground(color, label, scene, terminal_palette),
                        );
                    }
                }
            }
            for icon in &scene.icons {
                if let Some(colors) = icon.gradient {
                    let background = if icon.background == Color::Reset {
                        terminal_palette[DEFAULT_BACKGROUND]
                    } else {
                        rgb(icon.background, terminal_palette)
                    };
                    for color in colors {
                        self.palette
                            .reserve_gradient(background, rgb(color, terminal_palette));
                    }
                }
            }
            if scene.tab_baseline.is_some() {
                self.palette.reserve_gradient([0; 3], [255; 3]);
            }
            for cell in &scene.tab_edge_cells {
                let foreground = cell_colors(&cell.cell, terminal_palette).0;
                let background = scene
                    .tabs
                    .get(cell.tab)
                    .map_or(terminal_palette[DEFAULT_BACKGROUND], |tab| {
                        rgb(tab.background, terminal_palette)
                    });
                self.palette.reserve_gradient(background, foreground);
                self.palette
                    .reserve_gradient(terminal_palette[DEFAULT_BACKGROUND], foreground);
            }
            tab_raster::reserve_gradient_colors(
                &mut self.palette,
                terminal_palette,
                &scene.tabs,
                scene.tab_baseline,
            );
            for tab in scene.tabs.iter().filter(|tab| tab.fade_left) {
                self.palette.reserve_fade(
                    terminal_palette[DEFAULT_BACKGROUND],
                    rgb(tab.background, terminal_palette),
                );
            }
        }
        // Rounded controls share this raster with changing graph hues. Protect
        // their solid and 4x4 stroke-coverage shades before graph allocation;
        // palette exhaustion must not recolor an otherwise static border.
        for scene in &active {
            for button in &scene.buttons {
                let fill = if button.background == Color::Reset {
                    terminal_palette[DEFAULT_BACKGROUND]
                } else {
                    rgb(button.background, terminal_palette)
                };
                let stroke = rgb(button.border, terminal_palette);
                if scene.fixed_screen {
                    // Opaque panels occupy much of the screen. Keep the nearest
                    // protocol color, not just the nearest whole RGB percentage.
                    let index = self.palette.index(fill, false);
                    let slot = usize::from(index - 1);
                    if self.palette.colors[slot] == Palette::rgb_percent(fill)
                        && self.palette.glow[slot] == [0; 3]
                        && self.palette.definitions[slot].is_none()
                    {
                        self.palette.definitions[slot] = Some(sixel_color::panel_fill(fill));
                    }
                }
                for under in [terminal_palette[DEFAULT_BACKGROUND], fill] {
                    for coverage in 0..=16_u16 {
                        self.palette.index(
                            std::array::from_fn(|i| {
                                ((u16::from(under[i]) * (16 - coverage)
                                    + u16::from(stroke[i]) * coverage
                                    + 8)
                                    / 16) as u8
                            }),
                            false,
                        );
                    }
                }
            }
        }
        self.palette.finish_gradients();
        // Reserve primitive inks before antialias/emoji colors consume the palette.
        for scene in &active {
            if scene.graph_grid {
                self.palette
                    .index(graph_ink([67, 61, 78], scene, terminal_palette), false);
                self.palette
                    .index(graph_ink([83, 67, 100], scene, terminal_palette), false);
                for lane in &scene.graph_lanes {
                    self.palette.index(
                        graph_ink(
                            lane_background(lane.color, terminal_palette),
                            scene,
                            terminal_palette,
                        ),
                        false,
                    );
                }
            }
            if scene.graph_grid {
                for color in [[198, 195, 207], [139, 212, 80], [20, 18, 27]] {
                    self.palette
                        .index(graph_ink(color, scene, terminal_palette), false);
                }
            }
            for cell in &scene.cells {
                primitive_ink(&mut self.palette, scene, cell, false, terminal_palette);
                if cell.halo_radius > 0 && !scene.graph_grid {
                    primitive_ink(&mut self.palette, scene, cell, true, terminal_palette);
                }
            }
            if let Some(baseline) = scene.tab_baseline {
                self.palette.index(rgb(baseline, terminal_palette), false);
            }
            for tab in &scene.tabs {
                self.palette
                    .index(rgb(tab.background, terminal_palette), false);
                self.palette.index(rgb(tab.border, terminal_palette), false);
            }
            for disclosure in &scene.graph_disclosures {
                self.palette.index(
                    graph_ink(
                        rgb(disclosure.color, terminal_palette),
                        scene,
                        terminal_palette,
                    ),
                    false,
                );
            }
            for icon in &scene.icons {
                self.palette.index(rgb(icon.color, terminal_palette), false);
                self.palette
                    .index(rgb(icon.background, terminal_palette), false);
            }
            for label in &scene.menu_labels {
                let (foreground, background) = menu_label_colors(label, scene, terminal_palette);
                self.palette.index(foreground, false);
                self.palette.index(background, false);
                if let Some(colors) = &label.column_colors {
                    for &color in colors.iter() {
                        self.palette.index(
                            menu_label_foreground(color, label, scene, terminal_palette),
                            false,
                        );
                    }
                }
            }
            for header in &scene.graph_lane_headers {
                if header.selected_offset.is_some() {
                    self.palette.index(
                        graph_ink(rgb(MENU_SELECTED_BORDER, terminal_palette), scene, terminal_palette),
                        false,
                    );
                }
                self.palette.index(
                    graph_ink(rgb(header.color, terminal_palette), scene, terminal_palette),
                    false,
                );
                self.palette.index(
                    graph_ink(
                        lane_header_background(header.color, header.selected_offset.is_some(), terminal_palette),
                        scene,
                        terminal_palette,
                    ),
                    false,
                );
            }
        }
        // Spend the graph's remaining slots evenly across its visible hues,
        // coarse shades first. Otherwise early yellow/neutral AA can exhaust
        // the palette and turn downsampled blue or green edges gray.
        for step in [4_u16, 2, 6, 1, 3, 5, 7] {
            for ramp in 0..graph_gradients {
                if self.palette.colors.len() == 256 {
                    break;
                }
                let (from, to) = self.palette.gradients[ramp];
                let shade = std::array::from_fn(|channel| {
                    ((u16::from(from[channel]) * (8 - step) + u16::from(to[channel]) * step + 4)
                        / 8) as u8
                });
                self.palette.index(shade, false);
            }
        }
        let mut transforms = Vec::new();
        for scene in &active {
            let group_key = transform_group(scene);
            if !group_key.0.valid() {
                return Err(io::Error::other("Invalid Graph transform"));
            }
            if !transforms.contains(&group_key) {
                transforms.push(group_key);
            }
        }

        let capture = self.lane_drag_active.then(|| LaneDrag::layer(&active, &transforms)).flatten();
        for (transform, physical, overlay) in transforms {
            // The lattice is anchored in canonical physical pixels, including
            // negative space, but rasterized directly at the output resolution.
            for scene in active.iter().filter(|scene| {
                scene.graph_grid
                    && !scene.overlay
                    && scene.transform == Some(transform)
                    && scene.physical_clip() == physical
                    && scene.overlay == overlay
            }) {
                let mut canvas = Canvas {
                    source_rows: None,
                    pixels: &mut self.pixels,
                    width: width as i32,
                    height: height as i32,
                    density: 1,
                    metrics,
                    origin: (i32::from(clip.x), i32::from(clip.y)),
                    radius: 0,
                    clip: screen_clip(physical, clip, metrics),
                };
                if let Some(frame) = scene.graph_frame {
                    canvas.clip = graph_frame_clip(frame, &canvas);
                }
                let first_layer = std::mem::take(&mut clear_base);
                if first_layer
                    && !scene.graph_lanes.is_empty()
                    && scene.graph_lanes.iter().all(|lane| !lane.horizontal)
                    && canvas.clip.1 >= 0 && canvas.clip.1 < canvas.clip.3 && canvas.clip.3 <= canvas.height
                {
                    initialize_lane_rows(&mut canvas, transform, scene, &mut self.palette, terminal_palette);
                } else {
                    if first_layer {
                        canvas.pixels.fill(0);
                    }
                    paint_graph_lanes(&mut canvas, transform, scene, &mut self.palette, terminal_palette);
                }
                canvas.clip = screen_clip(physical.intersection(transform.viewport), clip, metrics);
                let opacity = transform.scale.min(1.0);
                let grid = std::array::from_fn(|channel| {
                    let background = f64::from(terminal_palette[DEFAULT_BACKGROUND][channel]);
                    (background + (f64::from([67, 61, 78][channel]) - background) * opacity).round()
                        as u8
                });
                let ink = self
                    .palette
                    .index(graph_ink(grid, scene, terminal_palette), false);
                paint_grid(&mut canvas, transform, ink);
            }
            if std::mem::take(&mut clear_base) {
                self.pixels.fill(0);
            }
            let group: Vec<_> = active
                .iter()
                .copied()
                .filter(|scene| {
                    scene.physical_clip() == physical
                        && scene.overlay == overlay
                        && scene.transform.map_or(
                            transform.scale == 1.0
                                && transform.viewport == scene.clip
                                && transform.offset_x == -f64::from(scene.clip.x)
                                && transform.offset_y == -f64::from(scene.clip.y),
                            |value| value == transform,
                        )
                })
                .collect();
            // Palette saturation must see the same canonical composition and
            // projection order regardless of a later physical output crop.
            // Bound the complete projection as well as its canonical allocation.
            dimensions(transform.viewport, metrics, MAX_PIXELS)?;
            let source = if let Some(damage) = damage {
                // Shape neighboring controls in full before clipping their
                // edges: their optical center must not shift with the crop.
                Rect::new(damage.x.saturating_sub(3), damage.y.saturating_sub(3),
                    damage.width.saturating_add(6), damage.height.saturating_add(6)).intersection(transform.viewport)
            } else { source_viewport(transform)? };
            // Keep screen-fixed layers visible even when pan exposes only
            // negative canonical space, outside the terminal Buffer domain.
            let source = if source.is_empty() {
                Rect::new(0, 0, 1, 1)
            } else {
                source
            };
            // Shape once in canonical columns. Rasterize outlines at the next
            // integer resolution bucket, then filter at most that small residual
            // ratio. At 200/300% glyphs are already at the exact output resolution.
            // The source is the inverse viewport, never the full graph.
            let density = transform.scale.ceil().max(1.0) as i32;
            let raster_metrics = Metrics {
                width: metrics.width.saturating_mul(density),
                height: metrics.height.saturating_mul(density),
            };
            let (raster_width, raster_height) =
                dimensions(source, raster_metrics, MAX_SOURCE_PIXELS)?;
            let source_width = usize::from(source.width) * metrics.width as usize;
            let source_height = usize::from(source.height) * metrics.height as usize;
            // Every initialized pixel is zero between groups. Retain length as
            // well as capacity so smaller layers do not reinitialize old tails.
            let source_pixels = raster_width * raster_height;
            if self.canonical.len() < source_pixels {
                self.canonical.resize(source_pixels, 0);
            }
            // Supersampled magnification sources can be larger than the
            // viewport. Track the written spans for filtering and clearing
            // rather than rediscovering or resetting the whole canvas.
            let source_rows_min = if transform.scale >= 1.0 {
                LARGE_SOURCE_ROWS_MIN_PIXELS
            } else {
                SOURCE_ROWS_MIN_PIXELS
            };
            #[cfg(test)]
            let source_rows_min = SOURCE_ROWS_MIN_PIXELS_LIMIT
                .with(|limit| limit.get().unwrap_or(source_rows_min));
            let source_rows = if source_pixels >= source_rows_min {
                prepare_source_rows(raster_height, &mut self.source_rows)
            } else {
                self.source_rows.clear();
                None
            };
            let mut canvas = Canvas {
                source_rows,
                pixels: &mut self.canonical[..source_pixels],
                width: source_width as i32,
                height: source_height as i32,
                density,
                metrics,
                origin: (i32::from(source.x), i32::from(source.y)),
                radius: 0,
                clip: (0, 0, source_width as i32, source_height as i32),
            };
            // Graph backgrounds are shape masks, painted after routes. Cell-wide
            // backing is retained only for non-Graph surfaces such as Kanban.
            for scene in &group {
                if scene.transform.is_some() && !scene.graph_grid {
                    if let Some(buffer) = &scene.graph_buffer {
                        canvas.clip = source_clip(transform, source, scene.clip, metrics);
                        paint_backgrounds(
                            buffer,
                            damage.map_or(buffer.area, |_| source.intersection(buffer.area)),
                            &mut canvas,
                            &mut self.palette,
                            terminal_palette,
                            scene.faded_node,
                        );
                    }
                }
            }
            for scene in &group {
                if scene.transform.is_some() {
                    canvas.clip = source_clip(transform, source, scene.clip, metrics);
                    paint_graph_boxes(
                        scene,
                        &mut canvas,
                        &mut self.palette,
                        terminal_palette,
                        true,
                    );
                }
            }
            for pass in 0..6 {
                for scene in group.iter().filter(|scene| scene.graph_grid) {
                    for cell in &scene.cells {
                        let paint_pass = match cell.shape {
                            Shape::Portal => 4,
                            Shape::FocusedPortal => 5,
                            _ => u8::from(cell.shape.head()),
                        };
                        // Primitive inks were reserved above; inactive passes
                        // need neither another palette lookup nor a clip.
                        if pass != paint_pass {
                            continue;
                        }
                        canvas.clip = source_clip(transform, source, cell.clip, metrics);
                        let ink =
                            primitive_ink(&mut self.palette, scene, cell, false, terminal_palette);
                        paint_graph_cell(
                            *cell,
                            scene,
                            &mut canvas,
                            &mut self.palette,
                            &mut self.segment_masks,
                            terminal_palette,
                            ink,
                            pass,
                        );
                    }
                }
            }
            for pass in 0..4 {
                for scene in &group {
                    for cell in &scene.cells {
                        if cell.halo_radius == 0 || scene.graph_grid {
                            continue;
                        }
                        canvas.radius = cell.halo_radius;
                        canvas.clip = source_clip(transform, source, cell.clip, metrics);
                        let color =
                            primitive_ink(&mut self.palette, scene, cell, true, terminal_palette);
                        canvas.cell(*cell, color, pass);
                    }
                }
            }
            canvas.radius = 0;
            for scene in &group {
                if scene.transform.is_some() {
                    canvas.clip = source_clip(transform, source, scene.clip, metrics);
                    paint_graph_boxes(
                        scene,
                        &mut canvas,
                        &mut self.palette,
                        terminal_palette,
                        false,
                    );
                    if let Some(buffer) = &scene.graph_buffer {
                        canvas.clip = source_clip(transform, source, scene.clip, metrics);
                        paint_text(
                            buffer,
                            &mut canvas,
                            &mut self.fonts,
                            &mut self.tabs,
                            &mut self.palette,
                            terminal_palette,
                            scene.faded_node,
                            scene.graph_grid.then_some(scene.graph_dimmed),
                        );
                    }
                }
            }
            for pass in 0..6 {
                for scene in &group {
                    if scene.graph_grid {
                        continue;
                    }
                    for cell in &scene.cells {
                        canvas.clip = source_clip(transform, source, cell.clip, metrics);
                        let color =
                            primitive_ink(&mut self.palette, scene, cell, false, terminal_palette);
                        canvas.cell(*cell, color, pass);
                    }
                }
            }
            for scene in &group {
                if let Some(baseline) = scene.tab_baseline {
                    canvas.clip = source_clip(transform, source, scene.clip, metrics);
                    self.tabs.paint(
                        &mut canvas,
                        &mut self.palette,
                        terminal_palette,
                        &scene.tabs,
                        &scene.tab_edge_cells,
                        &mut self.fonts,
                        baseline,
                        scene.tab_exclusion,
                    );
                }
                canvas.clip = source_clip(transform, source, scene.clip, metrics);
                tab_raster::paint_buttons(
                    &mut self.tabs,
                    &mut canvas,
                    &mut self.palette,
                    terminal_palette,
                    &scene.buttons,
                    scene.tab_exclusion,
                );
                for icon in &scene.icons {
                    let mut faded;
                    let icon = if scene
                        .faded_node
                        .is_some_and(|rect| rect.intersects(icon.rect))
                    {
                        faded = icon.clone();
                        let foreground = half_rgb(
                            rgb(icon.color, terminal_palette),
                            terminal_palette[DEFAULT_BACKGROUND],
                        );
                        let background = half_rgb(
                            rgb(icon.background, terminal_palette),
                            terminal_palette[DEFAULT_BACKGROUND],
                        );
                        faded.color = Color::Rgb(foreground[0], foreground[1], foreground[2]);
                        faded.gradient = icon.gradient.map(|colors| {
                            colors.map(|color| {
                                let [r, g, b] = half_rgb(
                                    rgb(color, terminal_palette),
                                    terminal_palette[DEFAULT_BACKGROUND],
                                );
                                Color::Rgb(r, g, b)
                            })
                        });
                        faded.background = Color::Rgb(background[0], background[1], background[2]);
                        &faded
                    } else {
                        icon
                    };
                    tab_raster::paint_icons(
                        &mut self.tabs,
                        &mut canvas,
                        &mut self.palette,
                        terminal_palette,
                        std::slice::from_ref(icon),
                        scene.tab_exclusion,
                    );
                }
                paint_menu_labels(
                    scene,
                    &mut canvas,
                    &mut self.fonts,
                    &mut self.palette,
                    terminal_palette,
                );
                center_button_contents(scene, &mut canvas, &mut self.palette, terminal_palette);
            }
            // Native modal primitives are the last screen-space layer. Clear
            // underlying raster pixels first, then retain the modal's sparse
            // outlines/icons so terminal-rendered mono text stays unobscured.
            if group.iter().any(|scene| scene.native_overlay) {
                let exclusion = physical.intersection(clip);
                let left = usize::from(exclusion.x - clip.x) * metrics.width as usize;
                let right = usize::from(exclusion.right() - clip.x) * metrics.width as usize;
                let top = usize::from(exclusion.y - clip.y) * metrics.height as usize;
                let bottom = usize::from(exclusion.bottom() - clip.y) * metrics.height as usize;
                for y in top..bottom {
                    self.pixels[y * width + left..y * width + right].fill(0);
                }
            }

            // HeaderButton labels remain terminal-native. Clear only their
            // label slots in an overlapping graph, then reuse the shared control
            // renderer above; no separate zoom widget or graph-space text.
            for scene in &group {
                for button in scene.buttons.iter().filter(|button| !button.center_contents) {
                    let label = scene
                        .graph_transform()
                        .map_or(button.label, |transform| transform.rect(button.label))
                        .intersection(physical)
                        .intersection(clip);
                    if label.is_empty() { continue; }
                    for y in label.y..label.bottom() {
                        let top = usize::from(y - clip.y) * metrics.height as usize;
                        let left = usize::from(label.x - clip.x) * metrics.width as usize;
                        let right = usize::from(label.right() - clip.x) * metrics.width as usize;
                        for py in top..top + metrics.height as usize {
                            self.pixels[py * width + left..py * width + right].fill(0);
                        }
                    }
                }
            }
            let source_rows = canvas.source_rows.as_deref();
            project(
                canvas.pixels,
                source,
                &mut self.pixels,
                clip,
                physical.intersection(transform.viewport).intersection(clip),
                transform,
                metrics,
                density,
                &mut self.palette,
                terminal_palette[DEFAULT_BACKGROUND],
                source_rows,
            );
            // Filtering workers have joined; include every source row, even
            // margins not sampled by the physical output crop.
            clear_composed_source(canvas.pixels, raster_width, source_rows);
            // Unlike a font glyph minified with the world, this compact title
            // affordance retains a legible stroke at every supported zoom.
            for scene in &group {
                let mut canvas = Canvas {
                    source_rows: None,
                    pixels: &mut self.pixels,
                    width: width as i32,
                    height: height as i32,
                    density: 1,
                    metrics,
                    origin: (i32::from(clip.x), i32::from(clip.y)),
                    radius: 0,
                    clip: screen_clip(physical.intersection(transform.viewport), clip, metrics),
                };
                paint_graph_disclosures(
                    scene,
                    transform,
                    &mut canvas,
                    &mut self.palette,
                    terminal_palette,
                );
                canvas.clip = scene
                    .graph_frame
                    .map_or(canvas.clip, |frame| graph_frame_clip(frame, &canvas));
                let capturing = capture.is_some_and(|selected| std::ptr::eq(selected, *scene));
                let mut drag = capturing.then(|| LaneDrag::new(scene, clip, metrics, terminal_palette));
                paint_lane_headers(
                    scene,
                    &mut canvas,
                    &mut self.fonts,
                    &mut self.tabs,
                    &mut self.palette,
                    terminal_palette,
                    &mut self.lane_header_pixels,
                    &mut self.lane_header_icon,
                    drag.as_mut().map(|drag| &mut drag.sprite),
                );
                if scene.overlay
                    && let Some(frame) = scene.graph_frame
                {
                    // Keep frame chrome below subsequent native modal layers.
                    canvas.clip = screen_clip(physical, clip, metrics);
                    paint_graph_frame(
                        frame,
                        &mut canvas,
                        &mut self.palette,
                        scene,
                        terminal_palette,
                    );
                }
                if let Some(drag) = drag {
                    // From here on, projection, label slots and cutouts simply
                    // replace pixels. Tag the existing layer so a later write
                    // (even transparent or the very same color) protects it.
                    LaneDrag::mark_base(canvas.pixels);
                    self.lane_drag = Some(drag);
                }
            }
        }

        // Floating native overlays are screen-space cutouts. Apply them after
        // projection as well as in the header raster so zoomed graph text,
        // routes, and filter taps cannot paint over the Load explorer.
        for scene in &active {
            let exclusion = scene.tab_exclusion.intersection(clip);
            if exclusion.is_empty()
                || active.iter().any(|overlay| {
                    (overlay.native_overlay
                        && overlay.physical_clip().intersection(exclusion) == exclusion)
                        || (overlay.overlay && overlay.buttons.iter().any(|button|
                            !button.center_contents && button.label.intersection(exclusion) == exclusion))
                })
            {
                continue;
            }
            let left = usize::from(exclusion.x - clip.x) * metrics.width as usize;
            let right = usize::from(exclusion.right() - clip.x) * metrics.width as usize;
            let top = usize::from(exclusion.y - clip.y) * metrics.height as usize;
            let bottom = usize::from(exclusion.bottom() - clip.y) * metrics.height as usize;
            for y in top..bottom {
                self.pixels[y * width + left..y * width + right].fill(0);
            }
        }

        if let Some(drag) = &mut self.lane_drag {
            drag.finish_base(&mut self.pixels, &mut self.palette, terminal_palette);
        }

        self.cell_fills.clear();
        let fixed_surface = active.iter().find(|s| s.fixed_screen)
            .and_then(|s| s.graph_buffer.as_ref());
        let (mut wire_width, mut wire_height) = (width, height);
        if let Some((w, h)) = self.fixed_extent.filter(|_| damage.is_none())
            && (w, h) != (width, height) && w >= width && h >= height
            && let Some(first) = fixed_surface.and_then(|surface| surface.content.first())
        {
            let ink = self.palette.index(cell_colors(first, terminal_palette).1, false);
            self.pixels.resize(w * h, ink);
            if w > width {
                for row in (0..height).rev() {
                    self.pixels.copy_within(row * width..(row + 1) * width, row * w);
                    self.pixels[row * w + width..(row + 1) * w].fill(ink);
                }
            }
            // Fixed Context pages reserve the last complete cell row for
            // frame chrome. Anchor the closing band to the physical page;
            // extend its straight sides through the fractional-row gutter.
            // No content, glyph, corner or stroke is stretched.
            let ch = metrics.height as usize;
            let shift = (h - height).saturating_sub(ch / 7);
            if shift != 0 && height >= 3 * ch {
                let seam = (height - ch) * w;
                self.pixels.copy_within(seam..height * w, seam + shift * w);
                let side = seam + shift * w;
                for row in 0..shift {
                    self.pixels.copy_within(side..side + w, seam + row * w);
                }
            }
            (wire_width, wire_height) = (w, h);
        }
        if self.konsole_truecolor && let Some(surface) = fixed_surface
            && clip.intersection(surface.area) == clip && surface.area.x == 0 && surface.area.y == 0
        {
            encode_flat_cell_fills(&mut self.cell_fills, surface, clip, &self.pixels, wire_width, metrics, &self.palette)?;
        }
        self.encoder.encode(
            &mut self.pixels,
            wire_width,
            wire_height,
            self.palette.colors.len(),
            &mut self.encoded,
        );

        if active.iter().any(|scene| scene.transient_pan) {
            self.clip = clip;
            // Keep the storage for the next stationary frame. The snapshots
            // no longer describe this image, including on a pan back to them.
            self.metrics = None;
            return Ok(());
        }
        self.previous.truncate(active.len());
        for (index, scene) in active.iter().enumerate() {
            if let Some(snapshot) = self.previous.get_mut(index) {
                snapshot.update(scene);
            } else {
                self.previous.push(Snapshot {
                    clip: scene.clip,
                    fixed_screen: scene.fixed_screen,
                    output_clip: scene.output_clip,
                    transform: scene.transform,
                    cells: scene.cells.clone(),
                    buffer: scene.graph_buffer.clone(),
                    graph_grid: scene.graph_grid,
                    graph_boxes: scene.graph_boxes.clone(),
                    graph_lanes: scene.graph_lanes.clone(),
                    graph_frame: scene.graph_frame,
                    graph_lane_headers: scene.graph_lane_headers.clone(),
                    graph_disclosures: scene.graph_disclosures.clone(),
                    graph_dimmed: scene.graph_dimmed,
                    faded_node: scene.faded_node,
                    overlay: scene.overlay,
                    native_overlay: scene.native_overlay,
                    tabs: scene.tabs.clone(),
                    tab_edge_cells: scene.tab_edge_cells.clone(),
                    buttons: scene.buttons.clone(),
                    icons: scene.icons.clone(),
                    menu_labels: scene.menu_labels.clone(),
                    tab_baseline: scene.tab_baseline,
                    tab_exclusion: scene.tab_exclusion,
                    scroll_region: scene.scroll_region,
                    native_captions: scene.native_captions,
                });
            }
        }
        self.clip = clip;
        self.metrics = Some(metrics);
        self.terminal_palette = Some(*terminal_palette);
        Ok(())
    }
}

/// A SIXEL register cannot represent every 24-bit RGB. Restore an authored
/// cell background with SGR only if the complete final tile is that flat ink
/// and the native text cell is blank. Never overwrite displaced text, a wide
/// glyph's second cell, antialiasing, a separator, or an image-owned control.
fn encode_flat_cell_fills(out: &mut Vec<u8>, surface: &Buffer, clip: Rect, pixels: &[u16], stride: usize,
    metrics: Metrics, palette: &Palette) -> io::Result<()> {
    let (cw, ch) = (metrics.width as usize, metrics.height as usize);
    let mut emitted = None;
    let rows = surface.content.chunks_exact(usize::from(surface.area.width))
        .skip(usize::from(clip.y)).take(usize::from(clip.height));
    for (y, row) in rows.enumerate() {
        let mut next = 0;
        let mut last = None;
        for (x, cell) in row[usize::from(clip.x)..usize::from(clip.right())].iter().enumerate() {
            if x < next { continue; }
            if cell.symbol() != " " {
                next = x + cell.symbol().width().max(1);
                last = None;
                continue;
            }
            let Color::Rgb(r, g, b) = cell.bg else { last = None; continue };
            if cell.skip || !cell.modifier.is_empty() { last = None; continue; }
            let percent = Palette::rgb_percent([r, g, b]);
            let Some(&ink) = palette.indices.get(&Palette::mixed_key(percent, [0; 3])) else {
                last = None; continue;
            };
            let i = usize::from(ink - 1);
            if palette.colors[i] != percent || palette.glow[i] != [0; 3] ||
                !(0..ch).all(|dy| {
                    let at = (y * ch + dy) * stride + x * cw;
                    pixels[at..at + cw].iter().all(|&p| p == ink)
                }) {
                last = None; continue;
            }
            if last != Some(x) { write!(out, "\x1b[{};{}H", usize::from(clip.y) + y + 1, usize::from(clip.x) + x + 1)?; }
            if emitted != Some((r, g, b)) {
                write!(out, "\x1b[0;48;2;{r};{g};{b}m")?;
                emitted = Some((r, g, b));
            }
            out.push(b' ');
            last = Some(x + 1);
        }
    }
    Ok(())
}

fn transform_group(scene: &Scene) -> (GraphTransform, Rect, bool) {
    let transform = scene.transform.unwrap_or(GraphTransform {
        viewport: scene.clip,
        scale: 1.0,
        offset_x: -f64::from(scene.clip.x),
        offset_y: -f64::from(scene.clip.y),
    });
    (transform, scene.physical_clip(), scene.overlay)
}

fn menu_label_foreground(
    color: Color,
    label: &super::MenuLabel,
    scene: &Scene,
    terminal: &TerminalPalette,
) -> [u8; 3] {
    let foreground = rgb(color, terminal);
    if scene
        .faded_node
        .is_some_and(|rect| rect.intersects(label.rect))
    {
        half_rgb(foreground, terminal[DEFAULT_BACKGROUND])
    } else {
        foreground
    }
}

fn menu_label_colors(
    label: &super::MenuLabel,
    scene: &Scene,
    terminal: &TerminalPalette,
) -> ([u8; 3], [u8; 3]) {
    let foreground = rgb(label.color, terminal);
    let background = if label.background == Color::Reset {
        terminal[DEFAULT_BACKGROUND]
    } else {
        rgb(label.background, terminal)
    };
    if scene
        .faded_node
        .is_some_and(|rect| rect.intersects(label.rect))
    {
        (
            half_rgb(foreground, terminal[DEFAULT_BACKGROUND]),
            half_rgb(background, terminal[DEFAULT_BACKGROUND]),
        )
    } else {
        (foreground, background)
    }
}

/// Move the complete caption's painted extent as one unit. Borders, hit boxes,
/// icon geometry and font shaping stay unchanged; no scratch allocation.
fn center_button_contents(
    scene: &Scene,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
) {
    let density = canvas.density;
    let stride = (canvas.width * density) as usize;
    for button in scene.buttons.iter().filter(|button| button.center_contents) {
        let region = button.label;
        // Compact controls have subcell borders. Never include their stroke
        // in the ink bounds or move it while centering the raster label.
        let inset_y = if button.rect.height < 3 { 2 * density } else { 0 };
        let left = ((i32::from(region.x) - canvas.origin.0) * canvas.metrics.width)
            .max(canvas.clip.0.max(0))
            * density;
        let right = ((i32::from(region.right()) - canvas.origin.0) * canvas.metrics.width)
            .min(canvas.clip.2.min(canvas.width))
            * density;
        let top = ((i32::from(region.y) - canvas.origin.1) * canvas.metrics.height)
            .max(canvas.clip.1.max(0))
            * density + inset_y;
        let bottom = ((i32::from(region.bottom()) - canvas.origin.1) * canvas.metrics.height)
            .min(canvas.clip.3.min(canvas.height))
            * density - inset_y;
        if left >= right || top >= bottom {
            continue;
        }
        let background = if button.background == Color::Reset {
            terminal[DEFAULT_BACKGROUND]
        } else {
            rgb(button.background, terminal)
        };
        let background_index = palette.index(background, false);
        let background = palette.decoded(background_index);
        let mut first = right;
        let mut last = left;
        for y in top..bottom {
            let row = &canvas.pixels[y as usize * stride..(y as usize + 1) * stride];
            for x in left..right {
                let pixel = row[x as usize];
                if pixel != 0 && palette.decoded(pixel) != background {
                    first = first.min(x);
                    last = last.max(x + 1);
                }
            }
        }
        if first >= last {
            continue;
        }
        let offset = (left + right - first - last).div_euclid(2);
        if offset == 0 {
            continue;
        }
        for y in top..bottom {
            let row = &mut canvas.pixels[y as usize * stride..(y as usize + 1) * stride];
            // Refill the vacated margin with the control's opaque background.
            if offset > 0 {
                row.copy_within(
                    left as usize..(right - offset) as usize,
                    (left + offset) as usize,
                );
                row[left as usize..(left + offset) as usize].fill(background_index);
            } else {
                row.copy_within((left - offset) as usize..right as usize, left as usize);
                row[(right + offset) as usize..right as usize].fill(background_index);
            }
            canvas.record_span(y, left, right);
        }
    }
}

/// Reuse Foot's color-independent glyph tiles, including fractional advances.
/// Placement and clipping belong to the label, never to neighboring native text.
fn paint_menu_labels(
    scene: &Scene,
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts,
    palette: &mut Palette,
    terminal: &TerminalPalette,
) {
    for label in &scene.menu_labels {
        if label.rect.is_empty() || label.text.is_empty() || label.scale_percent == 0 {
            continue;
        }
        let density = canvas.density;
        let metrics = Metrics {
            width: canvas.metrics.width * density,
            height: canvas.metrics.height * density,
        };
        let left = (i32::from(label.rect.x) - canvas.origin.0) * metrics.width;
        let top = (i32::from(label.rect.y) - canvas.origin.1) * metrics.height;
        let right = left + i32::from(label.rect.width) * metrics.width;
        let bottom = top + i32::from(label.rect.height) * metrics.height;
        let (left, weight, advance) = if label.compact_heading {
            (left + metrics.width / 2, Modifier::empty(), 89)
        } else { (left, Modifier::empty(), 100) };
        let visible_left = left.max(canvas.clip.0.max(0) * density);
        let visible_top = top.max(canvas.clip.1.max(0) * density);
        let visible_right = right.min(canvas.clip.2.min(canvas.width) * density);
        let visible_bottom = bottom.min(canvas.clip.3.min(canvas.height) * density);
        if visible_left >= visible_right || visible_top >= visible_bottom {
            continue;
        }
        let bitmap = fonts.edge_text.scaled_glyph(
            &mut fonts.system,
            &mut fonts.swash,
            &label.text,
            metrics,
            weight,
            label.scale_percent,
            advance,
            ((right - left) as usize, (bottom - top) as usize),
        );
        let glyph_top = top
            + (bottom - top - bitmap.height as i32).div_euclid(2)
            + label.pixel_offset_y * density;
        let (foreground, background) = menu_label_colors(label, scene, terminal);
        let faded = scene
            .faded_node
            .is_some_and(|rect| rect.intersects(label.rect));
        let mut mask_colors = [0; 8];
        let mut mask_foreground = foreground;
        let cell_width = metrics.width as f32 * f32::from(label.scale_percent) * f32::from(advance) / 10_000.0;
        for py in visible_top.max(glyph_top)..visible_bottom.min(glyph_top + bitmap.height as i32) {
            for px in visible_left..visible_right.min(left + bitmap.width as i32) {
                if tab_raster::excluded(canvas, px / density, py / density, scene.tab_exclusion) {
                    continue;
                }
                let pixel =
                    bitmap.pixels[(py - glyph_top) as usize * bitmap.width + (px - left) as usize];
                let foreground = label
                    .column_colors
                    .as_ref()
                    .and_then(|colors| colors.get(((px - left) as f32 / cell_width) as usize))
                    .map_or(foreground, |&color| {
                        menu_label_foreground(color, label, scene, terminal)
                    });
                if mask_foreground != foreground {
                    mask_colors.fill(0);
                    mask_foreground = foreground;
                }
                let (ink, alpha) = match pixel {
                    edge_text::GlyphPixel::Mask(alpha) => (foreground, alpha),
                    edge_text::GlyphPixel::Color([r, g, b, alpha]) => (
                        if faded {
                            half_rgb([r, g, b], terminal[DEFAULT_BACKGROUND])
                        } else {
                            [r, g, b]
                        },
                        alpha,
                    ),
                };
                // Match ordinary raster text's bounded coverage vocabulary.
                let alpha = (u16::from(alpha) * 7 + 127) / 255;
                if alpha == 0 {
                    continue;
                }
                let mask = matches!(pixel, edge_text::GlyphPixel::Mask(_));
                let cached = &mut mask_colors[alpha as usize];
                let color = if mask && *cached != 0 {
                    *cached
                } else {
                    let color = palette.index(
                        std::array::from_fn(|channel| {
                            ((u16::from(ink[channel]) * alpha
                                + u16::from(background[channel]) * (7 - alpha)
                                + 3)
                                / 7) as u8
                        }),
                        false,
                    );
                    if mask {
                        *cached = color;
                    }
                    color
                };
                canvas.pixel(px, py, color);
            }
        }
    }
}

fn lane_header_background(color: Color, selected: bool, terminal: &TerminalPalette) -> [u8; 3] {
    let color = rgb(color, terminal);
    let pink = rgb(MENU_SELECTED_BORDER, terminal);
    std::array::from_fn(|channel| {
        let base = (u16::from(terminal[DEFAULT_BACKGROUND][channel]) * 7 + u16::from(color[channel])) / 8;
        if selected { ((base * 7 + u16::from(pink[channel])) / 8) as u8 } else { base as u8 }
    })
}

/// Paint a single physical-resolution row, then rotate that row -90 degrees for
/// a left header. Scratch storage is bounded by the visible band, not the full
/// label, lane, or DAG; shaping and Lucide coverage use the existing caches.
fn paint_lane_headers(
    scene: &Scene,
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts,
    icons: &mut tab_raster::TabRaster,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    pixels: &mut Vec<u16>,
    icon_pixels: &mut Vec<u16>,
    mut capture: Option<&mut LaneSprite>,
) {
    let metrics = canvas.metrics;
    for header in &scene.graph_lane_headers {
        let (left, top, right, bottom) = header.bounds();
        let viewport = header.viewport;
        let (vx, vy, vr, vb) = (
            f64::from(viewport.x),
            f64::from(viewport.y),
            f64::from(viewport.right()),
            f64::from(viewport.bottom()),
        );
        // The inner halves of border cells belong to the lane, including
        // during a drag. Selection changes the ink, not the pinned footprint.
        let (cx, cy, cr, cb) = scene.graph_frame.map_or((vx, vy, vr, vb), |frame| {
            (
                f64::from(frame.x) + 0.5,
                f64::from(frame.y) + 0.5,
                f64::from(frame.right()) - 0.5,
                f64::from(frame.bottom()) - 0.5,
            )
        });
        let origin = canvas.origin;
        // Round ties toward the next pixel even when the output crop makes
        // coordinates negative, so a crop cannot shift a half-cell boundary.
        let project_x =
            |x: f64| ((x - f64::from(origin.0)) * f64::from(metrics.width) + 0.5).floor() as i32;
        let project_y =
            |y: f64| ((y - f64::from(origin.1)) * f64::from(metrics.height) + 0.5).floor() as i32;
        let left = project_x(if left == vx { cx } else { left });
        let top = project_y(if top == vy { cy } else { top });
        let right = project_x(if right == vr { cr } else { right });
        let bottom = project_y(if bottom == vb { cb } else { bottom });
        if left >= right || top >= bottom {
            continue;
        }
        let (width, height, center) = if header.horizontal {
            (bottom - top, right - left, (bottom - top) / 2)
        } else {
            (right - left, bottom - top, project_x(header.center) - left)
        };
        let bounds = (left, top, right, bottom);
        let (dx, dy) = header.selected_offset.unwrap_or_default();
        let dx = dx * metrics.width;
        let dy = dy * metrics.height;
        let (left, top, right, bottom) = (left + dx, top + dy, right + dx, bottom + dy);
        // Clip only the final translated pixels, never the caption layout.
        let clip = (
            project_x(cx).max(canvas.clip.0),
            project_y(cy).max(canvas.clip.1),
            project_x(cr).min(canvas.clip.2),
            project_y(cb).min(canvas.clip.3),
        );
        let (x0, y0, x1, y1) = (
            left.max(clip.0),
            top.max(clip.1),
            right.min(clip.2),
            bottom.min(clip.3),
        );
        let sprite = capture
            .as_deref_mut()
            .filter(|_| header.selected_offset.is_some());
        if sprite.is_none() && (x0 >= x1 || y0 >= y1) {
            continue;
        }
        let background = graph_ink(
            lane_header_background(header.color, header.selected_offset.is_some(), terminal),
            scene,
            terminal,
        );
        let foreground = graph_ink(rgb(header.color, terminal), scene, terminal);
        let fill = palette.index(background, false);
        let size = width as usize * height as usize;
        pixels.clear();
        pixels.resize(size, fill);
        // Header typography is screen-space chrome: never fit it to an owner's
        // content/model length. Compact captions handle limited room instead.
        let label_metrics = metrics;
        let label_width = (header.columns.saturating_add(3) as f64 * f64::from(label_metrics.width))
            .min(f64::from(i32::MAX)) as i32;
        let compact_width = (header.compact_columns.saturating_add(3) as f64
            * f64::from(label_metrics.width))
        .min(f64::from(i32::MAX)) as i32;
        let (label, label_left, _) = header.caption(center, width, label_width, compact_width, 4);
        let label_top = (height - label_metrics.height) / 2;
        let mut row = Canvas {
            pixels,
            source_rows: None,
            width,
            height,
            density: 1,
            metrics: label_metrics,
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, width, height),
        };
        fonts.draw_run(
            RunKey {
                text: RunText::Shared(label.clone()),
                metrics: label_metrics,
                bold: false,
                italic: false,
            },
            &mut row,
            (
                label_left.saturating_add(3 * label_metrics.width),
                label_top,
            ),
            foreground,
            background,
            false,
            terminal[DEFAULT_BACKGROUND],
            palette,
        );
        let icon_width = 2 * label_metrics.width;
        let icon_height = label_metrics.height;
        if label_left < width && label_left.saturating_add(icon_width) > 0 {
            icon_pixels.clear();
            icon_pixels.resize((icon_width * icon_height) as usize, fill);
            tab_raster::paint_icons(
                icons,
                &mut Canvas {
                    pixels: icon_pixels,
                    source_rows: None,
                    width: icon_width,
                    height: icon_height,
                    density: 1,
                    metrics: label_metrics,
                    origin: (0, 0),
                    radius: 0,
                    clip: (0, 0, icon_width, icon_height),
                },
                palette,
                terminal,
                &[super::Icon {
                    heading: false,
                    rect: Rect::new(0, 0, 2, 1),
                    kind: super::IconKind::Bot,
                    color: Color::Rgb(foreground[0], foreground[1], foreground[2]),
                    background: Color::Rgb(background[0], background[1], background[2]),
                    gradient: None,
                }],
                Rect::default(),
            );
            for y in 0..icon_height {
                for x in 0..icon_width {
                    row.pixel(
                        label_left + x,
                        label_top + y,
                        icon_pixels[(y * icon_width + x) as usize],
                    );
                }
            }
        }
        if header.selected_offset.is_some() {
            let pink = palette.index(graph_ink(rgb(MENU_SELECTED_BORDER, terminal), scene, terminal), false);
            row.horizontal(0, width - 1, 0, pink);
            row.horizontal(0, width - 1, height - 1, pink);
            row.vertical(0, 0, height - 1, pink);
            row.vertical(width - 1, 0, height - 1, pink);
        } else {
            let border = palette.index(foreground, false);
            row.horizontal(0, width - 1, height - 1, border);
            if header.horizontal {
                if header.start.is_some_and(|start| project_y(start) == top) {
                    row.vertical(width - 1, 0, height - 1, border);
                }
            } else if header.start.is_some_and(|start| project_x(start) == left) {
                row.vertical(0, 0, height - 1, border);
            }
        }
        if let Some(sprite) = sprite {
            sprite.bounds = bounds;
            sprite.clip = clip;
            if header.horizontal {
                sprite.pixels.clear();
                sprite.pixels.reserve(size);
                for x in (0..width as usize).rev() {
                    sprite
                        .pixels
                        .extend(row.pixels.chunks_exact(width as usize).map(|r| r[x]));
                }
            } else {
                std::mem::swap(&mut sprite.pixels, pixels);
            }
            continue;
        }
        for py in y0..y1 {
            for px in x0..x1 {
                let (x, y) = if header.horizontal {
                    (bottom - 1 - py, px - left)
                } else {
                    (px - left, py - top)
                };
                canvas.pixel(px, py, row.pixels[(y * width + x) as usize]);
            }
        }
    }
}

fn graph_ink(color: [u8; 3], scene: &Scene, terminal: &TerminalPalette) -> [u8; 3] {
    if scene.graph_dimmed {
        modal_rgb(color, terminal[DEFAULT_BACKGROUND])
    } else {
        color
    }
}

fn graph_background(color: Color, terminal: &TerminalPalette) -> [u8; 3] {
    if color == Color::Reset {
        terminal[DEFAULT_BACKGROUND]
    } else {
        rgb(color, terminal)
    }
}

fn screen_clip(rect: Rect, output: Rect, metrics: Metrics) -> (i32, i32, i32, i32) {
    (
        (i32::from(rect.x) - i32::from(output.x)) * metrics.width,
        (i32::from(rect.y) - i32::from(output.y)) * metrics.height,
        (i32::from(rect.right()) - i32::from(output.x)) * metrics.width,
        (i32::from(rect.bottom()) - i32::from(output.y)) * metrics.height,
    )
}

fn lane_background(color: Color, terminal: &TerminalPalette) -> [u8; 3] {
    let color = rgb(color, terminal);
    std::array::from_fn(|channel| {
        ((u16::from(terminal[DEFAULT_BACKGROUND][channel]) * 15 + u16::from(color[channel])) / 16)
            as u8
    })
}

/// Chrome occupies the inner half of the border cells, not just Block::inner.
fn graph_frame_clip(frame: Rect, canvas: &Canvas<'_>) -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = screen_clip(
        frame,
        Rect::new(canvas.origin.0 as u16, canvas.origin.1 as u16, 0, 0),
        canvas.metrics,
    );
    (
        (left + canvas.metrics.width / 2).max(canvas.clip.0),
        (top + canvas.metrics.height / 2).max(canvas.clip.1),
        (right - canvas.metrics.width / 2).min(canvas.clip.2),
        (bottom - canvas.metrics.height / 2).min(canvas.clip.3),
    )
}

/// Rasterize only the border-cell perimeter. The interior is already painted;
/// rounded exterior samples stay transparent rather than covering the terminal.
fn paint_graph_frame(
    frame: Rect,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    scene: &Scene,
    terminal: &TerminalPalette,
) {
    paint_graph_frame_stroke(frame, canvas, palette, graph_ink([83, 76, 96], scene, terminal), terminal);
}

fn paint_graph_frame_stroke(
    frame: Rect,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    stroke: [u8; 3],
    terminal: &TerminalPalette,
) {
    let (x0, y0, x1, y1) = screen_clip(
        frame,
        Rect::new(canvas.origin.0 as u16, canvas.origin.1 as u16, 0, 0),
        canvas.metrics,
    );
    let left = f64::from(x0) + f64::from(canvas.metrics.width) * 0.5;
    let right = f64::from(x1) - f64::from(canvas.metrics.width) * 0.5;
    let top = f64::from(y0) + f64::from(canvas.metrics.height) * 0.5;
    let bottom = f64::from(y1) - f64::from(canvas.metrics.height) * 0.5;
    let radius = 4.0_f64
        .min((right - left) * 0.5)
        .min((bottom - top) * 0.5)
        .max(0.0);
    // In this strip the x component is nonpositive and at least one
    // pixel inside the edge. Either y determines the stroke, or both
    // components are too far inside to change the existing image.
    let flat_left = (left + radius.max(1.0) - 0.5).ceil() as i32;
    let flat_end = (right - radius.max(1.0) - 0.5).floor() as i32 + 1;
    for y in y0.max(canvas.clip.1)..y1.min(canvas.clip.3) {
        let interior_y = y >= y0 + canvas.metrics.height && y < y1 - canvas.metrics.height;
        let dy = (f64::from(y) + 0.5 - (top + bottom) * 0.5).abs() - (bottom - top) * 0.5
            + radius;
        for (begin, end) in if interior_y {
            [
                (x0, x0 + canvas.metrics.width),
                (x1 - canvas.metrics.width, x1),
            ]
        } else {
            [(x0, x1), (x1, x1)]
        } {
            let begin = begin.max(canvas.clip.0);
            let end = end.min(canvas.clip.2);
            if begin >= end {
                continue;
            }
            let a = flat_left.clamp(begin, end);
            let b = flat_end.clamp(a, end);
            let row = (y * canvas.width) as usize;
            for (range, flat) in [(begin..a, false), (a..b, true), (b..end, false)] {
                if range.is_empty() {
                    continue;
                }
                if flat {
                    paint_frame_span(
                        &mut canvas.pixels[row + range.start as usize..row + range.end as usize],
                        dy - radius,
                        palette,
                        stroke,
                        terminal,
                    );
                } else {
                    for x in range {
                        let dx = (f64::from(x) + 0.5 - (left + right) * 0.5).abs()
                            - (right - left) * 0.5 + radius;
                        let distance = if dx <= 0.0 || dy <= 0.0 {
                            dx.max(dy)
                        } else {
                            dx.hypot(dy)
                        } - radius;
                        let index = row + x as usize;
                        paint_frame_span(
                            &mut canvas.pixels[index..=index], distance, palette, stroke, terminal,
                        );
                    }
                }
            }
        }
    }
}

fn paint_frame_span(
    pixels: &mut [u16],
    distance: f64,
    palette: &mut Palette,
    stroke: [u8; 3],
    terminal: &TerminalPalette,
) {
    if distance > 0.5 {
        pixels.fill(0);
    } else if distance == 0.0 {
        pixels.fill(palette.index(stroke, false));
    } else if distance > -1.0 {
        let coverage = 1.0 - distance.abs();
        let mut previous = (u16::MAX, 0_u16);
        for pixel in pixels {
            if previous.0 != *pixel {
                let under = if *pixel == 0 {
                    terminal[DEFAULT_BACKGROUND]
                } else {
                    palette.decoded(*pixel)
                };
                let color = std::array::from_fn(|i| {
                    (f64::from(under[i]) * (1.0 - coverage) + f64::from(stroke[i]) * coverage)
                        .round() as u8
                });
                previous = (*pixel, palette.index(color, false));
            }
            *pixel = previous.1;
        }
    }
}

/// Vertical lane tints and dividers repeat exactly before the lattice and
/// world are painted. Initialize every output pixel without a separate clear.
fn initialize_lane_rows(
    canvas: &mut Canvas<'_>, transform: GraphTransform, scene: &Scene,
    palette: &mut Palette, terminal: &TerminalPalette,
) {
    let top = canvas.clip.1 as usize;
    let bottom = canvas.clip.3 as usize;
    let stride = canvas.width as usize;
    canvas.pixels[..(top + 1) * stride].fill(0);
    canvas.pixels[bottom * stride..].fill(0);
    canvas.clip.3 = top as i32 + 1;
    paint_graph_lanes(canvas, transform, scene, palette, terminal);
    canvas.clip.3 = bottom as i32;
    let (first, rest) = canvas.pixels[top * stride..bottom * stride].split_at_mut(stride);
    for row in rest.chunks_exact_mut(stride) {
        row.copy_from_slice(first);
    }
}

fn paint_graph_lanes(
    canvas: &mut Canvas<'_>,
    transform: GraphTransform,
    scene: &Scene,
    palette: &mut Palette,
    terminal: &TerminalPalette,
) {
    // Lane chrome is painted directly into the output raster, not the
    // supersampled world. A clipped span fills each row in one slice write.
    debug_assert_eq!(canvas.density, 1);
    debug_assert_eq!(canvas.radius, 0);
    let (left, top, right, bottom) = canvas.clip;
    for lane in &scene.graph_lanes {
        let (origin, offset, cell_size, low, high) = if lane.horizontal {
            (
                i32::from(transform.viewport.y) - canvas.origin.1,
                transform.offset_y,
                canvas.metrics.height,
                top,
                bottom,
            )
        } else {
            (
                i32::from(transform.viewport.x) - canvas.origin.0,
                transform.offset_x,
                canvas.metrics.width,
                left,
                right,
            )
        };
        let project = |value: i32| {
            ((f64::from(origin) + offset + f64::from(value) * transform.scale)
                * f64::from(cell_size))
            .round() as i32
        };
        let start = lane.start.map_or(low, project).max(low);
        let end = lane.end.map_or(high, project).min(high);
        if start >= end {
            continue;
        }
        let tinted = lane_background(lane.color, terminal);
        let fill = palette.index(graph_ink(tinted, scene, terminal), false);
        let border = palette.index(graph_ink([83, 67, 100], scene, terminal), false);
        if lane.horizontal {
            for y in start..end {
                canvas.span(left, right, y, fill);
            }
            if lane.start.is_some_and(|value| project(value) == start) {
                canvas.span(left, right, start, border);
            }
        } else {
            for y in top..bottom {
                canvas.span(start, end, y, fill);
            }
            if lane.start.is_some_and(|value| project(value) == start) {
                canvas.vertical(start, top, bottom - 1, border);
            }
        }
    }
}

fn paint_grid(canvas: &mut Canvas<'_>, transform: GraphTransform, ink: u16) {
    let spacing = 34.0 * transform.scale;
    let radius = transform.scale.round().clamp(0.0, 3.0) as i32;
    let margin = f64::from(radius + 1);
    // A bounded number of marks even for pathological caller-provided scales.
    if spacing < 2.0 {
        return;
    }
    let ox = (f64::from(transform.viewport.x) + transform.offset_x - f64::from(canvas.origin.0))
        * f64::from(canvas.metrics.width);
    let oy = (f64::from(transform.viewport.y) + transform.offset_y - f64::from(canvas.origin.1))
        * f64::from(canvas.metrics.height);
    let (left, top, right, bottom) = canvas.clip;
    let first_x = ((f64::from(left) - ox - margin) / spacing).ceil();
    let first_y = ((f64::from(top) - oy - margin) / spacing).ceil();
    let columns = ((f64::from(right - left) + 2.0 * margin) / spacing).ceil() as i32 + 1;
    let rows = ((f64::from(bottom - top) + 2.0 * margin) / spacing).ceil() as i32 + 1;
    // This is the physical output canvas, not a supersampled source.
    // Round each X center once, then emit contiguous scanlines of crosses.
    debug_assert!(canvas.density == 1 && canvas.radius == 0 && canvas.source_rows.is_none());
    let (left, right) = (left.max(0), right.min(canvas.width));
    let (top, bottom) = (top.max(0), bottom.min(canvas.height));
    if left >= right || top >= bottom { return; }
    let stride = canvas.width as usize;
    let mut xs = [0; 64];
    for start in (0..columns).step_by(xs.len()) {
        let count = ((columns - start) as usize).min(xs.len());
        let xs = &mut xs[..count];
        for (i, x) in xs.iter_mut().enumerate() {
            *x = (ox + (first_x + f64::from(start + i as i32)) * spacing).round() as i32;
        }
        for row in 0..rows {
            let y = (oy + (first_y + f64::from(row)) * spacing).round() as i32;
            for py in (y - radius).max(top)..=(y + radius).min(bottom - 1) {
                let at = py as usize * stride;
                let line = &mut canvas.pixels[at..at + stride];
                if py == y {
                    for &x in &*xs {
                        let a = (x - radius).max(left);
                        let b = (x + radius + 1).min(right);
                        if a < b { line[a as usize..b as usize].fill(ink); }
                    }
                } else {
                    for &x in &*xs {
                        if (left..right).contains(&x) { line[x as usize] = ink; }
                    }
                }
            }
        }
    }
}

fn paint_graph_boxes(
    scene: &Scene,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    behind_edges: bool,
) {
    for card in scene
        .graph_boxes
        .iter()
        .filter(|card| card.behind_edges == behind_edges)
    {
        let (left, top, right, bottom) = card.bounds.pixels(canvas.metrics, canvas.origin);
        let radius = card.bounds.rounded_radius(canvas.metrics);
        let mut fill = graph_background(card.background, terminal);
        if scene.faded_node.is_some_and(|rect| {
            i32::from(rect.x) == card.bounds.x && i32::from(rect.y) == card.bounds.y
        }) {
            fill = half_rgb(fill, terminal[DEFAULT_BACKGROUND]);
        }
        // Card edges are on canonical half-pixels (GraphBounds::pixels).
        // Outside the corner squares, a scanline has constant coverage:
        // opaque, or eight taps along a half-pixel horizontal edge.
        let ink = palette.index(fill, false); // Even a clipped card reserves its ink.
        let d = f64::from(canvas.density);
        let x0 = ((left * d).floor() as i32).max(canvas.clip.0.max(0) * canvas.density);
        let x1 = ((right * d).ceil() as i32).min(canvas.clip.2.min(canvas.width) * canvas.density);
        let y0 = ((top * d).floor() as i32).max(canvas.clip.1.max(0) * canvas.density);
        let y1 = ((bottom * d).ceil() as i32).min(canvas.clip.3.min(canvas.height) * canvas.density);
        if x0 >= x1 || y0 >= y1 || left >= right || top >= bottom {
            continue;
        }
        let center_span = |inset: f64| {
            let begin = (((left + inset) * d).ceil() as i32).clamp(x0, x1);
            let end = (((right - inset) * d).floor() as i32).clamp(begin, x1);
            begin..end
        };
        let straight = center_span(0.0);
        let corners = center_span(radius);
        let straight_y = ((top + radius) * d).ceil() as i32..((bottom - radius) * d).floor() as i32;
        let opaque_y = (top * d).ceil() as i32..(bottom * d).floor() as i32;
        let distance = |x: f64, y: f64| {
            let dx = (x - (left + right) * 0.5).abs() - (right - left) * 0.5 + radius;
            let dy = (y - (top + bottom) * 0.5).abs() - (bottom - top) * 0.5 + radius;
            if dx <= 0.0 || dy <= 0.0 {
                dx.max(dy) - radius
            } else {
                dx.hypot(dy) - radius
            }
        };
        let mut blends = [(u16::MAX, 0_u16); 17];
        for y in y0..y1 {
            let middle = straight_y.contains(&y);
            let span = if middle { &straight } else { &corners };
            let row = (y * canvas.width * canvas.density) as usize;
            // Resolve non-opaque samples in the original left-to-right palette order.
            for (range, center) in [
                (x0..span.start, false),
                (span.clone(), true),
                (span.end..x1, false),
            ] {
                if center && opaque_y.contains(&y) {
                    canvas.span(range.start, range.end, y, ink);
                    continue;
                }
                for x in range {
                    let coverage = if center || middle {
                        8
                    } else {
                        shape_coverage(&distance, x, y, d)
                    };
                    if coverage != 0 {
                        let backdrop = canvas.pixels[row + x as usize];
                        let color = if coverage == 16 {
                            ink
                        } else {
                            shape_blend(palette, terminal, fill, &mut blends, coverage, backdrop)
                        };
                        canvas.pixel(x, y, color);
                    }
                }
            }
        }
    }
}

/// Coverage is measured in canonical physical pixels before the single zoom
/// projection. Transparent outer samples preserve the grid, including corners.
/// Distance must be 1-Lipschitz along each axis (as for the current rounded
/// rectangles, capsule segments and axis-aligned arrow inequalities).
fn paint_graph_shape(
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    bounds: (f64, f64, f64, f64),
    fill: [u8; 3],
    distance: impl Fn(f64, f64) -> f64,
) {
    paint_graph_shape_coverage(canvas, palette, terminal, bounds, fill, distance, None);
}

fn shape_coverage(distance: &impl Fn(f64, f64) -> f64, x: i32, y: i32, density: f64) -> u8 {
    let mut inside = 0;
    for sy in 0..4 {
        for sx in 0..4 {
            if distance(
                (f64::from(x) + (f64::from(sx) + 0.5) / 4.0) / density,
                (f64::from(y) + (f64::from(sy) + 0.5) / 4.0) / density,
            ) <= 0.0
            {
                inside += 1;
            }
        }
    }
    inside
}

fn shape_blend(
    palette: &mut Palette,
    terminal: &TerminalPalette,
    fill: [u8; 3],
    blends: &mut [(u16, u16); 17],
    coverage: u8,
    backdrop: u16,
) -> u16 {
    let entry = &mut blends[usize::from(coverage)];
    if entry.0 == backdrop {
        return entry.1;
    }
    let under = if backdrop == 0 { terminal[DEFAULT_BACKGROUND] } else { palette.decoded(backdrop) };
    let inside = u32::from(coverage);
    let color = std::array::from_fn(|i| {
        ((u32::from(under[i]) * (16 - inside) + u32::from(fill[i]) * inside + 8) / 16) as u8
    });
    let ink = palette.index(color, false);
    *entry = (backdrop, ink);
    ink
}

fn paint_graph_shape_coverage(
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    bounds: (f64, f64, f64, f64),
    fill: [u8; 3],
    distance: impl Fn(f64, f64) -> f64,
    coverage: Option<SegmentCoverage<'_>>,
) {
    let density = f64::from(canvas.density);
    // Taps lie at most 0.375/density from the center along either axis.
    // Each shape changes by at most the L1 tap displacement (including
    // arrow edges with slopes 1 and 0.45), bounded by 0.75/density.
    let sample_margin = 0.75 / density;
    let (left, top, right, bottom) = bounds;
    let x0 = ((left - 1.0).max(f64::from(canvas.clip.0.max(0))) * density).floor() as i32;
    let x1 =
        ((right + 1.0).min(f64::from(canvas.clip.2.min(canvas.width))) * density).ceil() as i32;
    let y0 = ((top - 1.0).max(f64::from(canvas.clip.1.max(0))) * density).floor() as i32;
    let y1 =
        ((bottom + 1.0).min(f64::from(canvas.clip.3.min(canvas.height))) * density).ceil() as i32;
    let fill_percent = Palette::rgb_percent(fill);
    let fill_ink = palette.mixed(fill_percent, [0; 3]);
    let slot = fill_ink as usize - 1;
    // Only an exact, memoized ordinary ink is idempotent for every coverage:
    // decode/blend/requantize stays in the fill's percent bin. Never skip
    // quantized aliases, glow, header definitions, or reserved header slots.
    let exact_fill = palette.colors[slot] == fill_percent
        && palette.glow[slot] == [0; 3]
        && palette.definitions[slot].is_none()
        && (slot < palette.header_filled || slot >= palette.header_limit)
        && palette
            .indices
            .get(&Palette::mixed_key(fill_percent, [0; 3]))
            == Some(&fill_ink);
    // Each coverage count keeps only its last backdrop/result for this fill.
    // Palette slots stay immutable during this paint; first uses still resolve
    // in pixel order, including saturation aliases. Valid backdrop indices are 0..=256.
    let mut blends = [(u16::MAX, 0_u16); 17];
    for y in y0..y1 {
        let mut x = x0;
        while x < x1 {
            let index = (y * canvas.width * canvas.density + x) as usize;
            let backdrop = canvas.pixels[index];
            if exact_fill && backdrop == fill_ink {
                x += 1;
                continue;
            }
            let center_distance = distance(
                (f64::from(x) + 0.5) / density,
                (f64::from(y) + 0.5) / density,
            );
            if center_distance < -sample_margin {
                // At k pixels to the right, distance increases by at most
                // k/density. Floor the remaining opaque depth: the last
                // skipped center retains a full pixel of safety, not merely
                // a floating-point epsilon at the AA threshold.
                let depth = (-center_distance - sample_margin) * density;
                // Thin route cores cannot cover a second center; avoid their
                // float-to-integer conversion and range clamp entirely.
                let count = if depth >= 2.0 {
                    (depth as i32).min(x1 - x)
                } else {
                    1
                };
                if count == 1 {
                    canvas.pixel(x, y, fill_ink);
                } else {
                    canvas.span(x, x + count, y, fill_ink);
                }
                x += count;
                continue;
            }
            if center_distance > sample_margin {
                let gap = (center_distance - sample_margin) * density;
                x += if gap >= 2.0 {
                    (gap as i32).min(x1 - x)
                } else {
                    1
                };
                continue;
            }
            let inside = if let Some(coverage) = &coverage {
                coverage.at(x, y)
            } else {
                shape_coverage(&distance, x, y, density)
            };
            if inside == 0 {
                x += 1;
                continue;
            }
            let ink = shape_blend(palette, terminal, fill, &mut blends, inside, backdrop);
            canvas.pixel(x, y, ink);
            x += 1;
        }
    }
}

/// Resolve ports against the same border centerlines as the shape fill.
/// Only endpoint spans change; the authored route cells retain their topology.
fn graph_attachment(
    scene: &Scene,
    canvas: &Canvas<'_>,
    point: (f64, f64),
    direction: (f64, f64),
) -> Option<(f64, f64)> {
    let limit = if direction.0 != 0.0 {
        canvas.metrics.width
    } else {
        canvas.metrics.height
    };
    scene
        .graph_boxes
        .iter()
        // Phase frames annotate groups; they must never steal an item's port.
        .filter(|card| !card.behind_edges)
        .filter_map(|card| {
            let bounds = card.bounds;
            let (left, top, right, bottom) = bounds.pixels(canvas.metrics, canvas.origin);
            let cx = (left + right) * 0.5;
            let cy = (top + bottom) * 0.5;
            let radius = bounds.rounded_radius(canvas.metrics);
            let (x, y) = if direction.0 != 0.0 {
                if point.1 < top || point.1 > bottom {
                    return None;
                }
                let half = (right - left) * 0.5;
                let dy = ((point.1 - cy).abs() - (bottom - top) * 0.5 + radius).max(0.0);
                let extent = half - radius + (radius * radius - dy * dy).max(0.0).sqrt();
                (cx - direction.0 * extent, point.1)
            } else {
                if point.0 < left || point.0 > right {
                    return None;
                }
                let half = (bottom - top) * 0.5;
                let dx = ((point.0 - cx).abs() - (right - left) * 0.5 + radius).max(0.0);
                let extent = half - radius + (radius * radius - dx * dx).max(0.0).sqrt();
                (point.0, cy - direction.1 * extent)
            };
            let distance = (x - point.0) * direction.0 + (y - point.1) * direction.1;
            (distance >= 0.0 && distance <= f64::from(limit) * 1.5).then_some((distance, (x, y)))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, point)| point)
}

fn paint_graph_cell(
    cell: Cell,
    scene: &Scene,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    masks: &mut SegmentMasks,
    terminal: &TerminalPalette,
    ink: u16,
    pass: u8,
) {
    if matches!(cell.shape, Shape::Portal | Shape::FocusedPortal) {
        if let Some(lane) = scene.graph_lanes.first() {
            let w = canvas.metrics.width;
            let h = canvas.metrics.height;
            let x = (cell.x - canvas.origin.0) * w;
            let y = (cell.y - canvas.origin.1) * h;
            // Lane strokes are at the leading pixel of a cell. Center the
            // long axis on that stroke rather than on its terminal glyph.
            let (cx, cy, rx, ry) = if lane.horizontal {
                (x + (w - 1) / 2, y, 19.0, 7.0)
            } else {
                (x, y + (h - 1) / 2, 7.0, 19.0)
            };
            let (cx, cy) = (f64::from(cx) + 0.5, f64::from(cy) + 0.5);
            let (sx, sy) = (7.0 / rx, 7.0 / ry);
            // Contract the long axis into a circle. Its signed distance
            // stays 1-Lipschitz, as required by the coverage painter's skips.
            paint_graph_shape(
                canvas, palette, terminal, (cx - rx, cy - ry, cx + rx, cy + ry),
                rgb(cell.color, terminal),
                |px, py| {
                    let dx = (px - cx) * sx;
                    let dy = (py - cy) * sy;
                    (dx * dx + dy * dy).sqrt() - 7.0
                },
            );
        } else {
            canvas.cell(cell, ink, pass);
        }
        return;
    }
    if pass != u8::from(cell.shape.head()) {
        return;
    }
    let w = f64::from(canvas.metrics.width);
    let h = f64::from(canvas.metrics.height);
    let x = f64::from(cell.x - canvas.origin.0) * w;
    let y = f64::from(cell.y - canvas.origin.1) * h;
    let (cx, cy, _, _) = super::GraphBounds {
        x: cell.x,
        y: cell.y,
        width: 1,
        height: 1,
    }
    .pixels(canvas.metrics, canvas.origin);
    let center = (
        cx,
        if cell.shape == Shape::HorizontalTop {
            y
        } else {
            cy
        },
    );
    if cell.shape.head() {
        let direction = match cell.shape {
            Shape::Right => (1.0, 0.0),
            Shape::Left => (-1.0, 0.0),
            Shape::Down => (0.0, 1.0),
            Shape::Up => (0.0, -1.0),
            _ => unreachable!(),
        };
        let tip = graph_attachment(scene, canvas, center, direction)
            .unwrap_or((center.0 + direction.0 * w, center.1 + direction.1 * h));
        let mut start = (
            center.0 - direction.0 * w * 0.5,
            center.1 - direction.1 * h * 0.5,
        );
        if cell.departure != Departure::None {
            start = graph_attachment(scene, canvas, center, (-direction.0, -direction.1))
                .unwrap_or(start);
        }
        graph_segment(canvas, palette, terminal, start, tip, ink, Some(masks));
        let length = (w - 1.0).clamp(5.0, 11.0);
        let half = length * 0.45;
        let base = (tip.0 - direction.0 * length, tip.1 - direction.1 * length);
        let a = (base.0 - direction.1 * half, base.1 + direction.0 * half);
        let b = (base.0 + direction.1 * half, base.1 - direction.0 * half);
        paint_graph_shape(
            canvas,
            palette,
            terminal,
            (
                tip.0.min(a.0).min(b.0),
                tip.1.min(a.1).min(b.1),
                tip.0.max(a.0).max(b.0),
                tip.1.max(a.1).max(b.1),
            ),
            rgb(cell.color, terminal),
            |px, py| {
                let back = (tip.0 - px) * direction.0 + (tip.1 - py) * direction.1;
                let side = ((px - tip.0) * direction.1 - (py - tip.1) * direction.0).abs();
                (-back).max(back - length).max(side - back * half / length)
            },
        );
        return;
    }
    let (left, right, up, down) = match cell.shape {
        Shape::Horizontal | Shape::HorizontalTop => (true, true, false, false),
        Shape::Vertical => (false, false, true, true),
        Shape::UpperHalf => (false, false, true, false),
        Shape::LowerHalf => (false, false, false, true),
        Shape::PortalExit => (true, false, false, false),
        Shape::PortalEntry => (false, true, false, false),
        Shape::TopLeft => (false, true, false, true),
        Shape::TopRight => (true, false, false, true),
        Shape::BottomLeft => (false, true, true, false),
        Shape::BottomRight => (true, false, true, false),
        Shape::Cross => (true, true, true, true),
        Shape::TeeLeft => (true, false, true, true),
        Shape::TeeRight => (false, true, true, true),
        Shape::TeeUp => (true, true, true, false),
        Shape::TeeDown => (true, true, false, true),
        _ => unreachable!(),
    };
    for (present, end) in [
        (left, (x, center.1)),
        (right, (x + w, center.1)),
        (up, (center.0, y)),
        (down, (center.0, y + h)),
    ] {
        if present {
            graph_segment(canvas, palette, terminal, center, end, ink, Some(masks));
        }
    }
    let departure = match cell.departure {
        Departure::Right => Some((-1.0, 0.0)),
        Departure::Left => Some((1.0, 0.0)),
        Departure::Down => Some((0.0, -1.0)),
        Departure::None => match cell.shape {
            Shape::PortalEntry => Some((-1.0, 0.0)),
            Shape::PortalExit => Some((1.0, 0.0)),
            Shape::LowerHalf => Some((0.0, -1.0)),
            Shape::UpperHalf => Some((0.0, 1.0)),
            _ => None,
        },
    };
    if let Some(direction) = departure {
        if let Some(port) = graph_attachment(scene, canvas, center, direction) {
            graph_segment(canvas, palette, terminal, port, center, ink, Some(masks));
        }
    }
}

fn paint_segment_shape(
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    a: (f64, f64),
    b: (f64, f64),
    fill: [u8; 3],
    distance: impl Fn(f64, f64) -> f64,
    masks: Option<&mut SegmentMasks>,
) {
    let coverage = masks.and_then(|masks| masks.get(canvas.density, a, b, &distance));
    paint_graph_shape_coverage(
        canvas,
        palette,
        terminal,
        (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
        fill,
        distance,
        coverage,
    );
}

fn graph_segment(
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    a: (f64, f64),
    b: (f64, f64),
    ink: u16,
    masks: Option<&mut SegmentMasks>,
) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let length = dx * dx + dy * dy;
    let color = palette.decoded(ink);
    let bounds = (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
    // Straight graph routes dominate large viewports. Their interior
    // distance is only the perpendicular offset; reserve the expensive
    // endpoint hypot for caps. Keep the same sample positions, AA painter,
    // and palette allocation order as the general segment path.
    if dy == 0.0 && dx != 0.0 {
        let (start, end) = (bounds.0, bounds.2);
        paint_segment_shape(
            canvas,
            palette,
            terminal,
            a,
            b,
            color,
            |x, y| {
                let side = y - a.1;
                if x < start {
                    (start - x).hypot(side) - 0.9
                } else if x > end {
                    (x - end).hypot(side) - 0.9
                } else {
                    side.abs() - 0.9
                }
            },
            masks,
        );
        return;
    }
    if dx == 0.0 && dy != 0.0 {
        let (start, end) = (bounds.1, bounds.3);
        paint_segment_shape(
            canvas,
            palette,
            terminal,
            a,
            b,
            color,
            |x, y| {
                let side = x - a.0;
                if y < start {
                    side.hypot(start - y) - 0.9
                } else if y > end {
                    side.hypot(y - end) - 0.9
                } else {
                    side.abs() - 0.9
                }
            },
            masks,
        );
        return;
    }
    paint_graph_shape(canvas, palette, terminal, bounds, color, |x, y| {
        let px = x - a.0;
        let py = y - a.1;
        let t = if length == 0.0 {
            0.0
        } else {
            ((px * dx + py * dy) / length).clamp(0.0, 1.0)
        };
        let qx = px - t * dx;
        let qy = py - t * dy;
        // Keep the original projection arithmetic, including residuals.
        // Axis-aligned stroke interiors commonly have an exact zero;
        // hypot then reduces to abs without changing a coverage sample.
        (if qx == 0.0 {
            qy.abs()
        } else if qy == 0.0 {
            qx.abs()
        } else {
            qx.hypot(qy)
        }) - 0.9
    });
}

fn paint_graph_disclosures(
    scene: &Scene,
    transform: GraphTransform,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
) {
    for disclosure in &scene.graph_disclosures {
        let (left, top, right, bottom) = disclosure.screen_bounds(transform);
        let px = |x| (x - f64::from(canvas.origin.0)) * f64::from(canvas.metrics.width);
        let py = |y| (y - f64::from(canvas.origin.1)) * f64::from(canvas.metrics.height);
        // Inset by the stroke radius: painted coverage and pointer bounds agree.
        let (left, top, right, bottom) = (
            px(left) + 0.9,
            py(top) + 0.9,
            px(right) - 0.9,
            py(bottom) - 0.9,
        );
        let points = if disclosure.expanded {
            [(left, top), ((left + right) * 0.5, bottom), (right, top)]
        } else {
            [(left, top), (right, (top + bottom) * 0.5), (left, bottom)]
        };
        let mut color = graph_ink(rgb(disclosure.color, terminal), scene, terminal);
        if scene
            .faded_node
            .is_some_and(|rect| rect.contains((disclosure.source.x, disclosure.source.y).into()))
        {
            color = half_rgb(color, terminal[DEFAULT_BACKGROUND]);
        }
        let ink = palette.index(color, false);
        for pair in points.windows(2) {
            graph_segment(canvas, palette, terminal, pair[0], pair[1], ink, None);
        }
    }
}

fn paint_checkbox(
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal: &TerminalPalette,
    x: u16,
    y: u16,
    checked: bool,
    dimmed: bool,
    faded: bool,
) {
    let shade = |color| {
        let color = if dimmed {
            modal_rgb(color, terminal[DEFAULT_BACKGROUND])
        } else {
            color
        };
        if faded {
            half_rgb(color, terminal[DEFAULT_BACKGROUND])
        } else {
            color
        }
    };
    let border = palette.index(shade([198, 195, 207]), false);
    let check = palette.index(shade([139, 212, 80]), false);
    let size = f64::from((canvas.metrics.height - 3).max(2));
    let left = f64::from((i32::from(x) - canvas.origin.0) * canvas.metrics.width)
        + (f64::from(canvas.metrics.width) - size) * 0.5;
    let top = f64::from((i32::from(y) - canvas.origin.1) * canvas.metrics.height)
        + (f64::from(canvas.metrics.height) - size) * 0.5;
    for (a, b) in [
        ((left, top), (left + size, top)),
        ((left + size, top), (left + size, top + size)),
        ((left + size, top + size), (left, top + size)),
        ((left, top + size), (left, top)),
    ] {
        graph_segment(canvas, palette, terminal, a, b, border, None);
    }
    if checked {
        let a = (left + size * 0.22, top + size * 0.52);
        let b = (left + size * 0.43, top + size * 0.73);
        let c = (left + size * 0.80, top + size * 0.27);
        graph_segment(canvas, palette, terminal, a, b, check, None);
        graph_segment(canvas, palette, terminal, b, c, check, None);
    }
}

fn dimensions(rect: Rect, metrics: Metrics, max_pixels: usize) -> io::Result<(usize, usize)> {
    let width = usize::from(rect.width) * metrics.width as usize;
    let height = usize::from(rect.height) * metrics.height as usize;
    if width
        .checked_mul(height)
        .is_none_or(|pixels| pixels > max_pixels)
    {
        return Err(io::Error::other(
            "Graph viewport exceeds bounded raster capacity",
        ));
    }
    Ok((width, height))
}

fn source_viewport(transform: GraphTransform) -> io::Result<Rect> {
    let clip = transform.viewport;
    let (left, top) = transform.inverse(f64::from(clip.x), f64::from(clip.y));
    let (right, bottom) = transform.inverse(f64::from(clip.right()), f64::from(clip.bottom()));
    // A one-cell margin preserves glyph overhang and halo coverage at cuts.
    let left = (left.floor() - 1.0).max(0.0);
    let top = (top.floor() - 1.0).max(0.0);
    let right = (right.ceil() + 1.0).max(0.0);
    let bottom = (bottom.ceil() + 1.0).max(0.0);
    if right <= left || bottom <= top {
        return Ok(Rect::default());
    }
    if right > f64::from(u16::MAX) || bottom > f64::from(u16::MAX) {
        return Err(io::Error::other(
            "Graph canonical viewport exceeds terminal buffer coordinates",
        ));
    }
    Ok(Rect::new(
        left as u16,
        top as u16,
        (right - left) as u16,
        (bottom - top) as u16,
    ))
}

fn source_clip(
    transform: GraphTransform,
    source: Rect,
    canonical_clip: Rect,
    metrics: Metrics,
) -> (i32, i32, i32, i32) {
    let physical = transform.viewport;
    let (left, top) = transform.inverse(f64::from(physical.x), f64::from(physical.y));
    let (right, bottom) =
        transform.inverse(f64::from(physical.right()), f64::from(physical.bottom()));
    (
        ((left.max(f64::from(canonical_clip.x)) - f64::from(source.x)) * f64::from(metrics.width))
            .floor() as i32,
        ((top.max(f64::from(canonical_clip.y)) - f64::from(source.y)) * f64::from(metrics.height))
            .floor() as i32,
        ((right.min(f64::from(canonical_clip.right())) - f64::from(source.x))
            * f64::from(metrics.width))
        .ceil() as i32,
        ((bottom.min(f64::from(canonical_clip.bottom())) - f64::from(source.y))
            * f64::from(metrics.height))
        .ceil() as i32,
    )
}
fn primitive_ink(
    palette: &mut Palette,
    scene: &Scene,
    cell: &Cell,
    halo: bool,
    terminal: &TerminalPalette,
) -> u16 {
    let color = rgb(if halo { cell.halo_color } else { cell.color }, terminal);
    // Only Scene::border creates this halo radius. Connector strokes and halos
    // retain their ink even where they touch or cross the source node.
    let faded = cell.halo_radius == BORDER_HALO_RADIUS
        && scene.faded_node.is_some_and(|rect| {
            cell.x >= i32::from(rect.x)
                && cell.x < i32::from(rect.right())
                && cell.y >= i32::from(rect.y)
                && cell.y < i32::from(rect.bottom())
        });
    if !faded {
        return palette.index(color, halo);
    }
    if halo {
        let solid = terminal[DEFAULT_BACKGROUND].map(|c| ((u16::from(c) * 100 + 255) / 510) as u8);
        let glow = color.map(|c| ((u16::from(c) * 100 + 255) / 510) as u8);
        palette.mixed(solid, glow)
    } else {
        palette.index(half_rgb(color, terminal[DEFAULT_BACKGROUND]), false)
    }
}

fn cell_colors(
    cell: &ratatui::buffer::Cell,
    terminal_palette: &TerminalPalette,
) -> ([u8; 3], [u8; 3]) {
    let mut fg = rgb(cell.fg, terminal_palette);
    let mut bg = if cell.bg == Color::Reset {
        terminal_palette[DEFAULT_BACKGROUND]
    } else {
        rgb(cell.bg, terminal_palette)
    };
    if cell.modifier.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.modifier.contains(Modifier::DIM) {
        fg = fg.map(|channel| channel / 2);
    }
    (fg, bg)
}

fn paint_backgrounds(
    buffer: &Buffer,
    area: Rect,
    canvas: &mut Canvas<'_>,
    palette: &mut Palette,
    terminal_palette: &TerminalPalette,
    faded_node: Option<Rect>,
) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = &buffer[(x, y)];
            if cell.bg == Color::Reset && !cell.modifier.contains(Modifier::REVERSED) {
                continue;
            }
            let (_, mut bg) = cell_colors(cell, terminal_palette);
            if faded_node.is_some_and(|rect| rect.contains((x, y).into())) {
                bg = half_rgb(bg, terminal_palette[DEFAULT_BACKGROUND]);
            }
            let color = palette.index(bg, false);
            let left = (i32::from(x) - canvas.origin.0) * canvas.metrics.width;
            let top = (i32::from(y) - canvas.origin.1) * canvas.metrics.height;
            let d = canvas.density;
            for py in top * d..(top + canvas.metrics.height) * d {
                canvas.span(left * d, (left + canvas.metrics.width) * d, py, color);
            }
        }
    }
}

fn paint_text(
    buffer: &Buffer,
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts,
    icons: &mut tab_raster::TabRaster,
    palette: &mut Palette,
    terminal_palette: &TerminalPalette,
    faded_node: Option<Rect>,
    graph_dimmed: Option<bool>,
) {
    for y in buffer.area.y..buffer.area.bottom() {
        let start = usize::from(y - buffer.area.y) * usize::from(buffer.area.width);
        let row = &buffer.content[start..start + usize::from(buffer.area.width)];
        let mut x = buffer.area.x;
        while x < buffer.area.right() {
            let cell = &row[usize::from(x - buffer.area.x)];
            if cell.skip || cell.modifier.contains(Modifier::HIDDEN) {
                x += 1;
                continue;
            }
            let faded = faded_node.is_some_and(|rect| rect.contains((x, y).into()));
            let (mut foreground, mut background) = cell_colors(cell, terminal_palette);
            if faded {
                foreground = half_rgb(foreground, terminal_palette[DEFAULT_BACKGROUND]);
                background = half_rgb(background, terminal_palette[DEFAULT_BACKGROUND]);
            }
            if let Some(dimmed) = graph_dimmed {
                if matches!(cell.symbol(), "☐" | "☑") {
                    paint_checkbox(
                        canvas,
                        palette,
                        terminal_palette,
                        x,
                        y,
                        cell.symbol() == "☑",
                        dimmed,
                        faded,
                    );
                    x += 1;
                    continue;
                }
                let kind = match cell.symbol() {
                    "↻" => Some(super::IconKind::TaskLoop),
                    "♙" => Some(super::IconKind::TaskPerson),
                    "🗨" => Some(super::IconKind::TaskMessage),
                    _ => None,
                };
                if let Some(kind) = kind {
                    tab_raster::paint_icons(
                        icons,
                        canvas,
                        palette,
                        terminal_palette,
                        &[super::Icon {
                            heading: false,
                            rect: Rect::new(x.saturating_sub(1), y, 3, 1),
                            kind,
                            color: Color::Rgb(foreground[0], foreground[1], foreground[2]),
                            background: Color::Rgb(background[0], background[1], background[2]),
                            gradient: None,
                        }],
                        Rect::default(),
                    );
                    x += cell.symbol().width().max(1) as u16;
                    continue;
                }
            }
            if let Some(shape) = Shape::parse(cell.symbol()).filter(|shape| !shape.head()) {
                let border = Cell {
                    x: i32::from(x),
                    y: i32::from(y),
                    shape,
                    color: cell.fg,
                    sequential: false,
                    departure: Departure::None,
                    halo_radius: 0,
                    halo_color: cell.fg,
                    clip: buffer.area,
                };
                let color = palette.index(foreground, false);
                for pass in 0..6 {
                    canvas.cell(border, color, pass);
                }
                x += 1;
                continue;
            }
            let start = x;
            let mut text = String::new();
            // Most inverse-viewport cells are blank. Defer ASCII spaces so
            // empty runs allocate nothing; shaped runs retain exact padding.
            let mut spaces = 0;
            while x < buffer.area.right() {
                let next = &row[usize::from(x - buffer.area.x)];
                if next.skip
                    || next.fg != cell.fg
                    || next.bg != cell.bg
                    || next.modifier != cell.modifier
                    || faded_node.is_some_and(|rect| rect.contains((x, y).into())) != faded
                {
                    break;
                }
                let symbol = next.symbol();
                if symbol == " " {
                    spaces += 1;
                    x += 1;
                    continue;
                }
                if Shape::parse(symbol).is_some_and(|shape| !shape.head())
                    || (graph_dimmed.is_some() && matches!(symbol, "☐" | "☑" | "↻" | "♙" | "🗨"))
                {
                    break;
                }
                text.extend(std::iter::repeat_n(' ', spaces));
                spaces = 0;
                text.push_str(symbol);
                x = x.saturating_add(symbol.width().max(1) as u16);
            }
            let left = (i32::from(start) - canvas.origin.0) * canvas.metrics.width;
            let top = (i32::from(y) - canvas.origin.1) * canvas.metrics.height;
            if !text.trim().is_empty() {
                text.extend(std::iter::repeat_n(' ', spaces));
                fonts.draw_run(
                    RunKey {
                        text: RunText::Owned(text),
                        metrics: canvas.metrics,
                        bold: cell.modifier.contains(Modifier::BOLD),
                        italic: cell.modifier.contains(Modifier::ITALIC),
                    },
                    canvas,
                    (left, top),
                    foreground,
                    background,
                    faded,
                    terminal_palette[DEFAULT_BACKGROUND],
                    palette,
                );
            }
            let color = palette.index(foreground, false);
            let right = (i32::from(x) - canvas.origin.0) * canvas.metrics.width - 1;
            if cell.modifier.contains(Modifier::UNDERLINED) {
                canvas.horizontal(left, right, top + canvas.metrics.height - 2, color);
            }
            if cell.modifier.contains(Modifier::CROSSED_OUT) {
                canvas.horizontal(left, right, top + canvas.metrics.height / 2, color);
            }
        }
    }
}

// A uniform rectangle of source taps can represent this many output columns
// with one result. Mixed blocks still use the exact filter in column order.
const PROJECT_BLOCK: usize = 32;

#[derive(Clone, Copy)]
enum ProjectedPixel {
    Source(u16),
    Run { color: u16, len: u8 },
    Mixed([u8; 3], [u8; 3]),
}

impl ProjectedPixel {
    #[inline]
    fn commit(
        self,
        x: usize,
        y: usize,
        palette: &mut Palette,
        write: &mut impl FnMut(std::ops::Range<usize>, usize, u16),
    ) -> usize {
        match self {
            Self::Source(0) => {}
            Self::Source(color) => write(x..x + 1, y, color),
            Self::Mixed(solid, glow) => write(x..x + 1, y, palette.mixed(solid, glow)),
            Self::Run { color, len } => {
                let end = x + usize::from(len);
                if color != 0 {
                    write(x..end, y, color);
                }
                return end;
            }
        }
        x + 1
    }
}

#[derive(Default)]
struct ProjectedRows {
    pixels: Vec<ProjectedPixel>,
    columns: Vec<std::ops::Range<usize>>,
}

impl ProjectedRows {
    fn scratch(width: usize, rows: usize) -> Option<Self> {
        Some(Self {
            pixels: projection_scratch(width * rows)?,
            columns: projection_scratch(rows)?,
        })
    }
}

#[derive(Clone, Copy)]
struct ProjectTaps {
    start: i32,
    end: i32,
    edge_weights: [f64; 2],
}

impl ProjectTaps {
    fn new(origin: f64, step: f64, extent: usize) -> Self {
        let limit = origin + step;
        let start = (origin.floor() as i32).max(0);
        let end = (limit.ceil() as i32).min(extent as i32);
        let overlap =
            |p: i32| (limit.min(f64::from(p + 1)) - origin.max(f64::from(p))).max(0.0);
        Self {
            start,
            end,
            edge_weights: if start < end {
                [overlap(start), overlap(end - 1)]
            } else {
                [0.0; 2]
            },
        }
    }

    fn weight(self, p: i32) -> f64 {
        if p == self.start {
            self.edge_weights[0]
        } else if p == self.end - 1 {
            self.edge_weights[1]
        } else {
            1.0
        }
    }
}

struct ProjectFilter<'a> {
    source_pixels: &'a [u16],
    source_rows: Option<&'a [SourceRow]>,
    source_width: usize,
    source_height: usize,
    occupied_rows: std::ops::Range<usize>,
    source: Rect,
    metrics: Metrics,
    density: i32,
    origin_y: f64,
    step: f64,
    weight_scale: f64,
    columns: &'a [ProjectTaps],
    background: [f64; 3],
}

fn first_occupied_pixel(pixels: &[u16]) -> Option<usize> {
    if pixels.first().is_some_and(|&color| color != 0) {
        return Some(0);
    }
    for (block, pixels) in pixels.chunks(64).enumerate() {
        if pixels == [0; 64] {
            continue;
        }
        if let Some(offset) = pixels.iter().position(|&color| color != 0) {
            return Some(block * 64 + offset);
        }
    }
    None
}

fn last_occupied_pixel(pixels: &[u16]) -> Option<usize> {
    if pixels.last().is_some_and(|&color| color != 0) {
        return Some(pixels.len() - 1);
    }
    let mut start = pixels.len();
    for pixels in pixels.rchunks(64) {
        start -= pixels.len();
        if pixels == [0; 64] {
            continue;
        }
        if let Some(offset) = pixels.iter().rposition(|&color| color != 0) {
            return Some(start + offset);
        }
    }
    None
}

fn prepare_source_rows(height: usize, rows: &mut Vec<SourceRow>) -> Option<&mut [SourceRow]> {
    rows.clear();
    #[cfg(test)]
    let budget = SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.get().unwrap_or(SOURCE_ROW_BYTES));
    #[cfg(not(test))]
    let budget = SOURCE_ROW_BYTES;
    if height > budget / std::mem::size_of::<SourceRow>() || rows.try_reserve_exact(height).is_err()
    {
        return None;
    }
    rows.resize(height, SourceRow::default());
    Some(rows)
}

#[cfg(test)]
fn occupied_source_rows<'a>(
    pixels: &[u16],
    width: usize,
    storage: &'a mut Vec<SourceRow>,
) -> Option<&'a [SourceRow]> {
    let rows = prepare_source_rows(pixels.len() / width, storage)?;
    for (span, row) in rows.iter_mut().zip(pixels.chunks_exact(width)) {
        if let Some(start) = first_occupied_pixel(row) {
            span.start = start as u32;
            span.end = (start + last_occupied_pixel(&row[start..]).unwrap() + 1) as u32;
        }
    }
    Some(rows)
}

fn clear_composed_source(pixels: &mut [u16], width: usize, rows: Option<&[SourceRow]>) {
    if let Some(rows) = rows {
        for (row, span) in pixels.chunks_exact_mut(width).zip(rows) {
            row[span.start as usize..span.end as usize].fill(0);
        }
    } else {
        pixels.fill(0);
    }
}

impl ProjectFilter<'_> {
    fn row_origin(&self, y: usize) -> f64 {
        (y as f64 - self.origin_y) * self.step
            - f64::from(self.source.y) * f64::from(self.metrics.height) * f64::from(self.density)
    }

    fn row_taps(&self, y: usize) -> ProjectTaps {
        ProjectTaps::new(self.row_origin(y), self.step, self.source_height)
    }

    fn row_columns(&self, row: ProjectTaps) -> std::ops::Range<usize> {
        let top = row.start.max(self.occupied_rows.start as i32);
        let bottom = row.end.min(self.occupied_rows.end as i32);
        let mut left = self.source_width;
        let mut right = 0;
        for y in top..bottom {
            if let Some(rows) = self.source_rows {
                let span = rows[y as usize];
                if span.end != 0 {
                    left = left.min(span.start as usize);
                    right = right.max(span.end as usize);
                }
            } else {
                let row = &self.source_pixels
                    [y as usize * self.source_width..(y as usize + 1) * self.source_width];
                // Search only outside bounds covered by another tap row.
                if let Some(x) = first_occupied_pixel(&row[..left]) {
                    left = x;
                    right = right.max(x + 1);
                } else if right == 0 {
                    continue;
                }
                if let Some(x) = last_occupied_pixel(&row[right..]) {
                    right += x + 1;
                }
            }
            if left == 0 && right == self.source_width {
                return 0..self.columns.len();
            }
        }
        if right == 0 {
            return 0..0;
        }
        // Reuse the filter's exact integer tap footprints, including their
        // fractional edge taps. Only disjoint zero-only columns are omitted.
        let start = self
            .columns
            .partition_point(|column| column.end <= left as i32);
        let end = self
            .columns
            .partition_point(|column| column.start < right as i32);
        start..end
    }

    fn uniform_block(&self, row: ProjectTaps, columns: &[ProjectTaps]) -> Option<ProjectedPixel> {
        let start = columns[0].start;
        let end = columns[columns.len() - 1].end;
        let run = |color| Some(ProjectedPixel::Run {
            color,
            len: columns.len() as u8,
        });
        if start >= end || row.start >= row.end {
            return run(0);
        }
        let first = self.source_pixels[row.start as usize * self.source_width + start as usize];
        // An opaque clipped footprint may mix with the backdrop. Keep the
        // scalar filter's conservative interior rule for every column.
        if first != 0
            && (start == 0 || end == self.source_width as i32
                || row.start == 0 || row.end == self.source_height as i32)
        {
            return None;
        }
        let repeated = [first; 8];
        for py in row.start..row.end {
            let base = py as usize * self.source_width;
            let samples = &self.source_pixels[base + start as usize..base + end as usize];
            let mut chunks = samples.chunks_exact(repeated.len());
            if !chunks.all(|chunk| chunk == repeated)
                || !chunks.remainder().iter().all(|&sample| sample == first)
            {
                return None;
            }
        }
        run(first)
    }

    fn pixel(
        &self,
        row: ProjectTaps,
        column: ProjectTaps,
        colors: &[[u8; 3]],
        glows: &[[u8; 3]],
    ) -> ProjectedPixel {
        let ProjectTaps { start, end, .. } = column;
        if start >= end || row.start >= row.end {
            return ProjectedPixel::Source(0);
        }
        // A clipped flat ink may still mix with the backdrop; transparent
        // footprints never do. Mixed blocks often contain short flat spans.
        let first = self.source_pixels[row.start as usize * self.source_width + start as usize];
        if (first == 0
            || (start > 0
                && end < self.source_width as i32
                && row.start > 0
                && row.end < self.source_height as i32))
            && (row.start..row.end).all(|py| {
                let base = py as usize * self.source_width;
                let samples = &self.source_pixels[base + start as usize..base + end as usize];
                match samples {
                    // Common fractional zooms have two or three horizontal taps.
                    [a, b] => *a == first && *b == first,
                    [a, b, c] => *a == first && *b == first && *c == first,
                    _ => samples.iter().all(|&color| color == first),
                }
            })
        {
            return ProjectedPixel::Source(first);
        }
        let mut solid = [0.0; 3];
        let mut glow = [0.0; 3];
        let mut coverage = 0.0;
        let mut first = 0;
        let mut mixed = false;
        for py in row.start..row.end {
            let wy = row.weight(py);
            let base = py as usize * self.source_width;
            let samples = &self.source_pixels[base + start as usize..base + end as usize];
            for (px, &color) in (start..end).zip(samples) {
                if color == 0 {
                    continue;
                }
                let weight = column.weight(px) * wy * self.weight_scale;
                if first == 0 {
                    first = color;
                } else if color != first && !mixed {
                    // Preserve the first-ink accumulation shortcut and FP order.
                    for channel in 0..3 {
                        solid[channel] = f64::from(colors[first as usize - 1][channel]) * coverage;
                        glow[channel] = f64::from(glows[first as usize - 1][channel]) * coverage;
                    }
                    mixed = true;
                }
                coverage += weight;
                if mixed {
                    for channel in 0..3 {
                        solid[channel] += f64::from(colors[color as usize - 1][channel]) * weight;
                        glow[channel] += f64::from(glows[color as usize - 1][channel]) * weight;
                    }
                }
            }
        }
        if coverage <= 1e-9 {
            return ProjectedPixel::Source(0);
        }
        if !mixed && coverage >= 1.0 - 1e-9 {
            return ProjectedPixel::Source(first);
        }
        if !mixed {
            for channel in 0..3 {
                solid[channel] = f64::from(colors[first as usize - 1][channel]) * coverage;
                glow[channel] = f64::from(glows[first as usize - 1][channel]) * coverage;
            }
        }
        let solid = std::array::from_fn(|channel| {
            (solid[channel] + self.background[channel] * (1.0 - coverage).max(0.0))
                .round()
                .clamp(0.0, 100.0) as u8
        });
        let glow = glow.map(|channel| channel.round().clamp(0.0, 100.0) as u8);
        ProjectedPixel::Mixed(solid, glow)
    }

    fn rows(
        &self,
        start: usize,
        end: usize,
        results: &mut ProjectedRows,
        colors: &[[u8; 3]],
        glows: &[[u8; 3]],
    ) {
        // Recycled chunks retain capacity, never samples or spans from a
        // previous stripe. Only the conservative occupied span is packed.
        results.pixels.clear();
        results.columns.clear();
        for y in start..end {
            let row = self.row_taps(y);
            let columns = self.row_columns(row);
            for block in self.columns[columns.clone()].chunks(PROJECT_BLOCK) {
                if let Some(run) = self.uniform_block(row, block) {
                    results.pixels.push(run);
                } else {
                    // An edge or glyph often occupies only part of the block.
                    // Keep the neighboring flat pixels out of the scalar mixer.
                    for group in block.chunks(8) {
                        if let Some(run) = self.uniform_block(row, group) {
                            results.pixels.push(run);
                        } else {
                            results.pixels.extend(group.iter().map(|&column| {
                                self.pixel(row, column, colors, glows)
                            }));
                        }
                    }
                }
            }
            results.columns.push(columns);
        }
    }
}

fn commit_project_rows(
    results: &ProjectedRows,
    start: usize,
    palette: &mut Palette,
    write: &mut impl FnMut(std::ops::Range<usize>, usize, u16),
) {
    let mut samples = results.pixels.iter();
    for (row, columns) in results.columns.iter().enumerate() {
        let mut x = columns.start;
        while x < columns.end {
            x = samples
                .next()
                .expect("missing projected sample")
                .commit(x, start + row, palette, write);
        }
    }
}

// Optional bulk allocations are fallible; no projection work starts until all succeed.
fn projection_scratch<T>(len: usize) -> Option<Vec<T>> {
    #[cfg(test)]
    if !PROJECT_SCRATCH_LIMIT.with(|limit| match limit.get() {
        Some(0) => false,
        Some(remaining) => {
            limit.set(Some(remaining - 1));
            true
        }
        None => true,
    }) {
        return None;
    }
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(len).ok()?;
    Some(buffer)
}

// False always means no output or palette mutation: the caller may replay
// serially. Worker/invariant panics after startup must instead propagate.
fn project_parallel(
    filter: &ProjectFilter<'_>,
    height: usize,
    palette: &mut Palette,
    write: &mut impl FnMut(std::ops::Range<usize>, usize, u16),
) -> bool {
    let width = filter.columns.len();
    let pixels = width.saturating_mul(height);
    if pixels < PARALLEL_MIN_PIXELS {
        return false;
    }
    let parallelism = std::thread::available_parallelism().map_or(1, usize::from);
    // Extra workers earn their startup cost only on large output viewports.
    // Smaller scenes retain the measured four-participant working set.
    let participant_limit = if pixels >= PARALLEL_LARGE_MIN_PIXELS {
        PARALLEL_MAX_PARTICIPANTS
    } else {
        PARALLEL_BASE_PARTICIPANTS
    };
    // The ordered-commit caller is not a filtering worker. Keep the available
    // filtering capacity when dedicating it to replay, within the same total
    // participant and scratch limits. A single CPU retains serial projection.
    let participants = if parallelism < 2 {
        1
    } else {
        parallelism.saturating_add(1).min(participant_limit)
    }
    .min(height);
    #[cfg(test)]
    let participants = if PROJECT_WORKER_START_LIMIT.with(|limit| limit.get().is_some()) {
        PARALLEL_MAX_PARTICIPANTS.min(height)
    } else {
        participants
    };
    if participants < 2 {
        return false;
    }
    let reserved = std::mem::size_of_val(filter.columns)
        + std::mem::size_of_val(palette.colors.as_slice())
        + std::mem::size_of_val(palette.glow.as_slice());
    let row_bytes = width * std::mem::size_of::<ProjectedPixel>()
        + std::mem::size_of::<std::ops::Range<usize>>();
    let scratch_bytes = if participants > PARALLEL_BASE_PARTICIPANTS {
        PARALLEL_LARGE_SCRATCH_BYTES
    } else {
        PARALLEL_SCRATCH_BYTES
    };
    let chunk_rows = (scratch_bytes.saturating_sub(reserved) / row_bytes / participants)
        .min(height.div_ceil(participants));
    // An unusually wide viewport may not fit even one row per participant.
    // Fall back before allocating snapshots, buffers, channels, or threads.
    if chunk_rows == 0 {
        return false;
    }
    // Source indices predate projection. Palette::mixed only appends entries,
    // so workers never need colors added by the serial replay.
    let Some(mut colors) = projection_scratch(palette.colors.len()) else {
        return false;
    };
    colors.extend_from_slice(&palette.colors);
    let Some(mut glows) = projection_scratch(palette.glow.len()) else {
        return false;
    };
    glows.extend_from_slice(&palette.glow);

    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        if workers.try_reserve_exact(participants - 1).is_err() {
            return false;
        }
        for _ in 1..participants {
            let (send_work, receive_work) =
                std::sync::mpsc::sync_channel::<(usize, usize, ProjectedRows)>(1);
            let (send_result, receive_result) = std::sync::mpsc::sync_channel(1);
            let colors = &colors;
            let glows = &glows;
            let start_worker = || {
                std::thread::Builder::new()
                    .stack_size(PARALLEL_STACK_BYTES)
                    .spawn_scoped(scope, move || {
                        while let Ok((start, end, mut results)) = receive_work.recv() {
                            filter.rows(start, end, &mut results, colors, glows);
                            if send_result.send(results).is_err() {
                                break;
                            }
                        }
                    })
            };
            #[cfg(test)]
            let started = PROJECT_WORKER_START_LIMIT.with(|limit| match limit.get() {
                Some(0) => Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "injected projection worker startup failure",
                )),
                Some(remaining) => {
                    limit.set(Some(remaining - 1));
                    start_worker()
                }
                None => start_worker(),
            });
            #[cfg(not(test))]
            let started = start_worker();
            if started.is_err() {
                // No work is sent until every worker starts. Dropping workers
                // closes their input/output channels before scope joins them,
                // so even a partial startup leaves serial replay safe.
                return false;
            }
            // Preserve startup/allocation overlap. Workers are still idle:
            // allocation rejection closes every channel before scoped joins.
            let Some(buffer) = ProjectedRows::scratch(width, chunk_rows) else {
                return false;
            };
            workers.push((send_work, receive_result, buffer));
        }
        let Some(mut spare) = ProjectedRows::scratch(width, chunk_rows) else {
            return false;
        };

        // A lone worker still needs the caller's filtering capacity. With
        // multiple workers, dedicate the caller to overlapping ordered replay.
        let caller_filters = workers.len() == 1;
        let worker_offset = usize::from(caller_filters);
        let stripe_rows = chunk_rows * (workers.len() + worker_offset);
        // Start only after every worker and scratch buffer is ready.
        for (index, (send, _, results)) in workers.iter_mut().enumerate() {
            let start = (index + worker_offset) * chunk_rows;
            if start < height {
                send.send((
                    start,
                    (start + chunk_rows).min(height),
                    std::mem::take(results),
                ))
                .expect("projection worker stopped after startup");
            }
        }

        for stripe in (0..height).step_by(stripe_rows) {
            if caller_filters {
                filter.rows(
                    stripe,
                    (stripe + chunk_rows).min(height),
                    &mut spare,
                    &colors,
                    &glows,
                );
                commit_project_rows(&spare, stripe, palette, write);
            }
            // Clipped-out pixels still allocate colors in row-major order.
            for (index, (send, receive, results)) in workers.iter_mut().enumerate() {
                let start = stripe + (index + worker_offset) * chunk_rows;
                if start < height {
                    *results = receive
                        .recv()
                        .expect("projection worker stopped after startup");

                    // Lend the spare before replaying this result, then reclaim
                    // the committed result as the next spare. Filtering reads
                    // immutable snapshots; commits stay row-major without
                    // allocating another buffer.
                    let next_start = start + stripe_rows;
                    if next_start < height {
                        send.send((
                            next_start,
                            (next_start + chunk_rows).min(height),
                            std::mem::take(&mut spare),
                        ))
                        .expect("projection worker stopped after startup");
                    }
                    commit_project_rows(results, start, palette, write);
                    if next_start < height {
                        std::mem::swap(&mut spare, results);
                    }
                }
            }
        }
        // On success, early return, or unwinding, this closure drops every
        // work sender AND result receiver before scope joins any worker.
        // Workers blocked receiving work or sending results can then exit.
        // A disconnect after startup is an invariant failure, never a retry
        // of the possibly already mutated output/palette.

        true
    })
}

/// Area-filter the complete composition, retaining fractional shaft/halo coverage.
/// Resolution buckets change glyph detail, not the affine geometry. Filtered
/// projection retains full-viewport row-major palette allocation while omitting
/// only zero-only footprints. Aligned 1:1 projection needs no additional colors.
fn project(
    source_pixels: &[u16],
    source: Rect,
    output: &mut [u16],
    output_rect: Rect,
    physical_clip: Rect,
    transform: GraphTransform,
    metrics: Metrics,
    density: i32,
    palette: &mut Palette,
    background: [u8; 3],
    source_rows: Option<&[SourceRow]>,
) {
    let source_width = usize::from(source.width) * metrics.width as usize * density as usize;
    let source_height = usize::from(source.height) * metrics.height as usize * density as usize;
    let output_width = usize::from(output_rect.width) * metrics.width as usize;
    let viewport_width = usize::from(transform.viewport.width) * metrics.width as usize;
    let viewport_height = usize::from(transform.viewport.height) * metrics.height as usize;
    let left = usize::from(physical_clip.x - transform.viewport.x) * metrics.width as usize;
    let top = usize::from(physical_clip.y - transform.viewport.y) * metrics.height as usize;
    let right = usize::from(physical_clip.right() - transform.viewport.x) * metrics.width as usize;
    let bottom =
        usize::from(physical_clip.bottom() - transform.viewport.y) * metrics.height as usize;
    let output_left = usize::from(physical_clip.x - output_rect.x) * metrics.width as usize;
    let output_top = usize::from(physical_clip.y - output_rect.y) * metrics.height as usize;
    let origin_x = transform.offset_x * f64::from(metrics.width);
    let origin_y = transform.offset_y * f64::from(metrics.height);
    if transform.scale == f64::from(density) && origin_x.fract() == 0.0 && origin_y.fract() == 0.0 {
        let source_x =
            origin_x as i64 + i64::from(source.x) * i64::from(metrics.width) * i64::from(density);
        let source_y =
            origin_y as i64 + i64::from(source.y) * i64::from(metrics.height) * i64::from(density);
        let start = (left as i64).max(source_x).min(right as i64) as usize;
        let end = (right as i64)
            .min(source_x + source_width as i64)
            .max(start as i64) as usize;
        if start == end {
            return;
        }
        let visible_start = (start as i64 - source_x) as usize;
        let visible_end = visible_start + (end - start);
        for y in top..bottom {
            let sy = y as i64 - source_y;
            if !(0..source_height as i64).contains(&sy) {
                continue;
            }
            let sy = sy as usize;
            let (row_start, row_end) = if let Some(rows) = source_rows {
                let span = rows[sy];
                (
                    visible_start.max(span.start as usize),
                    visible_end.min(span.end as usize),
                )
            } else {
                (visible_start, visible_end)
            };
            if row_start >= row_end {
                continue;
            }
            let destination = (output_top + y - top) * output_width + output_left + start - left
                + (row_start - visible_start);
            let row = &source_pixels[sy * source_width + row_start..sy * source_width + row_end];
            let target = &mut output[destination..destination + row.len()];
            // Screen-space layers are mostly transparent. Compare entire
            // blocks before entering the per-pixel composition loop; zeros
            // must still preserve every earlier layer underneath this one.
            for (source, target) in row.chunks(64).zip(target.chunks_mut(64)) {
                if source == [0; 64] {
                    continue;
                }
                for (&color, target) in source.iter().zip(target) {
                    if color != 0 {
                        *target = color;
                    }
                }
            }
        }
        return;
    }

    // Trim fully transparent source rows before allocating geometry or starting
    // workers. A zero source is a no-op composition, not an output clear.
    let occupied_rows = if let Some(rows) = source_rows {
        let Some(first) = rows.iter().position(|row| row.end != 0) else {
            return;
        };
        let last = rows.iter().rposition(|row| row.end != 0).unwrap();
        first..last + 1
    } else {
        let Some(first) = first_occupied_pixel(source_pixels) else {
            return;
        };
        let last = first + last_occupied_pixel(&source_pixels[first..]).unwrap();
        first / source_width..last / source_width + 1
    };
    let background = background.map(|channel| f64::from(channel) * 100.0 / 255.0);
    let step = f64::from(density) / transform.scale;
    let weight_scale = 1.0 / (step * step);
    // Every output row shares these X footprints and exact edge overlaps.
    let columns: Vec<_> = (0..viewport_width)
        .map(|x| {
            let sx = (x as f64 - origin_x) * step
                - f64::from(source.x) * f64::from(metrics.width) * f64::from(density);
            ProjectTaps::new(sx, step, source_width)
        })
        .collect();
    let filter = ProjectFilter {
        source_pixels,
        source_rows,
        source_width,
        source_height,
        occupied_rows,
        source,
        metrics,
        density,
        origin_y,
        step,
        weight_scale,
        columns: &columns,
        background,
    };
    let mut write = |xs: std::ops::Range<usize>, y, color| {
        let start = xs.start.max(left);
        let end = xs.end.min(right);
        if start < end && (top..bottom).contains(&y) {
            let at = (output_top + y - top) * output_width + output_left + (start - left);
            if end == start + 1 {
                output[at] = color;
            } else {
                output[at..at + end - start].fill(color);
            }
        }
    };

    if project_parallel(&filter, viewport_height, palette, &mut write) {
        return;
    }

    for y in 0..viewport_height {
        let row = filter.row_taps(y);
        let columns = filter.row_columns(row);
        let mut x = columns.start;
        for block in filter.columns[columns].chunks(PROJECT_BLOCK) {
            if let Some(run) = filter.uniform_block(row, block) {
                x = run.commit(x, y, palette, &mut write);
            } else {
                for &column in block {
                    let pixel = filter.pixel(row, column, &palette.colors, &palette.glow);
                    x = pixel.commit(x, y, palette, &mut write);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{
        style::Style as CellStyle,
        widgets::{Block, BorderType, Borders, Widget},
    };

    const METRICS: Metrics = Metrics {
        width: 9,
        height: 20,
    };
    const TERMINAL: TerminalPalette = [
        [0, 0, 0],
        [200, 30, 30],
        [30, 200, 30],
        [200, 200, 30],
        [30, 30, 200],
        [200, 30, 200],
        [30, 200, 200],
        [220, 220, 220],
        [80, 80, 80],
        [255, 50, 50],
        [50, 255, 50],
        [255, 255, 50],
        [50, 50, 255],
        [255, 50, 255],
        [50, 255, 255],
        [255, 255, 255],
        [229, 233, 240],
        [11, 17, 23],
    ];

    #[test]
    fn typing_reuses_only_the_unchanged_area_outside_the_native_field() {
        let mut scene = text_scene("draft", 1);
        scene.fixed_screen = true;
        scene.native_text = Rect::new(1, 1, 8, 1);
        scene.tab_exclusion = scene.native_text;
        let mut raster = GraphRaster::new();
        raster.paint(&mut Vec::new(), &[&scene], METRICS, &TERMINAL).unwrap();
        scene.graph_buffer.as_mut().unwrap()[(1,1)].set_symbol("X");
        assert!(raster.retains_editor(&scene, METRICS, &TERMINAL));
        scene.graph_buffer.as_mut().unwrap()[(1,0)].set_symbol("*");
        assert!(!raster.retains_editor(&scene, METRICS, &TERMINAL), "a changed status must be painted");
    }

    #[test]
    fn scrolling_a_fixed_list_repaints_only_its_tiles_and_preserves_the_paper() {
        use super::super::{HeaderButton, Icon, IconKind, MenuLabel};
        let area = Rect::new(0, 0, 28, 16);
        let mut s = Scene::default();
        s.reset(true);
        s.clip = area;
        s.fixed_screen = true;
        s.native_captions = area;
        s.native_text = Rect::new(18, 4, 8, 6);
        s.tab_exclusion = s.native_text;
        s.scroll_region = Rect::new(2, 4, 12, 6);
        let bg = Color::Rgb(17, 16, 21);
        let mut buffer = Buffer::empty(area);
        buffer.set_style(area, CellStyle::default().bg(bg));
        buffer[(19, 4)].set_symbol("P").set_skip(true);
        buffer[(3, 6)].set_symbol("A").set_skip(true);
        s.set_graph(buffer, GraphTransform { viewport: area, scale: 1.0, offset_x: 0.0, offset_y: 0.0 });
        s.icons.push(Icon { rect: Rect::new(2, 4, 3, 2), kind: IconKind::Document, color: Color::Blue,
            background: bg, heading: true, gradient: None });
        s.menu_labels.push(MenuLabel::regular(Rect::new(5, 4, 8, 2), "First", Color::White, bg));
        let mut raster = GraphRaster::new();
        let mut wire = Vec::new();
        raster.paint(&mut wire, &[&s], METRICS, &TERMINAL).unwrap();
        s.icons[0].kind = IconKind::Edit;
        s.menu_labels[0].text = "Next".into();
        s.graph_buffer.as_mut().unwrap()[(3, 6)].set_symbol("B");
        s.buttons.push(HeaderButton {
            rect: Rect::new(2, 3, 12, 3), label: Rect::new(3, 4, 10, 2),
            pixel_edges: [0, METRICS.height / 2, 0, METRICS.height / 2], center_contents: false,
            background: bg, border: Color::Blue, rounded_left: true, rounded_right: true,
        });
        assert!(raster.retains_editor(&s, METRICS, &TERMINAL));
        wire.clear();
        raster.paint(&mut wire, &[&s], METRICS, &TERMINAL).unwrap();
        let patch = raster.clip;
        assert!(wire.starts_with(b"\x1b7\x1b[4;2H\x1bP7;1;q\"1;1;126;160"));
        assert!(!patch.intersects(s.native_text));
        let mut reference = GraphRaster::new();
        reference.render(&[&s], METRICS, &TERMINAL).unwrap();
        let stride = usize::from(area.width) * METRICS.width as usize;
        let width = usize::from(patch.width) * METRICS.width as usize;
        for i in 0..raster.pixels.len() {
            let full = (usize::from(patch.y) * METRICS.height as usize + i / width) * stride
                + usize::from(patch.x) * METRICS.width as usize + i % width;
            assert_eq!(decoded_ink(&raster, i), decoded_ink(&reference, full), "patch pixel {i}");
        }
        // A subsequently requested full replay cannot reuse the patch bytes.
        wire.clear();
        raster.paint(&mut wire, &[&s], METRICS, &TERMINAL).unwrap();
        assert!(wire.starts_with(b"\x1b[?80h\x1b7\x1b[1;1H\x1bP7;1;q\"1;1;252;320"));
        s.graph_buffer.as_mut().unwrap()[(19, 4)].set_symbol("X");
        assert!(raster.retains_editor(&s, METRICS, &TERMINAL) && !raster.scroll_pending());
        s.menu_labels[0].text = "Last".into();
        s.graph_buffer.as_mut().unwrap()[(3, 1)].set_symbol("!");
        assert!(!raster.retains_editor(&s, METRICS, &TERMINAL));
    }

    // Apply the real cursor-addressed DCS packets to the previously displayed
    // image. Comparing only the renderer's RAM would miss bad CUPs/strides.
    fn apply_lane_packets(wire: &[u8], screen: &mut [u16], area: Rect) -> usize {
        let text = std::str::from_utf8(wire).unwrap();
        let packets = text.strip_prefix("\x1b[?2026h\x1b7").unwrap()
            .strip_suffix("\x1b8\x1b[?2026l").unwrap();
        let mut count = 0;
        let stride = usize::from(area.width) * METRICS.width as usize;
        for packet in packets.split_inclusive("\x1b\\") {
            let (cursor, image) = packet.strip_prefix("\x1b[").unwrap()
                .split_once("H\x1bP7;1;q\"1;1;").unwrap();
            let (y, x) = cursor.split_once(';').unwrap();
            let x = (x.parse::<usize>().unwrap() - 1 - usize::from(area.x)) * METRICS.width as usize;
            let y = (y.parse::<usize>().unwrap() - 1 - usize::from(area.y)) * METRICS.height as usize;
            let (w, image) = image.split_once(';').unwrap();
            let w = w.parse::<usize>().unwrap();
            let i = image.find(|c: char| !c.is_ascii_digit()).unwrap();
            let h = image[..i].parse::<usize>().unwrap();
            let (pixels, _) = super::super::tests::decode_sixel(image[i..].as_bytes(), w, h);
            for (row, src) in pixels.chunks_exact(w).enumerate() {
                screen[(y + row) * stride + x..][..w].copy_from_slice(src);
            }
            count += 1;
        }
        count
    }

    #[test]
    fn lane_drag_packets_restore_graph_and_preserve_upper_controls() {
        let frame = Rect::new(3, 2, 82, 30);
        let viewport = Rect::new(4, 3, 80, 28);
        let color = Color::Rgb(137, 180, 250);
        let mut world = Scene::default();
        world.reset(true);
        world.clip = frame;
        world.graph_grid = true;
        world.graph_lanes.push(super::super::GraphLane { start: None, end: None, horizontal: false, color });
        let mut buffer = Buffer::empty(frame);
        buffer.set_string(11, 6, "under the lane", CellStyle::default().fg(Color::Yellow));
        world.set_graph(buffer, transform_group(&world).0);
        let mut labels = Scene::default();
        labels.reset(true);
        labels.overlay = true;
        labels.clip = frame;
        labels.graph_frame = Some(frame);
        let mut controls = Scene::default();
        controls.reset(true);
        controls.overlay = true;
        controls.clip = Rect::new(10, 5, 9, 3);
        controls.buttons.push(super::super::HeaderButton {
            rect: controls.clip, label: Rect::new(12, 6, 5, 1), pixel_edges: [0; 4],
            center_contents: false, background: Color::Blue, border: Color::White,
            rounded_left: true, rounded_right: true,
        });
        controls.tab_exclusion = Rect::new(10, 10, 5, 2);

        let mut fast = GraphRaster::new();
        let mut reference = GraphRaster::new();
        for horizontal in [false, true] {
            labels.graph_lane_headers.clear();
            labels.graph_lane_headers.push(super::super::GraphLaneHeader {
                viewport, selected_offset: Some((0, 0)), start: None,
                end: Some(if horizontal { 12.75 } else { 22.25 }), center: 12.0,
                horizontal, color, label: "Owner / Model".into(), columns: 13,
                compact_label: "Owner".into(), compact_columns: 5,
            });
            fast.set_lane_drag_active(true);
            let mut full = Vec::new();
            fast.paint(&mut full, &[&world, &labels, &controls], METRICS, &TERMINAL).unwrap();
            let mut displayed = fast.pixels.clone();
            for offset in [(0, 0), (1, 1), (6, 4), (45, 18), (70, 22), (-90, -40), (0, 0)] {
                let mut packet = Vec::new();
                assert!(fast.present_lane_drag(&mut packet, offset).unwrap());
                if !packet.is_empty() {
                    assert!((1..=2).contains(&apply_lane_packets(&packet, &mut displayed, frame)));
                    assert!(packet.len() < full.len(), "damage {} >= full {}", packet.len(), full.len());
                }
                labels.graph_lane_headers[0].selected_offset = Some(offset);
                reference.render(&[&world, &labels, &controls], METRICS, &TERMINAL).unwrap();
                for (i, &ink) in displayed.iter().enumerate() {
                    assert_eq!(ink, fast.pixels[i], "wire mismatch at {i} for {offset:?}");
                    assert_eq!(decoded_ink(&fast, i), decoded_ink(&reference, i),
                        "full render mismatch at {i} for {offset:?}, horizontal={horizontal}");
                }
            }
            fast.set_lane_drag_active(false);
            assert!(!fast.present_lane_drag(&mut Vec::new(), (3, 7)).unwrap());
            fast.render(&[&world, &labels, &controls], METRICS, &TERMINAL).unwrap();
            assert_eq!(fast.encoded, reference.encoded, "release must restore the ordinary full image");
        }
    }

    #[test]
    fn menu_label_cache_respects_clipping_recoloring_and_scale_changes() {
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = Rect::new(0, 0, 14, 4);
        scene.menu_labels.push(super::super::MenuLabel {
            pixel_offset_y: 0,
            rect: Rect::new(1, 1, 12, 2),
            text: Arc::from("Project roster"),
            color: Color::White,
            column_colors: None,
            background: Color::Reset,
            scale_percent: 125,
            compact_heading: false,
        });
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let wide: Vec<_> = (0..raster.pixels.len())
            .map(|index| decoded_ink(&raster, index))
            .collect();
        let width = usize::from(scene.clip.width) * METRICS.width as usize;
        let ink_top = |pixels: &[Option<[u8; 3]>]| {
            pixels
                .iter()
                .enumerate()
                .filter_map(|(index, pixel)| pixel.is_some().then_some(index / width))
                .min()
                .unwrap()
        };
        let baseline_top = ink_top(&wide);
        scene.menu_labels[0].pixel_offset_y = -5;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let nudged: Vec<_> = (0..raster.pixels.len())
            .map(|index| decoded_ink(&raster, index))
            .collect();
        assert_eq!(
            baseline_top - ink_top(&nudged),
            5,
            "rasterized text follows the selector by exactly five pixels"
        );
        scene.menu_labels[0].pixel_offset_y = 0;
        scene.menu_labels[0].rect.width = 3;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let clipped: Vec<_> = (0..raster.pixels.len())
            .map(|index| decoded_ink(&raster, index))
            .collect();
        let width = usize::from(scene.clip.width) * METRICS.width as usize;
        let mut visible_ink = false;
        for (index, pixel) in clipped.iter().enumerate() {
            let x = index % width;
            let y = index / width;
            if (METRICS.width as usize..4 * METRICS.width as usize).contains(&x)
                && (METRICS.height as usize..3 * METRICS.height as usize).contains(&y)
            {
                assert_eq!(
                    *pixel, wide[index],
                    "clipping must not reshape retained glyphs"
                );
                visible_ink |= pixel.is_some();
            } else {
                assert!(pixel.is_none(), "menu text escaped its declared rectangle");
            }
        }
        assert!(visible_ink, "the cropped label must retain readable ink");
        scene.menu_labels[0].color = Color::Red;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let recolored: Vec<_> = (0..raster.pixels.len())
            .map(|index| decoded_ink(&raster, index))
            .collect();
        assert_ne!(
            clipped, recolored,
            "cached glyphs must use the current label color"
        );
        assert!(
            clipped
                .iter()
                .zip(&recolored)
                .all(|(a, b)| a.is_some() == b.is_some()),
            "recoloring must preserve the cached glyph silhouette"
        );
        scene.menu_labels[0].column_colors = Some(Arc::from([Color::Blue]));
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let first_column_end = METRICS.width as f32 * 2.25;
        let mut blue_ink = false;
        for (index, before) in recolored.iter().enumerate() {
            let pixel = decoded_ink(&raster, index);
            assert_eq!(
                pixel.is_some(),
                before.is_some(),
                "gradient must preserve glyph size"
            );
            if (index % width) as f32 >= first_column_end {
                assert_eq!(
                    pixel, *before,
                    "missing column colors must use the label foreground"
                );
            } else if let Some([r, _, b]) = pixel {
                blue_ink |= b > r;
            }
        }
        assert!(
            blue_ink,
            "the first scaled column must retain its blue gradient color"
        );
        scene.menu_labels[0].scale_percent = 100;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert!(
            raster
                .pixels
                .iter()
                .zip(&recolored)
                .any(|(a, b)| (*a != 0) != b.is_some()),
            "scale changes must select a new glyph size"
        );
        scene.reset(true);
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert!(
            raster.pixels.is_empty(),
            "reset must retire the last label-only raster"
        );
    }

    #[test]
    fn horizontal_identity_keeps_normal_size_and_centers_in_clipped_lane_bands() {
        let mut fonts = Fonts::new();
        if !fonts.available() {
            return;
        }
        let metrics = Metrics {
            width: 10,
            height: 15,
        };
        let mut thickness = None;
        for (start, end, graph_center) in [(2.25, 15.75, -20.0), (-8.0, 9.0, 100.0)] {
            let mut scene = Scene::default();
            scene
                .graph_lane_headers
                .push(super::super::GraphLaneHeader {
                    viewport: Rect::new(0, 0, 30, 30),
                    selected_offset: None,
                    start: Some(start),
                    end: Some(end),
                    center: graph_center,
                    horizontal: true,
                    color: Color::Rgb(137, 180, 250),
                    label: "Agent 2  provider/exact-model-with-a-long-selector".into(),
                    columns: "Agent 2  provider/exact-model-with-a-long-selector".width(),
                    compact_label: "Agent 2".into(),
                    compact_columns: 7,
                });
            let mut palette = Palette::default();
            let mut pixels = vec![0; 300 * 450];
            paint_lane_headers(
                &scene,
                &mut Canvas {
                    pixels: &mut pixels,
                    source_rows: None,
                    width: 300,
                    height: 450,
                    density: 1,
                    metrics,
                    origin: (0, 0),
                    radius: 0,
                    clip: (0, 0, 300, 450),
                },
                &mut fonts,
                &mut tab_raster::TabRaster::default(),
                &mut palette,
                &TERMINAL,
                &mut Vec::new(),
                &mut Vec::new(),
                None,
            );
            let top = (start.max(0.0) * 15.0).round() as usize;
            let bottom = (end * 15.0).round() as usize;
            let fill = palette.index(
                lane_header_background(Color::Rgb(137, 180, 250), false, &TERMINAL),
                false,
            );
            let mut bounds = (30, bottom, 0, top);
            for y in top + 1..bottom - 1 {
                for x in 1..28 {
                    let pixel = pixels[y * 300 + x];
                    if pixel != 0 && pixel != fill {
                        bounds.0 = bounds.0.min(x);
                        bounds.1 = bounds.1.min(y);
                        bounds.2 = bounds.2.max(x + 1);
                        bounds.3 = bounds.3.max(y + 1);
                    }
                }
            }
            assert!(bounds.0 < bounds.2 && bounds.1 < bounds.3);
            assert_eq!(
                *thickness.get_or_insert(bounds.2 - bounds.0),
                bounds.2 - bounds.0
            );
            assert!(
                (bounds.1 + bounds.3).abs_diff(top + bottom) <= 3,
                "caption must stay centered in the visible lane, not at its offscreen task: {bounds:?}"
            );
        }
    }

    #[test]
    fn lane_identity_rotates_bottom_to_top_without_painting_outside_its_band() {
        let mut fonts = Fonts::new();
        if !fonts.available() {
            return;
        }
        let metrics = Metrics {
            width: 10,
            height: 15,
        };
        let mut icons = tab_raster::TabRaster::default();
        let mut palette = Palette::default();
        let mut scratch = Vec::new();
        let mut icon = Vec::new();
        let label: Arc<str> =
            "Owner  provider/exact-model-selector-that-is-wider-than-the-viewport".into();
        let mut outputs = Vec::new();
        for horizontal in [false, true] {
            let mut scene = Scene::default();
            scene
                .graph_lane_headers
                .push(super::super::GraphLaneHeader {
                    viewport: Rect::new(0, 0, 30, 20),
                    selected_offset: None,
                    start: None,
                    end: None,
                    center: if horizontal { 10.0 } else { 15.0 },
                    horizontal,
                    color: Color::Rgb(137, 180, 250),
                    columns: label.width(),
                    label: label.clone(),
                    compact_label: "Owner".into(),
                    compact_columns: 5,
                });
            let mut pixels = vec![0; 300 * 300];
            paint_lane_headers(
                &scene,
                &mut Canvas {
                    pixels: &mut pixels,
                    source_rows: None,
                    width: 300,
                    height: 300,
                    density: 1,
                    metrics,
                    origin: (0, 0),
                    radius: 0,
                    clip: (0, 0, 300, 300),
                },
                &mut fonts,
                &mut icons,
                &mut palette,
                &TERMINAL,
                &mut scratch,
                &mut icon,
                None,
            );
            for y in 0..300 {
                for x in 0..300 {
                    if if horizontal { x >= 30 } else { y >= 30 } {
                        assert_eq!(pixels[y * 300 + x], 0, "identity leaked beyond its band");
                    }
                }
            }
            outputs.push(pixels);
        }
        let fill = palette.index(
            lane_header_background(Color::Rgb(137, 180, 250), false, &TERMINAL),
            false,
        );
        assert!(
            outputs[0][..29 * 300]
                .iter()
                .any(|&pixel| pixel != fill && pixel != 0)
        );
        for y in 0..300 {
            for x in 0..30 {
                assert_eq!(outputs[1][y * 300 + x], outputs[0][x * 300 + 299 - y]);
            }
        }
    }

    #[test]
    fn lane_selection_preserves_the_frame_footprint_and_translates_the_caption() {
        let mut fonts = Fonts::new();
        let has_fonts = fonts.available();
        let mut icons = tab_raster::TabRaster::default();
        let mut palette = Palette::default();
        let mut scratch = Vec::new();
        let mut icon = Vec::new();
        let color = Color::Rgb(137, 180, 250);
        let metrics = Metrics { width: 9, height: 15 };
        let (w, h) = (24 * metrics.width, 16 * metrics.height);
        // Odd cell metrics exercise rounding at all four half-cell frame edges.
        let frame = (5, 8, 212, 233);
        for horizontal in [false, true] {
            let mut scene = Scene::default();
            scene.graph_frame = Some(Rect::new(0, 0, 24, 16));
            scene.graph_lane_headers.push(super::super::GraphLaneHeader {
                viewport: Rect::new(1, 1, 22, 14),
                selected_offset: None,
                start: None,
                end: None,
                center: 12.0,
                horizontal,
                color,
                label: "Owner X".into(),
                columns: 7,
                compact_label: "X".into(),
                compact_columns: 1,
            });
            let mut render = |offset, clip| {
                scene.graph_lane_headers[0].selected_offset = offset;
                let mut output = vec![0; (w * h) as usize];
                paint_lane_headers(
                    &scene,
                    &mut Canvas {
                        pixels: &mut output,
                        source_rows: None,
                        width: w,
                        height: h,
                        density: 1,
                        metrics,
                        origin: (0, 0),
                        radius: 0,
                        clip,
                    },
                    &mut fonts,
                    &mut icons,
                    &mut palette,
                    &TERMINAL,
                    &mut scratch,
                    &mut icon,
                    None,
                );
                output
            };
            let full = (0, 0, w, h);
            let idle = render(None, full);
            let selected = render(Some((0, 0)), full);
            let (dx, dy) = if horizontal { (1, -6) } else { (-6, 1) };
            let moved = render(Some((dx, dy)), full);
            // This crop cuts through the caption. It must not center or fit a
            // different caption to the part that remains on screen.
            let crop = if horizontal { (14, 20, 52, 70) } else { (5, 13, 62, 63) };
            let cropped = render(Some((dx, dy)), crop);
            let idle_fill = palette.index(lane_header_background(color, false, &TERMINAL), false);
            let fill = palette.index(lane_header_background(color, true, &TERMINAL), false);
            let edge = palette.index(rgb(MENU_SELECTED_BORDER, &TERMINAL), false);
            let (l, t, r, b) = if horizontal {
                (frame.0, frame.1, 4 * metrics.width, frame.3)
            } else {
                (frame.0, frame.1, frame.2, 3 * metrics.height)
            };
            let center = if horizontal { (b - t) / 2 } else { 12 * metrics.width - l };
            let label_left = center - 10 * metrics.width / 2;
            let (mut icon_ink, mut text_ink) = (false, false);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) as usize;
                    if (l..r).contains(&x) && (t..b).contains(&y) {
                        assert_ne!(idle[i], 0);
                        assert_ne!(selected[i], 0, "selection left a hole at {x},{y}");
                        if x == l || x == r - 1 || y == t || y == b - 1 {
                            assert_eq!(selected[i], edge, "outline at {x},{y}");
                        } else {
                            let ink = idle[i] != idle_fill;
                            assert_eq!(selected[i] != fill, ink, "caption shifted at {x},{y}");
                            let along = if horizontal { b - 1 - y } else { x - l };
                            icon_ink |= ink && (label_left..label_left + 2 * metrics.width).contains(&along);
                            text_ink |= ink && along >= label_left + 3 * metrics.width;
                        }
                    } else {
                        assert_eq!((idle[i], selected[i]), (0, 0));
                    }
                    let (sx, sy) = (x - dx * metrics.width, y - dy * metrics.height);
                    let expected = if (frame.0..frame.2).contains(&x)
                        && (frame.1..frame.3).contains(&y)
                        && (l..r).contains(&sx)
                        && (t..b).contains(&sy)
                    {
                        selected[(sy * w + sx) as usize]
                    } else {
                        0
                    };
                    assert_eq!(moved[i], expected, "translated pixel at {x},{y}");
                    let in_crop = (crop.0..crop.2).contains(&x) && (crop.1..crop.3).contains(&y);
                    assert_eq!(cropped[i], if in_crop { expected } else { 0 });
                }
            }
            assert!(icon_ink, "the Lucide bot disappeared");
            assert!(!has_fonts || text_ink, "the identity text disappeared");
        }
    }

    #[test]
    fn lane_header_dim_uses_the_modal_palette() {
        let mut scene = Scene::default();
        scene.set_palette(Some(TERMINAL));
        scene
            .graph_lane_headers
            .push(super::super::GraphLaneHeader {
                viewport: Rect::new(0, 0, 10, 3),
                selected_offset: None,
                start: None,
                end: None,
                center: 5.0,
                horizontal: false,
                color: Color::Rgb(137, 180, 250),
                label: "Agent exact/model".into(),
                columns: 17,
                compact_label: "Agent".into(),
                compact_columns: 5,
            });
        scene.dim();
        let mut palette = Palette::default();
        let mut pixels = vec![0; 100 * 45];
        paint_lane_headers(
            &scene,
            &mut Canvas {
                pixels: &mut pixels,
                source_rows: None,
                width: 100,
                height: 45,
                density: 1,
                metrics: Metrics {
                    width: 10,
                    height: 15,
                },
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 100, 45),
            },
            &mut Fonts::new(),
            &mut tab_raster::TabRaster::default(),
            &mut palette,
            &TERMINAL,
            &mut Vec::new(),
            &mut Vec::new(),
            None,
        );
        let expected = palette.index(
            modal_rgb([137, 180, 250], TERMINAL[DEFAULT_BACKGROUND]),
            false,
        );
        assert_eq!(
            pixels[29 * 100 + 50],
            expected,
            "header border must dim behind a modal"
        );
    }

    #[test]
    fn compact_popups_preserve_every_pixel_outside_the_visible_perimeter() {
        use ratatui::{Terminal, backend::TestBackend};
        use crate::tui::view;
        let area = Rect::new(0, 0, 146, 21);
        for kind in 0..3 {
            let mut world = Scene::default();
            world.reset(true);
            world.clip = area;
            world.graph_grid = true;
            world.graph_lanes.push(super::super::GraphLane {
                start: None, end: None, horizontal: false, color: Color::Cyan,
            });
            world.set_graph(Buffer::empty(area), transform_group(&world).0);
            let mut popup = Scene::default();
            popup.reset(true);
            popup.overlay = true;
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            let mut panel = Rect::default();
            terminal.draw(|frame| {
                for cell in &mut frame.buffer_mut().content {
                    cell.set_symbol("X").set_bg(Color::Blue);
                }
                if kind == 0 {
                    panel = view::context_menu(frame, &mut view::Geometry::default(),
                        &mut popup, Rect::new(17, 5, 0, 0), 0, None, 0).0;
                } else {
                    let width = if kind == 1 { 38 } else { 54 };
                    let title = view::CompactTitle::new(
                        if kind == 1 { "Rename Agent" } else { "Delete Workspace?" }, width, true);
                    panel = Rect::new(17, 5, width, title.panel_height(6));
                    view::compact_dialog_header(frame, &mut popup, panel, &title, super::super::IconKind::Edit, 6);
                }
            }).unwrap();
            let inner = view::rounded().inner(panel);
            let mut base = GraphRaster::new();
            let mut covered = GraphRaster::new();
            let mut isolated = GraphRaster::new();
            base.render(&[&world], METRICS, &TERMINAL).unwrap();
            world.tab_exclusion = inner;
            covered.render(&[&world, &popup], METRICS, &TERMINAL).unwrap();
            isolated.render(&[&popup], METRICS, &TERMINAL).unwrap();
            let sample = |r: &GraphRaster, x: i32, y: i32| {
                let px = x - i32::from(r.clip.x) * METRICS.width;
                let py = y - i32::from(r.clip.y) * METRICS.height;
                decoded_ink(r, (py * i32::from(r.clip.width) * METRICS.width + px) as usize)
            };
            let mut exterior = 0;
            let mut opaque_border = 0;
            for y in panel.y..panel.bottom() {
                for x in panel.x..panel.right() {
                    if inner.contains((x, y).into()) { continue; }
                    let cell = &terminal.backend().buffer()[(x, y)];
                    assert_eq!(cell.symbol(), "X");
                    assert_eq!(cell.bg, Color::Blue);
                    for dy in 0..METRICS.height {
                        for dx in 0..METRICS.width {
                            let px = i32::from(x) * METRICS.width + dx;
                            let py = i32::from(y) * METRICS.height + dy;
                            if sample(&isolated, px, py).is_none() {
                                exterior += 1;
                                assert_eq!(sample(&covered, px, py), sample(&base, px, py),
                                    "popup {kind} masks exterior pixel {px},{py}");
                            } else {
                                opaque_border += 1;
                            }
                        }
                    }
                }
            }
            assert!(exterior > 0 && opaque_border > 0);
            assert_eq!(sample(&covered, i32::from(inner.x) * METRICS.width,
                i32::from(inner.bottom() - 1) * METRICS.height), None);
        }
    }

    #[test]
    fn hover_box_keeps_graph_and_native_pixels_outside_all_four_arcs() {
        use crate::tui::usage_display;
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        use herdr_trackr::usage::UsageStatus;
        use ratatui::{Terminal, backend::TestBackend};

        let area = Rect::new(0, 0, 64, 14);
        let mut world = Scene::default();
        world.reset(true);
        world.clip = area;
        world.graph_grid = true;
        world.graph_lanes.push(super::super::GraphLane {
            start: None, end: None, horizontal: false, color: Color::Cyan,
        });
        world.set_graph(Buffer::empty(area), transform_group(&world).0);

        let mut usage = usage_display::State::default();
        let mut status = UsageStatus::default();
        status.policy.enabled = true;
        let anchor = Rect::new(3, 1, usage_display::width(&status, 60), 1);
        let mut header = Scene::default();
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut tip = Rect::default();
        terminal.draw(|frame| {
            for cell in &mut frame.buffer_mut().content {
                cell.set_symbol("X").set_bg(Color::Blue);
            }
            usage.draw(frame, &status, anchor, &mut header, 0);
            usage.mouse(MouseEvent {
                kind: MouseEventKind::Moved, column: anchor.x, row: anchor.y,
                modifiers: KeyModifiers::NONE,
            });
            tip = usage.draw_tooltip(frame, &status, true, 0);
        }).unwrap();
        let text = terminal.backend().buffer();
        assert_eq!(text[(tip.x + 1, tip.y + 1)].symbol(), "P");
        assert_eq!(text[(tip.x + 1, tip.y + 1)].bg, Color::Reset);

        let mut base = GraphRaster::new();
        let mut covered = GraphRaster::new();
        let mut only_tip = GraphRaster::new();
        base.render(&[&world], METRICS, &TERMINAL).unwrap();
        covered.render(&[&world, &usage.scene], METRICS, &TERMINAL).unwrap();
        only_tip.render(&[&usage.scene], METRICS, &TERMINAL).unwrap();
        let pixel = |r: &GraphRaster, x: u16, y: u16, dx: i32, dy: i32| {
            let px = i32::from(x - r.clip.x) * METRICS.width + dx;
            let py = i32::from(y - r.clip.y) * METRICS.height + dy;
            decoded_ink(r, (py * i32::from(r.clip.width) * METRICS.width + px) as usize)
        };
        for (x, right) in [(tip.x, false), (tip.right() - 1, true)] {
            for (y, bottom) in [(tip.y, false), (tip.bottom() - 1, true)] {
                assert_eq!(text[(x, y)].symbol(), "X");
                assert_eq!(text[(x, y)].bg, Color::Blue);
                let sample = |r, dx, dy| pixel(r, x, y,
                    if right { METRICS.width - 1 - dx } else { dx },
                    if bottom { METRICS.height - 1 - dy } else { dy });
                // Includes the rounded notch at the intersection of the two
                // straight border centerlines, not just the far-away corner.
                for (dx, dy) in [(0, 0), (2, 15), (8, 8), (4, 10)] {
                    assert_eq!(sample(&only_tip, dx, dy), None, "native corner at {dx},{dy}");
                    assert!(sample(&base, dx, dy).is_some());
                    assert_eq!(sample(&covered, dx, dy), sample(&base, dx, dy));
                }
                // At (3,15) the outer 4x4 samples graze the 0.65px stroke:
                // partial coverage belongs to the outline, not to the exterior.
                assert_ne!(sample(&only_tip, 3, 15), None);
                assert_ne!(sample(&only_tip, 4, 17), None, "missing stroke");
                let fill = sample(&only_tip, 8, 17).expect("missing border-cell fill");
                assert!(fill.iter().zip(TERMINAL[DEFAULT_BACKGROUND])
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 2));
                assert_eq!(sample(&covered, 8, 17), Some(fill));
            }
        }
        // The text slot punches through even an opaque lane. Only the terminal
        // should supply its background and glyphs.
        assert!(pixel(&base, tip.x + 1, tip.y + 1, 2, 5).is_some());
        assert_eq!(pixel(&covered, tip.x + 1, tip.y + 1, 2, 5), None);
    }

    #[test]
    fn rounded_graph_controls_preserve_the_lane_outside_their_outlines() {
        use ratatui::{Terminal, backend::TestBackend};
        let area = Rect::new(0, 0, 40, 20);
        let mut world = Scene::default();
        world.reset(true);
        world.clip = area;
        world.graph_grid = true;
        world.graph_lanes.push(super::super::GraphLane {
            start: None,
            end: None,
            horizontal: false,
            color: Color::Rgb(137, 180, 250),
        });
        let transform = GraphTransform {
            viewport: area,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        };
        world.set_graph(Buffer::empty(area), transform);
        let mut controls = Scene::default();
        controls.reset(true);
        controls.clip = area;
        controls.overlay = true;
        controls.set_transform(transform);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        let mut geometry = crate::tui::view::Geometry::default();
        let rects = [Rect::new(20, 5, 10, 3), Rect::new(20, 8, 10, 3)];
        terminal
            .draw(|frame| {
                for (index, rect) in rects.into_iter().enumerate() {
                    crate::tui::view::segmented_button(
                        frame,
                        &mut controls,
                        0,
                        &mut geometry,
                        if index == 0 { crate::tui::view::Target::DagZoom }
                        else { crate::tui::view::Target::DagDirection },
                        crate::tui::view::Segment {
                            rect,
                            label: if index == 0 { "88%" } else { "" },
                            icon: (index == 0).then_some(super::super::IconKind::Search),
                            hovered: false,
                            state: crate::tui::menu::ButtonState::Idle,
                            available: true,
                            rounded_left: true,
                            rounded_right: true,
                        },
                    );
                }
            })
            .unwrap();
        let mut raster = GraphRaster::new();
        raster.render(&[&world], METRICS, &TERMINAL).unwrap();
        let before: Vec<_> = raster
            .pixels
            .iter()
            .map(|&index| raster.palette.decoded(index))
            .collect();
        raster
            .render(&[&world, &controls], METRICS, &TERMINAL)
            .unwrap();
        let width = 40 * METRICS.width as usize;
        for rect in rects {
            for y in 0..60 {
                for x in 0..90 {
                    if x < 3 || x >= 87 || y < 8 || y >= 52 {
                        let i =
                            (usize::from(rect.y) * 20 + y) * width + usize::from(rect.x) * 9 + x;
                        assert_ne!(raster.pixels[i], 0, "rectangular control cutout at {x},{y}");
                        assert_eq!(
                            raster.palette.decoded(raster.pixels[i]),
                            before[i],
                            "control backing escaped the rounded outline at {x},{y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn graph_control_label_centering_never_moves_or_masks_the_border() {
        use ratatui::{Terminal, backend::TestBackend};
        use crate::tui::{menu::ButtonState, view::{self, Target}};
        for height in [1, 3] {
            let mut scene = Scene::default();
            scene.reset(true);
            scene.overlay = true;
            scene.clip = Rect::new(0, 0, 146, 21);
            let mut terminal = Terminal::new(TestBackend::new(146, 21)).unwrap();
            terminal.draw(|frame| {
                for cell in &mut frame.buffer_mut().content { cell.set_symbol("X"); }
                for (index, (label, target)) in [
                    ("100%", Target::DagZoom), ("Rotate", Target::DagDirection),
                    ("Clean-up", Target::CleanCompleted),
                ].into_iter().enumerate() {
                    view::segmented_button(frame, &mut scene, 0, &mut view::Geometry::default(), target,
                        view::Segment {
                            rect: Rect::new(100 + index as u16 * 13, 5, 13, height),
                            label, icon: None, hovered: false, state: ButtonState::Idle,
                            available: true, rounded_left: true, rounded_right: true,
                        });
                }
            }).unwrap();
            let mut labeled = GraphRaster::new();
            labeled.render(&[&scene], METRICS, &TERMINAL).unwrap();
            scene.menu_labels.clear();
            let mut outline = GraphRaster::new();
            outline.render(&[&scene], METRICS, &TERMINAL).unwrap();
            for button in &scene.buttons {
                for y in 0..i32::from(button.rect.height) * METRICS.height {
                    for x in 0..i32::from(button.rect.width) * METRICS.width {
                        let in_label = x >= METRICS.width
                            && x < i32::from(button.rect.width - 1) * METRICS.width
                            && if height == 1 { y >= 2 && y < METRICS.height - 2 }
                                else { y >= METRICS.height && y < 2 * METRICS.height };
                        if in_label { continue; }
                        let px = i32::from(button.rect.x) * METRICS.width + x;
                        let py = i32::from(button.rect.y) * METRICS.height + y;
                        let index = (py * 146 * METRICS.width + px) as usize;
                        assert_eq!(decoded_ink(&labeled, index), decoded_ink(&outline, index),
                            "label changed the perimeter at {px},{py}");
                    }
                }
                assert_eq!(terminal.backend().buffer()[(button.rect.x, button.rect.y)].symbol(), "X");
            }
        }
    }

    #[test]
    fn frame_inner_edge_preserves_the_decoded_lane_ink() {
        let metrics = Metrics {
            width: 9,
            height: 20,
        };
        let frame = Rect::new(0, 0, 20, 10);
        let mut palette = Palette::default();
        let lane = palette.index([22, 25, 33], false);
        // A palette index is one-based and stores percentages, not display RGB.
        palette.index([255, 0, 0], false);
        let mut pixels = vec![lane; 180 * 200];
        paint_graph_frame(
            frame,
            &mut Canvas {
                pixels: &mut pixels,
                source_rows: None,
                width: 180,
                height: 200,
                density: 1,
                metrics,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 180, 200),
            },
            &mut palette,
            &Scene::default(),
            &TERMINAL,
        );
        assert_eq!(
            palette.decoded(pixels[80 * 180 + 5]),
            palette.decoded(lane),
            "zero stroke coverage must not darken the lane"
        );
        let border = palette.decoded(pixels[80 * 180 + 4]);
        assert!(
            border[0].abs_diff(83) <= 3
                && border[1].abs_diff(76) <= 3
                && border[2].abs_diff(96) <= 3
        );
    }

    #[test]
    fn rounded_control_borders_keep_their_ink_when_graph_colors_change() {
        let mut raster = GraphRaster::new();
        assert!(raster.available());
        let area = Rect::new(0, 0, 30, 15);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        scene.set_transform(GraphTransform {
            viewport: area,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        });
        scene.buttons.push(super::super::HeaderButton {
            pixel_edges: [0; 4],
            rect: Rect::new(1, 0, 11, 3),
            label: Rect::new(2, 1, 9, 1),
            background: Color::Reset,
            border: Color::Rgb(132, 113, 153),
            rounded_left: true,
            rounded_right: true,
            center_contents: false,
        });
        scene.buttons.push(super::super::HeaderButton {
            pixel_edges: [0; 4],
            rect: Rect::new(15, 0, 11, 3),
            label: Rect::new(16, 1, 9, 1),
            background: Color::Rgb(98, 55, 133),
            border: Color::Magenta,
            rounded_left: true,
            rounded_right: true,
            center_contents: false,
        });
        let mut expected = None;
        for phase in [0_u8, 71, 143, 0] {
            scene.cells.clear();
            for n in 0..256 {
                let n = n as u8;
                scene.cell(
                    i32::from(n % 30),
                    4 + i32::from(n / 30),
                    "─",
                    Color::Rgb(
                        n.wrapping_add(phase),
                        n.wrapping_mul(31),
                        n.wrapping_mul(73),
                    ),
                    false,
                    super::super::Departure::None,
                );
            }
            raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
            let width = usize::from(area.width) * METRICS.width as usize;
            let ink: Vec<_> = (0..60 * width)
                .map(|i| (raster.pixels[i] != 0).then(|| raster.palette.decoded(raster.pixels[i])))
                .collect();
            if let Some(expected) = &expected {
                assert!(
                    &ink == expected,
                    "unrelated graph inks recolored a static control at {:?}",
                    ink.iter().zip(expected).position(|(a, b)| a != b)
                );
            } else {
                expected = Some(ink);
            }
        }
    }

    #[test]
    fn frame_spans_match_per_pixel_distance_on_mixed_backdrops() {
        let stroke = [83, 76, 96];
        for metrics in [METRICS, Metrics { width: 8, height: 17 }] {
            let (w, h) = (metrics.width, metrics.height);
            let frame = Rect::new(0, 0, 12, 8);
            let (width, height) = (12 * w, 8 * h);
            for clip in [(0, 0, width, height), (w - 2, h / 2, width - 3, height - h / 2)] {
                let render = |reference| {
                    let mut palette = Palette::default();
                    for color in &TERMINAL[1..5] {
                        palette.index(*color, false);
                    }
                    let mut pixels: Vec<u16> = (0..width * height)
                        .map(|i| ((i / 7) % 5) as u16)
                        .collect();
                    if reference {
                        let rx = f64::from(width - w) / 2.0;
                        let ry = f64::from(height - h) / 2.0;
                        for y in clip.1..clip.3 {
                            for x in clip.0..clip.2 {
                                if (w..width - w).contains(&x) && (h..height - h).contains(&y) {
                                    continue;
                                }
                                let dx = (f64::from(x) + 0.5 - f64::from(width) / 2.0).abs() - rx + 4.0;
                                let dy = (f64::from(y) + 0.5 - f64::from(height) / 2.0).abs() - ry + 4.0;
                                let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 4.0;
                                let pixel = &mut pixels[(y * width + x) as usize];
                                if distance > 0.5 {
                                    *pixel = 0;
                                } else if distance > -1.0 {
                                    let alpha = 1.0 - distance.abs();
                                    let under = if *pixel == 0 { TERMINAL[DEFAULT_BACKGROUND] } else { palette.decoded(*pixel) };
                                    let color = std::array::from_fn(|i| {
                                        (f64::from(under[i]) * (1.0 - alpha) + f64::from(stroke[i]) * alpha).round() as u8
                                    });
                                    *pixel = palette.index(color, false);
                                }
                            }
                        }
                    } else {
                        let mut canvas = Canvas {
                            pixels: &mut pixels, source_rows: None, width, height, density: 1,
                            metrics, origin: (0, 0), radius: 0, clip,
                        };
                        paint_graph_frame_stroke(frame, &mut canvas, &mut palette, stroke, &TERMINAL);
                    }
                    (pixels, palette.colors, palette.indices)
                };
                assert_eq!(render(false), render(true), "{metrics:?} {clip:?}");
            }
        }
    }

    #[test]
    fn graph_chrome_meets_frame_without_painting_its_exterior() {
        let metrics = Metrics {
            width: 9,
            height: 20,
        };
        let mut raster = GraphRaster::new();
        assert!(
            raster.available(),
            "Graph verification requires system fonts"
        );
        for horizontal in [false, true] {
            for frame in [Rect::new(2, 3, 24, 16), Rect::new(2, 3, 15, 23)] {
                let viewport = frame.inner(ratatui::layout::Margin::new(1, 1));
                for scale in [0.25, 0.625, 1.0, 3.0] {
                    let mut graph = Scene::default();
                    graph.enabled = true;
                    graph.graph_grid = true;
                    graph.graph_frame = Some(frame);
                    graph.clip = Rect::new(0, 0, 30, 30);
                    graph.graph_lanes.push(super::super::GraphLane {
                        start: None,
                        end: None,
                        horizontal,
                        color: Color::Rgb(137, 180, 250),
                    });
                    graph.set_graph(
                        Buffer::empty(graph.clip),
                        GraphTransform {
                            viewport,
                            scale,
                            offset_x: -0.375,
                            offset_y: 0.25,
                        },
                    );
                    let mut labels = Scene::default();
                    labels.enabled = true;
                    labels.overlay = true;
                    labels.clip = frame;
                    labels.graph_frame = Some(frame);
                    labels
                        .graph_lane_headers
                        .push(super::super::GraphLaneHeader {
                            viewport,
                            selected_offset: None,
                            start: None,
                            end: None,
                            center: if horizontal {
                                f64::from(viewport.y + viewport.height / 2)
                            } else {
                                f64::from(viewport.x + viewport.width / 2)
                            },
                            horizontal,
                            color: Color::Rgb(137, 180, 250),
                            label: "Owner".into(),
                            columns: 5,
                            compact_label: "Owner".into(),
                            compact_columns: 5,
                        });
                    raster
                        .render(&[&graph, &labels], metrics, &TERMINAL)
                        .unwrap();
                    let width = usize::from(frame.width) * metrics.width as usize;
                    let height = usize::from(frame.height) * metrics.height as usize;
                    let pixel = |x: usize, y: usize| raster.pixels[y * width + x];
                    // These are precisely the former half-cell gaps between
                    // Block::inner and the border-cell centers, on all sides.
                    for x in 7..width - 7 {
                        assert_ne!(pixel(x, 12), 0, "top chrome gap");
                        assert_ne!(pixel(x, height - 12), 0, "bottom chrome gap");
                    }
                    for y in 14..height - 14 {
                        assert_ne!(pixel(6, y), 0, "left chrome gap");
                        assert_ne!(pixel(width - 7, y), 0, "right chrome gap");
                    }
                    assert!((0..width).all(|x| pixel(x, 0) == 0 && pixel(x, height - 1) == 0));
                    assert!((0..height).all(|y| pixel(0, y) == 0 && pixel(width - 1, y) == 0));
                    let once = raster.pixels.clone();
                    raster
                        .render(&[&graph, &labels], metrics, &TERMINAL)
                        .unwrap();
                    assert_eq!(raster.pixels, once, "cached frame must retain the chrome");
                }
            }
        }
    }

    #[test]
    fn graph_portal_ink_straddles_divider_and_meets_shaft_on_both_axes() {
        let metrics = Metrics { width: 9, height: 20 };
        let area = Rect::new(0, 0, 24, 12);
        let mut raster = GraphRaster::new();
        for horizontal in [false, true] {
            let mut scene = Scene::default();
            scene.reset(true);
            scene.clip = area;
            scene.graph_grid = true;
            scene.graph_lanes.push(super::super::GraphLane {
                start: Some(6), end: None, horizontal, color: Color::Blue,
            });
            for n in 1..6 {
                let (x, y, symbol) = if horizontal { (6, n, "│") } else { (n, 6, "─") };
                scene.cell(x, y, symbol, Color::White, false, Departure::None);
            }
            scene.cell(6, 6, "⬮", Color::Rgb(255, 0, 0), false, Departure::None);
            scene.set_graph(Buffer::empty(area), GraphTransform {
                viewport: area, scale: 1.0, offset_x: 0.0, offset_y: 0.0,
            });
            raster.render(&[&scene], metrics, &TERMINAL).unwrap();
            let sample = |delta: i32, along: i32| {
                let (x, y) = if horizontal { (58 + along, 120 + delta) } else { (54 + delta, 129 + along) };
                decoded_ink(&raster, (y * 216 + x) as usize).unwrap_or_default()
            };
            for d in -6..=6 { assert_eq!(sample(d, 0), [255, 0, 0]); }
            for d in -18..=18 { assert_eq!(sample(0, d), [255, 0, 0]); }
            assert_ne!(sample(0, 20), [255, 0, 0]);
            for d in -16..-7 {
                assert!(sample(d, 0).iter().all(|c| *c > 50), "shaft gap at {d}, horizontal={horizontal}");
            }
            // At integer zoom the projection adds no filtering of its own.
            // Intermediate inks on a curved quadrant must come from coverage
            // at the current density, not from enlarging a binary silhouette.
            for scale in [1, 2, 3] {
                let scale_f = f64::from(scale);
                scene.set_graph(Buffer::empty(area), GraphTransform {
                    viewport: area, scale: scale_f,
                    offset_x: 6.0 * (1.0 - scale_f), offset_y: 6.0 * (1.0 - scale_f),
                });
                raster.render(&[&scene], metrics, &TERMINAL).unwrap();
                let cx = 54 + if horizontal { 4 * scale } else { 0 };
                let cy = 120 + if horizontal { 0 } else { 9 * scale };
                let mut shades = std::collections::BTreeSet::new();
                for along in 4 * scale..18 * scale {
                    for across in 2 * scale..=7 * scale {
                        let (x, y) = if horizontal {
                            (cx + along, cy + across)
                        } else {
                            (cx + across, cy + along)
                        };
                        let [r, g, b] = decoded_ink(&raster, (y * 216 + x) as usize).unwrap_or_default();
                        if r > 60 && r < 245 && g < 60 && b < 60 { shades.insert(r); }
                    }
                }
                assert!(shades.len() >= 3, "binary portal rim at {scale}x, horizontal={horizontal}: {shades:?}");
            }
        }
    }

    #[test]
    fn agent_lane_strips_cover_resized_viewports_after_zoom_and_pan() {
        for horizontal in [false, true] {
            for (width, height) in [(19, 11), (7, 23)] {
                for scale in [0.25, 1.0, 2.5] {
                    for offset in [-100.5, -2.25, 0.0, 100.5] {
                        let mut scene = Scene::default();
                        scene.graph_lanes = vec![
                            super::super::GraphLane {
                                start: None,
                                end: Some(7),
                                horizontal,
                                color: Color::Rgb(137, 180, 250),
                            },
                            super::super::GraphLane {
                                start: Some(7),
                                end: None,
                                horizontal,
                                color: Color::Rgb(166, 227, 161),
                            },
                        ];
                        let transform = GraphTransform {
                            viewport: Rect::new(3, 2, width as u16, height as u16),
                            scale,
                            offset_x: offset,
                            offset_y: offset,
                        };
                        let mut pixels = vec![0; width * height];
                        let mut palette = Palette::default();
                        let tint = |rgb: [u8; 3]| {
                            std::array::from_fn(|i| {
                                ((u16::from(TERMINAL[DEFAULT_BACKGROUND][i]) * 15
                                    + u16::from(rgb[i]))
                                    / 16) as u8
                            })
                        };
                        let first = palette.index(tint([137, 180, 250]), false);
                        let last = palette.index(tint([166, 227, 161]), false);
                        let border = palette.index([83, 67, 100], false);
                        paint_graph_lanes(
                            &mut Canvas {
                                pixels: &mut pixels,
                                source_rows: None,
                                width: width as i32,
                                height: height as i32,
                                density: 1,
                                metrics: Metrics {
                                    width: 1,
                                    height: 1,
                                },
                                origin: (3, 2),
                                radius: 0,
                                clip: (0, 0, width as i32, height as i32),
                            },
                            transform,
                            &scene,
                            &mut palette,
                            &TERMINAL,
                        );
                        let boundary = (offset + 7.0 * scale).round() as i32;
                        for y in 0..height {
                            for x in 0..width {
                                let coordinate = if horizontal { y } else { x } as i32;
                                let expected = if coordinate < boundary {
                                    first
                                } else if coordinate == boundary {
                                    border
                                } else {
                                    last
                                };
                                assert_eq!(
                                    pixels[y * width + x],
                                    expected,
                                    "gap or double boundary at {x},{y}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn source_row_spans_clear_unsampled_ink_and_metadata_rejection() {
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.set(self.0));
            }
        }
        let source = Rect::new(3, 4, 67, 7);
        let viewport = Rect::new(0, 0, 13, 5);
        let metrics = Metrics {
            width: 1,
            height: 1,
        };
        let seed = || {
            let mut palette = Palette::default();
            palette.mixed([80, 10, 20], [0; 3]);
            palette.mixed([10, 90, 20], [0, 10, 0]);
            palette.mixed([20, 30, 90], [5, 0, 10]);
            palette
        };
        for (budget, empty, density) in [
            (SOURCE_ROW_BYTES, false, 1),
            (SOURCE_ROW_BYTES, true, 1),
            (0, false, 1),
            (SOURCE_ROW_BYTES, false, 2),
            (SOURCE_ROW_BYTES, false, 3),
        ] {
            let _restore =
                Restore(SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.replace(Some(budget))));
            let mut pixels = vec![0; (67 * 7 * density * density) as usize];
            let mut storage = Vec::new();
            let mut rows = prepare_source_rows((7 * density) as usize, &mut storage);
            {
                let mut canvas = Canvas {
                    pixels: &mut pixels,
                    source_rows: rows.as_deref_mut(),
                    width: 67,
                    height: 7,
                    density,
                    metrics,
                    origin: (3, 4),
                    radius: 0,
                    clip: (0, 0, 67, 7),
                };
                // A zero overwrite leaves conservative bounds even when the
                // whole source is transparent; filtering must not allocate ink.
                canvas.span(-density, 4 * density, density, 3);
                canvas.span(-density, 4 * density, density, 0);
                if !empty {
                    canvas.pixel(0, 0, 2);
                    canvas.pixel(20 * density, 3 * density, 3);
                    canvas.point(66, 6, 2);
                    canvas.radius = 1;
                    canvas.point(10, 3, 2);
                }
                canvas.clip = (1, 1, 66, 6);
                let before_rejected_writes = canvas.pixels.to_vec();
                canvas.pixel(-1, -1, 3);
                canvas.point(0, 0, 3);
                canvas.span(-density, 70 * density, -1, 3);
                canvas.span(-density, 70 * density, 6 * density, 3);
                assert_eq!(canvas.pixels, before_rejected_writes);
            }
            let rows = rows.as_deref();
            let transform = GraphTransform {
                viewport,
                scale: 0.25,
                offset_x: -0.375,
                offset_y: 0.2,
            };
            let crop = Rect::new(2, 1, 5, 3);
            let mut actual = vec![1; 13 * 5];
            let mut expected = actual.clone();
            let mut palette = seed();
            let mut reference_palette = seed();
            project(
                &pixels,
                source,
                &mut actual,
                viewport,
                crop,
                transform,
                metrics,
                density,
                &mut palette,
                [11, 17, 23],
                rows,
            );
            project_unhoisted_reference(
                &pixels,
                source,
                &mut expected,
                viewport,
                crop,
                transform,
                metrics,
                density,
                &mut reference_palette,
                [11, 17, 23],
            );
            assert_eq!(actual, expected);
            assert_eq!(palette.colors, reference_palette.colors);
            assert_eq!(palette.glow, reference_palette.glow);
            clear_composed_source(&mut pixels, (67 * density) as usize, rows);
            // Make all former margins visible in the next composition.
            let next = Rect::new(0, 0, 80, 20);
            let mut next_frame = vec![1; 80 * 20];
            project(
                &pixels,
                source,
                &mut next_frame,
                next,
                next,
                GraphTransform {
                    viewport: next,
                    scale: 1.0,
                    offset_x: 0.0,
                    offset_y: 0.0,
                },
                metrics,
                density,
                &mut palette,
                [11, 17, 23],
                rows,
            );
            assert_eq!(next_frame, vec![1; 80 * 20]);
        }
    }

    #[test]
    fn cleared_canonical_storage_preserves_output_after_shrink_and_growth() {
        struct Restore(Option<usize>, Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SOURCE_ROWS_MIN_PIXELS_LIMIT.with(|limit| limit.set(self.0));
                SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.set(self.1));
            }
        }
        let _restore = Restore(
            SOURCE_ROWS_MIN_PIXELS_LIMIT.with(|limit| limit.replace(Some(0))),
            SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.replace(Some(SOURCE_ROW_BYTES))),
        );
        let mut reused = GraphRaster::new();
        if !reused.available() {
            return;
        }
        let viewport = Rect::new(0, 0, 16, 10);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 80, 50));
        buffer[(1, 1)].set_symbol("A").set_fg(Color::White);
        buffer[(60, 30)].set_bg(Color::Magenta);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = viewport;
        scene.set_graph(
            buffer,
            GraphTransform {
                viewport,
                scale: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
            },
        );
        for scale in [0.25, 1.0, 0.625, 1.125, 0.25] {
            scene.set_transform(GraphTransform {
                viewport,
                scale,
                offset_x: 0.0,
                offset_y: 0.0,
            });
            let mut actual = Vec::new();
            reused
                .paint(&mut actual, &[&scene], METRICS, &TERMINAL)
                .unwrap();
            let mut expected = Vec::new();
            let _fallback = Restore(
                SOURCE_ROWS_MIN_PIXELS_LIMIT.with(|limit| limit.get()),
                SOURCE_ROW_BYTES_LIMIT.with(|limit| limit.replace(Some(0))),
            );
            GraphRaster::new()
                .paint(&mut expected, &[&scene], METRICS, &TERMINAL)
                .unwrap();
            assert_eq!(actual, expected, "scale={scale}");
        }
    }

    #[test]
    fn blank_runs_keep_bidi_padding_decorations_and_palette_order() {
        fn canvas(pixels: &mut [u16]) -> Canvas<'_> {
            Canvas {
                source_rows: None,
                pixels,
                width: 24 * METRICS.width,
                height: 3 * METRICS.height,
                density: 1,
                metrics: METRICS,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 24 * METRICS.width, 3 * METRICS.height),
            }
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, 24, 3));
        buffer.set_style(
            buffer.area,
            CellStyle::default()
                .fg(Color::Rgb(200, 180, 160))
                .bg(Color::Rgb(20, 30, 40)),
        );
        buffer.set_string(0, 0, "   AV אב", CellStyle::default());
        buffer.set_style(
            Rect::new(0, 1, 24, 1),
            CellStyle::default()
                .fg(Color::Rgb(120, 200, 50))
                .add_modifier(Modifier::UNDERLINED),
        );
        buffer.set_style(
            Rect::new(0, 2, 24, 1),
            CellStyle::default()
                .fg(Color::Rgb(100, 50, 220))
                .add_modifier(Modifier::CROSSED_OUT),
        );
        let mut fonts = Fonts::new();
        let mut expected = vec![0; 24 * 3 * 9 * 20];
        let mut expected_palette = Palette::default();
        fonts.draw_run(
            RunKey {
                text: RunText::Owned(format!("{:<24}", "   AV אב")),
                metrics: METRICS,
                bold: false,
                italic: false,
            },
            &mut canvas(&mut expected),
            (0, 0),
            [200, 180, 160],
            [20, 30, 40],
            false,
            TERMINAL[DEFAULT_BACKGROUND],
            &mut expected_palette,
        );
        expected_palette.index([200, 180, 160], false);
        let underline = expected_palette.index([120, 200, 50], false);
        canvas(&mut expected).horizontal(0, 24 * METRICS.width - 1, 38, underline);
        let strike = expected_palette.index([100, 50, 220], false);
        canvas(&mut expected).horizontal(0, 24 * METRICS.width - 1, 50, strike);
        let mut actual = vec![0; expected.len()];
        let mut actual_palette = Palette::default();
        paint_text(
            &buffer,
            &mut canvas(&mut actual),
            &mut fonts,
            &mut tab_raster::TabRaster::default(),
            &mut actual_palette,
            &TERMINAL,
            None,
            None,
        );
        let mut expected_definitions = Vec::new();
        let mut actual_definitions = Vec::new();
        expected_palette
            .write_definitions(&mut expected_definitions, 18)
            .unwrap();
        actual_palette
            .write_definitions(&mut actual_definitions, 18)
            .unwrap();
        assert_eq!(actual_definitions, expected_definitions);
        assert_eq!(actual, expected);
        // Changing the source rectangle's origin must not change shaped text,
        // blank decorations, or palette order, including near terminal limits.
        for origin in [(17_u16, 29_u16), (u16::MAX - 24, u16::MAX - 3)] {
            let mut translated = buffer.clone();
            translated.area.x = origin.0;
            translated.area.y = origin.1;
            let mut pixels = vec![0; expected.len()];
            let mut target = canvas(&mut pixels);
            target.origin = (i32::from(origin.0), i32::from(origin.1));
            let mut palette = Palette::default();
            paint_text(
                &translated,
                &mut target,
                &mut fonts,
                &mut tab_raster::TabRaster::default(),
                &mut palette,
                &TERMINAL,
                None,
                None,
            );
            let mut definitions = Vec::new();
            palette.write_definitions(&mut definitions, 18).unwrap();
            assert_eq!(definitions, expected_definitions, "origin={origin:?}");
            assert_eq!(pixels, expected, "origin={origin:?}");
        }
    }

    // Independent coverage oracle: evaluate all 16 taps, without center-distance
    // shortcuts. Keep palette allocation/composition order part of the contract.
    fn reference_graph_shape(
        canvas: &mut Canvas<'_>,
        palette: &mut Palette,
        terminal: &TerminalPalette,
        bounds: (f64, f64, f64, f64),
        fill: [u8; 3],
        distance: impl Fn(f64, f64) -> f64,
    ) {
        let density = f64::from(canvas.density);
        let (left, top, right, bottom) = bounds;
        let x0 = ((left - 1.0).max(f64::from(canvas.clip.0.max(0))) * density).floor() as i32;
        let x1 =
            ((right + 1.0).min(f64::from(canvas.clip.2.min(canvas.width))) * density).ceil() as i32;
        let y0 = ((top - 1.0).max(f64::from(canvas.clip.1.max(0))) * density).floor() as i32;
        let y1 = ((bottom + 1.0).min(f64::from(canvas.clip.3.min(canvas.height))) * density).ceil()
            as i32;
        palette.index(fill, false);
        for y in y0..y1 {
            for x in x0..x1 {
                let mut inside = 0_u32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        if distance(
                            (f64::from(x) + (f64::from(sx) + 0.5) / 4.0) / density,
                            (f64::from(y) + (f64::from(sy) + 0.5) / 4.0) / density,
                        ) <= 0.0
                        {
                            inside += 1;
                        }
                    }
                }
                if inside == 0 {
                    continue;
                }
                let index = (y * canvas.width * canvas.density + x) as usize;
                let under = if canvas.pixels[index] == 0 {
                    terminal[DEFAULT_BACKGROUND]
                } else {
                    palette.decoded(canvas.pixels[index])
                };
                let color = std::array::from_fn(|i| {
                    ((u32::from(under[i]) * (16 - inside) + u32::from(fill[i]) * inside + 8) / 16)
                        as u8
                });
                canvas.pixel(x, y, palette.index(color, false));
            }
        }
    }

    #[test]
    fn distance_row_runs_preserve_reversals_and_threshold_coverage() {
        for density in 1..=3 {
            for shift in [0.0, 0.125, 0.499999999, 0.5, 0.500000001, 0.875] {
                for saturated in [false, true] {
                    let render = |reference| {
                        let mut palette = Palette::default();
                        let colors = if saturated { 256 } else { 4 };
                        for i in 0..colors {
                            palette.mixed(
                                [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                                [0, (i % 7) as u8, 0],
                            );
                        }
                        let mut pixels: Vec<_> = (0..193 * 8 * density * density)
                            .map(|index| (index % (colors + 1)) as u16)
                            .collect();
                        let mut canvas = Canvas {
                            pixels: &mut pixels,
                            source_rows: None,
                            width: 193,
                            height: 8,
                            density,
                            metrics: METRICS,
                            origin: (0, 0),
                            radius: 0,
                            clip: (1, 1, 192, 7),
                        };
                        // A continuous 1-Lipschitz triangular wave reverses
                        // inside opaque/empty runs; phases straddle integer
                        // step thresholds rather than assuming monotonicity.
                        let distance =
                            |x: f64, _: f64| ((x - shift).rem_euclid(31.5) - 15.75).abs() - 8.125;
                        if reference {
                            reference_graph_shape(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                (0.0, 0.0, 193.0, 8.0),
                                [177, 70, 201],
                                distance,
                            );
                        } else {
                            paint_graph_shape(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                (0.0, 0.0, 193.0, 8.0),
                                [177, 70, 201],
                                distance,
                            );
                        }
                        (pixels, palette.colors, palette.glow, palette.definitions)
                    };
                    assert_eq!(
                        render(false),
                        render(true),
                        "density={density}, shift={shift}, saturated={saturated}"
                    );
                }
            }
        }
    }

    #[test]
    fn rounded_cards_preserve_exact_coverage_at_edges_corners_and_clips() {
        use super::super::GraphBounds;
        for metrics in [
            METRICS,
            Metrics {
                width: 8,
                height: 17,
            },
        ] {
            for density in 1..=3 {
                for origin in [(0, 0), (4, 2), (-2, -1)] {
                    let mut scene = Scene::default();
                    scene.graph_boxes = vec![
                        GraphBox {
                            bounds: GraphBounds {
                                x: 1,
                                y: 1,
                                width: 12,
                                height: 5,
                            },
                            background: Color::Rgb(20, 18, 27),
                            behind_edges: false,
                        },
                        GraphBox {
                            bounds: GraphBounds {
                                x: 8,
                                y: 4,
                                width: 3,
                                height: 2,
                            },
                            background: Color::Rgb(79, 52, 103),
                            behind_edges: false,
                        },
                    ];
                    let width = 16 * metrics.width;
                    let height = 8 * metrics.height;
                    let render = |reference| {
                        let mut palette = Palette::default();
                        let backing = palette.index([36, 72, 108], false);
                        let mut pixels =
                            vec![backing; (width * height * density * density) as usize];
                        let mut canvas = Canvas {
                            source_rows: None,
                            pixels: &mut pixels,
                            width,
                            height,
                            density,
                            metrics,
                            origin,
                            radius: 0,
                            clip: (3, 5, width - 7, height - 3),
                        };
                        if reference {
                            for card in &scene.graph_boxes {
                                let (left, top, right, bottom) =
                                    card.bounds.pixels(metrics, origin);
                                let radius = card.bounds.rounded_radius(metrics);
                                reference_graph_shape(
                                    &mut canvas,
                                    &mut palette,
                                    &TERMINAL,
                                    (left, top, right, bottom),
                                    graph_background(card.background, &TERMINAL),
                                    |x, y| {
                                        let dx = (x - (left + right) * 0.5).abs()
                                            - (right - left) * 0.5
                                            + radius;
                                        let dy = (y - (top + bottom) * 0.5).abs()
                                            - (bottom - top) * 0.5
                                            + radius;
                                        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)
                                            - radius
                                    },
                                );
                            }
                        } else {
                            paint_graph_boxes(&scene, &mut canvas, &mut palette, &TERMINAL, false);
                        }
                        (pixels, palette.colors, palette.glow)
                    };
                    assert_eq!(
                        render(false),
                        render(true),
                        "{metrics:?} {density} {origin:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn connector_strokes_preserve_exact_caps_crossings_and_fractional_coverage() {
        let mut masks = SegmentMasks::default();
        let segments: [((f64, f64), (f64, f64)); 8] = [
            ((1.5, 12.5), (60.5, 12.5)),
            ((28.5, 0.5), (28.5, 55.5)),
            ((55.0625, 20.875), (6.3125, 20.875)),
            ((38.375, 51.0625), (38.375, 3.1875)),
            ((15.0, 29.0), (15.0, 29.0)),
            ((42.5, 35.125), (42.625, 35.125)),
            ((5.25, 45.875), (56.3125, 4.125)),
            ((49.3, 53.7), (21.1, 23.9)),
        ];
        for density in 1..=3 {
            for offset in [0.0, 0.125, -0.375] {
                let mut render = |reference, cached: bool| {
                    let mut palette = Palette::default();
                    let backing = palette.index([36, 72, 108], false);
                    let mut pixels = vec![backing; (64 * 60 * density * density) as usize];
                    let mut canvas = Canvas {
                        source_rows: None,
                        pixels: &mut pixels,
                        width: 64,
                        height: 60,
                        density,
                        metrics: METRICS,
                        origin: (0, 0),
                        radius: 0,
                        clip: (3, 2, 62, 58),
                    };
                    for (index, (a, b)) in segments.into_iter().enumerate() {
                        let a = (a.0 + offset, a.1 + offset);
                        let b = (b.0 + offset, b.1 + offset);
                        let ink = palette.index(TERMINAL[index + 1], false);
                        if reference {
                            let dx = b.0 - a.0;
                            let dy = b.1 - a.1;
                            let length = dx * dx + dy * dy;
                            let color = palette.decoded(ink);
                            reference_graph_shape(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
                                color,
                                |x, y| {
                                    let px = x - a.0;
                                    let py = y - a.1;
                                    let t = if length == 0.0 {
                                        0.0
                                    } else {
                                        ((px * dx + py * dy) / length).clamp(0.0, 1.0)
                                    };
                                    (px - t * dx).hypot(py - t * dy) - 0.9
                                },
                            );
                        } else {
                            graph_segment(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                a,
                                b,
                                ink,
                                cached.then_some(&mut masks),
                            );
                        }
                    }
                    (pixels, palette.colors, palette.glow)
                };
                let expected = render(true, false);
                assert_eq!(
                    render(false, false),
                    expected,
                    "scalar density={density} offset={offset}"
                );
                assert_eq!(
                    render(false, true),
                    expected,
                    "cold density={density} offset={offset}"
                );
                assert_eq!(
                    render(false, true),
                    expected,
                    "warm density={density} offset={offset}"
                );
            }
        }
    }

    #[test]
    fn segment_masks_preserve_samples_across_integer_translation() {
        let mut masks = SegmentMasks::default();
        for density in [1, 2, 3] {
            for (vertical, phase_x, phase_y) in [
                (false, 0.0, 0.0),
                (false, 0.5, 0.0),
                (false, 0.0, 0.5),
                (false, 0.5, 0.5),
                (true, 0.0, 0.0),
                (true, 0.5, 0.0),
                (true, 0.0, 0.5),
                (true, 0.5, 0.5),
            ] {
                for reverse in [false, true] {
                    for shift in [
                        (0.0, 0.0),
                        (13.0, -7.0),
                        (-29.0, 31.0),
                        (MAX_SOURCE_PIXELS as f64 - 64.0, -1_048_576.0),
                        (
                            -(MAX_SOURCE_PIXELS as f64) + 64.0,
                            MAX_SOURCE_PIXELS as f64 - 64.0,
                        ),
                        (
                            (MAX_SOURCE_PIXELS as f64
                                - 2.0
                                - phase_x
                                - if vertical { 0.0 } else { 9.5 })
                            .floor(),
                            (MAX_SOURCE_PIXELS as f64
                                - 3.0
                                - phase_y
                                - if vertical { 10.5 } else { 0.0 })
                            .floor(),
                        ),
                        (
                            (-(MAX_SOURCE_PIXELS as f64) - 2.0 - phase_x).ceil(),
                            (-(MAX_SOURCE_PIXELS as f64) - 3.0 - phase_y).ceil(),
                        ),
                    ] {
                        let mut a = (2.0 + phase_x + shift.0, 3.0 + phase_y + shift.1);
                        let mut b = if vertical {
                            (a.0, a.1 + 10.5)
                        } else {
                            (a.0 + 9.5, a.1)
                        };
                        if reverse {
                            std::mem::swap(&mut a, &mut b);
                        }
                        let (start, end) = if vertical {
                            (a.1.min(b.1), a.1.max(b.1))
                        } else {
                            (a.0.min(b.0), a.0.max(b.0))
                        };
                        let distance = |x: f64, y: f64| {
                            let (along, side) = if vertical { (y, x - a.0) } else { (x, y - a.1) };
                            if along < start {
                                (start - along).hypot(side) - 0.9
                            } else if along > end {
                                (along - end).hypot(side) - 0.9
                            } else {
                                side.abs() - 0.9
                            }
                        };
                        let d = f64::from(density);
                        let coverage = masks.get(density, a, b, &distance).unwrap();
                        for y in ((a.1.min(b.1) - 1.0) * d).floor() as i32
                            ..((a.1.max(b.1) + 1.0) * d).ceil() as i32
                        {
                            for x in ((a.0.min(b.0) - 1.0) * d).floor() as i32
                                ..((a.0.max(b.0) + 1.0) * d).ceil() as i32
                            {
                                assert_eq!(
                                    coverage.at(x, y),
                                    shape_coverage(&distance, x, y, d),
                                    "density={density} vertical={vertical} phase=({phase_x},{phase_y}) reverse={reverse} shift={shift:?} point=({x},{y})",
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn segment_masks_preserve_composition_through_eviction_and_scalar_fallback() {
        let mut masks = SegmentMasks::default();
        for frame in 0..54 {
            let density = 1 + frame % 3;
            let render = |cache: Option<&mut SegmentMasks>| {
                let mut cache = cache;
                let mut palette = Palette::default();
                if frame % 2 == 0 {
                    for i in 0..256 {
                        palette.mixed(
                            [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                            [0; 3],
                        );
                    }
                }
                let backing = palette.index([36, 72, 108], false);
                let mut pixels: Vec<_> = (0..64 * 60 * density * density)
                    .map(|index| if index % 3 == 0 { 0 } else { backing })
                    .collect();
                let mut canvas = Canvas {
                    source_rows: None,
                    pixels: &mut pixels,
                    width: 64,
                    height: 60,
                    density,
                    metrics: METRICS,
                    origin: (0, 0),
                    radius: 0,
                    clip: if frame % 2 == 0 {
                        (0, 0, 64, 60)
                    } else {
                        (3, 2, 58, 53)
                    },
                };
                let shift = f64::from(frame % 5);
                // Finish with large admitted masks so the byte budget, not
                // only the entry-count limit, must evict earlier coverage.
                let length = if frame < 48 {
                    5.0 + f64::from(frame % 17)
                } else {
                    2_000.0 + f64::from(frame)
                };
                let a = (2.5 + shift, 9.5 + shift);
                let b = (a.0 + length, a.1);
                for (index, (a, b)) in [
                    (a, b),
                    ((a.0 + 1.0, a.1 + 1.0), (b.0 + 1.0, b.1 + 1.0)),
                    (b, a),
                    ((24.5, 3.5), (24.5, 3.5 + length)),
                    ((0.125, 30.125), (55.125, 30.125)),
                    ((-100_000.0, 40.5), (100_000.0, 40.5)),
                    ((5.25, 45.875), (56.3125, 4.125)),
                ]
                .into_iter()
                .enumerate()
                {
                    let ink = palette.index(TERMINAL[1 + (index + frame as usize) % 7], false);
                    graph_segment(
                        &mut canvas,
                        &mut palette,
                        &TERMINAL,
                        a,
                        b,
                        ink,
                        cache.as_deref_mut(),
                    );
                }
                let mut definitions = Vec::new();
                palette.write_definitions(&mut definitions, 18).unwrap();
                (pixels, definitions)
            };
            let expected = render(None);
            assert_eq!(render(Some(&mut masks)), expected, "frame={frame}");
            assert!(masks.entries.len() <= SEGMENT_MASK_ENTRIES);
            assert!(masks.bytes <= SEGMENT_MASK_BYTES);
        }
    }

    #[test]
    fn arrowheads_preserve_exact_coverage_across_density_direction_and_clipping() {
        let heads: [((f64, f64), (f64, f64), f64); 4] = [
            ((12.5, 12.5), (1.0, 0.0), 5.0),
            ((40.25, 20.75), (-1.0, 0.0), 8.0),
            ((27.375, 45.125), (0.0, 1.0), 11.0),
            ((52.875, 3.5), (0.0, -1.0), 7.0),
        ];
        for density in 1..=3 {
            for offset in [0.0, 0.125, -0.375] {
                let render = |reference| {
                    let mut palette = Palette::default();
                    let backing = palette.index([36, 72, 108], false);
                    let mut pixels: Vec<_> = (0..64 * 60 * density * density)
                        .map(|index| if index % 3 == 0 { backing } else { 0 })
                        .collect();
                    let mut canvas = Canvas {
                        source_rows: None,
                        pixels: &mut pixels,
                        width: 64,
                        height: 60,
                        density,
                        metrics: METRICS,
                        origin: (0, 0),
                        radius: 0,
                        clip: (3, 2, 62, 58),
                    };
                    for (index, (tip, direction, length)) in heads.into_iter().enumerate() {
                        let tip = (tip.0 + offset, tip.1 + offset);
                        let half = length * 0.45;
                        let base = (tip.0 - direction.0 * length, tip.1 - direction.1 * length);
                        let a = (base.0 - direction.1 * half, base.1 + direction.0 * half);
                        let b = (base.0 + direction.1 * half, base.1 - direction.0 * half);
                        let bounds = (
                            tip.0.min(a.0).min(b.0),
                            tip.1.min(a.1).min(b.1),
                            tip.0.max(a.0).max(b.0),
                            tip.1.max(a.1).max(b.1),
                        );
                        let distance = |px: f64, py: f64| {
                            let back = (tip.0 - px) * direction.0 + (tip.1 - py) * direction.1;
                            let side =
                                ((px - tip.0) * direction.1 - (py - tip.1) * direction.0).abs();
                            (-back).max(back - length).max(side - back * half / length)
                        };
                        if reference {
                            reference_graph_shape(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                bounds,
                                TERMINAL[index + 1],
                                distance,
                            );
                        } else {
                            paint_graph_shape(
                                &mut canvas,
                                &mut palette,
                                &TERMINAL,
                                bounds,
                                TERMINAL[index + 1],
                                distance,
                            );
                        }
                    }
                    (pixels, palette.colors, palette.glow)
                };
                assert_eq!(
                    render(false),
                    render(true),
                    "density={density} offset={offset}"
                );
            }
        }
    }

    #[test]
    fn exact_fill_coverage_preserves_low_rgb_and_transparent_pixels() {
        let render = |reference| {
            let mut palette = Palette::default();
            let fill = [3, 6, 9];
            let ink = palette.index(fill, false);
            let mut pixels = vec![ink, 0, 0, ink];
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut pixels,
                width: 2,
                height: 2,
                density: 1,
                metrics: METRICS,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 2, 2),
            };
            let distance = |x: f64, y: f64| (x + y) * 0.5 - 0.75;
            if reference {
                reference_graph_shape(
                    &mut canvas,
                    &mut palette,
                    &TERMINAL,
                    (0.0, 0.0, 2.0, 2.0),
                    fill,
                    distance,
                );
            } else {
                paint_graph_shape(
                    &mut canvas,
                    &mut palette,
                    &TERMINAL,
                    (0.0, 0.0, 2.0, 2.0),
                    fill,
                    distance,
                );
            }
            let first = palette.decoded(pixels[0]);
            (
                pixels,
                palette.colors,
                palette.glow,
                palette.definitions,
                first,
            )
        };
        let actual = render(false);
        assert_eq!(actual, render(true));
        assert_eq!(actual.4, [2, 5, 10]);
    }

    #[test]
    fn aliased_fill_still_blends_over_its_own_raw_index() {
        let render = |reference| {
            let mut palette = Palette::default();
            palette.mixed([2, 2, 9], [0; 3]);
            palette.mixed([3, 3, 10], [0; 3]);
            for i in 0..254 {
                palette.mixed(
                    [90 + (i % 11) as u8, (i / 11) as u8, ((i * 13) % 101) as u8],
                    [0; 3],
                );
            }
            let fill = [25, 2, 9];
            let mut pixels = vec![palette.index(fill, false)];
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut pixels,
                width: 1,
                height: 1,
                density: 1,
                metrics: METRICS,
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 1, 1),
            };
            let distance = |x: f64, _y: f64| x - 0.75;
            if reference {
                reference_graph_shape(
                    &mut canvas,
                    &mut palette,
                    &TERMINAL,
                    (0.0, 0.0, 1.0, 1.0),
                    fill,
                    distance,
                );
            } else {
                paint_graph_shape(
                    &mut canvas,
                    &mut palette,
                    &TERMINAL,
                    (0.0, 0.0, 1.0, 1.0),
                    fill,
                    distance,
                );
            }
            let first = palette.decoded(pixels[0]);
            (
                pixels,
                palette.colors,
                palette.glow,
                palette.definitions,
                first,
            )
        };
        let actual = render(false);
        assert_eq!(actual, render(true));
        assert_eq!(actual.4, [5, 5, 22]);
    }

    #[test]
    fn reused_graph_colors_follow_the_current_frame_palette() {
        let mut palette = Palette::default();
        for first in [10, 10, 22] {
            palette.clear();
            for red in [first, 32 - first] {
                palette.mixed([red, 0, 0], [0; 3]);
            }
            for i in 0..254 {
                palette.mixed([i % 100, i / 100, 100], [0; 3]);
            }
            let assigned = palette.mixed([12, 0, 0], [0; 3]);
            assert_eq!(palette.colors[usize::from(assigned) - 1], [10, 0, 0]);
        }
    }

    #[test]
    fn overlapping_shape_blends_preserve_pixels_through_palette_and_memo_saturation() {
        let render = |reference| {
            let mut palette = Palette::default();
            for i in 0..240 {
                palette.mixed(
                    [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                    [0, ((i * 53) % 101) as u8, 0],
                );
            }
            let mut pixels: Vec<_> = (0..64 * 48 * 4)
                .map(|i| if i % 3 == 0 { 0 } else { 1 + (i % 240) as u16 })
                .collect();
            for phase in 0..2 {
                if phase == 1 {
                    // Saturated fallback aliases must stay exact after the memo fills.
                    for i in 0..16500 {
                        palette.mixed(
                            [(i % 101) as u8, ((i / 101) % 101) as u8, (i / 10201) as u8],
                            [0, (i % 7) as u8, 0],
                        );
                    }
                }
                let mut canvas = Canvas {
                    source_rows: None,
                    pixels: &mut pixels,
                    width: 64,
                    height: 48,
                    density: 2,
                    metrics: METRICS,
                    origin: (0, 0),
                    radius: 0,
                    clip: (2, 3, 61, 46),
                };
                for (step, fill) in [[241, 92, 181], [93, 212, 71], [64, 128, 243]]
                    .into_iter()
                    .enumerate()
                {
                    let center = 24.375 + step as f64 * 4.125 + phase as f64 * 0.375;
                    let distance = |x: f64, y: f64| (x - center).hypot(y - 23.625) - 18.25;
                    if reference {
                        reference_graph_shape(
                            &mut canvas,
                            &mut palette,
                            &TERMINAL,
                            (0.5, 0.75, 63.25, 47.375),
                            fill,
                            distance,
                        );
                    } else {
                        paint_graph_shape(
                            &mut canvas,
                            &mut palette,
                            &TERMINAL,
                            (0.5, 0.75, 63.25, 47.375),
                            fill,
                            distance,
                        );
                    }
                }
            }
            (pixels, palette.colors, palette.glow, palette.definitions)
        };
        assert_eq!(render(false), render(true));
    }

    #[test]
    fn fractional_disclosures_keep_distinct_visible_ink_inside_click_bounds() {
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let viewport = Rect::new(2, 3, 24, 12);
        let source = Rect::new(2, 2, 1, 1);
        for zoom in 0..crate::tui::view::DAG_ZOOM_LEVELS {
            for offset in [0.0, 0.375, -0.25] {
                let transform = GraphTransform {
                    viewport,
                    scale: crate::tui::view::dag_scale(zoom),
                    offset_x: offset,
                    offset_y: offset,
                };
                let mut scene = Scene::default();
                scene.reset(true);
                scene.clip = Rect::new(0, 0, 12, 8);
                scene.set_graph(Buffer::empty(scene.clip), transform);
                scene.graph_disclosures.push(super::super::GraphDisclosure {
                    source,
                    expanded: false,
                    color: Color::Rgb(45, 212, 191),
                });
                let mut previous = None;
                for expanded in [false, true] {
                    scene.graph_disclosures[0].expanded = expanded;
                    raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
                    let hit = scene.graph_disclosures[0].hit_rect(transform);
                    let stride = usize::from(viewport.width) * METRICS.width as usize;
                    let mut ink = Vec::new();
                    let mut strong = 0;
                    for (index, &pixel) in raster
                        .pixels
                        .iter()
                        .enumerate()
                        .filter(|(_, pixel)| **pixel != 0)
                    {
                        let x = index % stride;
                        let y = index / stride;
                        assert!(
                            hit.contains(
                                (
                                    viewport.x + (x / METRICS.width as usize) as u16,
                                    viewport.y + (y / METRICS.height as usize) as u16
                                )
                                    .into()
                            )
                        );
                        let color = raster.palette.decoded(pixel);
                        strong += usize::from(
                            color[1] > 120 && u16::from(color[1]) > u16::from(color[0]) * 2,
                        );
                        ink.push((x, y, color));
                    }
                    assert!(
                        strong >= 2,
                        "disclosure must retain contrast at zoom {zoom}"
                    );
                    if let Some(previous) = previous {
                        assert_ne!(
                            ink, previous,
                            "expanded and collapsed must remain distinct at zoom {zoom}"
                        );
                    }
                    previous = Some(ink);
                }
                scene.clip_to(Rect::new(3, 3, 23, 12));
                raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
                let hit = scene.graph_disclosures[0]
                    .hit_rect(transform)
                    .intersection(raster.clip);
                let stride = usize::from(raster.clip.width) * METRICS.width as usize;
                for (index, _) in raster
                    .pixels
                    .iter()
                    .enumerate()
                    .filter(|(_, pixel)| **pixel != 0)
                {
                    assert!(
                        hit.contains(
                            (
                                raster.clip.x + ((index % stride) / METRICS.width as usize) as u16,
                                raster.clip.y + ((index / stride) / METRICS.height as usize) as u16
                            )
                                .into()
                        )
                    );
                }
            }
        }
    }

    pub(super) fn with_project_worker_start_limit<T>(limit: usize, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PROJECT_WORKER_START_LIMIT.with(|limit| limit.set(self.0));
            }
        }
        let _restore = Restore(PROJECT_WORKER_START_LIMIT.with(|state| state.replace(Some(limit))));
        run()
    }

    fn with_project_scratch_limit<T>(limit: Option<usize>, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<usize>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PROJECT_SCRATCH_LIMIT.with(|limit| limit.set(self.0));
            }
        }
        let _restore = Restore(PROJECT_SCRATCH_LIMIT.with(|state| state.replace(limit)));
        run()
    }

    fn parallel_failure_filter<'a>(
        source_pixels: &'a [u16],
        columns: &'a [ProjectTaps],
    ) -> ProjectFilter<'a> {
        ProjectFilter {
            source_pixels,
            source_rows: None,
            source_width: 1,
            source_height: 512,
            occupied_rows: 0..512,
            source: Rect::new(0, 0, 1, 512),
            metrics: Metrics {
                width: 1,
                height: 1,
            },
            density: 1,
            origin_y: 0.0,
            step: 1.0,
            weight_scale: 1.0,
            columns,
            background: [0.0; 3],
        }
    }

    #[test]
    fn parallel_resource_failure_leaves_output_and_palette_untouched() {
        let columns = vec![ProjectTaps::new(0.0, 1.0, 1); 512];
        let source_pixels = vec![1; 512];
        let filter = parallel_failure_filter(&source_pixels, &columns);
        // Reject each bulk allocation, plus first and partial worker startup.
        let failures = [0, PARALLEL_MAX_PARTICIPANTS - 2]
            .into_iter()
            .map(|n| (n, None))
            .chain((0..2 + 2 * PARALLEL_MAX_PARTICIPANTS).map(|n| (usize::MAX, Some(n))));
        for (started_workers, scratch) in failures {
            let mut palette = Palette::default();
            palette.mixed([80, 20, 10], [0, 10, 0]);
            let colors = palette.colors.clone();
            let glow = palette.glow.clone();
            let definitions = palette.definitions.clone();
            let indices = palette.indices.clone();
            let mut output = vec![0; 512 * 512];
            with_project_worker_start_limit(started_workers, || {
                with_project_scratch_limit(scratch, || {
                    assert!(!project_parallel(
                        &filter,
                        512,
                        &mut palette,
                        &mut |xs, y, color| output[y * 512 + xs.start..y * 512 + xs.end].fill(color),
                    ));
                });
            });
            assert!(output.iter().all(|&pixel| pixel == 0));
            assert_eq!(palette.colors, colors);
            assert_eq!(palette.glow, glow);
            assert_eq!(palette.definitions, definitions);
            assert_eq!(palette.indices, indices);
        }
    }

    #[test]
    fn parallel_resource_failure_replays_exact_serial_projection() {
        let metrics = Metrics {
            width: 1,
            height: 1,
        };
        let viewport = Rect::new(0, 0, 512, 512);
        let source = Rect::new(0, 0, 600, 600);
        let clip = Rect::new(11, 13, 487, 479);
        let transform = GraphTransform {
            viewport,
            scale: 0.875,
            offset_x: -2.375,
            offset_y: 1.125,
        };
        let pixels: Vec<_> = (0..600 * 600)
            .map(|i| if i % 11 < 3 { 0 } else { 1 + (i % 7) as u16 })
            .collect();
        let seed = || {
            let mut palette = Palette::default();
            for i in 0..8 {
                palette.mixed([i * 11, i * 7, i * 3], [0, i * 5, 0]);
            }
            palette
        };
        let mut expected = vec![1; 512 * 512];
        let mut expected_palette = seed();
        project_unhoisted_reference(
            &pixels,
            source,
            &mut expected,
            viewport,
            clip,
            transform,
            metrics,
            1,
            &mut expected_palette,
            [11, 17, 23],
        );
        let failures = [0, PARALLEL_MAX_PARTICIPANTS - 2]
            .into_iter()
            .map(|n| (n, None))
            .chain((0..2 + 2 * PARALLEL_MAX_PARTICIPANTS).map(|n| (usize::MAX, Some(n))));
        for (started_workers, scratch) in failures {
            let mut actual = vec![1; 512 * 512];
            let mut actual_palette = seed();
            with_project_worker_start_limit(started_workers, || {
                with_project_scratch_limit(scratch, || {
                    project(
                        &pixels,
                        source,
                        &mut actual,
                        viewport,
                        clip,
                        transform,
                        metrics,
                        1,
                        &mut actual_palette,
                        [11, 17, 23],
                        None,
                    );
                });
            });
            assert_eq!(actual, expected);
            assert_eq!(actual_palette.colors, expected_palette.colors);
            assert_eq!(actual_palette.glow, expected_palette.glow);
            assert_eq!(actual_palette.definitions, expected_palette.definitions);
            assert_eq!(actual_palette.indices, expected_palette.indices);
        }
    }

    #[test]
    fn parallel_projection_preserves_palette_order_across_recycled_stripes() {
        let metrics = Metrics {
            width: 1,
            height: 1,
        };
        let source = Rect::new(0, 0, 1200, 900);
        let pixels: Vec<_> = (0..1200 * 900)
            .map(|i| {
                let x = i % 1200;
                let y = i / 1200;
                if (x + y) % 11 < 3 {
                    0
                } else {
                    1 + ((x / 13 + y / 7) % 7) as u16
                }
            })
            .collect();
        let seed = || {
            let mut palette = Palette::default();
            // Exhaust the remaining slots during replay: commit order must
            // stay deterministic even when later stripes finish filtering early.
            for i in 0..240 {
                palette.mixed(
                    [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                    [0, ((i * 53) % 101) as u8, 0],
                );
            }
            palette
        };
        // Exercise partial final stripes ending at different workers.
        for height in [600, 650, 700] {
            let viewport = Rect::new(0, 0, 1024, height);
            let clip = Rect::new(11, 13, 997, height - 21);
            let transform = GraphTransform {
                viewport,
                scale: 0.875,
                offset_x: -2.375,
                offset_y: 1.125,
            };
            let mut actual = vec![1; 1024 * usize::from(height)];
            let mut expected = actual.clone();
            let mut actual_palette = seed();
            let mut expected_palette = seed();
            project_unhoisted_reference(
                &pixels,
                source,
                &mut expected,
                viewport,
                clip,
                transform,
                metrics,
                1,
                &mut expected_palette,
                [11, 17, 23],
            );
            with_project_worker_start_limit(usize::MAX, || {
                project(
                    &pixels,
                    source,
                    &mut actual,
                    viewport,
                    clip,
                    transform,
                    metrics,
                    1,
                    &mut actual_palette,
                    [11, 17, 23],
                    None,
                );
            });
            assert_eq!(actual, expected, "height={height}");
            assert_eq!(actual_palette.colors, expected_palette.colors);
            assert_eq!(actual_palette.glow, expected_palette.glow);
            assert_eq!(actual_palette.definitions, expected_palette.definitions);
            assert_eq!(actual_palette.indices, expected_palette.indices);
        }
    }

    #[test]
    fn parallel_commit_panic_shuts_down_workers_without_replacing_panic() {
        struct CommitPanic;
        let columns = vec![ProjectTaps::new(0.0, 1.0, 1); 1024];
        let source_pixels = vec![1; 512];
        let filter = parallel_failure_filter(&source_pixels, &columns);
        // Cover both the first commit and a later stripe, when recycled
        // buffers may already be computing or waiting in result channels.
        for panic_row in [0, 256] {
            let mut palette = Palette::default();
            palette.mixed([80, 20, 10], [0, 10, 0]);
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_project_worker_start_limit(usize::MAX, || {
                    project_parallel(&filter, 512, &mut palette, &mut |_, y, _| {
                        if y == panic_row {
                            std::panic::panic_any(CommitPanic);
                        }
                    });
                });
            }));
            assert!(failure.is_err_and(|panic| panic.is::<CommitPanic>()));
        }
    }

    #[test]
    fn parallel_worker_invariant_panic_propagates_after_partial_commit() {
        let columns = vec![ProjectTaps::new(0.0, 1.0, 1); 512];
        // The first chunk fits; later chunks encounter malformed source
        // storage. This must panic, not retry an already committed frame.
        let source_pixels = vec![1; 512 / PARALLEL_MAX_PARTICIPANTS];
        let filter = parallel_failure_filter(&source_pixels, &columns);
        let mut palette = Palette::default();
        palette.mixed([80, 20, 10], [0, 10, 0]);
        let mut output = vec![0; 512 * 512];
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_project_worker_start_limit(usize::MAX, || {
                project_parallel(&filter, 512, &mut palette, &mut |xs, y, color| {
                    output[y * 512 + xs.start..y * 512 + xs.end].fill(color);
                });
            });
        }));
        assert!(failure.is_err());
        assert_eq!(output[0], 1);
        assert_eq!(output[output.len() - 1], 0);
    }

    #[test]
    fn projection_preserves_sparse_ink_at_scan_block_boundaries() {
        let metrics = Metrics {
            width: 1,
            height: 1,
        };
        let viewport = Rect::new(0, 0, 300, 8);
        for width in [63, 64, 65, 127, 128, 129, 257] {
            for (scale, offset_x, offset_y) in [
                (0.75_f64, -0.375, 0.2),
                (1.0, -2.0, 1.0),
                (1.125, -0.375, 0.2),
                (2.0, 3.0, -1.0),
            ] {
                let density = scale.ceil() as i32;
                let source = Rect::new(0, 0, width, 3);
                let source_width = usize::from(width) * density as usize;
                let source_height = 3 * density as usize;
                let mut positions = vec![0, 63, 64, 65, 127, 128, 129, source_width - 1];
                positions.retain(|&x| x < source_width);
                positions.sort_unstable();
                positions.dedup();
                for x in positions {
                    let mut pixels = vec![0; source_width * source_height];
                    pixels[x] = 2;
                    pixels[source_width + (x + 1).min(source_width - 1)] = 3;
                    pixels[(source_height - 1) * source_width + source_width - x - 1] = 2;
                    let seed_palette = || {
                        let mut palette = Palette::default();
                        palette.mixed([80, 20, 10], [0; 3]);
                        palette.mixed([10, 90, 60], [0, 10, 0]);
                        palette.mixed([20, 30, 90], [5, 0, 10]);
                        palette
                    };
                    let transform = GraphTransform {
                        viewport,
                        scale,
                        offset_x,
                        offset_y,
                    };
                    let crop = if scale == f64::from(density) {
                        Rect::new(2, 1, 194, 5)
                    } else {
                        viewport
                    };
                    let mut actual = vec![1; 300 * 8];
                    let mut expected = actual.clone();
                    let mut actual_palette = seed_palette();
                    let mut expected_palette = seed_palette();
                    let mut source_rows = Vec::new();
                    let rows =
                        occupied_source_rows(&pixels, source_width, &mut source_rows).unwrap();
                    project(
                        &pixels,
                        source,
                        &mut actual,
                        viewport,
                        crop,
                        transform,
                        metrics,
                        density,
                        &mut actual_palette,
                        [11, 17, 23],
                        Some(rows),
                    );
                    project_unhoisted_reference(
                        &pixels,
                        source,
                        &mut expected,
                        viewport,
                        crop,
                        transform,
                        metrics,
                        density,
                        &mut expected_palette,
                        [11, 17, 23],
                    );
                    assert_eq!(actual, expected, "width={width}, scale={scale}, x={x}");
                    assert_eq!(actual_palette.colors, expected_palette.colors);
                    assert_eq!(actual_palette.glow, expected_palette.glow);
                    assert_eq!(actual_palette.indices, expected_palette.indices);
                    clear_composed_source(&mut pixels, source_width, Some(rows));
                    assert!(pixels.iter().all(|&pixel| pixel == 0));
                }
            }
        }
    }

    #[test]
    fn fractional_projection_matches_original_pixels_and_palette_order() {
        let metrics = Metrics {
            width: 2,
            height: 3,
        };
        let viewport = Rect::new(4, 3, 9, 7);
        let output_rect = Rect::new(2, 1, 14, 11);
        let output_len = usize::from(output_rect.width)
            * metrics.width as usize
            * usize::from(output_rect.height)
            * metrics.height as usize;
        for saturated in [false, true] {
            let seed_palette = || {
                let mut palette = Palette::default();
                for i in 0..if saturated { 256 } else { 8 } {
                    palette.mixed(
                        [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                        [0, ((i * 53) % 101) as u8, 0],
                    );
                }
                palette
            };
            for source in [Rect::new(0, 0, 17, 12), Rect::new(2, 3, 11, 9)] {
                for scale in [0.25_f64, 0.75, 1.0, 1.5, 2.25, 3.0] {
                    let density = scale.ceil().max(1.0) as i32;
                    let source_width =
                        usize::from(source.width) * metrics.width as usize * density as usize;
                    let source_height =
                        usize::from(source.height) * metrics.height as usize * density as usize;
                    // Transparent holes, flat runs and mixed/glowing boundaries.
                    let source_pixels: Vec<_> = (0..source_width * source_height)
                        .map(|i| {
                            let x = i % source_width;
                            let y = i / source_width;
                            if (x + 3 * y) % 7 < 2 {
                                0
                            } else {
                                (1 + (x / 3 + y / 2) % 7) as u16
                            }
                        })
                        .collect();
                    let mut row_storage = Vec::new();
                    let source_rows =
                        occupied_source_rows(&source_pixels, source_width, &mut row_storage)
                            .unwrap();
                    for (offset_x, offset_y) in
                        [(-3.125, -1.2), (2.25, 3.4), (100.0, -100.0), (0.0, 0.0)]
                    {
                        let transform = GraphTransform {
                            viewport,
                            scale,
                            offset_x,
                            offset_y,
                        };
                        for physical_clip in [viewport, Rect::new(6, 5, 4, 3)] {
                            for source_rows in [None, Some(source_rows)] {
                                let mut actual = vec![1; output_len];
                                let mut expected = actual.clone();
                                let mut actual_palette = seed_palette();
                                let mut expected_palette = seed_palette();
                                project(
                                    &source_pixels,
                                    source,
                                    &mut actual,
                                    output_rect,
                                    physical_clip,
                                    transform,
                                    metrics,
                                    density,
                                    &mut actual_palette,
                                    [11, 17, 23],
                                    source_rows,
                                );
                                project_unhoisted_reference(
                                    &source_pixels,
                                    source,
                                    &mut expected,
                                    output_rect,
                                    physical_clip,
                                    transform,
                                    metrics,
                                    density,
                                    &mut expected_palette,
                                    [11, 17, 23],
                                );
                                assert_eq!(
                                    actual, expected,
                                    "scale={scale}, offset=({offset_x},{offset_y}), source={source:?}, clip={physical_clip:?}, saturated={saturated}",
                                );
                                assert_eq!(actual_palette.colors, expected_palette.colors);
                                assert_eq!(actual_palette.glow, expected_palette.glow);
                                assert_eq!(actual_palette.indices, expected_palette.indices);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn solid_projection_shortcut_preserves_fractional_edges_and_palette_order() {
        let metrics = Metrics {
            width: 2,
            height: 3,
        };
        let source = Rect::new(0, 0, 18, 13);
        for scale in [0.25_f64, 0.875, 1.125, 2.5] {
            let density = scale.ceil().max(1.0) as i32;
            let width = usize::from(source.width) * metrics.width as usize * density as usize;
            let height = usize::from(source.height) * metrics.height as usize * density as usize;
            let source_pixels: Vec<u16> = (0..width * height)
                .map(|index| {
                    let (x, y) = (index % width, index / width);
                    if x < 3 || y < 3 || x >= width - 3 || y >= height - 3 {
                        0
                    } else if (width / 3..width / 3 + 3).contains(&x)
                        && (height / 3..height / 3 + 5).contains(&y)
                    {
                        2
                    } else {
                        1
                    }
                })
                .collect();
            for (offset_x, offset_y) in [(0.0, 0.0), (-0.375, 0.25)] {
                let transform = GraphTransform {
                    viewport: source,
                    scale,
                    offset_x,
                    offset_y,
                };
                for clip in [source, Rect::new(4, 3, 8, 6)] {
                    let mut actual = vec![
                        0;
                        usize::from(source.width)
                            * metrics.width as usize
                            * usize::from(source.height)
                            * metrics.height as usize
                    ];
                    let mut expected = actual.clone();
                    let seed = || {
                        let mut palette = Palette::default();
                        palette.mixed([25, 35, 45], [0; 3]);
                        palette.mixed([85, 15, 30], [0; 3]);
                        palette
                    };
                    let mut actual_palette = seed();
                    let mut expected_palette = seed();
                    project(
                        &source_pixels,
                        source,
                        &mut actual,
                        source,
                        clip,
                        transform,
                        metrics,
                        density,
                        &mut actual_palette,
                        [9, 12, 17],
                        None,
                    );
                    project_unhoisted_reference(
                        &source_pixels,
                        source,
                        &mut expected,
                        source,
                        clip,
                        transform,
                        metrics,
                        density,
                        &mut expected_palette,
                        [9, 12, 17],
                    );
                    assert_eq!(
                        actual, expected,
                        "scale={scale}, offset=({offset_x},{offset_y}), clip={clip:?}"
                    );
                    assert_eq!(actual_palette.colors, expected_palette.colors);
                    assert_eq!(actual_palette.glow, expected_palette.glow);
                    assert_eq!(actual_palette.indices, expected_palette.indices);
                }
            }
        }
    }

    #[test]
    fn loop_timer_progress_invalidates_cached_pixels_through_graph_zoom() {
        let mut reused = GraphRaster::new();
        if !reused.available() {
            return;
        }
        for scale in [0.25, 1.0, 3.0] {
            let source = Rect::new(0, 0, 8, 4);
            let mut scene = Scene::default();
            scene.reset(true);
            scene.clip = source;
            scene.set_graph(
                Buffer::empty(source),
                GraphTransform {
                    viewport: Rect::new(0, 0, 24, 12),
                    scale,
                    offset_x: 0.0,
                    offset_y: 0.0,
                },
            );
            scene.icons.push(super::super::Icon {
                heading: false,
                rect: Rect::new(2, 1, 2, 1),
                kind: super::super::IconKind::UsagePie(Some(7)),
                color: Color::White,
                background: Color::Reset,
                gradient: None,
            });
            let mut previous = None;
            for progress in [Some(7), Some(75), None] {
                scene.icons[0].kind = super::super::IconKind::UsagePie(progress);
                reused.render(&[&scene], METRICS, &TERMINAL).unwrap();
                let actual: Vec<_> = (0..reused.pixels.len())
                    .map(|index| decoded_ink(&reused, index))
                    .collect();
                let mut fresh = GraphRaster::new();
                fresh.render(&[&scene], METRICS, &TERMINAL).unwrap();
                let expected: Vec<_> = (0..fresh.pixels.len())
                    .map(|index| decoded_ink(&fresh, index))
                    .collect();
                assert_eq!(
                    actual, expected,
                    "progress-only update reused stale timer pixels"
                );
                if let Some(previous) = previous {
                    assert_ne!(
                        actual, previous,
                        "timer states became indistinguishable at {scale}"
                    );
                }
                previous = Some(actual);
            }
        }
    }

    #[test]
    fn snapshot_reuse_preserves_output_across_source_transitions() {
        let mut reused = GraphRaster::new();
        if !reused.available() {
            return;
        }
        let area = Rect::new(0, 0, 16, 10);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        scene.graph_grid = true;
        scene.set_transform(GraphTransform {
            viewport: area,
            scale: 0.875,
            offset_x: 0.125,
            offset_y: -0.375,
        });
        let mut base = Buffer::empty(Rect::new(0, 0, 12, 8));
        base[(2, 2)].set_symbol("A").set_fg(Color::White);
        let mut altered = base.clone();
        altered[(2, 2)].skip = true;
        altered[(3, 2)]
            .set_symbol(&format!("a{}", "\u{301}".repeat(16)))
            .set_fg(Color::Magenta);
        altered[(3, 2)].modifier = Modifier::UNDERLINED;
        let reshaped = Buffer {
            area: Rect::new(1, 1, 8, 12),
            content: base.content.clone(),
        };
        let mut small = Buffer::empty(Rect::new(0, 0, 3, 3));
        small[(1, 1)].set_symbol("C").set_fg(Color::Green);
        for source in [
            Some(base.clone()),
            Some(altered),
            Some(base.clone()),
            Some(reshaped),
            Some(base.clone()),
            Some(small),
            Some(base.clone()),
            None,
            Some(base),
        ] {
            scene.graph_buffer = source;
            let mut actual = Vec::new();
            reused
                .paint(&mut actual, &[&scene], METRICS, &TERMINAL)
                .unwrap();
            let mut expected = Vec::new();
            GraphRaster::new()
                .paint(&mut expected, &[&scene], METRICS, &TERMINAL)
                .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn empty_fractional_composition_retains_frame_and_native_overlay_clears() {
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let area = Rect::new(0, 0, 12, 8);
        let transform = GraphTransform {
            viewport: area,
            scale: 0.875,
            offset_x: 0.125,
            offset_y: -0.375,
        };
        let mut buffer = Buffer::empty(area);
        buffer[(2, 2)].set_bg(Color::Green);
        let mut populated = Scene::default();
        populated.reset(true);
        populated.clip = area;
        populated.set_graph(buffer, transform);
        let mut empty = Scene::default();
        empty.reset(true);
        empty.clip = area;
        empty.set_graph(Buffer::empty(area), transform);
        for native_overlay in [false, true] {
            raster.render(&[&populated], METRICS, &TERMINAL).unwrap();
            assert!(raster.pixels.iter().any(|&color| color != 0));
            empty.overlay = native_overlay;
            empty.native_overlay = native_overlay;
            let scenes = if native_overlay {
                vec![&populated, &empty]
            } else {
                vec![&empty]
            };
            raster.render(&scenes, METRICS, &TERMINAL).unwrap();
            assert_eq!(raster.clip, area);
            assert_eq!(
                raster.pixels.len(),
                usize::from(area.width)
                    * METRICS.width as usize
                    * usize::from(area.height)
                    * METRICS.height as usize,
            );
            assert!(raster.pixels.iter().all(|&color| color == 0));
        }
    }

    // Preserve the original calculation as an independent differential oracle.
    fn project_unhoisted_reference(
        source_pixels: &[u16],
        source: Rect,
        output: &mut [u16],
        output_rect: Rect,
        physical_clip: Rect,
        transform: GraphTransform,
        metrics: Metrics,
        density: i32,
        palette: &mut Palette,
        background: [u8; 3],
    ) {
        let source_width = usize::from(source.width) * metrics.width as usize * density as usize;
        let source_height = usize::from(source.height) * metrics.height as usize * density as usize;
        let output_width = usize::from(output_rect.width) * metrics.width as usize;
        let viewport_width = usize::from(transform.viewport.width) * metrics.width as usize;
        let viewport_height = usize::from(transform.viewport.height) * metrics.height as usize;
        let left = usize::from(physical_clip.x - transform.viewport.x) * metrics.width as usize;
        let top = usize::from(physical_clip.y - transform.viewport.y) * metrics.height as usize;
        let right =
            usize::from(physical_clip.right() - transform.viewport.x) * metrics.width as usize;
        let bottom =
            usize::from(physical_clip.bottom() - transform.viewport.y) * metrics.height as usize;
        let output_left = usize::from(physical_clip.x - output_rect.x) * metrics.width as usize;
        let output_top = usize::from(physical_clip.y - output_rect.y) * metrics.height as usize;
        let origin_x = transform.offset_x * f64::from(metrics.width);
        let origin_y = transform.offset_y * f64::from(metrics.height);
        if transform.scale == f64::from(density)
            && origin_x.fract() == 0.0
            && origin_y.fract() == 0.0
        {
            let source_x = origin_x as i64
                + i64::from(source.x) * i64::from(metrics.width) * i64::from(density);
            let source_y = origin_y as i64
                + i64::from(source.y) * i64::from(metrics.height) * i64::from(density);
            for y in top..bottom {
                let sy = y as i64 - source_y;
                if !(0..source_height as i64).contains(&sy) {
                    continue;
                }
                let start = (left as i64).max(source_x).min(right as i64) as usize;
                let end = (right as i64)
                    .min(source_x + source_width as i64)
                    .max(start as i64) as usize;
                let destination = (output_top + y - top) * output_width + output_left;
                for x in start..end {
                    let color =
                        source_pixels[sy as usize * source_width + (x as i64 - source_x) as usize];
                    if color != 0 {
                        output[destination + x - left] = color;
                    }
                }
            }
            return;
        }
        let background = background.map(|channel| f64::from(channel) * 100.0 / 255.0);
        let step = f64::from(density) / transform.scale;
        let weight_scale = 1.0 / (step * step);
        for y in 0..viewport_height {
            let sy = (y as f64 - origin_y) * step
                - f64::from(source.y) * f64::from(metrics.height) * f64::from(density);
            for x in 0..viewport_width {
                let sx = (x as f64 - origin_x) * step
                    - f64::from(source.x) * f64::from(metrics.width) * f64::from(density);
                let mut solid = [0.0; 3];
                let mut glow = [0.0; 3];
                let mut coverage = 0.0;
                let mut first = 0;
                let mut mixed = false;
                for py in (sy.floor() as i32).max(0)
                    ..((sy + step).ceil() as i32).min(source_height as i32)
                {
                    let wy = ((sy + step).min(f64::from(py + 1)) - sy.max(f64::from(py))).max(0.0);
                    for px in (sx.floor() as i32).max(0)
                        ..((sx + step).ceil() as i32).min(source_width as i32)
                    {
                        let color = source_pixels[py as usize * source_width + px as usize];
                        if color == 0 {
                            continue;
                        }
                        let wx =
                            ((sx + step).min(f64::from(px + 1)) - sx.max(f64::from(px))).max(0.0);
                        let weight = wx * wy * weight_scale;
                        if first == 0 {
                            first = color;
                        } else if color != first && !mixed {
                            // Most footprints are transparent or one flat ink.
                            // Only fetch/mix palette channels at actual boundaries.
                            for channel in 0..3 {
                                solid[channel] =
                                    f64::from(palette.colors[first as usize - 1][channel])
                                        * coverage;
                                glow[channel] =
                                    f64::from(palette.glow[first as usize - 1][channel]) * coverage;
                            }
                            mixed = true;
                        }
                        coverage += weight;
                        if mixed {
                            for channel in 0..3 {
                                solid[channel] +=
                                    f64::from(palette.colors[color as usize - 1][channel]) * weight;
                                glow[channel] +=
                                    f64::from(palette.glow[color as usize - 1][channel]) * weight;
                            }
                        }
                    }
                }
                if coverage <= 1e-9 {
                    continue;
                }
                let color = if !mixed && coverage >= 1.0 - 1e-9 {
                    first
                } else {
                    if !mixed {
                        for channel in 0..3 {
                            solid[channel] =
                                f64::from(palette.colors[first as usize - 1][channel]) * coverage;
                            glow[channel] =
                                f64::from(palette.glow[first as usize - 1][channel]) * coverage;
                        }
                    }
                    let solid = std::array::from_fn(|channel| {
                        (solid[channel] + background[channel] * (1.0 - coverage).max(0.0))
                            .round()
                            .clamp(0.0, 100.0) as u8
                    });
                    let glow = glow.map(|channel| channel.round().clamp(0.0, 100.0) as u8);
                    palette.mixed(solid, glow)
                };
                if (left..right).contains(&x) && (top..bottom).contains(&y) {
                    output[(output_top + y - top) * output_width + output_left + x - left] = color;
                }
            }
        }
    }

    fn ink(raster: &GraphRaster, index: usize) -> ([u8; 3], [u8; 3]) {
        let index = raster.pixels[index];
        if index == 0 {
            ([0; 3], [0; 3])
        } else {
            (
                raster.palette.colors[index as usize - 1],
                raster.palette.glow[index as usize - 1],
            )
        }
    }

    fn decoded_ink(raster: &GraphRaster, pixel: usize) -> Option<[u8; 3]> {
        let index = raster.pixels[pixel];
        (index != 0).then(|| raster.palette.decoded(index))
    }

    fn composition(transform: GraphTransform) -> (Scene, Scene) {
        let area = Rect::new(0, 0, 20, 8);
        let card = Rect::new(1, 1, 13, 5);
        let mut buffer = Buffer::empty(area);
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .render(card, &mut buffer);
        buffer.set_string(
            2,
            2,
            "é e\u{301} 界 👩‍🔬",
            CellStyle::default().fg(Color::White),
        );
        buffer.set_string(
            2,
            3,
            "second line",
            CellStyle::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
        let mut text = Scene::default();
        text.reset(true);
        text.clip = area;
        text.border(&mut buffer, card.into(), area, Color::Magenta);
        text.clear_glyphs(&mut buffer);
        text.set_graph(buffer, transform);
        let mut routes = Scene::default();
        routes.reset(true);
        routes.clip = area;
        for x in 14..18 {
            routes.cell(x, 3, "─", Color::Cyan, false, Departure::None);
            routes.highlight_last(area);
        }
        routes.cell(18, 3, "▶", Color::Cyan, false, Departure::None);
        routes.highlight_last(area);
        routes.set_transform(transform);
        (text, routes)
    }

    #[test]
    fn portal_projection_keeps_both_border_centers_through_resize_pan_and_zoom() {
        let mut raster = GraphRaster::new();
        let mut terminal = TERMINAL;
        terminal[DEFAULT_BACKGROUND] = [0; 3];
        for metrics in [
            Metrics {
                width: 4,
                height: 8,
            },
            METRICS,
            Metrics {
                width: 12,
                height: 24,
            },
        ] {
            for border in [3, 12] {
                for scale in [0.5, 1.0, 1.5] {
                    let transform = GraphTransform {
                        viewport: Rect::new(2, 3, 30, 18),
                        scale,
                        offset_x: 0.375,
                        offset_y: -0.25,
                    };
                    let mut scene = Scene::default();
                    scene.reset(true);
                    scene.clip = Rect::new(0, 0, 18, 12);
                    scene.cell(border, 5, "⬮", Color::White, false, Departure::None);
                    // Highlighting changes priority, never shape, glow or clipping.
                    scene.highlight_last(Rect::new(border as u16, 0, 1, 12));
                    scene.set_transform(transform);
                    raster.render(&[&scene], metrics, &terminal).unwrap();
                    let width = usize::from(raster.clip.width) * metrics.width as usize;
                    let mut mass = 0.0;
                    let mut mx = 0.0;
                    let mut my = 0.0;
                    for (index, &pixel) in raster.pixels.iter().enumerate() {
                        if pixel == 0 {
                            continue;
                        }
                        let (solid, glow) = ink(&raster, index);
                        assert_eq!(glow, [0; 3], "solid portals never glow");
                        let weight = f64::from(solid[0]);
                        mass += weight;
                        mx += ((index % width) as f64 + 0.5) * weight;
                        my += ((index / width) as f64 + 0.5) * weight;
                    }
                    let cx = f64::from(border * metrics.width + (metrics.width - 1) / 2) + 0.5;
                    let cy = f64::from(5 * metrics.height + (metrics.height - 1) / 2) + 0.5;
                    let expected = transform.point(
                        cx / f64::from(metrics.width),
                        cy / f64::from(metrics.height),
                    );
                    let expected_x =
                        (expected.0 - f64::from(raster.clip.x)) * f64::from(metrics.width);
                    let expected_y =
                        (expected.1 - f64::from(raster.clip.y)) * f64::from(metrics.height);
                    assert!(
                        (mx / mass - expected_x).abs() < 0.3,
                        "border center at {metrics:?}, scale {scale}"
                    );
                    assert!(
                        (my / mass - expected_y).abs() < 0.3,
                        "endpoint center at {metrics:?}, scale {scale}"
                    );
                }
            }
        }
    }

    #[test]
    fn primitive_geometry_matches_canonical_projection_at_every_zoom() {
        let mut base = GraphRaster::new();
        if !base.available() {
            return;
        }
        let transform = GraphTransform {
            viewport: Rect::new(0, 0, 20, 8),
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        };
        let (mut borders, mut routes) = composition(transform);
        // Borders/highlights and connectors remain; glyph detail deliberately
        // no longer obeys the obsolete exact-bitmap-enlargement contract.
        borders.graph_buffer.as_mut().unwrap().reset();
        base.render(&[&borders, &routes], METRICS, &TERMINAL)
            .unwrap();
        let mut zoomed = GraphRaster::new();
        for scale in (0..crate::tui::view::DAG_ZOOM_LEVELS).map(crate::tui::view::dag_scale) {
            for (offset_x, offset_y) in [(0.0, 0.0), (-0.375, 0.25)] {
                let zoom = GraphTransform {
                    viewport: Rect::new(
                        0,
                        0,
                        (20.0_f64 * scale).ceil() as u16,
                        (8.0_f64 * scale).ceil() as u16,
                    ),
                    scale,
                    offset_x,
                    offset_y,
                };
                borders.set_transform(zoom);
                routes.set_transform(zoom);
                zoomed
                    .render(&[&borders, &routes], METRICS, &TERMINAL)
                    .unwrap();
                let mut expected = vec![0; zoomed.pixels.len()];
                let mut palette = Palette {
                    colors: base.palette.colors.clone(),
                    glow: base.palette.glow.clone(),
                    definitions: base.palette.definitions.clone(),
                    indices: base.palette.indices.clone(),
                    ..Palette::default()
                };
                project(
                    &base.pixels,
                    transform.viewport,
                    &mut expected,
                    zoom.viewport,
                    zoom.viewport,
                    zoom,
                    METRICS,
                    1,
                    &mut palette,
                    TERMINAL[DEFAULT_BACKGROUND],
                    None,
                );
                for (index, &color) in expected.iter().enumerate() {
                    assert_eq!(zoomed.pixels[index] == 0, color == 0, "coverage at {scale}");
                    if color == 0 {
                        continue;
                    }
                    let (solid, glow) = ink(&zoomed, index);
                    for (actual, expected) in solid.into_iter().chain(glow).zip(
                        palette.colors[color as usize - 1]
                            .into_iter()
                            .chain(palette.glow[color as usize - 1]),
                    ) {
                        // Area filtering at equivalent subdivisions can differ
                        // only in the final one-percent palette rounding.
                        assert!(
                            actual.abs_diff(expected) <= 1,
                            "ink at {scale}, pixel {index}"
                        );
                    }
                }
            }
        }
    }

    fn text_scene(text: &str, scale: u16) -> Scene {
        let area = Rect::new(0, 0, 10, 3);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(1, 1, text, CellStyle::default().fg(Color::White));
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        scene.set_graph(
            buffer,
            GraphTransform {
                viewport: Rect::new(0, 0, area.width * scale, area.height * scale),
                scale: f64::from(scale),
                offset_x: 0.0,
                offset_y: 0.0,
            },
        );
        scene
    }

    fn ink_bounds(raster: &GraphRaster) -> (usize, usize) {
        let width = usize::from(raster.clip.width) * METRICS.width as usize;
        let mut left = width;
        let mut top = raster.pixels.len() / width;
        let (mut right, mut bottom) = (0, 0);
        for index in 0..raster.pixels.len() {
            if ink(raster, index).0[0] < 40 {
                continue;
            }
            left = left.min(index % width);
            top = top.min(index / width);
            right = right.max(index % width + 1);
            bottom = bottom.max(index / width + 1);
        }
        assert!(
            right > left && bottom > top,
            "glyph must have a visible outline"
        );
        (right - left, bottom - top)
    }

    #[test]
    fn maximum_zoom_adds_outline_detail_without_moving_terminal_columns() {
        let mut base = GraphRaster::new();
        if !base.available() {
            return;
        }
        base.render(&[&text_scene("O   O", 1)], METRICS, &TERMINAL)
            .unwrap();
        let mut zoomed = GraphRaster::new();
        zoomed
            .render(&[&text_scene("O   O", 3)], METRICS, &TERMINAL)
            .unwrap();
        let width = usize::from(zoomed.clip.width) * METRICS.width as usize;
        let stride = METRICS.width as usize * 3;
        let mut detailed_blocks = 0;
        for y in 0..METRICS.height as usize * 9 {
            for x in 0..stride {
                assert_eq!(
                    ink(&zoomed, y * width + stride + x),
                    ink(&zoomed, y * width + stride * 5 + x),
                    "canonical four-column separation changed"
                );
            }
        }
        for y in 0..METRICS.height as usize * 3 {
            for x in 0..METRICS.width as usize * 10 {
                let first = ink(&zoomed, y * 3 * width + x * 3);
                if (0..3).any(|dy| {
                    (0..3).any(|dx| ink(&zoomed, (y * 3 + dy) * width + x * 3 + dx) != first)
                }) {
                    detailed_blocks += 1;
                }
            }
        }
        assert!(
            detailed_blocks > 12,
            "300% must resolve contours inside 100% pixels"
        );
        let low = ink_bounds(&base);
        let high = ink_bounds(&zoomed);
        assert!(high.0.abs_diff(low.0 * 3) <= 6);
        assert!(high.1.abs_diff(low.1 * 3) <= 6);
    }

    #[test]
    fn round_and_square_symbols_keep_natural_aspect_in_fixed_column_slots() {
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        for symbol in ["↻", "○", "□"] {
            raster
                .render(&[&text_scene(symbol, 3)], METRICS, &TERMINAL)
                .unwrap();
            let (width, height) = ink_bounds(&raster);
            assert!(
                width * 4 >= height * 3 && height * 4 >= width * 3,
                "{symbol} outline was squeezed: {width}×{height}"
            );
            assert!(
                width <= METRICS.width as usize * 3 + 2,
                "{symbol} spilled out of its allocated terminal column"
            );
        }
    }

    #[test]
    fn reused_connector_scene_does_not_restore_previous_scope_text() {
        let mut reused = GraphRaster::new();
        if !reused.available() {
            return;
        }
        let transform = GraphTransform {
            viewport: Rect::new(0, 0, 20, 8),
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        };
        let (mut previous_scope, routes) = composition(transform);
        previous_scope.reset(true);
        previous_scope.clip = transform.viewport;
        previous_scope.set_transform(transform);
        reused
            .render(&[&previous_scope, &routes], METRICS, &TERMINAL)
            .unwrap();
        let mut fresh = GraphRaster::new();
        fresh.render(&[&routes], METRICS, &TERMINAL).unwrap();
        for index in 0..fresh.pixels.len() {
            assert_eq!(ink(&reused, index), ink(&fresh, index));
        }
    }

    #[test]
    fn reused_raster_clears_ink_through_shrink_regrow_and_density_changes() {
        let mut reused = GraphRaster::new();
        if !reused.available() {
            return;
        }
        for (width, height, scale, x) in [
            (20, 8, 1.0, 15),
            (12, 5, 3.0, 1),
            (20, 8, 1.0, 3),
            (24, 10, 0.5, 12),
            (24, 10, 1.5, 5),
            (24, 10, 1.5, 9),
        ] {
            let transform = GraphTransform {
                viewport: Rect::new(0, 0, width, height),
                scale,
                offset_x: 0.0,
                offset_y: 0.0,
            };
            let mut scene = Scene::default();
            scene.reset(true);
            scene.clip = Rect::new(0, 0, 24, 10);
            scene.cell(x, 1, "─", Color::Cyan, false, Departure::None);
            scene.set_transform(transform);
            reused.render(&[&scene], METRICS, &TERMINAL).unwrap();
            let mut fresh = GraphRaster::new();
            fresh.render(&[&scene], METRICS, &TERMINAL).unwrap();
            assert_eq!(reused.clip, fresh.clip);
            assert_eq!(
                reused.pixels, fresh.pixels,
                "stale ink at viewport {width}×{height}, scale {scale}, x {x}"
            );
            assert_eq!(reused.palette.colors, fresh.palette.colors);
            assert_eq!(reused.palette.glow, fresh.palette.glow);
            assert_eq!(reused.palette.definitions, fresh.palette.definitions);
        }
    }

    #[test]
    fn output_clip_crops_fractional_transform_without_reanchoring() {
        let mut full = GraphRaster::new();
        if !full.available() {
            return;
        }
        let mut clipped = GraphRaster::new();
        for scale in [0.25, 0.375, 0.5, 1.25, 2.0, 3.0] {
            let transform = GraphTransform {
                viewport: Rect::new(2, 1, 25, 10),
                scale,
                offset_x: -0.375,
                offset_y: 0.25,
            };
            let (mut text, mut routes) = composition(transform);
            text.graph_grid = true;
            text.graph_boxes.push(GraphBox {
                bounds: super::super::GraphBounds {
                    x: -2,
                    y: 0,
                    width: 13,
                    height: 7,
                },
                background: Color::Rgb(20, 18, 27),
                behind_edges: false,
            });
            routes.graph_grid = true;
            full.render(&[&text, &routes], METRICS, &TERMINAL).unwrap();
            let crop = Rect::new(5, 3, 8, 4);
            text.clip_to(crop);
            routes.clip_to(crop);
            clipped
                .render(&[&text, &routes], METRICS, &TERMINAL)
                .unwrap();
            assert_eq!(clipped.clip, crop);
            assert_eq!(text.graph_transform(), Some(transform));
            let full_width = usize::from(full.clip.width) * METRICS.width as usize;
            let crop_width = usize::from(crop.width) * METRICS.width as usize;
            for y in 0..usize::from(crop.height) * METRICS.height as usize {
                for x in 0..crop_width {
                    let full_x = usize::from(crop.x - full.clip.x) * METRICS.width as usize + x;
                    let full_y = usize::from(crop.y - full.clip.y) * METRICS.height as usize + y;
                    assert_eq!(
                        ink(&clipped, y * crop_width + x),
                        ink(&full, full_y * full_width + full_x),
                        "pixel {x},{y}; palettes {} / {}",
                        clipped.palette.colors.len(),
                        full.palette.colors.len()
                    );
                }
            }
        }
    }

    #[test]
    fn phase_background_preserves_internal_arrows_but_cards_still_cover_edges() {
        use super::super::GraphBounds;
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let area = Rect::new(0, 0, 20, 10);
        let viewport = Rect::new(0, 0, 40, 20);
        let background = Color::Rgb(20, 18, 27);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        scene.graph_grid = true;
        scene.graph_boxes = vec![
            GraphBox {
                bounds: GraphBounds {
                    x: 0,
                    y: 0,
                    width: 20,
                    height: 10,
                },
                background,
                behind_edges: true,
            },
            GraphBox {
                bounds: GraphBounds {
                    x: 8,
                    y: 3,
                    width: 4,
                    height: 3,
                },
                background,
                behind_edges: false,
            },
        ];
        for x in 3..17 {
            scene.cell(x, 4, "─", Color::Rgb(238, 237, 242), false, Departure::None);
        }
        for scale in [0.375, 1.0, 2.0] {
            scene.set_graph(
                Buffer::empty(area),
                GraphTransform {
                    viewport,
                    scale,
                    offset_x: 0.0,
                    offset_y: 0.0,
                },
            );
            raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
            let width = usize::from(viewport.width) * METRICS.width as usize;
            let sample = |x: f64| {
                let x = (x * f64::from(METRICS.width) * scale).floor() as usize;
                let y = (4.5 * f64::from(METRICS.height) * scale).floor() as usize;
                raster.palette.decoded(raster.pixels[y * width + x])
            };
            assert!(
                sample(5.5).into_iter().max().unwrap() > 80,
                "phase background hid the internal connector at scale {scale}"
            );
            assert!(
                sample(9.5).into_iter().max().unwrap() < 80,
                "ordinary opaque card no longer covers an intersecting edge at scale {scale}"
            );
        }
    }

    #[test]
    fn graph_ports_touch_shapes_without_rectangular_backing_at_multiple_scales() {
        use super::super::GraphBounds;
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let mut bare = GraphRaster::new();
        let area = Rect::new(0, 0, 20, 20);
        let viewport = Rect::new(0, 0, 40, 40);
        let background = Color::Rgb(20, 18, 27);
        let edge = Color::Rgb(238, 237, 242);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        scene.graph_grid = true;
        let mut buffer = Buffer::empty(area);
        scene.graph_boxes.push(GraphBox {
            bounds: GraphBounds {
                x: 1,
                y: 13,
                width: 9,
                height: 5,
            },
            background,
            behind_edges: true,
        });
        for rect in [
            Rect::new(2, 2, 7, 3),
            Rect::new(11, 8, 5, 3),
            Rect::new(3, 14, 5, 3),
            Rect::new(2, 7, 7, 5),
        ] {
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .style(
                    CellStyle::default()
                        .fg(Color::Rgb(137, 180, 250))
                        .bg(background),
                )
                .render(rect, &mut buffer);
            scene.graph_boxes.push(GraphBox {
                bounds: GraphBounds {
                    x: i32::from(rect.x),
                    y: i32::from(rect.y),
                    width: i32::from(rect.width),
                    height: i32::from(rect.height),
                },
                background,
                behind_edges: false,
            });
        }
        for (x, y, symbol) in [
            (5, 5, "╷"),
            (5, 6, "▼"),
            (9, 9, "╶"),
            (10, 9, "▶"),
            (16, 9, "╶"),
            (17, 9, "─"),
            (18, 9, "╯"),
            (18, 3, "╮"),
            (9, 3, "◀"),
            (5, 12, "╷"),
            (5, 13, "▼"),
            (5, 17, "╷"),
        ] {
            scene.cell(x, y, symbol, edge, false, Departure::None);
        }
        for x in 10..18 {
            scene.cell(x, 3, "─", edge, false, Departure::None);
        }
        for y in 4..9 {
            scene.cell(18, y, "│", edge, false, Departure::None);
        }
        let center = |x, y| {
            let (x, y, _, _) = GraphBounds {
                x,
                y,
                width: 1,
                height: 1,
            }
            .pixels(METRICS, (0, 0));
            (x, y)
        };
        for scale in [0.25, 0.5, 0.625, 1.0, 2.0] {
            let transform = GraphTransform {
                viewport,
                scale,
                offset_x: 0.0,
                offset_y: 0.0,
            };
            scene.set_graph(buffer.clone(), transform);
            raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
            let mut grid = Scene::default();
            grid.reset(true);
            grid.clip = area;
            grid.graph_grid = true;
            grid.set_graph(Buffer::empty(area), transform);
            bare.render(&[&grid], METRICS, &TERMINAL).unwrap();
            let width = usize::from(viewport.width) * METRICS.width as usize;
            for (a, b) in [
                (center(5, 4), center(5, 7)),
                (center(8, 9), center(11, 9)),
                (center(8, 3), center(17, 3)),
                (center(15, 9), center(17, 9)),
                (center(5, 11), center(5, 14)),
                (center(5, 16), center(5, 17)),
            ] {
                let horizontal = a.1 == b.1;
                let start = if horizontal { a.0 } else { a.1 };
                let end = if horizontal { b.0 } else { b.1 };
                for along in (start * scale).ceil() as usize..(end * scale).floor() as usize {
                    let (x, y) = if horizontal {
                        (along, (a.1 * scale).floor() as usize)
                    } else {
                        ((a.0 * scale).floor() as usize, along)
                    };
                    let index = raster.pixels[y * width + x];
                    assert_ne!(index, 0, "detached port at {x},{y}, scale {scale}");
                    assert!(
                        raster.palette.decoded(index).into_iter().max().unwrap() > 80,
                        "background gap at {x},{y}, scale {scale}"
                    );
                }
            }
            // Cell backgrounds outside rounded card corners must not hide the grid.
            for (x, y) in [(19.0, 41.0), (19.0, 141.0), (100.0, 161.0)] {
                let index = (y * scale) as usize * width + (x * scale) as usize;
                assert_eq!(
                    ink(&raster, index),
                    ink(&bare, index),
                    "opaque padding at scale {scale}"
                );
            }
            let (x, y) = center(5, 9);
            let index = (y * scale) as usize * width + (x * scale) as usize;
            assert_ne!(
                ink(&raster, index),
                ink(&bare, index),
                "condition interior is opaque"
            );
            let (x, y) = center(4, 2);
            let index = (y * scale) as usize * width + (x * scale) as usize;
            let color = raster.palette.decoded(raster.pixels[index]);
            assert!(
                color[2] > color[0].saturating_add(20),
                "shape antialiasing lost the blue card border at scale {scale}: {color:?}"
            );
        }
    }

    #[test]
    fn minification_keeps_one_pixel_strokes_and_animated_coverage() {
        let source = Rect::new(0, 0, 2, 2);
        let output_rect = Rect::new(0, 0, 1, 1);
        let metrics = Metrics {
            width: 1,
            height: 1,
        };
        let transform = GraphTransform {
            viewport: output_rect,
            scale: 0.5,
            offset_x: 0.0,
            offset_y: 0.0,
        };
        let mut palette = Palette::default();
        let shaft = palette.index([255, 0, 0], false);
        let glow = palette.index([0, 0, 255], true);
        let mut output = [0];
        project(
            &[shaft, glow, 0, 0],
            source,
            &mut output,
            output_rect,
            output_rect,
            transform,
            metrics,
            1,
            &mut palette,
            [0; 3],
            None,
        );
        assert_eq!(palette.colors[output[0] as usize - 1], [25, 0, 0]);
        assert_eq!(palette.glow[output[0] as usize - 1], [0, 0, 25]);
        for (strength, blue) in [(20, 5), (100, 25)] {
            let mut wire = Vec::new();
            palette.write_definitions(&mut wire, strength).unwrap();
            let definition = format!("{};2;25;0;{blue}", output[0]);
            assert!(
                String::from_utf8(wire)
                    .unwrap()
                    .split('#')
                    .any(|entry| entry == definition),
                "projected glow must remain an animated RGB-percent contribution",
            );
        }
    }

    #[test]
    fn combining_sequence_matches_precomposed_glyph_without_losing_neighbor() {
        let mut composed = GraphRaster::new();
        if !composed.available() {
            return;
        }
        let area = Rect::new(0, 0, 6, 2);
        for scale in [1_u16, 3] {
            let transform = GraphTransform {
                viewport: Rect::new(0, 0, area.width * scale, area.height * scale),
                scale: f64::from(scale),
                offset_x: 0.0,
                offset_y: 0.0,
            };
            let make_scene = |text: &str| {
                let mut buffer = Buffer::empty(area);
                buffer.set_string(1, 0, text, CellStyle::default().fg(Color::White));
                let mut scene = Scene::default();
                scene.reset(true);
                scene.clip = area;
                scene.set_graph(buffer, transform);
                scene
            };
            composed
                .render(&[&make_scene("éX")], METRICS, &TERMINAL)
                .unwrap();
            let mut decomposed = GraphRaster::new();
            decomposed
                .render(&[&make_scene("e\u{301}X")], METRICS, &TERMINAL)
                .unwrap();
            let mut bare = GraphRaster::new();
            bare.render(&[&make_scene("eX")], METRICS, &TERMINAL)
                .unwrap();
            assert!(
                (0..composed.pixels.len())
                    .all(|index| ink(&composed, index) == ink(&decomposed, index))
            );
            assert!(
                (0..composed.pixels.len()).any(|index| ink(&composed, index) != ink(&bare, index))
            );
        }
    }

    #[test]
    fn enlarged_popup_buttons_keep_their_outline_around_the_label() {
        let mut raster = GraphRaster::new();
        if !raster.available() {
            return;
        }
        let area = Rect::new(0, 0, 24, 8);
        for scale in [1.25, 2.0] {
            let transform = GraphTransform {
                viewport: Rect::new(0, 0, (24.0 * scale) as u16, (8.0 * scale) as u16),
                scale,
                offset_x: 0.0,
                offset_y: 0.0,
            };
            let mut buffer = Buffer::empty(area);
            buffer.set_string(
                3,
                3,
                "Continue to review",
                CellStyle::default().fg(Color::White),
            );
            let mut scene = Scene::default();
            scene.reset(true);
            scene.clip = area;
            scene.set_graph(buffer, transform);
            scene.buttons.push(super::super::HeaderButton {
                pixel_edges: [0; 4],
                rect: Rect::new(2, 2, 20, 4),
                label: Rect::new(3, 3, 18, 2),
                background: Color::Black,
                border: Color::Rgb(255, 0, 0),
                rounded_left: true,
                rounded_right: true,
                center_contents: false,
            });
            raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
            let stride = usize::from(transform.viewport.width) * METRICS.width as usize;
            let right_edge = (0..raster.pixels.len())
                .filter(|&index| {
                    let color = ink(&raster, index).0;
                    color[0] > color[1].saturating_add(20) && color[0] > color[2].saturating_add(20)
                })
                .map(|index| index % stride)
                .max()
                .unwrap();
            let label_right = (21.0 * f64::from(METRICS.width) * scale) as usize;
            assert!(
                right_edge >= label_right,
                "outline must enclose the enlarged label"
            );
        }
    }

    #[test]
    fn tab_overlay_preserves_native_labels_and_popup_pixels_when_selection_changes() {
        let mut raster = GraphRaster::new();
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = Rect::new(0, 0, 40, 3);
        scene.set_transform(GraphTransform {
            viewport: scene.clip,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        });
        scene.tab_baseline = Some(Color::Magenta);
        scene.tabs.push(super::super::Tab {
            motion: None,
            offset_x: 0,
            clip: scene.clip,
            rect: Rect::new(0, 0, 20, 3),
            label: Rect::new(4, 1, 12, 1),
            active: false,
            fade_left: false,
            background: Color::Rgb(30, 20, 40),
            border: Color::Magenta,
        });
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let stride = 40 * METRICS.width as usize;
        let baseline = 47 * stride + 90;
        let closed_bottom = ink(&raster, baseline);
        for y in 20..40 {
            for x in 36..144 {
                assert_eq!(
                    raster.pixels[y * stride + x],
                    0,
                    "native text must remain visible"
                );
            }
        }
        scene.tabs[0].active = true;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert_ne!(
            ink(&raster, baseline),
            closed_bottom,
            "selection opens the bottom outline"
        );
        scene.tab_exclusion = Rect::new(8, 2, 12, 1);
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        for y in 40..60 {
            for x in 72..180 {
                assert_eq!(
                    raster.pixels[y * stride + x],
                    0,
                    "menu must cover fill and baseline"
                );
            }
        }
        scene.tab_exclusion = Rect::default();
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert_ne!(raster.pixels[baseline], 0, "dismissal restores the tab");
    }

    #[test]
    fn clipped_tab_filter_and_label_have_no_pixels_before_the_left_cutoff() {
        let mut raster = GraphRaster::new();
        let mut scene = Scene::default();
        scene.reset(true);
        scene.set_palette(Some(TERMINAL));
        scene.clip = Rect::new(0, 0, 50, 3);
        scene.tab_baseline = Some(Color::Magenta);
        scene.tabs.push(super::super::Tab {
            motion: None,
            rect: Rect::new(0, 0, 48, 3),
            offset_x: -5,
            clip: Rect::new(4, 0, 44, 3),
            label: Rect::new(4, 1, 40, 1),
            active: true,
            fade_left: true,
            background: Color::Rgb(98, 55, 133),
            border: Color::Magenta,
        });
        let mut buffer = Buffer::empty(scene.clip);
        ratatui::widgets::Paragraph::new("W".repeat(40))
            .style(ratatui::style::Style::default().fg(Color::White))
            .render(scene.tabs[0].label, &mut buffer);
        scene.capture_tab_label(0, &buffer);
        scene.capture_tab_edges(&mut buffer, METRICS);
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let stride = 50 * METRICS.width as usize;
        let cutoff = 4 * METRICS.width as usize;
        for y in 0..(2.35 * f64::from(METRICS.height)).round() as usize {
            for x in 0..=cutoff {
                assert_eq!(
                    raster.pixels[y * stride + x],
                    0,
                    "filtered silhouette or captured glyph leaked before the cutoff"
                );
            }
        }
        assert_eq!(
            buffer[(30, 1)].symbol(),
            "W",
            "unaffected text stays native"
        );
        let visible = |raster: &GraphRaster| {
            (20..40)
                .flat_map(|y| (cutoff..cutoff + 107).map(move |x| y * stride + x))
                .map(|index| decoded_ink(raster, index))
                .collect::<Vec<_>>()
        };
        let before = visible(&raster);
        for cell in &mut scene.tab_edge_cells {
            cell.cell.set_fg(Color::Red);
        }
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert_ne!(
            before,
            visible(&raster),
            "foreground recoloring must change visible captured glyph pixels"
        );
        scene.tab_exclusion = scene.tabs[0].label;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert!(
            visible(&raster).iter().all(Option::is_none),
            "captured glyphs and their layered backgrounds must not overwrite native popups"
        );
    }

    #[test]
    fn captured_normal_glyphs_cannot_overwrite_the_plus_layer() {
        let mut raster = GraphRaster::new();
        let mut scene = Scene::default();
        scene.reset(true);
        scene.set_palette(Some(TERMINAL));
        scene.clip = Rect::new(0, 0, 40, 3);
        scene.tab_baseline = Some(Color::Magenta);
        scene.tabs.push(super::super::Tab {
            motion: None,
            rect: Rect::new(0, 0, 35, 3),
            offset_x: 0,
            clip: scene.clip,
            label: Rect::new(4, 1, 28, 1),
            active: false,
            fade_left: false,
            background: Color::Rgb(50, 20, 80),
            border: Color::Magenta,
        });
        let mut buffer = Buffer::empty(scene.clip);
        ratatui::widgets::Paragraph::new("W".repeat(28))
            .style(ratatui::style::Style::default().fg(Color::White))
            .render(scene.tabs[0].label, &mut buffer);
        scene.capture_tab_label(0, &buffer);
        scene.tabs.push(super::super::Tab {
            motion: None,
            rect: Rect::new(20, 0, 12, 3),
            label: Rect::new(25, 1, 1, 1),
            background: Color::Rgb(20, 70, 30),
            ..scene.tabs[0].clone()
        });
        ratatui::widgets::Paragraph::new("+")
            .style(ratatui::style::Style::default().fg(Color::White))
            .render(scene.tabs[1].label, &mut buffer);
        scene.capture_tab_label(1, &buffer);
        scene.capture_tab_edges(&mut buffer, METRICS);
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let stride = 40 * METRICS.width as usize;
        let before: Vec<_> = (20..40)
            .flat_map(|y| (23 * 9..25 * 9).map(move |x| y * stride + x))
            .map(|index| decoded_ink(&raster, index))
            .collect();
        for cell in scene.tab_edge_cells.iter_mut().filter(|cell| cell.tab == 0) {
            cell.cell.set_symbol(" ");
        }
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let after: Vec<_> = (20..40)
            .flat_map(|y| (23 * 9..25 * 9).map(move |x| y * stride + x))
            .map(|index| decoded_ink(&raster, index))
            .collect();
        assert_eq!(
            before, after,
            "normal text must remain under the opaque + silhouette"
        );
    }

    #[test]
    fn selected_fill_reaches_foreground_plus_without_a_right_fade() {
        let mut raster = GraphRaster::new();
        let mut scene = Scene::default();
        scene.reset(true);
        scene.set_palette(Some(TERMINAL));
        scene.clip = Rect::new(0, 0, 50, 3);
        scene.tab_baseline = Some(Color::Magenta);
        let plus = Rect::new(25, 0, 12, 3);
        scene.tabs.push(super::super::Tab {
            motion: None,
            rect: Rect::new(0, 0, 48, 3),
            offset_x: 0,
            clip: scene.clip,
            label: Rect::default(),
            active: true,
            fade_left: false,
            background: Color::Rgb(100, 20, 80),
            border: Color::Magenta,
        });
        scene.tabs.push(super::super::Tab {
            motion: None,
            rect: plus,
            active: false,
            background: Color::Rgb(20, 100, 30),
            border: Color::Green,
            ..scene.tabs[0].clone()
        });
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        let stride = 50 * METRICS.width as usize;
        let fill = sixel_color::rgb(Palette::percent(
            rgb(scene.tabs[0].background, &TERMINAL).map(f32::from),
        ))
        .rgb;
        let plus_left = usize::from(plus.x) * METRICS.width as usize;
        for y in [15, 25, 35] {
            for x in plus_left - 16..plus_left {
                assert_eq!(
                    decoded_ink(&raster, y * stride + x),
                    Some(fill),
                    "selected fill must stay opaque immediately before +"
                );
            }
        }
        let plus_pixels = |raster: &GraphRaster| {
            (15..40)
                .flat_map(|y| (plus_left + 30..plus_left + 70).map(move |x| y * stride + x))
                .map(|index| decoded_ink(raster, index))
                .collect::<Vec<_>>()
        };
        let before = plus_pixels(&raster);
        scene.tabs[0].background = Color::Rgb(190, 10, 20);
        scene.tabs[0].border = Color::Yellow;
        raster.render(&[&scene], METRICS, &TERMINAL).unwrap();
        assert_eq!(
            before,
            plus_pixels(&raster),
            "foreground + pixels must not depend on hidden selected-tab ink"
        );
    }

    #[test]
    fn cached_gray_and_white_glyph_edges_stay_neutral_in_a_saturated_purple_palette() {
        let mut fonts = Fonts::new();
        let mut text = edge_text::EdgeText::new(&mut fonts.system);
        for (foreground, background, modifier) in [
            (160, [20; 3], Modifier::empty()),
            (255, [20; 3], Modifier::BOLD),
            (220, [34, 33, 40], Modifier::empty()),
            (255, [98, 55, 133], Modifier::BOLD),
        ] {
            let mut palette = Palette::default();
            palette.reserve_gradient([0; 3], [255; 3]);
            palette.reserve_gradient(background, [foreground; 3]);
            for border in [[151, 111, 160], [200, 30, 200], [98, 55, 133]] {
                palette.reserve_gradient(background, border);
            }
            palette.finish_gradients();
            saturate_with_purple(&mut palette);
            let bitmap = text.glyph(&mut fonts.system, &mut fonts.swash, "W", METRICS, modifier);
            let target_at = |coverage: u8| {
                background.map(|value| {
                    f32::from(value) + f32::from(coverage) / 255.0 * f32::from(foreground - value)
                })
            };
            palette.prepare_header_colors(bitmap.pixels.iter().filter_map(|pixel| match *pixel {
                edge_text::GlyphPixel::Mask(coverage) => Some(target_at(coverage)),
                edge_text::GlyphPixel::Color(_) => None,
            }));
            let mut antialiased = false;
            for pixel in &bitmap.pixels {
                let edge_text::GlyphPixel::Mask(coverage) = *pixel else {
                    continue;
                };
                antialiased |= (1..255).contains(&coverage);
                let target = target_at(coverage);
                let index = palette.quantized(target);
                let color = palette.decoded(index);
                if background == [20; 3] {
                    assert_eq!(color, [color[0]; 3], "neutral glyph acquired a border hue");
                }
                for channel in 0..3 {
                    assert!(
                        (f32::from(color[channel]) - target[channel]).abs() <= 2.0 * 255.0 / 100.0,
                        "glyph AA shade no longer follows its foreground/background blend"
                    );
                    assert!(
                        color[channel]
                            >= sixel_color::rgb(
                                background.map(|value| (u16::from(value) * 100 / 255) as u8),
                            )
                            .rgb[channel]
                            && color[channel]
                                <= sixel_color::rgb(
                                    [((u16::from(foreground) * 100 + 254) / 255) as u8; 3],
                                )
                                .rgb[channel],
                        "glyph acquired color outside its intended foreground/background range"
                    );
                }
                assert_eq!(palette.glow[index as usize - 1], [0; 3]);
            }
            assert!(
                antialiased,
                "the cached glyph must exercise fractional mask coverage"
            );
            for endpoint in [background, [foreground; 3]] {
                let index = palette.quantized(endpoint.map(f32::from));
                assert_eq!(
                    palette.decoded(index),
                    sixel_color::rgb(Palette::percent(endpoint.map(f32::from))).rgb,
                    "native foreground/background endpoint shifted"
                );
            }
        }
    }

    fn saturate_with_purple(palette: &mut Palette) {
        for n in 0..1024 {
            palette.mixed([50 + (n % 51) as u8, (n / 51) as u8, 90], [0; 3]);
            if palette.colors.len() == 256 {
                break;
            }
        }
        assert_eq!(palette.colors.len(), 256);
    }

    #[test]
    fn saturated_palette_preserves_each_pixel_of_the_32_pixel_left_fade() {
        let base = TERMINAL[DEFAULT_BACKGROUND];
        let fills = [[34, 33, 40], [98, 55, 133]];
        let border = [200, 30, 200];
        let mut palette = Palette::default();
        palette.reserve_gradient([0; 3], [255; 3]);
        for fill in fills {
            palette.reserve_gradient(base, fill);
            palette.reserve_gradient(fill, [220; 3]);
            palette.reserve_gradient(fill, border);
        }
        palette.reserve_gradient(base, [220; 3]);
        palette.reserve_gradient(base, border);
        palette.finish_gradients();
        saturate_with_purple(&mut palette);
        let mut fonts = Fonts::new();
        let mut text = edge_text::EdgeText::new(&mut fonts.system);
        let bitmap = text.glyph(
            &mut fonts.system,
            &mut fonts.swash,
            "W",
            METRICS,
            Modifier::BOLD,
        );
        let fade = |color: [f32; 3], x: usize| {
            let opacity = x as f32 / 32.0;
            std::array::from_fn(|channel| {
                f32::from(base[channel]) * (1.0 - opacity) + color[channel] * opacity
            })
        };
        let mut samples = Vec::new();
        for fill in fills {
            for x in 0..=32 {
                samples.push(fade(fill.map(f32::from), x));
                samples.push(fade(border.map(f32::from), x));
                for y in 0..bitmap.height {
                    let edge_text::GlyphPixel::Mask(coverage) =
                        bitmap.pixels[y * bitmap.width + x % bitmap.width]
                    else {
                        continue;
                    };
                    let glyph = fill.map(|value| {
                        f32::from(value) + f32::from(coverage) / 255.0 * f32::from(220 - value)
                    });
                    samples.push(fade(glyph, x));
                }
            }
        }
        palette.prepare_header_colors(samples.iter().copied());
        for target in samples {
            let index = palette.quantized(target);
            let actual = palette.decoded(index);
            // Preserve the former two-percent channel bound in decoded RGB units.
            for channel in 0..3 {
                assert!(
                    (f32::from(actual[channel]) - target[channel]).abs() <= 2.0 * 255.0 / 100.0,
                    "composed glyph/fill/outline {target:?} changed hue or acquired a large step: {actual:?}"
                );
            }
            assert_eq!(palette.glow[index as usize - 1], [0; 3]);
        }
        let brightness =
            |color: [f32; 3]| color[0] * 0.2126 + color[1] * 0.7152 + color[2] * 0.0722;
        for endpoint in fills.into_iter().chain([border]) {
            let mut previous = sixel_color::rgb(Palette::percent(base.map(f32::from))).rgb;
            for x in 0..=32 {
                let target = fade(endpoint.map(f32::from), x);
                let index = palette.quantized(target);
                let color = palette.decoded(index);
                let actual = brightness(color.map(f32::from));
                let expected = brightness(target);
                assert!(
                    (actual - expected).abs() <= 0.65 * 255.0 / 100.0,
                    "column {x}: brightness {actual}, expected {expected}"
                );
                assert!(
                    actual + 0.15 * 255.0 / 100.0 >= brightness(previous.map(f32::from)),
                    "column {x}: brightness reversed from {previous:?} to {color:?}"
                );
                for channel in 0..3 {
                    let step = f32::from(endpoint[channel].abs_diff(base[channel])) / 81.6;
                    assert!(
                        f32::from(color[channel].abs_diff(previous[channel]))
                            <= (step.ceil() + 1.0) * 255.0 / 100.0,
                        "column {x}: quantization enlarged a one-pixel step: {previous:?} -> {color:?}"
                    );
                }
                // Every row gets the same shade, not a row-averaged dither.
                for _ in 0..16 {
                    assert_eq!(palette.quantized(target), index);
                }
                if x == 0 || x == 32 {
                    assert_eq!(
                        color,
                        sixel_color::rgb(Palette::percent(target)).rgb,
                        "native endpoint shifted",
                    );
                }
                previous = color;
            }
        }
        assert_eq!(palette.colors.len(), 256);
    }

    #[test]
    fn decoded_normal_left_fade_stays_smooth_amid_competing_glyph_colors() {
        let base = [16, 16, 20];
        let fill = [34, 33, 40];
        let selected = [98, 55, 133];
        let border = [200, 30, 200];
        let mut palette = Palette::default();
        palette.reserve_fade(base, fill);
        palette.reserve_gradient([0; 3], [255; 3]);
        for background in [fill, selected] {
            palette.reserve_gradient(base, background);
            palette.reserve_gradient(background, [220; 3]);
            palette.reserve_gradient(background, border);
        }
        palette.reserve_gradient(base, [220; 3]);
        palette.reserve_gradient(base, border);
        palette.finish_gradients();
        saturate_with_purple(&mut palette);
        let targets: [[f32; 3]; 33] = std::array::from_fn(|x| {
            std::array::from_fn(|channel| {
                f32::from(base[channel])
                    + f32::from(fill[channel] - base[channel]) * x as f32 / 32.0
            })
        });
        let mut fonts = Fonts::new();
        let mut text = edge_text::EdgeText::new(&mut fonts.system);
        let glyph = text.glyph(
            &mut fonts.system,
            &mut fonts.swash,
            "W",
            METRICS,
            Modifier::BOLD,
        );
        let mut samples = targets.to_vec();
        for background in [fill, selected] {
            for x in 0..=32 {
                let opacity = if background == fill {
                    x as f32 / 32.0
                } else {
                    1.0
                };
                let fade = |color: [f32; 3]| {
                    std::array::from_fn(|channel| {
                        color[channel] * opacity + f32::from(base[channel]) * (1.0 - opacity)
                    })
                };
                samples.push(fade(background.map(f32::from)));
                samples.push(fade(border.map(f32::from)));
                for y in 0..glyph.height {
                    let edge_text::GlyphPixel::Mask(coverage) =
                        glyph.pixels[y * glyph.width + x % glyph.width]
                    else {
                        continue;
                    };
                    samples.push(fade(background.map(|channel| {
                        f32::from(channel) + f32::from(coverage) / 255.0 * f32::from(220 - channel)
                    })));
                }
            }
        }
        palette.prepare_header_colors(samples.iter().copied());
        let mut colors = targets.map(|target| palette.decoded(palette.quantized(target)));
        // Zero opacity leaves the native terminal backdrop uncovered rather
        // than painting its slightly darker RGB-percent palette approximation.
        colors[0] = base;
        let luminance = |color: [u8; 3]| {
            f32::from(color[0]) * 0.2126
                + f32::from(color[1]) * 0.7152
                + f32::from(color[2]) * 0.0722
        };
        for (x, pair) in colors.windows(2).enumerate() {
            assert_ne!(
                pair[0],
                pair[1],
                "fixed shade plateau at columns {x}..{}",
                x + 1
            );
            let step = luminance(pair[1]) - luminance(pair[0]);
            assert!(
                step > 0.0,
                "brightness reversed at column {}: {pair:?}",
                x + 1
            );
            assert!(
                step <= 1.3,
                "visible luminance jump at column {}: {step}",
                x + 1
            );
        }
        for (column, endpoint) in [(0, base), (32, fill)] {
            let percent = Palette::percent(endpoint.map(f32::from));
            let index = palette.quantized(targets[column]);
            assert_eq!(palette.decoded(index), sixel_color::rgb(percent).rgb);
            let mut output = Vec::new();
            palette.write_definitions(&mut output, 100).unwrap();
            assert!(
                String::from_utf8(output).unwrap().contains(&format!(
                    "#{index};2;{};{};{}",
                    percent[0], percent[1], percent[2],
                )),
                "opaque endpoint must retain its authored RGB-percent definition",
            );
        }
        let mut output = Vec::new();
        palette.write_definitions(&mut output, 100).unwrap();
        let definitions = String::from_utf8(output).unwrap();
        assert!(
            definitions
                .split('#')
                .skip(1)
                .any(|entry| entry.split(';').nth(1) == Some("1")),
            "sub-percent shades must reach the actual SIXEL stream",
        );
    }

    #[test]
    fn preparing_header_shades_cannot_recolor_existing_graph_or_header_pixels() {
        let mut palette = Palette::default();
        let base = [11, 17, 23];
        let fill = [98, 55, 133];
        palette.reserve_gradient(base, fill);
        palette.finish_gradients();
        let mut graph = Vec::new();
        for n in 0_u16..128 {
            let solid = [n % 101, (n * 3) % 101, (n * 7) % 101].map(|value| value as u8);
            let glow = [n % 17, n % 13, n % 11].map(|value| value as u8);
            let index = palette.mixed(solid, glow);
            graph.push((
                index,
                palette.colors[index as usize - 1],
                palette.glow[index as usize - 1],
            ));
        }
        let targets: Vec<[f32; 3]> = (0..=32)
            .map(|x| {
                std::array::from_fn(|channel| {
                    f32::from(base[channel])
                        + (f32::from(fill[channel]) - f32::from(base[channel])) * x as f32 / 32.0
                })
            })
            .collect();
        let midpoint = Palette::percent(targets[16]);
        let aliased = palette.mixed(midpoint, [0; 3]);
        graph.push((
            aliased,
            palette.colors[aliased as usize - 1],
            palette.glow[aliased as usize - 1],
        ));
        palette.prepare_header_colors(targets.iter().copied());
        let decoded_midpoint = palette.decoded(palette.quantized(targets[16]));
        assert!(
            decoded_midpoint
                .into_iter()
                .zip(targets[16])
                .all(|(actual, target)| (f32::from(actual) - target).abs() <= 1.5),
            "a saturated graph fallback alias replaced the prepared shade: {decoded_midpoint:?}"
        );
        let first: Vec<_> = targets
            .iter()
            .map(|&color| palette.quantized(color))
            .collect();
        let colors: Vec<_> = first.iter().map(|&index| palette.decoded(index)).collect();
        palette.prepare_header_colors([[255.0, 0.0, 0.0], [0.0, 255.0, 0.0]]);
        assert_eq!(
            first
                .iter()
                .map(|&index| palette.decoded(index))
                .collect::<Vec<_>>(),
            colors,
            "a later scene recolored emitted header pixels"
        );
        for (index, solid, glow) in graph {
            assert_eq!(
                palette.colors[index as usize - 1],
                solid,
                "graph solid shifted"
            );
            assert_eq!(palette.glow[index as usize - 1], glow, "graph glow shifted");
        }
        for (target, index) in targets.iter().copied().zip(first) {
            assert_eq!(
                palette.quantized(target),
                index,
                "mapping changed between scenes"
            );
        }
        assert_eq!(palette.colors.len(), 256);
        palette.clear();
        palette.reserve_gradient(base, fill);
        palette.finish_gradients();
        palette.prepare_header_colors(targets);
        let later_target = [83.25, 26.75, 129.5];
        let before = palette.quantized(later_target);
        palette.mixed(Palette::percent(later_target), [0; 3]);
        assert_eq!(
            palette.quantized(later_target),
            before,
            "later graph allocation changed the frozen header mapping"
        );
    }

    #[test]
    fn repeated_header_inputs_keep_color_families_after_memo_overflow() {
        // Fill the raw-input memo cheaply: distinct out-of-range red values
        // share one clamped off-ramp shade. Later colors must use fallback.
        let prefix = || (0..16384).map(|i| [300.0 + i as f32 / 256.0, 16.0, 32.0]);
        let off_ramp = [300.0, 100.0, 100.0];
        let on_ramp = [255.0, 100.0, 100.0];
        let separator = [7.0, 17.0, 27.0];
        let render = |tail: [[f32; 3]; 6]| {
            let mut palette = Palette::default();
            palette.reserve_gradient([255, 0, 0], [255, 200, 200]);
            palette.finish_gradients();
            palette.prepare_header_colors(prefix().chain(tail));
            let mut definitions = Vec::new();
            palette.write_definitions(&mut definitions, 100).unwrap();
            (palette.decoded(palette.quantized(on_ramp)), definitions)
        };
        // These adjacent raw inputs clamp to the same RGB but belong to
        // different hue families. Suppressing by clamped equality loses one.
        let adjacent = render([off_ramp, off_ramp, on_ramp, on_ramp, separator, separator]);
        let separated = render([off_ramp, separator, off_ramp, separator, on_ramp, on_ramp]);
        assert_eq!(adjacent, separated);
        assert_eq!(adjacent.0, sixel_color::encode(on_ramp).rgb);
    }

    #[test]
    fn prepared_color_mapping_tracks_new_palettes_and_unprepared_colors() {
        let mut palette = Palette::default();
        let old_fill = [98, 55, 133];
        palette.reserve_gradient([11, 17, 23], old_fill);
        palette.finish_gradients();
        palette.prepare_header_colors([old_fill.map(f32::from)]);
        assert_eq!(
            palette.decoded(palette.quantized(old_fill.map(f32::from))),
            sixel_color::rgb(Palette::percent(old_fill.map(f32::from))).rgb,
        );

        palette.clear();
        palette.reserve_gradient([0; 3], [255; 3]);
        palette.finish_gradients();
        let new_target = [70.0, 52.0, 114.0];
        palette.prepare_header_colors([new_target]);
        let expected = sixel_color::encode(new_target).rgb;
        for target in [old_fill.map(f32::from), new_target, [69.0, 51.0, 113.0]] {
            assert_eq!(
                palette.decoded(palette.quantized(target)),
                expected,
                "old and later colors must use the current frozen palette",
            );
        }
    }

    #[test]
    fn baseline_stays_fixed_away_from_tab_junctions_and_the_left_cutoff() {
        for metrics in [
            METRICS,
            Metrics {
                width: 13,
                height: 30,
            },
        ] {
            let mut raster = GraphRaster::new();
            let mut scene = Scene::default();
            scene.reset(true);
            scene.clip = Rect::new(0, 0, 40, 3);
            let muted = Color::Rgb(60, 40, 70);
            scene.tab_baseline = Some(muted);
            scene.tabs.push(super::super::Tab {
                motion: None,
                offset_x: 0,
                clip: Rect::new(2, 0, 36, 3),
                rect: Rect::new(10, 0, 20, 3),
                label: Rect::default(),
                active: false,
                fade_left: true,
                background: Color::Rgb(11, 17, 23),
                border: Color::Rgb(220, 160, 230),
            });
            let expected =
                sixel_color::rgb(Palette::percent(rgb(muted, &TERMINAL).map(f32::from))).rgb;
            let stride = 40 * metrics.width as usize;
            let y = (f64::from(metrics.height) * 2.35).round() as usize;
            for offset in [-15, -8, 0, 12, 25] {
                for selected in [false, true] {
                    scene.tabs[0].offset_x = offset;
                    scene.tabs[0].active = selected;
                    raster.render(&[&scene], metrics, &TERMINAL).unwrap();
                    let left = ((10 + offset) * metrics.width).max(2 * metrics.width);
                    let right = ((30 + offset) * metrics.width).min(38 * metrics.width);
                    let neighborhood = (3 * metrics.width).max(32);
                    let junctions = [
                        (10 + offset) * metrics.width,
                        (30 + offset) * metrics.width,
                        2 * metrics.width,
                    ];
                    for x in 0..stride {
                        // Junction continuity and the clipped-left fade have
                        // separate pixel-level tests in tab_raster. Retain the
                        // fixed rail position and selected gap away from them.
                        if junctions
                            .iter()
                            .any(|&junction| (x as i32 - junction).abs() <= neighborhood)
                        {
                            continue;
                        }
                        let color = decoded_ink(&raster, y * stride + x);
                        if selected && (left..right).contains(&(x as i32)) {
                            assert_ne!(
                                color,
                                Some(expected),
                                "selected tab must keep the rail gap away from its feet"
                            );
                        } else {
                            assert_eq!(
                                color,
                                Some(expected),
                                "rail must remain opaque and fixed away from color transitions"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "four_way_contract.rs"]
mod four_way_contract;
