//! Terminal graphics: legacy connector overlays and uniformly transformed DAG scenes.
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use std::{
    collections::HashMap,
    io::{self, Write},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[path = "graph_raster.rs"]
mod graph_raster;

// ANSI slots and terminal defaults are distinct (for example in Catppuccin).
const DEFAULT_FOREGROUND: usize = 16;
const DEFAULT_BACKGROUND: usize = 17;
pub(super) type TerminalPalette = [[u8; 3]; 18];

/// One affine mapping for the complete canonical DAG, including its text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GraphTransform {
    pub viewport: Rect,
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
}
impl GraphTransform {
    pub fn point(self, x: f64, y: f64) -> (f64, f64) {
        (
            f64::from(self.viewport.x) + self.offset_x + self.scale * x,
            f64::from(self.viewport.y) + self.offset_y + self.scale * y,
        )
    }

    pub fn inverse(self, x: f64, y: f64) -> (f64, f64) {
        (
            (x - f64::from(self.viewport.x) - self.offset_x) / self.scale,
            (y - f64::from(self.viewport.y) - self.offset_y) / self.scale,
        )
    }

    pub fn rect(self, source: Rect) -> Rect {
        if source.is_empty() || !self.valid() {
            return Rect::default();
        }
        let (left, top) = self.point(f64::from(source.x), f64::from(source.y));
        let (right, bottom) = self.point(f64::from(source.right()), f64::from(source.bottom()));
        let left = left.floor().max(f64::from(self.viewport.x));
        let top = top.floor().max(f64::from(self.viewport.y));
        let right = right.ceil().min(f64::from(self.viewport.right()));
        let bottom = bottom.ceil().min(f64::from(self.viewport.bottom()));
        if right <= left || bottom <= top {
            return Rect::default();
        }
        Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        )
    }

    fn valid(self) -> bool {
        self.scale.is_finite()
            && self.scale > 0.0
            && self.offset_x.is_finite()
            && self.offset_y.is_finite()
    }
}

const GAP: i32 = 3;
// Physical pixel radii, deliberately independent of terminal cell aspect ratio.
const ROUTE_HALO_RADIUS: i32 = 6;
const BORDER_HALO_RADIUS: i32 = 2;
const SHIMMER_PERIOD_MS: u128 = 1_800;

fn shimmer_strength(elapsed: u128) -> u16 {
    let phase = (elapsed % SHIMMER_PERIOD_MS) * 28 / SHIMMER_PERIOD_MS;
    let pulse = if phase <= 14 { phase } else { 28 - phase };
    18 + pulse as u16
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Horizontal,
    HorizontalTop,
    Vertical,
    UpperHalf,
    LowerHalf,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Cross,
    TeeLeft,
    TeeRight,
    TeeUp,
    TeeDown,
    Right,
    Left,
    Down,
    Up,
    Portal,
    FocusedPortal,
    PortalExit,
    PortalEntry,
}
impl Shape {
    fn parse(symbol: &str) -> Option<Self> {
        Some(match symbol {
            "─" => Self::Horizontal,
            "▔" => Self::HorizontalTop,
            "│" => Self::Vertical,
            "╵" => Self::UpperHalf,
            "╷" => Self::LowerHalf,
            "╭" => Self::TopLeft,
            "╮" => Self::TopRight,
            "╰" => Self::BottomLeft,
            "╯" => Self::BottomRight,
            "┼" => Self::Cross,
            "├" => Self::TeeRight,
            "┤" => Self::TeeLeft,
            "┬" => Self::TeeDown,
            "┴" => Self::TeeUp,
            "▶" => Self::Right,
            "◀" => Self::Left,
            "▼" => Self::Down,
            "▲" => Self::Up,
            "⬮" => Self::Portal,
            "╴" => Self::PortalExit,
            "╶" => Self::PortalEntry,
            _ => return None,
        })
    }
    fn head(self) -> bool {
        matches!(self, Self::Right | Self::Left | Self::Down | Self::Up)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Departure {
    #[default]
    None,
    Right,
    Left,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    x: i32,
    y: i32,
    shape: Shape,
    color: Color,
    sequential: bool,
    departure: Departure,
    halo_radius: i32,
    halo_color: Color,
    clip: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Tab {
    pub rect: Rect,
    pub offset_x: i32,
    pub motion: Option<TabMotion>,
    pub clip: Rect,
    pub label: Rect,
    pub active: bool,
    pub fade_left: bool,
    pub background: Color,
    pub border: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TabMotion {
    pub pixel_offset_x: i32,
    /// Unclipped cell origin of a label captured in its own local buffer.
    pub label_origin_x: i32,
}

pub(super) const TAB_FADE_PIXELS: u32 = 32;

impl Tab {
    /// The only tab opacity effect is the short left viewport fade.
    pub fn clip_opacity(&self, pixel_x: i32, _pixel_y: i32, metrics: Metrics) -> f32 {
        if self.fade_left {
            ((pixel_x - i32::from(self.clip.x) * metrics.width) as f32 / TAB_FADE_PIXELS as f32)
                .clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    pub fn opacity_row(&self, pixel_y: i32, metrics: Metrics) -> impl Fn(i32) -> f32 + '_ {
        move |pixel_x| self.clip_opacity(pixel_x, pixel_y, metrics)
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct TabEdgeCell {
    pub tab: usize,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub cell: ratatui::buffer::Cell,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct HeaderButton {
    pub rect: Rect,
    pub label: Rect,
    /// Physical-pixel deltas to the left, top, right and bottom of the
    /// silhouette. The cell-aligned label slot and hit rectangle do not move.
    pub pixel_edges: [i32; 4],
    /// Center rasterized icon/text ink together without moving the hit rectangle.
    pub center_contents: bool,
    pub background: Color,
    pub border: Color,
    pub rounded_left: bool,
    pub rounded_right: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IconKind {
    Save,
    Document,
    Calendar,
    FastForward,
    Database,
    ChevronLeft,
    Load,
    Kanban,
    Graph,
    Bot,
    /// Agents overview heading, at 80% of the regular heading icon size.
    BotCompact,
    TaskLoop,
    TaskPerson,
    TaskMessage,
    Coffee,
    Keyboard,
    New,
    Connect,
    Edit,
    Target,
    Duplicate,
    Layers,
    Cube,
    Delete,
    Orchestrate,
    Refresh,
    Search,
    RotateClockwise,
    RotateCounterclockwise,
    Broom,
    Completion(u8),
    /// Filled elapsed-time wedge; None visibly marks unknown interval timing.
    UsagePie(Option<u8>),
    Radio(bool),
    Checkbox(bool),
    ColorSwatch,
    Decisions,
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Icon {
    pub rect: Rect,
    pub kind: IconKind,
    /// Use the AGENTS heading scale within the supplied bounds, not toolbar sizing.
    pub heading: bool,
    pub color: Color,
    /// Optional left/right ink endpoints; geometry masks remain color-independent.
    pub gradient: Option<[Color; 2]>,
    pub background: Color,
}

/// Selected menu hierarchy, rendered with the configured terminal font.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MenuLabel {
    pub rect: Rect,
    /// Physical-pixel y translation within the label's cell rectangle.
    pub pixel_offset_y: i32,
    pub text: Arc<str>,
    pub color: Color,
    pub column_colors: Option<Arc<[Color]>>,
    pub background: Color,
    pub scale_percent: u16,
    /// Use tighter tracking and a half-cell leading inset without changing face weight.
    pub compact_heading: bool,
}

impl MenuLabel {
    /// Ordinary menu face at its configured advance and line height.
    pub(super) fn regular(rect: Rect, text: &str, color: Color, background: Color) -> Self {
        Self { rect, text: Arc::from(text), color, background, pixel_offset_y: 0,
            column_colors: None, scale_percent: 100, compact_heading: false }
    }
}

/// Canonical cell allocation. Borders run through the centers of its outer cells.
/// The raster, fill mask and route attachments all use these same bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GraphBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl GraphBounds {
    fn pixels(self, metrics: Metrics, origin: (i32, i32)) -> (f64, f64, f64, f64) {
        let cx = f64::from((metrics.width - 1) / 2) + 0.5;
        let cy = f64::from((metrics.height - 1) / 2) + 0.5;
        let left = f64::from(self.x - origin.0) * f64::from(metrics.width) + cx;
        let top = f64::from(self.y - origin.1) * f64::from(metrics.height) + cy;
        (
            left,
            top,
            left + f64::from(self.width - 1) * f64::from(metrics.width),
            top + f64::from(self.height - 1) * f64::from(metrics.height),
        )
    }

    fn rounded_radius(self, metrics: Metrics) -> f64 {
        f64::from(
            ((metrics.width - 1) / 2)
                .min((metrics.height - 1) / 2)
                .min(4),
        )
        .min(f64::from((self.width - 1) * metrics.width) * 0.5)
        .min(f64::from((self.height - 1) * metrics.height) * 0.5)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GraphBox {
    pub bounds: GraphBounds,
    pub background: Color,
    /// Compound phase backgrounds sit below their internal sequence arrows.
    pub behind_edges: bool,
}

/// Title disclosure is projected once, then stroked at output resolution.
/// Its minimum width uses only the marker and its existing following space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GraphDisclosure {
    pub source: Rect,
    pub expanded: bool,
    pub color: Color,
}

impl GraphDisclosure {
    pub fn screen_bounds(self, transform: GraphTransform) -> (f64, f64, f64, f64) {
        let (x, y) = transform.point(f64::from(self.source.x), f64::from(self.source.y));
        let width = (transform.scale * 0.6).max(0.5);
        let height = (transform.scale * 0.45).max(0.25);
        let left = x + (transform.scale - width).max(0.0) * 0.5;
        let top = y + (transform.scale - height) * 0.5;
        (left, top, left + width, top + height)
    }

    pub fn hit_rect(self, transform: GraphTransform) -> Rect {
        let (left, top, right, bottom) = self.screen_bounds(transform);
        let left = left.floor().max(f64::from(transform.viewport.x));
        let top = top.floor().max(f64::from(transform.viewport.y));
        let right = right.ceil().min(f64::from(transform.viewport.right()));
        let bottom = bottom.ceil().min(f64::from(transform.viewport.bottom()));
        if right <= left || bottom <= top {
            return Rect::default();
        }
        Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        )
    }
}

/// Adjacent lane strips extend to the viewport on their unbounded ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GraphLane {
    pub start: Option<i32>,
    pub end: Option<i32>,
    pub horizontal: bool,
    pub color: Color,
}

/// Screen-space lane chrome. Identity storage belongs to the cached DAG layout;
/// only the visible cross-axis projection changes while the camera moves.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GraphLaneHeader {
    pub viewport: Rect,
    /// Selected headers retain their pinned drop target; only their paint moves.
    pub selected_offset: Option<(i32, i32)>,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub center: f64,
    pub horizontal: bool,
    pub color: Color,
    pub label: std::sync::Arc<str>,
    pub columns: usize,
    pub compact_label: std::sync::Arc<str>,
    pub compact_columns: usize,
}

impl GraphLaneHeader {
    /// Keep normal font size and drop the model before a full identity clips.
    /// Horizontal identities stay centered even in partially visible lanes;
    /// vertical compact identities stay inside the band where possible.
    /// Coordinates follow the label's reading direction, including rotated rows.
    pub fn caption(
        &self,
        center: i32,
        extent: i32,
        full_width: i32,
        compact_width: i32,
        padding: i32,
    ) -> (&std::sync::Arc<str>, i32, i32) {
        let full_left = center.saturating_sub(full_width / 2);
        let right = extent.saturating_sub(padding);
        if full_left >= padding && full_left.saturating_add(full_width) <= right {
            (&self.label, full_left, full_width)
        } else {
            let left = center.saturating_sub(compact_width / 2);
            let left = if self.horizontal {
                left
            } else {
                left.clamp(padding, right.saturating_sub(compact_width).max(padding))
            };
            (&self.compact_label, left, compact_width)
        }
    }

    pub fn bounds(&self) -> (f64, f64, f64, f64) {
        let viewport = self.viewport;
        if self.horizontal {
            (
                f64::from(viewport.x),
                self.start
                    .unwrap_or(f64::from(viewport.y))
                    .max(f64::from(viewport.y)),
                f64::from(viewport.x.saturating_add(3).min(viewport.right())),
                self.end
                    .unwrap_or(f64::from(viewport.bottom()))
                    .min(f64::from(viewport.bottom())),
            )
        } else {
            (
                self.start
                    .unwrap_or(f64::from(viewport.x))
                    .max(f64::from(viewport.x)),
                f64::from(viewport.y),
                self.end
                    .unwrap_or(f64::from(viewport.right()))
                    .min(f64::from(viewport.right())),
                f64::from(viewport.y.saturating_add(2).min(viewport.bottom())),
            )
        }
    }

    pub fn hit_rect(&self) -> Rect {
        let (left, top, right, bottom) = self.bounds();
        if right <= left || bottom <= top {
            return Rect::default();
        }
        Rect::new(
            left.floor() as u16,
            top.floor() as u16,
            (right.ceil() - left.floor()) as u16,
            (bottom.ceil() - top.floor()) as u16,
        )
    }
}

#[derive(Default)]
pub(super) struct Scene {
    pub enabled: bool,
    pub clip: Rect,
    pub output_clip: Option<Rect>,
    /// Paint a whole-screen opaque image without scrolling at the last row.
    pub fixed_screen: bool,
    cells: Vec<Cell>,
    pub elapsed_ms: u128,
    graph_buffer: Option<Buffer>,
    transform: Option<GraphTransform>,
    pub graph_grid: bool,
    /// Pure camera motion: skip snapshotting a world that is about to move.
    pub transient_pan: bool,
    pub graph_boxes: Vec<GraphBox>,
    pub graph_lanes: Vec<GraphLane>,
    /// Outer ordinary Graph frame; chrome extends to its border-cell centers.
    pub graph_frame: Option<Rect>,
    pub graph_lane_headers: Vec<GraphLaneHeader>,
    pub graph_disclosures: Vec<GraphDisclosure>,
    graph_dimmed: bool,
    palette: Option<TerminalPalette>,
    pub faded_node: Option<Rect>,
    pub overlay: bool,
    pub native_overlay: bool,
    pub tabs: Vec<Tab>,
    pub tab_edge_cells: Vec<TabEdgeCell>,
    pub buttons: Vec<HeaderButton>,
    pub icons: Vec<Icon>,
    pub menu_labels: Vec<MenuLabel>,
    pub tab_baseline: Option<Color>,
    pub tab_exclusion: Rect,
    /// Terminal-owned text; protect its glyphs without cutting background pixels.
    pub native_text: Rect,
    /// Pinned menu region whose captions use the terminal's own typeface.
    /// Unlike `native_text` (the editable viewport), blank cells retain pixel chrome.
    pub native_captions: Rect,
    /// An independently scrolling, opaque list in a fixed native-caption page.
    pub scroll_region: Rect,
}
impl Scene {
    /// Empty scenes have no bounds; Rect::union would include the origin.
    pub fn extend_clip(&mut self, rect: Rect) -> Rect {
        if !rect.is_empty() {
            self.clip = if self.clip.is_empty() { rect } else { self.clip.union(rect) };
        }
        self.clip
    }

    pub fn reset(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.clip = Rect::default();
        self.output_clip = None;
        self.fixed_screen = false;
        self.cells.clear();
        self.tabs.clear();
        self.tab_edge_cells.clear();
        self.buttons.clear();
        self.icons.clear();
        self.menu_labels.clear();
        self.tab_baseline = None;
        self.tab_exclusion = Rect::default();
        self.native_text = Rect::default();
        self.native_captions = Rect::default();
        self.scroll_region = Rect::default();
        if let Some(buffer) = &mut self.graph_buffer {
            // Keep the allocation, not the previous scope's drawable contents.
            buffer.resize(Rect::default());
        }
        self.transform = None;
        self.graph_grid = false;
        self.transient_pan = false;
        self.graph_boxes.clear();
        self.graph_lanes.clear();
        self.graph_frame = None;
        self.graph_lane_headers.clear();
        self.graph_disclosures.clear();
        self.graph_dimmed = false;
        self.faded_node = None;
        self.overlay = false;
        self.native_overlay = false;
    }
    pub fn set_palette(&mut self, palette: Option<TerminalPalette>) {
        self.palette = palette;
    }

    pub fn secondary_foreground(&self) -> Color {
        let Some(palette) = self.palette else {
            return Color::Gray;
        };
        let [r, g, b] = std::array::from_fn(|i| {
            ((3 * u16::from(palette[DEFAULT_FOREGROUND][i])
                + u16::from(palette[DEFAULT_BACKGROUND][i]))
                / 4) as u8
        });
        Color::Rgb(r, g, b)
    }

    pub(super) fn fade_tooltip(&mut self, buffer: &mut Buffer, rect: Rect, progress: f32) {
        let Some(palette) = self.palette.as_ref() else {
            // Without terminal color replies only ANSI dim is theme-independent.
            self.dim_backdrop(buffer, rect);
            return;
        };
        let fade = |color| {
            let ink = rgb(color, palette);
            let [r, g, b] = std::array::from_fn(|i| {
                let start = f32::from(ink[i]);
                (start + (f32::from(palette[DEFAULT_BACKGROUND][i]) - start) * progress).round() as u8
            });
            Color::Rgb(r, g, b)
        };
        let text = fade(Color::Reset);
        let border = fade(Color::DarkGray);
        if let Some(button) = self.buttons.last_mut().filter(|b| b.rect == rect) {
            button.border = border;
        }
        let area = if self.enabled { rect.inner(ratatui::layout::Margin::new(1, 1)) } else { rect };
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let cell = &mut buffer[(x, y)];
                if cell.modifier.contains(Modifier::REVERSED) {
                    cell.bg = border;
                } else {
                    cell.fg = if cell.fg == Color::DarkGray { border } else { text };
                }
            }
        }
    }

    /// Preserve each layer's original text before a later tab overwrites cells.
    pub fn capture_tab_label(&mut self, index: usize, buffer: &Buffer) {
        if !self.enabled || self.palette.is_none() {
            return;
        }
        let label = self.tabs[index].label.intersection(buffer.area);
        for y in label.y..label.bottom() {
            let mut x = label.x;
            while x < label.right() {
                let cell = &buffer[(x, y)];
                let width = (cell.symbol().width().max(1) as u16).min(label.right() - x);
                self.tab_edge_cells.push(TabEdgeCell {
                    tab: index,
                    x,
                    y,
                    width,
                    cell: cell.clone(),
                });
                x += width;
            }
        }
    }

    /// Moving labels retain complete glyphs on both sides of the viewport cut.
    pub fn capture_moving_tab_label(&mut self, index: usize, buffer: &Buffer) {
        if !self.enabled || self.palette.is_none() {
            return;
        }
        let mut x = buffer.area.x;
        while x < buffer.area.right() {
            let cell = &buffer[(x, buffer.area.y)];
            let width = (cell.symbol().width().max(1) as u16).min(buffer.area.right() - x);
            self.tab_edge_cells.push(TabEdgeCell {
                tab: index,
                x: x - buffer.area.x,
                y: self.tabs[index].label.y,
                width,
                cell: cell.clone(),
            });
            x += width;
        }
    }

    /// Rasterize only fading or overlapping glyphs; all other text stays native.
    pub fn capture_tab_edges(&mut self, buffer: &mut Buffer, metrics: Metrics) {
        if !self.enabled || self.palette.is_none() {
            self.tab_edge_cells.clear();
            return;
        }
        if self.tab_edge_cells.is_empty() {
            for index in 0..self.tabs.len() {
                self.capture_tab_label(index, buffer);
            }
        }
        self.tab_edge_cells.retain(|cell| {
            let tab = &self.tabs[cell.tab];
            if tab.motion.is_some() {
                return true;
            }
            let left = i32::from(cell.x) * metrics.width;
            let right = i32::from(cell.x + cell.width) * metrics.width - 1;
            let top = i32::from(cell.y) * metrics.height;
            let bottom = top + metrics.height - 1;
            [top, bottom].into_iter().any(|y| {
                tab.clip_opacity(left, y, metrics) < 1.0
                    || tab.clip_opacity(right, y, metrics) < 1.0
            }) || self.tabs.iter().enumerate().any(|(index, other)| {
                if index == cell.tab {
                    return false;
                }
                let shift = other.motion.map_or(0, |motion| motion.pixel_offset_x);
                let other_left = ((i32::from(other.rect.x) + other.offset_x) * metrics.width
                    + shift)
                    .max(i32::from(other.clip.x) * metrics.width);
                let other_right =
                    ((i32::from(other.rect.right()) + other.offset_x) * metrics.width + shift)
                        .min(i32::from(other.clip.right()) * metrics.width);
                left < other_right
                    && right + 1 > other_left
                    && cell.y >= other.rect.y
                    && cell.y < other.rect.bottom()
            })
        });
        for cell in &self.tab_edge_cells {
            if self.tabs[cell.tab].motion.is_some() {
                continue;
            }
            for column in cell.x..cell.x + cell.width {
                buffer[(column, cell.y)]
                    .set_symbol(" ")
                    .set_bg(Color::Reset);
            }
        }
    }

    pub fn dim_backdrop(&self, buffer: &mut Buffer, rect: Rect) {
        if self.palette.is_some() {
            self.shade_cells(buffer, rect, true);
        } else {
            // Text-only terminals without palette replies still have a dim
            // rendition; do not guess their foreground/background RGB values.
            let rect = rect.intersection(buffer.area);
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    buffer[(x, y)].modifier.insert(Modifier::DIM);
                }
            }
        }
    }

    /// Resolve terminal defaults separately from ANSI slots. No guessed theme
    /// or arbitrary DIM modifier can implement a half-opacity source.
    pub fn fade_cells(&self, buffer: &mut Buffer, rect: Rect) {
        self.shade_cells(buffer, rect, false);
    }

    fn shade_cells(&self, buffer: &mut Buffer, rect: Rect, modal: bool) {
        let Some(palette) = self.palette else {
            return;
        };
        let backdrop = palette[DEFAULT_BACKGROUND];
        let rect = rect.intersection(buffer.area);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let cell = &mut buffer[(x, y)];
                let mut foreground = rgb(cell.fg, &palette);
                let mut background = if cell.bg == Color::Reset {
                    backdrop
                } else {
                    rgb(cell.bg, &palette)
                };
                if cell.modifier.contains(Modifier::REVERSED) {
                    std::mem::swap(&mut foreground, &mut background);
                }
                if cell.modifier.contains(Modifier::DIM) {
                    foreground = foreground.map(|channel| channel / 2);
                }
                let blend = |color: [u8; 3]| {
                    let [r, g, b] = if modal {
                        modal_rgb(color, backdrop)
                    } else {
                        half_rgb(color, backdrop)
                    };
                    Color::Rgb(r, g, b)
                };
                cell.fg = blend(foreground);
                cell.bg = blend(background);
                cell.modifier.remove(Modifier::DIM | Modifier::REVERSED);
            }
        }
    }

    /// Dim the underlying vector scenes before a native modal is painted.
    /// Exclusion still belongs to the modal, so graph glyph erasure cannot
    /// consume its text or border cells.
    pub fn dim(&mut self) {
        let Some(palette) = self.palette else {
            return;
        };
        let backdrop = palette[DEFAULT_BACKGROUND];
        let fade = |color: Color| {
            let [r, g, b] = modal_rgb(rgb(color, &palette), backdrop);
            Color::Rgb(r, g, b)
        };
        let fade_background = |color: Color| {
            if color == Color::Reset {
                let [r, g, b] = modal_rgb(backdrop, backdrop);
                Color::Rgb(r, g, b)
            } else {
                fade(color)
            }
        };
        self.graph_dimmed = true;
        for card in &mut self.graph_boxes {
            card.background = fade_background(card.background);
        }
        for cell in &mut self.cells {
            cell.color = fade(cell.color);
            cell.halo_color = fade(cell.halo_color);
        }
        for tab in &mut self.tabs {
            tab.background = fade_background(tab.background);
            tab.border = fade(tab.border);
        }
        for edge in &mut self.tab_edge_cells {
            edge.cell.fg = fade(edge.cell.fg);
            edge.cell.bg = fade_background(edge.cell.bg);
        }
        for button in &mut self.buttons {
            button.background = fade_background(button.background);
            button.border = fade(button.border);
        }
        for icon in &mut self.icons {
            icon.color = fade(icon.color);
            icon.gradient = icon.gradient.map(|colors| colors.map(fade));
            icon.background = fade_background(icon.background);
        }
        self.tab_baseline = self.tab_baseline.map(fade);
        if let Some(buffer) = &mut self.graph_buffer {
            for cell in &mut buffer.content {
                cell.fg = fade(cell.fg);
                if !self.graph_grid || cell.bg != Color::Reset {
                    cell.bg = fade_background(cell.bg);
                }
            }
        }
    }

    pub fn opaque_background(&self, buffer: &mut Buffer) {
        let Some(palette) = self.palette else {
            return;
        };
        let [r, g, b] = palette[DEFAULT_BACKGROUND];
        for cell in &mut buffer.content {
            if cell.bg == Color::Reset {
                cell.bg = Color::Rgb(r, g, b);
            }
        }
    }
    pub fn take_graph_buffer(&mut self) -> Buffer {
        self.graph_buffer
            .take()
            .unwrap_or_else(|| Buffer::empty(Rect::default()))
    }

    pub fn set_graph(&mut self, buffer: Buffer, transform: GraphTransform) {
        self.graph_buffer = Some(buffer);
        self.set_transform(transform);
    }

    pub fn set_transform(&mut self, transform: GraphTransform) {
        self.transform = Some(transform);
    }

    pub fn graph_transform(&self) -> Option<GraphTransform> {
        self.transform
    }

    #[cfg(test)]
    pub fn clip_to(&mut self, clip: Rect) {
        self.output_clip = Some(self.physical_clip().intersection(clip));
    }

    fn physical_clip(&self) -> Rect {
        self.output_clip.unwrap_or_else(|| {
            self.graph_frame.unwrap_or_else(|| {
                self.transform
                    .map_or(self.clip, |transform| transform.viewport)
            })
        })
    }
    pub fn cell(
        &mut self,
        x: i32,
        y: i32,
        symbol: &str,
        color: Color,
        sequential: bool,
        departure: Departure,
    ) -> bool {
        if !self.enabled
            || x < i32::from(self.clip.x) - 1
            || y < i32::from(self.clip.y) - 1
            || x > i32::from(self.clip.right())
            || y > i32::from(self.clip.bottom())
        {
            return false;
        }
        if let Some(shape) = Shape::parse(symbol) {
            self.cells.push(Cell {
                x,
                y,
                shape,
                color,
                sequential,
                departure,
                halo_radius: 0,
                halo_color: color,
                clip: self.clip,
            });
            true
        } else {
            false
        }
    }
    pub fn highlight_last(&mut self, clip: Rect) {
        if let Some(cell) = self.cells.last_mut() {
            if cell.shape == Shape::Portal {
                cell.shape = Shape::FocusedPortal;
            } else if cell.shape != Shape::FocusedPortal {
                cell.halo_radius = ROUTE_HALO_RADIUS;
                cell.clip = clip;
            }
        }
    }

    /// Only original perimeter glyphs participate: clipped edges and title text
    /// must never become a new rectangular outline or an opaque card backdrop.
    pub fn border(
        &mut self,
        buffer: &mut Buffer,
        rect: super::connection::WorldRect,
        clip: Rect,
        color: Color,
    ) {
        let visible = clip.intersection(buffer.area);
        let left = rect.x.max(i32::from(visible.x));
        let right = rect.right().min(i32::from(visible.right()));
        let top = rect.y.max(i32::from(visible.y));
        let bottom = rect.bottom().min(i32::from(visible.bottom()));
        for y in top..bottom {
            for x in left..right {
                if x != rect.x && x != rect.right() - 1 && y != rect.y && y != rect.bottom() - 1 {
                    continue;
                }
                let target = &mut buffer[(x as u16, y as u16)];
                let Some(shape) = Shape::parse(target.symbol()) else {
                    continue;
                };
                if shape.head() {
                    continue;
                }
                if self.enabled {
                    self.cells.push(Cell {
                        x,
                        y,
                        shape,
                        color: target.fg,
                        sequential: false,
                        departure: Departure::None,
                        halo_radius: BORDER_HALO_RADIUS,
                        clip,
                        halo_color: color,
                    });
                } else {
                    // Cell fallback emphasizes foreground only, never backgrounds.
                    target.set_fg(color);
                }
            }
        }
    }
    pub fn clear_glyphs(&self, buffer: &mut Buffer) {
        // Canonical DAG coordinates are unrelated to terminal cells; identity
        // scenes (including a dragged Kanban row) still own terminal glyphs.
        if self.transform.is_some_and(|transform| {
            transform.scale != 1.0
                || transform.offset_x != -f64::from(transform.viewport.x)
                || transform.offset_y != -f64::from(transform.viewport.y)
        }) {
            return;
        }
        for cell in &self.cells {
            let position = ratatui::layout::Position::new(cell.x as u16, cell.y as u16);
            if cell.x < i32::from(self.clip.x)
                || cell.y < i32::from(self.clip.y)
                || cell.x >= i32::from(self.clip.right())
                || cell.y >= i32::from(self.clip.bottom())
                || self.tab_exclusion.contains(position)
                || self.native_text.contains(position)
            {
                continue;
            }
            if let Some(target) = buffer.cell_mut((cell.x as u16, cell.y as u16)) {
                if Shape::parse(target.symbol()).is_some() {
                    target.set_symbol(" ");
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Metrics {
    pub(super) width: i32,
    pub(super) height: i32,
}
// Some terminals include the unused edge of a partial cell in TIOCGWINSZ.
// An explicit CSI 16 t measurement remains valid across resizes only while
// both new extents contain exactly the reported number of complete cells.
thread_local! {
    static REPORTED_CELL: std::cell::Cell<Option<Metrics>> = const { std::cell::Cell::new(None) };
}

impl Metrics {
    pub(super) fn current() -> Option<Self> {
        Self::measured().map(|(metrics, _)| metrics)
    }
    fn measured() -> Option<(Self, (u16, u16))> {
        let size = crossterm::terminal::window_size().ok()?;
        if let Some(cell) = REPORTED_CELL.get()
            && size.columns != 0 && size.rows != 0
            && i32::from(size.width) / cell.width == i32::from(size.columns)
            && i32::from(size.height) / cell.height == i32::from(size.rows)
        {
            return Some((cell, (size.columns, size.rows)));
        }
        if size.columns == 0
            || size.rows == 0
            || size.width == 0
            || size.height == 0
            || size.width % size.columns != 0
            || size.height % size.rows != 0
        {
            return None;
        }
        let metrics = Self {
            width: i32::from(size.width / size.columns),
            height: i32::from(size.height / size.rows),
        };
        (metrics.width >= 4 && metrics.height >= 8 && metrics.width <= 128 && metrics.height <= 256)
            .then_some((metrics, (size.columns, size.rows)))
    }
}

pub(super) struct Renderer {
    palette: Option<TerminalPalette>,
    sixel: bool,
    metrics: Option<Metrics>,
    screen_cells: Option<(u16, u16)>,
    pub notice: &'static str,
    pixels: Vec<u16>,
    colors: Vec<[u8; 3]>,
    encoded: Vec<u8>,
    encoder: SixelEncoder,
    previous: Vec<Cell>,
    previous_clip: Rect,
    halo_colors: Vec<bool>,
    previous_metrics: Option<Metrics>,
    painted: bool,
    graph: graph_raster::GraphRaster,
}
impl Renderer {
    /// Probe before crossterm starts its input reader. Unexpected input aborts rather than losing keys.
    pub fn detect(output: &mut impl Write) -> anyhow::Result<Self> {
        let mut query = String::from("\x1b[c\x1b[16t");
        for index in 0..16 {
            use std::fmt::Write;
            write!(query, "\x1b]4;{index};?\x1b\\")?;
        }
        query.push_str("\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
        output.write_all(query.as_bytes())?;
        output.flush()?;
        let mut replies = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline {
            let mut poll = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // The raw controlling terminal is owned by this startup probe until event::read begins.
            let ready = unsafe { libc::poll(&mut poll, 1, 10) };
            if ready < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if ready == 0 {
                continue;
            }
            let mut bytes = [0u8; 4096];
            let read =
                unsafe { libc::read(libc::STDIN_FILENO, bytes.as_mut_ptr().cast(), bytes.len()) };
            if read <= 0 {
                break;
            }
            replies.extend_from_slice(&bytes[..read as usize]);
            anyhow::ensure!(
                replies.len() <= 16384,
                "Terminal capability reply exceeded its bound"
            );
        }
        let mut sixel = false;
        REPORTED_CELL.set(None);
        let mut colors = [None; 18];
        let mut offset = 0;
        while offset < replies.len() {
            anyhow::ensure!(
                replies[offset] == 27,
                "Input arrived during the terminal graphics probe; no key was executed. Restart the dashboard."
            );
            if replies.get(offset + 1) == Some(&b'[') {
                let end =
                    (offset + 2..replies.len()).find(|&i| (0x40..=0x7e).contains(&replies[i]));
                let end = end.ok_or_else(|| {
                    anyhow::anyhow!("Incomplete terminal graphics reply; restart the dashboard")
                })?;
                let body = std::str::from_utf8(&replies[offset + 2..end])?;
                if replies[end] == b't' && let Some(dimensions) = body.strip_prefix("6;") {
                    let (h, w) = dimensions.split_once(';').ok_or_else(|| anyhow::anyhow!("Invalid cell geometry reply"))?;
                    let (height, width) = (h.parse::<i32>()?, w.parse::<i32>()?);
                    if (8..=256).contains(&height) && (4..=128).contains(&width) {
                        REPORTED_CELL.set(Some(Metrics { width, height }));
                    }
                    offset = end + 1;
                    continue;
                }
                anyhow::ensure!(
                    replies[end] == b'c' && body.starts_with('?'),
                    "Unexpected input during terminal graphics detection; restart the dashboard"
                );
                sixel = body[1..].split(';').any(|part| part == "4");
                offset = end + 1;
            } else if replies.get(offset + 1) == Some(&b']') {
                let end = (offset + 2..replies.len()).find(|&i| {
                    replies[i] == 7 || (replies[i] == 27 && replies.get(i + 1) == Some(&b'\\'))
                });
                let end = end.ok_or_else(|| {
                    anyhow::anyhow!("Incomplete terminal color reply; restart the dashboard")
                })?;
                let text = std::str::from_utf8(&replies[offset + 2..end])?;
                let mut fields = text.split(';');
                let index = match fields.next() {
                    Some("4") => fields
                        .next()
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|&index| index < 16),
                    Some("10") => Some(DEFAULT_FOREGROUND),
                    Some("11") => Some(DEFAULT_BACKGROUND),
                    _ => anyhow::bail!("Unexpected terminal color reply"),
                };
                if let (Some(index), Some(color)) = (index, fields.next().and_then(parse_rgb)) {
                    colors[index] = Some(color);
                }
                offset = end + if replies[end] == 7 { 1 } else { 2 };
            } else {
                anyhow::bail!(
                    "Input arrived during terminal graphics detection; restart the dashboard"
                );
            }
        }
        let palette = if colors.iter().all(Option::is_some) {
            Some(colors.map(Option::unwrap))
        } else {
            None
        };
        let mut result = Self {
            palette,
            sixel,
            metrics: None,
            screen_cells: None,
            notice: "",
            pixels: Vec::new(),
            colors: Vec::new(),
            encoded: Vec::new(),
            encoder: SixelEncoder::default(),
            previous: Vec::new(),
            previous_clip: Rect::default(),
            halo_colors: Vec::new(),
            previous_metrics: None,
            painted: false,
            graph: graph_raster::GraphRaster::new(),
        };
        if !sixel {
            result.notice = "No SIXEL support: text-only project tabs; Graph fixed at 100%.";
        } else if palette.is_none() {
            result.notice =
                "Terminal palette unavailable: text-only project tabs; Graph fixed at 100%.";
        }
        result.refresh_metrics();
        Ok(result)
    }
    pub fn terminal_palette(&self) -> Option<TerminalPalette> {
        self.palette
    }

    pub(super) fn cell_metrics(&self) -> Option<Metrics> {
        self.metrics
    }

    pub fn refresh_metrics(&mut self) -> bool {
        (self.metrics, self.screen_cells) = Metrics::measured().unzip();
        if self.sixel && self.palette.is_some() {
            self.notice = if self.metrics.is_none() {
                "Terminal pixel dimensions unavailable: text-only project tabs; Graph fixed at 100%."
            } else if !self.graph.available() {
                "No usable system fonts: text-only project tabs; Graph fixed at 100%."
            } else {
                ""
            };
        }
        self.sixel && self.palette.is_some() && self.metrics.is_some() && self.graph.available()
    }
    /// Physical graph area using the metrics already measured for this frame.
    pub(super) fn graph_pixel_area(&self, area: Rect) -> u64 {
        self.metrics.map_or(0, |cell| {
            u64::from(area.width) * u64::from(area.height) * cell.width as u64 * cell.height as u64
        })
    }
    pub fn set_lane_drag_active(&mut self, active: bool) {
        self.graph.set_lane_drag_active(active);
    }

    /// A pointer-only presentation does not clear the terminal or invoke Ratatui.
    /// A cell-grid resize matters even if the physical font metrics stayed fixed.
    pub fn present_lane_drag(&mut self, output: &mut impl Write, offset: (i32, i32)) -> io::Result<bool> {
        if !self.painted || self.metrics.zip(self.screen_cells) != Metrics::measured() {
            return Ok(false);
        }
        self.graph.present_lane_drag(output, offset)
    }

    pub fn retains_editor(&mut self, scene: &Scene) -> bool {
        self.painted && self.metrics.zip(self.palette.as_ref())
            .is_some_and(|(m,p)| self.graph.retains_editor(scene,m,p))
    }

    pub fn begin(&mut self, output: &mut impl Write) -> io::Result<bool> {
        let full = self.palette.is_some() || self.painted;
        if full {
            output.write_all(b"\x1b[?2026h")?;
        }
        Ok(full)
    }
    pub fn finish(&mut self, output: &mut impl Write, scenes: &[&Scene], retained: bool) -> io::Result<()> {
        // A regional repaint also keeps Ratatui from clearing the rest of
        // the screen, but still has a cursor-addressed image to send.
        let result = if retained && !self.graph.scroll_pending() { Ok(()) } else { self.paint(output, scenes) };
        if self.palette.is_some() || self.painted {
            output.write_all(b"\x1b[?2026l")?;
        }
        output.flush()?;
        result
    }
    fn paint(&mut self, output: &mut impl Write, scenes: &[&Scene]) -> io::Result<()> {
        if !self.sixel {
            self.painted = false;
            return Ok(());
        }
        let (Some(metrics), Some(palette)) = (self.metrics, self.palette) else {
            self.painted = false;
            return Ok(());
        };
        if scenes.iter().any(|scene| {
            scene.enabled
                && (scene.transform.is_some()
                    || !scene.menu_labels.is_empty()
                    || !scene.buttons.is_empty()
                    || !scene.icons.is_empty())
        }) {
            self.previous_metrics = None;
            self.painted = self.graph.paint(output, scenes, metrics, &palette)?;
            return Ok(());
        }
        self.graph.invalidate();
        let mut clip = Rect::default();
        for scene in scenes
            .iter()
            .filter(|scene| scene.enabled && !scene.cells.is_empty())
        {
            clip = if clip.is_empty() {
                scene.clip
            } else {
                clip.union(scene.clip)
            };
        }
        if clip.is_empty() {
            self.painted = false;
            self.previous.clear();
            return Ok(());
        }
        let same = self.previous_clip == clip
            && self.previous_metrics == Some(metrics)
            && self
                .previous
                .iter()
                .copied()
                .eq(scenes.iter().flat_map(|scene| scene.cells.iter().copied()));
        if !same {
            self.previous.clear();
            self.previous
                .extend(scenes.iter().flat_map(|scene| scene.cells.iter().copied()));
            self.previous_clip = clip;
            self.previous_metrics = Some(metrics);
            let width = usize::from(clip.width) * metrics.width as usize;
            let height = usize::from(clip.height) * metrics.height as usize;
            if width > 10000 || height > 10000 {
                return Err(io::Error::other(
                    "Graph exceeds terminal pixel graphics bounds",
                ));
            }
            self.pixels.resize(width * height, 0);
            self.pixels.fill(0);
            self.colors.clear();
            self.halo_colors.clear();
            let mut indices = HashMap::new();
            let colors: Vec<_> = self
                .previous
                .iter()
                .map(|cell| {
                    let mut index = |color, halo| {
                        let rgb = rgb(color, &palette)
                            .map(|channel| ((u16::from(channel) * 100 + 127) / 255) as u8);
                        *indices.entry((rgb, halo)).or_insert_with(|| {
                            self.colors.push(rgb);
                            self.halo_colors.push(halo);
                            self.colors.len() as u16
                        })
                    };
                    (
                        index(cell.color, false),
                        if cell.halo_radius > 0 {
                            index(cell.halo_color, true)
                        } else {
                            0
                        },
                    )
                })
                .collect();
            if self.colors.len() > 256 {
                return Err(io::Error::other(
                    "Graph exceeds 256 simultaneous connector colors",
                ));
            }
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut self.pixels,
                width: width as i32,
                height: height as i32,
                density: 1,
                metrics,
                origin: (i32::from(clip.x), i32::from(clip.y)),
                radius: 0,
                clip: (0, 0, width as i32, height as i32),
            };
            // All halos precede every thin stroke: no halo may recolor an
            // arrowhead or steal the exact FIFO crossing pixel.
            for halo in [true, false] {
                for pass in 0..6 {
                    for (cell, &(stroke, glow)) in self.previous.iter().zip(&colors) {
                        if halo && glow == 0 {
                            continue;
                        }
                        canvas.radius = if halo { cell.halo_radius } else { 0 };
                        canvas.clip = (
                            (i32::from(cell.clip.x) - i32::from(clip.x)) * metrics.width,
                            (i32::from(cell.clip.y) - i32::from(clip.y)) * metrics.height,
                            (i32::from(cell.clip.right()) - i32::from(clip.x)) * metrics.width,
                            (i32::from(cell.clip.bottom()) - i32::from(clip.y)) * metrics.height,
                        );
                        canvas.cell(*cell, if halo { glow } else { stroke }, pass);
                    }
                }
            }
            self.encoder.encode(
                &mut self.pixels,
                width,
                height,
                self.colors.len(),
                &mut self.encoded,
            );
        }
        write!(output, "\x1b7\x1b[{};{}H", clip.y + 1, clip.x + 1)?;
        // Reuse the raster and encoded runs on shimmer ticks; only the small
        // palette changes. The shared epoch drives task and connector halos.
        let strength = shimmer_strength(
            scenes
                .iter()
                .map(|scene| scene.elapsed_ms)
                .max()
                .unwrap_or(0),
        );
        write!(
            output,
            "\x1bP7;1;q\"1;1;{};{}",
            usize::from(clip.width) * metrics.width as usize,
            usize::from(clip.height) * metrics.height as usize
        )?;
        for (index, (&color, &halo)) in self.colors.iter().zip(&self.halo_colors).enumerate() {
            let color = color.map(|channel| {
                if halo {
                    (u16::from(channel) * strength / 100) as u8
                } else {
                    channel
                }
            });
            write!(
                output,
                "#{};2;{};{};{}",
                sixel_register(index + 1),
                color[0],
                color[1],
                color[2]
            )?;
        }
        output.write_all(&self.encoded)?;
        output.write_all(b"\x1b8")?;
        self.painted = true;
        Ok(())
    }
}

fn parse_rgb(text: &str) -> Option<[u8; 3]> {
    let mut result = [0; 3];
    let mut components = text.strip_prefix("rgb:")?.split('/');
    for out in &mut result {
        let component = components.next()?;
        if component.is_empty() || component.len() > 4 {
            return None;
        }
        let max = (1u32 << (component.len() * 4)) - 1;
        *out = (u32::from(u16::from_str_radix(component, 16).ok()?) * 255 / max) as u8;
    }
    components.next().is_none().then_some(result)
}

fn half_rgb(color: [u8; 3], background: [u8; 3]) -> [u8; 3] {
    std::array::from_fn(|channel| {
        ((u16::from(color[channel]) + u16::from(background[channel]) + 1) / 2) as u8
    })
}

/// Dark neutral modal veil, independent of the half-opacity task ghost effect.
fn modal_rgb(color: [u8; 3], background: [u8; 3]) -> [u8; 3] {
    let gray = (u16::from(color[0]) * 3 + u16::from(color[1]) * 6 + u16::from(color[2])) / 10;
    std::array::from_fn(|channel| {
        ((u16::from(color[channel]) + gray + 4 * u16::from(background[channel])) / 8) as u8
    })
}

fn rgb(color: Color, palette: &TerminalPalette) -> [u8; 3] {
    let index = match color {
        Color::Rgb(r, g, b) => return [r, g, b],
        Color::Indexed(index) => index,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::Reset => return palette[DEFAULT_FOREGROUND],
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    if index < 16 {
        palette[index as usize]
    } else if index >= 232 {
        [8 + (index - 232) * 10; 3]
    } else {
        let n = index - 16;
        [n / 36, n / 6 % 6, n % 6].map(|v| if v == 0 { 0 } else { 55 + v * 40 })
    }
}

// Conservative half-open physical-pixel bounds for all writes to one row.
// Overwritten/transparent pixels may remain included; no written ink is omitted.
#[derive(Clone, Copy, Default)]
struct SourceRow {
    start: u32,
    end: u32,
}
impl SourceRow {
    fn include(&mut self, start: u32, end: u32) {
        self.start = if self.end == 0 {
            start
        } else {
            self.start.min(start)
        };
        self.end = self.end.max(end);
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u16],
    source_rows: Option<&'a mut [SourceRow]>,
    width: i32,
    height: i32,
    // Geometry stays in canonical pixels; only the storage grid is denser.
    density: i32,
    metrics: Metrics,
    origin: (i32, i32),
    radius: i32,
    clip: (i32, i32, i32, i32),
}
impl Canvas<'_> {
    fn pixel(&mut self, x: i32, y: i32, color: u16) {
        let (left, top, right, bottom) = self.clip;
        let density = self.density;
        if x >= left.max(0) * density
            && y >= top.max(0) * density
            && x < right.min(self.width) * density
            && y < bottom.min(self.height) * density
        {
            self.pixels[(y * self.width * density + x) as usize] = color;
            self.record_span(y, x, x + 1);
        }
    }
    fn span(&mut self, start: i32, end: i32, y: i32, color: u16) {
        let density = self.density;
        let (left, top, right, bottom) = self.clip;
        let start = start.max(left.max(0) * density);
        let end = end.min(right.min(self.width) * density);
        if start < end && y >= top.max(0) * density && y < bottom.min(self.height) * density {
            let row = (y * self.width * density) as usize;
            self.pixels[row + start as usize..row + end as usize].fill(color);
            self.record_span(y, start, end);
        }
    }
    fn stamp(&mut self, x: i32, y: i32, color: u16) {
        let density = self.density;
        let stride = self.width * density;
        if density == 1 {
            self.pixels[(y * stride + x) as usize] = color;
            self.record_span(y, x, x + 1);
        } else {
            // Replicate canonical footprints, never rounded cell metrics.
            for row in y * density..(y + 1) * density {
                let start = (row * stride + x * density) as usize;
                self.pixels[start..start + density as usize].fill(color);
                self.record_span(row, x * density, (x + 1) * density);
            }
        }
    }
    fn record_span(&mut self, row: i32, start: i32, end: i32) {
        if let Some(rows) = &mut self.source_rows {
            rows[row as usize].include(start as u32, end as u32);
        }
    }
    fn point(&mut self, x: i32, y: i32, color: u16) {
        let (left, top, right, bottom) = self.clip;
        if self.radius == 0 {
            if x >= left.max(0)
                && y >= top.max(0)
                && x < right.min(self.width)
                && y < bottom.min(self.height)
            {
                self.stamp(x, y, color);
            }
            return;
        }
        for py in (y - self.radius).max(0).max(top)
            ..=(y + self.radius).min(self.height - 1).min(bottom - 1)
        {
            for px in (x - self.radius).max(0).max(left)
                ..=(x + self.radius).min(self.width - 1).min(right - 1)
            {
                if (px - x).pow(2) + (py - y).pow(2) <= self.radius.pow(2) {
                    self.stamp(px, py, color);
                }
            }
        }
    }
    fn horizontal(&mut self, x1: i32, x2: i32, y: i32, color: u16) {
        for x in x1.max(-self.radius)..=x2.min(self.width - 1 + self.radius) {
            self.point(x, y, color);
        }
    }
    fn vertical(&mut self, x: i32, y1: i32, y2: i32, color: u16) {
        for y in y1.max(-self.radius)..=y2.min(self.height - 1 + self.radius) {
            self.point(x, y, color);
        }
    }
    fn cell(&mut self, cell: Cell, color: u16, pass: u8) {
        let w = self.metrics.width;
        let h = self.metrics.height;
        let x = (cell.x - self.origin.0) * w;
        let y = (cell.y - self.origin.1) * h;
        let cx = (w - 1) / 2;
        let cy = if cell.shape == Shape::HorizontalTop {
            0
        } else {
            (h - 1) / 2
        };
        if matches!(cell.shape, Shape::Portal | Shape::FocusedPortal) {
            let portal_pass = if cell.shape == Shape::FocusedPortal {
                5
            } else {
                4
            };
            if pass == portal_pass && self.radius == 0 {
                self.ellipse(x + cx, y + cy, 2.5, 10.5, color);
            }
            return;
        }
        if matches!(cell.shape, Shape::PortalExit | Shape::PortalEntry) {
            if pass == 0 {
                if cell.shape == Shape::PortalExit {
                    self.horizontal(x, x + cx, y + cy, color);
                } else {
                    self.horizontal(x + cx, x + w - 1, y + cy, color);
                }
            }
            return;
        }
        if cell.shape.head() {
            if pass == 3 {
                self.head(x, y, cell.shape, color);
            }
            return;
        }
        let vertical_pass = if cell.sequential { 2 } else { 1 };
        let (left, right, up, down) = match cell.shape {
            Shape::Horizontal | Shape::HorizontalTop => (true, true, false, false),
            Shape::Vertical => (false, false, true, true),
            Shape::UpperHalf => (false, false, true, false),
            Shape::LowerHalf => (false, false, false, true),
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
        let corner = matches!(
            cell.shape,
            Shape::TopLeft | Shape::TopRight | Shape::BottomLeft | Shape::BottomRight
        );
        let radius = if corner { cx.min(cy).min(4) } else { 0 };
        if pass == 0 {
            if left {
                self.horizontal(x, x + cx - radius, y + cy, color);
            }
            if right {
                self.horizontal(x + cx + radius, x + w - 1, y + cy, color);
            }
            if corner {
                let sx = if right { 1 } else { -1 };
                let sy = if down { 1 } else { -1 };
                for step in 0..=radius * 3 {
                    let angle =
                        f64::from(step) / f64::from(radius * 3) * std::f64::consts::FRAC_PI_2;
                    let dx = (f64::from(radius) * (1.0 - angle.cos())).round() as i32;
                    let dy = (f64::from(radius) * (1.0 - angle.sin())).round() as i32;
                    self.point(x + cx + sx * dx, y + cy + sy * dy, color);
                }
            }
            if cell.departure == Departure::Right {
                // Stop at the arc tangent, not its virtual square corner.
                self.horizontal(x - w + cx + GAP, x + cx - radius, y + cy, color);
            }
            if cell.departure == Departure::Left {
                self.horizontal(x + cx + radius, x + w + cx - GAP, y + cy, color);
            }
        }
        if pass == vertical_pass {
            if up {
                self.vertical(x + cx, y, y + cy - radius, color);
            }
            if down {
                self.vertical(x + cx, y + cy + radius, y + h - 1, color);
            }
            if cell.departure == Departure::Down {
                self.vertical(x + cx, y - h + cy + GAP, y + cy - radius, color);
            }
        }
    }
    /// Same pixel center as the border stroke and connector shaft, not the
    /// geometric cell midpoint (which differs for even terminal metrics).
    fn ellipse(&mut self, cx: i32, cy: i32, rx: f64, ry: f64, color: u16) {
        let density = self.density;
        let (w, h) = (rx.ceil() as i32, ry.ceil() as i32);
        for y in (cy - h) * density..=(cy + h) * density {
            let dy = (f64::from(y) + 0.5) / f64::from(density) - (f64::from(cy) + 0.5);
            for x in (cx - w) * density..=(cx + w) * density {
                let dx = (f64::from(x) + 0.5) / f64::from(density) - (f64::from(cx) + 0.5);
                if dx * dx / (rx * rx) + dy * dy / (ry * ry) <= 1.0 {
                    self.pixel(x, y, color);
                }
            }
        }
    }
    fn head(&mut self, x: i32, y: i32, shape: Shape, color: u16) {
        let w = self.metrics.width;
        let h = self.metrics.height;
        let cx = (w - 1) / 2;
        let cy = (h - 1) / 2;
        let length = (w - 2).clamp(4, 10);
        let half = (length - 1) / 2;
        let (tx, ty, dx, dy) = match shape {
            Shape::Right => (x + w + cx - GAP, y + cy, 1, 0),
            Shape::Left => (x - w + cx + GAP, y + cy, -1, 0),
            Shape::Down => (x + cx, y + h + cy - GAP, 0, 1),
            Shape::Up => (x + cx, y - h + cy + GAP, 0, -1),
            _ => unreachable!(),
        };
        if self.radius > 0 {
            // Rounded shaft halo ends at the original tip, retaining its exact
            // three-pixel clearance instead of dilating through the task border.
            match shape {
                Shape::Right => self.horizontal(x, tx - self.radius, ty, color),
                Shape::Left => self.horizontal(tx + self.radius, x + w - 1, ty, color),
                Shape::Down => self.vertical(tx, y, ty - self.radius, color),
                Shape::Up => self.vertical(tx, ty + self.radius, y + h - 1, color),
                _ => unreachable!(),
            }
            return;
        }
        match shape {
            Shape::Right => self.horizontal(x, tx - length, ty, color),
            Shape::Left => self.horizontal(tx + length, x + w - 1, ty, color),
            Shape::Down => self.vertical(tx, y, ty - length, color),
            Shape::Up => self.vertical(tx, ty + length, y + h - 1, color),
            _ => unreachable!(),
        }
        for back in 0..=length {
            let span = half * back / length;
            for perpendicular in -span..=span {
                self.point(
                    tx - dx * back - dy * perpendicular,
                    ty - dy * back + dx * perpendicular,
                    color,
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SixelRun {
    x: u32,
    mask: u8,
    len: u8,
}

/// Zero in the working surface is transparent and never emits a selector.
/// The 256th opaque ink therefore owns wire register #0, not the invalid #256.
fn sixel_register(ink: usize) -> usize {
    debug_assert!((1..=256).contains(&ink));
    ink & 255
}

#[derive(Default)]
struct SixelEncoder {
    bands: SixelBands,
    workers: Vec<SixelWorker>,
    shared_pixels: Option<Arc<Vec<u16>>>,
}

struct SixelChunk {
    pixels: Arc<Vec<u16>>,
    start_row: usize,
    rows: usize,
    width: usize,
    colors: usize,
    bytes: Vec<u8>,
}

struct SixelWorker {
    jobs: mpsc::SyncSender<SixelChunk>,
    results: mpsc::Receiver<Vec<u8>>,
    bytes: Vec<u8>,
}

impl SixelWorker {
    fn spawn() -> io::Result<Self> {
        // At most one job per worker is in flight. Dropping the encoder
        // closes its job senders and wakes the idle workers to exit.
        let (jobs, incoming) = mpsc::sync_channel::<SixelChunk>(1);
        let (done, results) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("sixel-band".into()).spawn(move || {
            let mut bands = SixelBands::default();
            for mut chunk in incoming {
                bands.encode_bands(
                    &chunk.pixels[chunk.start_row * chunk.width..],
                    chunk.width, chunk.rows, chunk.width, chunk.colors, &mut chunk.bytes, |_| {},
                );
                // Receipt of the result guarantees this worker no longer
                // holds the caller's framebuffer, even before it parks again.
                drop(chunk.pixels);
                if done.send(chunk.bytes).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self { jobs, results, bytes: Vec::new() })
    }
}

#[derive(Default)]
struct SixelBands {
    // Callers cap rasters at 32M pixels (or 10K columns for legacy graphics).
    // u32 columns halve each sparse entry's storage on 64-bit targets.
    columns: Vec<Vec<SixelRun>>,
}

impl SixelEncoder {
    fn encode(
        &mut self,
        pixels: &mut Vec<u16>,
        width: usize,
        height: usize,
        color_count: usize,
        output: &mut Vec<u8>,
    ) {
        const PIXELS_PER_PARTICIPANT: usize = 512 * 1024;
        let limit = (width.saturating_mul(height) / PIXELS_PER_PARTICIPANT)
            .min(height.div_ceil(6))
            .min(8);
        if limit >= 2 {
            let participants = std::thread::available_parallelism().map_or(1, usize::from).min(limit);
            if participants >= 2
                && self.encode_parallel(pixels, width, height, color_count, output, participants)
            {
                return;
            }
        }
        self.encode_region(pixels, width, height, width, color_count, output, |_| {});
    }

    fn encode_parallel(
        &mut self,
        pixels: &mut Vec<u16>,
        width: usize,
        height: usize,
        color_count: usize,
        output: &mut Vec<u8>,
        participants: usize,
    ) -> bool {
        let bands = height.div_ceil(6);
        debug_assert!((2..=bands).contains(&participants));
        while self.workers.len() < participants - 1 {
            match SixelWorker::spawn() {
                Ok(worker) => self.workers.push(worker),
                Err(_) => break,
            }
        }
        let count = participants.min(self.workers.len() + 1);
        if count < 2 {
            return false;
        }
        let workers = &mut self.workers[..count - 1];
        let shared = self.shared_pixels.get_or_insert_with(|| Arc::new(Vec::new()));
        // Lend the Vec allocation itself; neither dispatch nor collection
        // copies a pixel. Nothing mutates the raster until all replies arrive.
        std::mem::swap(pixels, Arc::get_mut(shared).unwrap());
        let boundary = |part: usize| (part * bands / count * 6).min(height);
        for (part, worker) in workers.iter_mut().enumerate() {
            let start_row = boundary(part + 1);
            // If the worker exited, its result channel will also be closed.
            let _ = worker.jobs.send(SixelChunk {
                pixels: Arc::clone(shared),
                start_row,
                rows: boundary(part + 2) - start_row,
                width,
                colors: color_count,
                bytes: std::mem::take(&mut worker.bytes),
            });
        }
        self.bands.encode_bands(shared, width, boundary(1), width, color_count, output, |_| {});
        let mut complete = true;
        for worker in workers.iter_mut() {
            match worker.results.recv() {
                Ok(bytes) => worker.bytes = bytes,
                Err(_) => complete = false,
            }
        }
        std::mem::swap(pixels, Arc::get_mut(shared).unwrap());
        if !complete {
            self.workers.clear();
            return false;
        }
        output.reserve(workers.iter().map(|worker| worker.bytes.len()).sum());
        for worker in workers {
            output.extend_from_slice(&worker.bytes);
        }
        Self::finish(output);
        true
    }

    fn encode_region(
        &mut self,
        pixels: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        color_count: usize,
        output: &mut Vec<u8>,
        used: impl FnMut(usize),
    ) {
        self.bands.encode_bands(pixels, width, height, stride, color_count, output, used);
        Self::finish(output);
    }

    fn finish(output: &mut Vec<u8>) {
        // Leave the graphical cursor after the last painted column. Foot only
        // trims a partial six-pixel band there; a final return/newline can round
        // a full-height image past the viewport and scroll away its first row.
        while matches!(output.last(), Some(b'$' | b'-')) {
            output.pop();
        }
        output.extend_from_slice(b"\x1b\\");
    }
}

impl SixelBands {
    fn encode_bands(
        &mut self,
        pixels: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        color_count: usize,
        output: &mut Vec<u8>,
        mut used: impl FnMut(usize),
    ) {
        output.clear();
        if self.columns.len() <= color_count {
            self.columns.resize_with(color_count + 1, Vec::new);
        }
        for y in (0..height).step_by(6) {
            for columns in &mut self.columns[..=color_count] {
                columns.clear();
            }
            // Full bands have six equal-length rows: check their bounds once,
            // then skip transparent columns before touching any color planes.
            if height - y >= 6 && width != 0 {
                let rows = &pixels[y * stride..];
                let rows: [&[u16]; 6] = std::array::from_fn(|bit| &rows[bit * stride..][..width]);
                // A transparent background or solid lane can occupy thousands of
                // consecutive columns. Record one plane entry per wide block;
                // only text, edges and the right tail need the finer tile scan.
                const WIDE: usize = 64;
                let blocks = rows.map(|row| row.as_chunks::<WIDE>());
                for group in 0..width / WIDE {
                    let block = blocks.map(|(row, _)| &row[group]);
                    let color = block[0][0];
                    let solid = [color; WIDE];
                    let x = group * WIDE;
                    if block.iter().all(|row| **row == solid) {
                        if color != 0 {
                            self.columns[color as usize].push(SixelRun {
                                x: x as u32, mask: 63, len: WIDE as u8,
                            });
                        }
                    } else {
                        self.add_tiles(x, block.map(|row| row.as_slice()));
                    }
                }
                self.add_tiles(width / WIDE * WIDE, blocks.map(|(_, tail)| tail));
            } else {
                // Keep the short final band bounded by the actual image height.
                for x in 0..width {
                    for bit in 0..(height - y).min(6) {
                        self.add_pixel(x, pixels[(y + bit) * stride + x], 1 << bit);
                    }
                }
            }
            for (color, columns) in self.columns[..=color_count].iter().enumerate().skip(1) {
                if columns.is_empty() {
                    continue;
                }
                used(color);
                output.push(b'#');
                Self::decimal(output, sixel_register(color));
                let mut position = 0;
                let mut index = 0;
                while index < columns.len() {
                    let SixelRun { x, mask, len } = columns[index];
                    let x = x as usize;
                    Self::run(output, 0, x - position);
                    let mut end = x + usize::from(len);
                    let mut next = index + 1;
                    while next < columns.len() && columns[next].x as usize == end && columns[next].mask == mask {
                        end += usize::from(columns[next].len);
                        next += 1;
                    }
                    Self::run(output, mask, end - x);
                    position = end;
                    index = next;
                }
                output.push(b'$');
            }
            // Keep even empty bands until all chunks are joined. Only the
            // final image may trim trailing separators.
            output.push(b'-');
        }
    }

    #[inline]
    fn add_tiles(&mut self, start: usize, rows: [&[u16]; 6]) {
        const TILE: usize = 8;
        let tiles = rows.map(|row| row.as_chunks::<TILE>());
        for tile in 0..tiles[0].0.len() {
            let block = tiles.map(|(row, _)| &row[tile]);
            let occupied: [u16; TILE] = std::array::from_fn(|i| {
                block[0][i] | block[1][i] | block[2][i] | block[3][i] | block[4][i] | block[5][i]
            });
            if occupied == [0; TILE] {
                continue;
            }
            let x = start + tile * TILE;
            let color = block[0][0];
            if color != 0 && block.iter().all(|row| **row == [color; TILE]) {
                self.columns[color as usize].push(SixelRun { x: x as u32, mask: 63, len: TILE as u8 });
            } else {
                for (i, ink) in occupied.into_iter().enumerate() {
                    if ink != 0 {
                        self.add_column(x + i, block.map(|row| row[i]));
                    }
                }
            }
        }
        let tail = tiles.map(|(_, tail)| tail);
        let x = start + tiles[0].0.len() * TILE;
        for i in 0..tail[0].len() {
            self.add_column(x + i, tail.map(|row| row[i]));
        }
    }

    #[inline(always)]
    fn add_column(&mut self, x: usize, colors: [u16; 6]) {
        if colors[0] != 0 && colors[1..].iter().all(|&color| color == colors[0]) {
            // This is the only entry for x when all six bits have the same ink.
            self.columns[colors[0] as usize].push(SixelRun { x: x as u32, mask: 63, len: 1 });
        } else {
            for (bit, color) in colors.into_iter().enumerate() {
                self.add_pixel(x, color, 1 << bit);
            }
        }
    }

    #[inline]
    fn add_pixel(&mut self, x: usize, color: u16, bit: u8) {
        if color == 0 {
            return;
        }
        let x = x as u32;
        let columns = &mut self.columns[color as usize];
        if let Some(last) = columns.last_mut() {
            if last.x == x {
                last.mask |= bit;
                return;
            }
        }
        columns.push(SixelRun { x, mask: bit, len: 1 });
    }

    #[inline]
    fn decimal(output: &mut Vec<u8>, mut value: usize) {
        let mut digits = [0; usize::MAX.ilog10() as usize + 1];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        output.extend_from_slice(&digits[start..]);
    }

    fn run(output: &mut Vec<u8>, mask: u8, length: usize) {
        if length > 3 {
            output.push(b'!');
            Self::decimal(output, length);
            output.push(63 + mask);
        } else {
            output.extend(std::iter::repeat_n(63 + mask, length));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_bounds_start_at_first_nonempty_primitive() {
        let mut scene = Scene::default();
        let panel = Rect::new(27, 12, 38, 10);
        assert_eq!(scene.extend_clip(panel), panel);
        assert_eq!(scene.extend_clip(Rect::default()), panel);
        assert_eq!(scene.extend_clip(Rect::new(30, 14, 8, 3)), panel);
        scene.reset(true);
        let next = Rect::new(40, 20, 6, 3);
        assert_eq!(scene.extend_clip(next), next);
    }

    // Decode the encoder's color-index stream and apply Foot's transparent-image
    // tail rules (sixel_unhook, Foot 1.27). Image height controls terminal scrolling.
    pub(super) fn decode_sixel(output: &[u8], width: usize, height: usize) -> (Vec<u16>, usize) {
        fn number(bytes: &[u8], offset: &mut usize) -> usize {
            let start = *offset;
            let mut value = 0;
            while let Some(digit @ b'0'..=b'9') = bytes.get(*offset) {
                value = value * 10 + usize::from(digit - b'0');
                *offset += 1;
            }
            assert!(*offset > start, "missing SIXEL number");
            value
        }

        let bytes = output.strip_suffix(b"\x1b\\").expect("unterminated SIXEL");
        let mut pixels = vec![0; width * height];
        let (mut x, mut y, mut offset, mut color, mut bottom_mask) = (0, 0, 0, 0, 0u8);
        while let Some(&command) = bytes.get(offset) {
            offset += 1;
            match command {
                b'#' => {
                    let register = number(bytes, &mut offset);
                    assert!(register < 256, "out-of-range SIXEL color register");
                    color = if register == 0 { 256 } else { register as u16 };
                    if bytes.get(offset) == Some(&b';') {
                        for _ in 0..4 {
                            assert_eq!(bytes[offset], b';');
                            offset += 1;
                            number(bytes, &mut offset);
                        }
                    }
                }
                b'$' => x = 0,
                b'-' => {
                    x = 0;
                    y += 6;
                    bottom_mask = 0;
                }
                b'!' | b'?'..=b'~' => {
                    let (count, mask) = if command == b'!' {
                        let count = number(bytes, &mut offset);
                        let mask = bytes[offset] - b'?';
                        offset += 1;
                        (count, mask)
                    } else {
                        (1, command - b'?')
                    };
                    bottom_mask |= mask;
                    for column in x..x + count {
                        for bit in 0..6 {
                            if mask & (1 << bit) != 0 {
                                assert!(column < width && y + bit < height, "ink outside raster");
                                pixels[(y + bit) * width + column] = color;
                            }
                        }
                    }
                    x += count;
                }
                _ => panic!("invalid SIXEL command"),
            }
        }
        let allocation_height = height.div_ceil(6) * 6;
        let mut image_height = if y < height && y + 6 >= height {
            allocation_height
        } else {
            height
        };
        if x > 0 && y + 6 >= allocation_height {
            image_height = allocation_height - (6 - (8 - bottom_mask.leading_zeros() as usize));
        }
        (pixels, image_height)
    }

    #[test]
    fn sixel_full_bands_and_tails_preserve_pixels_and_reuse() {
        let mut encoder = SixelEncoder::default();
        let mut output = Vec::new();
        for tail in 0..=6 {
            let width = 12;
            let height = 6 + tail;
            let mut pixels = vec![0; width * height];
            for y in 0..6 {
                pixels[y * width + 4..y * width + 8].fill(1 + (y % 2) as u16);
            }
            pixels[5 * width + 10] = 3;
            for y in 6..height {
                pixels[y * width..y * width + 3].fill(1);
            }
            if tail != 0 {
                pixels[(height - 1) * width + 7..(height - 1) * width + 11].fill(2);
            }
            encoder.encode(&mut pixels, width, height, 3, &mut output);
            assert_eq!(decode_sixel(&output, width, height).0, pixels);

            // Reusing the encoder must not leak old colors, runs or dimensions.
            for (mut pixels, width, height, colors) in [
                (vec![255, 256, 0, 1], 4, 1, 256),
                (vec![1; 24], 4, 6, 1),
                (vec![0; 35], 5, 7, 1),
                (vec![], 0, 7, 0),
                (vec![], 12, 0, 0),
            ] {
                encoder.encode(&mut pixels, width, height, colors, &mut output);
                assert_eq!(decode_sixel(&output, width, height).0, pixels);
            }
        }
    }

    #[test]
    fn sixel_parallel_chunks_match_serial_bytes() {
        const WIDTH: usize = 37;
        let mut encoder = SixelEncoder::default();
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        for height in 55usize..=60 {
            let mut pixels = vec![0; WIDTH * height];
            let allocation = pixels.as_ptr();
            // Reuse all scratch for transparent frames, trailing empty
            // chunks, then ink on both sides of whole empty chunks.
            for last_ink in [None, Some(0), Some(height - 1)] {
                if let Some(y) = last_ink {
                    pixels[y * WIDTH + 1..y * WIDTH + 16].fill(1);
                    pixels[y * WIDTH + 34] = 2;
                }
                encoder.encode_region(&pixels, WIDTH, height, WIDTH, 2, &mut serial, |_| {});
                for participants in [2, 3, 4] {
                    assert!(encoder.encode_parallel(
                        &mut pixels, WIDTH, height, 2, &mut parallel, participants,
                    ));
                    assert_eq!(parallel, serial, "height {height}, {last_ink:?}, {participants} parts");
                    assert_eq!(pixels.as_ptr(), allocation);
                }
            }
        }
    }

    #[test]
    fn sixel_worker_failure_returns_original_frame() {
        let mut encoder = SixelEncoder::default();
        let mut pixels = vec![1; 12];
        pixels[6] = 2; // Invalid palette index in the second worker's band.
        let allocation = pixels.as_ptr();
        let mut output = Vec::new();
        assert!(!encoder.encode_parallel(&mut pixels, 1, 12, 1, &mut output, 2));
        assert_eq!(pixels.as_ptr(), allocation);
        assert_eq!(pixels, [1, 1, 1, 1, 1, 1, 2, 1, 1, 1, 1, 1]);
        assert!(encoder.encode_parallel(&mut pixels, 1, 12, 2, &mut output, 2));
        assert_eq!(decode_sixel(&output, 1, 12).0, pixels);
    }

    #[test]
    fn sixel_strided_tiles_preserve_exact_runs_and_used_colors() {
        const WIDTH: usize = 309;
        const STRIDE: usize = 313;
        // Padding is not part of the region and is outside its palette.
        let mut pixels = [99; STRIDE * 7];
        for (y, row) in pixels.chunks_exact_mut(STRIDE).enumerate() {
            row[..WIDTH].fill(0);
            if y == 6 {
                row[308] = 1;
                continue;
            }
            row[6..154].fill(1); // One run across mixed tiles and a solid 64-column block.
            if y == 0 || y == 5 {
                row[296] = 2; // First ink after a transparent 64-column block.
            }
            if y == 1 || y == 4 {
                row[297] = 1;
            }
            if y == 2 {
                row[304] = 2; // Scalar right edge.
            }
        }
        let mut output = Vec::new();
        let mut used = Vec::new();
        SixelEncoder::default().encode_region(&pixels, WIDTH, 7, STRIDE, 2, &mut output, |c| {
            used.push(c);
        });
        assert_eq!(output, b"#1!6?!148~!143?Q$#2!296?`!7?C$-#1!308?@\x1b\\");
        assert_eq!(used, [1, 2, 1]);
    }

    #[test]
    fn sixel_full_height_frames_do_not_scroll_away_the_header() {
        let mut encoder = SixelEncoder::default();
        let mut output = Vec::new();
        for cell_height in [11usize, 13, 17, 20] {
            for rows in 8..=13 {
                let height = rows * cell_height;
                for blank_tail in [0, 1, 7, 13] {
                    let mut pixels = vec![0; 12 * height];
                    pixels[..12].fill(1);
                    pixels[(height - blank_tail - 1) * 12 + 9] = 2;
                    encoder.encode(&mut pixels, 12, height, 2, &mut output);
                    let (decoded, image_height) = decode_sixel(&output, 12, height);
                    assert_eq!(decoded, pixels, "header/footer ink changed");
                    assert!(
                        image_height.div_ceil(cell_height) <= rows,
                        "{rows} rows at {cell_height}px, {blank_tail}px transparent tail: image height {image_height}px scrolls the header"
                    );
                }
            }
        }
    }

    #[test]
    fn colored_elbow_endpoints_do_not_form_a_cross_or_bypass() {
        let mut pixels = vec![0; 9 * 20];
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width: 9,
            height: 20,
            density: 1,
            metrics: Metrics {
                width: 9,
                height: 20,
            },
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, 9, 20),
        };
        let cell = Cell {
            x: 0,
            y: 0,
            shape: Shape::UpperHalf,
            color: Color::White,
            sequential: false,
            departure: Departure::None,
            halo_radius: 0,
            halo_color: Color::White,
            clip: Rect::new(0, 0, 1, 1),
        };
        canvas.cell(
            Cell {
                shape: Shape::PortalExit,
                ..cell
            },
            2,
            0,
        );
        canvas.cell(cell, 1, 1);
        for y in 0..20 {
            for x in 0..9 {
                let expected = if x == 4 && y <= 9 {
                    1
                } else if x < 4 && y == 9 {
                    2
                } else {
                    0
                };
                assert_eq!(canvas.pixels[y * 9 + x], expected, "pixel ({x}, {y})");
            }
        }
    }

    #[test]
    fn solid_portals_share_border_and_endpoint_centers_at_all_cell_metrics() {
        for metrics in [
            Metrics {
                width: 4,
                height: 8,
            },
            Metrics {
                width: 9,
                height: 20,
            },
            Metrics {
                width: 12,
                height: 24,
            },
        ] {
            for x in [3, 12] {
                let mut pixels = vec![0; 200 * 200];
                let mut canvas = Canvas {
                    source_rows: None,
                    pixels: &mut pixels,
                    width: 200,
                    height: 200,
                    density: 1,
                    metrics,
                    origin: (1, 1),
                    radius: 0,
                    clip: (0, 0, 200, 200),
                };
                let cell = Cell {
                    x,
                    y: 5,
                    shape: Shape::Vertical,
                    color: Color::Cyan,
                    sequential: false,
                    departure: Departure::None,
                    halo_radius: 0,
                    halo_color: Color::Cyan,
                    clip: Rect::new(1, 1, 18, 10),
                };
                let cx = (x - 1) * metrics.width + (metrics.width - 1) / 2;
                let cy = 4 * metrics.height + (metrics.height - 1) / 2;
                canvas.cell(cell, 1, 1);
                canvas.cell(
                    Cell {
                        shape: Shape::PortalExit,
                        ..cell
                    },
                    2,
                    0,
                );
                assert_eq!(canvas.pixels[(cy * 200 + cx) as usize], 2);
                assert_eq!(canvas.pixels[(cy * 200 + cx + 1) as usize], 0);
                canvas.cell(
                    Cell {
                        shape: Shape::Portal,
                        ..cell
                    },
                    3,
                    4,
                );
                for dy in -11..=11 {
                    let mut width = 0;
                    for dx in -3..=3 {
                        let actual = canvas.pixels[((cy + dy) * 200 + cx + dx) as usize] == 3;
                        let expected =
                            f64::from(dx * dx) / 6.25 + f64::from(dy * dy) / 110.25 <= 1.0;
                        assert_eq!(
                            actual, expected,
                            "filled ellipse at {metrics:?}, ({dx}, {dy})"
                        );
                        width += usize::from(actual);
                    }
                    if dy == 0 {
                        assert_eq!(width, 5);
                    }
                    if dy.abs() == 10 {
                        assert_eq!(width, 1);
                    }
                }
                // Both sides of the border survive even when the cell is
                // narrower than the ellipse and only one side owns the route.
                assert_eq!(canvas.pixels[(cy * 200 + cx - 2) as usize], 3);
                assert_eq!(canvas.pixels[(cy * 200 + cx + 2) as usize], 3);
                canvas.cell(
                    Cell {
                        shape: Shape::FocusedPortal,
                        ..cell
                    },
                    4,
                    5,
                );
                assert_eq!(canvas.pixels[(cy * 200 + cx) as usize], 4);
            }
        }
    }

    #[test]
    fn heads_share_pixel_clearance_rotation_and_continuous_shafts() {
        let mut pixels = vec![0; 120 * 120];
        let metrics = Metrics {
            width: 9,
            height: 20,
        };
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width: 120,
            height: 120,
            density: 1,
            metrics,
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, 120, 120),
        };
        canvas.head(9, 20, Shape::Right, 1);
        canvas.head(54, 20, Shape::Down, 2);
        let right_border = 18 + 4;
        let lower_border = 40 + 9;
        assert_eq!(
            right_border
                - (0..120)
                    .filter(|&x| canvas.pixels[29 * 120 + x] == 1)
                    .max()
                    .unwrap() as i32,
            GAP
        );
        assert_eq!(
            lower_border
                - (0..120)
                    .filter(|&y| canvas.pixels[y * 120 + 58] == 2)
                    .max()
                    .unwrap() as i32,
            GAP
        );
        assert!((9..=right_border - GAP).all(|x| canvas.pixels[(29 * 120 + x) as usize] == 1));
        assert!((20..=lower_border - GAP).all(|y| canvas.pixels[(y * 120 + 58) as usize] == 2));
        for back in 0..=7 {
            for side in -4..=4 {
                assert_eq!(
                    canvas.pixels[((29 + side) * 120 + right_border - GAP - back) as usize] == 1,
                    canvas.pixels[((lower_border - GAP - back) * 120 + 58 - side) as usize] == 2
                );
            }
        }
    }
    #[test]
    fn top_aligned_rule_survives_clipping_at_its_cell_edge() {
        let mut pixels = vec![0; 9 * 40];
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width: 9,
            height: 40,
            density: 1,
            metrics: Metrics {
                width: 9,
                height: 20,
            },
            origin: (0, 0),
            radius: 0,
            clip: (0, 20, 9, 40),
        };
        let rule = Cell {
            x: 0,
            y: 1,
            shape: Shape::HorizontalTop,
            color: Color::Magenta,
            sequential: false,
            departure: Departure::None,
            halo_radius: 0,
            halo_color: Color::Magenta,
            clip: Rect::new(0, 1, 1, 1),
        };
        for pass in 0..4 {
            canvas.cell(rule, 1, pass);
        }
        assert!(
            canvas.pixels[20 * 9..21 * 9]
                .iter()
                .all(|&pixel| pixel == 1)
        );
        assert!(canvas.pixels[..20 * 9].iter().all(|&pixel| pixel == 0));
        assert!(canvas.pixels[21 * 9..].iter().all(|&pixel| pixel == 0));
    }

    #[test]
    fn crossing_preserves_horizontal_color_except_exact_vertical_pixels() {
        let mut pixels = vec![0; 9 * 20];
        let mut canvas = Canvas {
            source_rows: None,
            pixels: &mut pixels,
            width: 9,
            height: 20,
            density: 1,
            metrics: Metrics {
                width: 9,
                height: 20,
            },
            origin: (0, 0),
            radius: 0,
            clip: (0, 0, 9, 20),
        };
        let horizontal = Cell {
            x: 0,
            y: 0,
            shape: Shape::Horizontal,
            color: Color::Magenta,
            sequential: false,
            departure: Departure::None,
            halo_radius: 0,
            halo_color: Color::Magenta,
            clip: Rect::new(0, 0, 1, 1),
        };
        let vertical = Cell {
            shape: Shape::Vertical,
            sequential: true,
            ..horizontal
        };
        for pass in 0..4 {
            canvas.cell(horizontal, 1, pass);
            canvas.cell(vertical, 2, pass);
        }
        for x in 0..9 {
            assert_eq!(canvas.pixels[9 * 9 + x], if x == 4 { 2 } else { 1 });
        }
        for y in 0..20 {
            assert_eq!(canvas.pixels[y * 9 + 4], 2);
        }
    }
    #[test]
    fn rounded_departures_stop_at_the_arc_tangent_without_a_stub() {
        for (shape, departure) in [
            (Shape::BottomRight, Departure::Right),
            (Shape::TopRight, Departure::Right),
            (Shape::BottomLeft, Departure::Left),
            (Shape::TopLeft, Departure::Left),
            (Shape::BottomRight, Departure::Down),
            (Shape::BottomLeft, Departure::Down),
        ] {
            let mut pixels = vec![0; 54 * 100];
            let mut canvas = Canvas {
                source_rows: None,
                pixels: &mut pixels,
                width: 54,
                height: 100,
                density: 1,
                metrics: Metrics {
                    width: 9,
                    height: 20,
                },
                origin: (0, 0),
                radius: 0,
                clip: (0, 0, 54, 100),
            };
            let cell = Cell {
                x: 2,
                y: 2,
                shape,
                color: Color::Magenta,
                sequential: false,
                departure,
                halo_radius: 0,
                halo_color: Color::Magenta,
                clip: Rect::new(0, 0, 6, 5),
            };
            for pass in 0..4 {
                canvas.cell(cell, 1, pass);
            }
            let ink = |x: usize, y: usize| canvas.pixels[y * 54 + x] == 1;
            assert!(
                !ink(22, 49),
                "a rounded turn must not retain a square-corner stub"
            );
            let start: (usize, usize) = match departure {
                Departure::Right => {
                    assert!(ink(16, 49) && !ink(15, 49));
                    assert!(!ink(21, 49));
                    (16, 49)
                }
                Departure::Left => {
                    assert!(ink(28, 49) && !ink(29, 49));
                    assert!(!ink(23, 49));
                    (28, 49)
                }
                Departure::Down => {
                    assert!(ink(22, 32) && !ink(22, 31));
                    assert!(!ink(22, 48));
                    (22, 32)
                }
                Departure::None => unreachable!(),
            };
            // Every stroke pixel belongs to the continuous departure/arc/shaft,
            // including diagonal adjacency along the rounded one-pixel curve.
            let mut pending = vec![start];
            let mut visited = std::collections::HashSet::from([start]);
            while let Some((x, y)) = pending.pop() {
                for nx in x.saturating_sub(1)..=(x + 1).min(53) {
                    for ny in y.saturating_sub(1)..=(y + 1).min(99) {
                        if ink(nx, ny) && visited.insert((nx, ny)) {
                            pending.push((nx, ny));
                        }
                    }
                }
            }
            assert_eq!(
                visited.len(),
                canvas.pixels.iter().filter(|&&p| p == 1).count()
            );
        }
    }

    fn render_scene(scene: &Scene) -> Renderer {
        let mut renderer = Renderer {
            palette: Some(std::array::from_fn(|index| {
                [50 + index as u8 * 10, 200 - index as u8 * 10, 100]
            })),
            sixel: true,
            metrics: Some(Metrics {
                width: 9,
                height: 20,
            }),
            screen_cells: None,
            notice: "",
            pixels: Vec::new(),
            colors: Vec::new(),
            halo_colors: Vec::new(),
            encoded: Vec::new(),
            encoder: SixelEncoder::default(),
            previous: Vec::new(),
            previous_clip: Rect::default(),
            previous_metrics: None,
            painted: false,
            graph: graph_raster::GraphRaster::new(),
        };
        renderer.paint(&mut Vec::new(), &[scene]).unwrap();
        renderer
    }

    #[test]
    fn icon_only_compact_header_preserves_bot_pixels() {
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = Rect::new(0, 0, 4, 2);
        scene.icons.push(Icon {
            heading: false,
            rect: Rect::new(1, 0, 2, 1),
            kind: IconKind::BotCompact,
            color: Color::Magenta,
            gradient: None,
            background: Color::Reset,
        });
        let mut renderer = render_scene(&Scene::default());
        let mut expected = Vec::new();
        renderer
            .graph
            .paint(
                &mut expected,
                &[&scene],
                renderer.metrics.unwrap(),
                &renderer.palette.unwrap(),
            )
            .unwrap();
        let mut actual = Vec::new();
        renderer.paint(&mut actual, &[&scene]).unwrap();
        let pixels = |output: &[u8]| {
            let prefix = b"\x1b7\x1b[1;1H\x1bP7;1;q\"1;1;36;40";
            let raster = output
                .strip_prefix(prefix)
                .expect("compact header icon must emit its SIXEL raster")
                .strip_suffix(b"\x1b8")
                .unwrap();
            decode_sixel(raster, 36, 40).0
        };
        assert_eq!(pixels(&actual), pixels(&expected));
    }

    #[test]
    fn native_popup_preserves_raster_pixels_outside_exact_bounds() {
        let area = Rect::new(0, 0, 24, 16);
        let panel = Rect::new(9, 6, 10, 6);
        let mut board = Scene::default();
        board.reset(true);
        board.extend_clip(area);
        board.set_transform(GraphTransform {
            viewport: area, scale: 1.0, offset_x: 0.0, offset_y: 0.0,
        });
        for y in 0..area.height {
            for x in 0..area.width {
                board.cell(i32::from(x), i32::from(y), "─", Color::Cyan, false, Departure::None);
            }
        }
        let mut popup = Scene::default();
        popup.reset(true);
        popup.overlay = true;
        popup.native_overlay = true;
        popup.extend_clip(panel);
        popup.buttons.push(HeaderButton {
            rect: panel,
            label: super::super::view::rounded().inner(panel),
            pixel_edges: [0; 4],
            center_contents: false,
            background: Color::Reset,
            border: Color::Magenta,
            rounded_left: true,
            rounded_right: true,
        });
        let mut renderer = render_scene(&Scene::default());
        let metrics = renderer.metrics.unwrap();
        let palette = renderer.palette.unwrap();
        let width = usize::from(area.width) * metrics.width as usize;
        let height = usize::from(area.height) * metrics.height as usize;
        let mut image = |scenes: &[&Scene]| {
            let mut output = Vec::new();
            assert!(renderer.graph.paint(&mut output, scenes, metrics, &palette).unwrap());
            let payload = output.iter().position(|byte| *byte == b'#').unwrap();
            decode_sixel(&output[payload..output.len() - 2], width, height).0
        };
        let before = image(&[&board]);
        board.tab_exclusion = panel;
        let after = image(&[&board, &popup]);
        assert!(before.iter().any(|pixel| *pixel != 0));
        for y in 0..height {
            for x in 0..width {
                let cell = ((x / metrics.width as usize) as u16, (y / metrics.height as usize) as u16);
                if !panel.contains(cell.into()) {
                    assert_eq!(before[y * width + x] != 0, after[y * width + x] != 0,
                        "popup changed exposed graph pixel {x},{y}");
                }
            }
        }
        let x = usize::from(panel.x + 2) * metrics.width as usize;
        assert!((usize::from(panel.y + 2) * metrics.height as usize
            ..usize::from(panel.bottom() - 2) * metrics.height as usize)
            .all(|y| after[y * width + x] == 0));
    }

    #[test]
    fn route_halos_have_equal_pixel_width_and_keep_fifo_crossing_and_tip_ownership() {
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = Rect::new(0, 0, 10, 6);
        for x in 1..8 {
            assert!(scene.cell(x, 2, "─", Color::Magenta, false, Departure::None));
            scene.highlight_last(scene.clip);
        }
        for y in 0..5 {
            assert!(scene.cell(4, y, "│", Color::Cyan, true, Departure::None));
            scene.highlight_last(scene.clip);
        }
        assert!(scene.cell(8, 2, "▶", Color::Magenta, false, Departure::None));
        scene.highlight_last(scene.clip);
        let renderer = render_scene(&scene);
        let ink = |x: usize, y: usize| renderer.pixels[y * 90 + x];
        // Away from the crossing, both perpendicular profiles are 13 pixels.
        assert_eq!((30..70).filter(|&y| ink(22, y) != 0).count(), 13);
        assert_eq!((20..60).filter(|&x| ink(x, 15) != 0).count(), 13);
        let horizontal = ink(22, 49);
        let vertical = ink(40, 15);
        assert_ne!(horizontal, vertical);
        assert_eq!(ink(39, 49), horizontal);
        assert_eq!(ink(40, 49), vertical);
        assert_eq!(ink(41, 49), horizontal);
        // Destination border is x85: halo and arrowhead still stop at x82.
        assert_eq!(ink(82, 49), horizontal);
        assert!((83..90).all(|x| ink(x, 49) == 0));
    }

    #[test]
    fn box_glow_is_hollow_rounded_and_does_not_invent_a_clipped_border() {
        use ratatui::widgets::{Block, BorderType, Borders, Widget};
        let area = Rect::new(0, 0, 10, 6);
        let rect = Rect::new(1, 1, 6, 3);
        for enabled in [false, true] {
            let mut buffer = Buffer::empty(area);
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .render(rect, &mut buffer);
            buffer[(3, 2)].set_symbol("T");
            let mut scene = Scene::default();
            scene.reset(enabled);
            scene.clip = area;
            scene.border(&mut buffer, rect.into(), area, Color::Magenta);
            assert_eq!(buffer[(3, 2)].symbol(), "T");
            assert!(buffer.content.iter().all(|cell| cell.bg == Color::Reset));
            if !enabled {
                continue;
            }
            let renderer = render_scene(&scene);
            assert!((33..66).all(|y| (17..55).all(|x| renderer.pixels[y * 90 + x] == 0)));
            assert_eq!(
                renderer.pixels[20 * 90 + 9],
                0,
                "rounded corner must stay transparent"
            );
            assert_ne!(renderer.pixels[29 * 90 + 30], 0);

            scene.reset(true);
            scene.clip = Rect::new(2, 1, 5, 4);
            scene.border(&mut buffer, rect.into(), scene.clip, Color::Magenta);
            let cropped = render_scene(&scene);
            assert!(
                (15..45).all(|y| cropped.pixels[y * 45] == 0),
                "viewport cut through a box interior must not acquire a left edge"
            );
        }
    }

    #[test]
    fn modal_borders_survive_overlapping_connector_glyph_clearance() {
        use ratatui::widgets::{Block, Borders, Widget};
        let area = Rect::new(0, 0, 10, 6);
        let modal = Rect::new(2, 2, 6, 3);
        let mut buffer = Buffer::empty(area);
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = area;
        for y in [1, 2] {
            buffer[(3, y)].set_symbol("│");
            scene.cell(3, y as i32, "│", Color::Cyan, false, Departure::None);
        }
        Block::default()
            .borders(Borders::ALL)
            .render(modal, &mut buffer);
        scene.tab_exclusion = modal;
        scene.clear_glyphs(&mut buffer);
        assert_eq!(
            buffer[(3, 2)].symbol(),
            "─",
            "the popup owns overlapping cells"
        );
        assert_eq!(
            buffer[(3, 1)].symbol(),
            " ",
            "exposed routes still use SIXEL"
        );
    }

    #[test]
    fn halo_palette_shimmers_without_recoloring_strokes_and_modal_reset_clears_scene() {
        let mut scene = Scene::default();
        scene.reset(true);
        scene.clip = Rect::new(0, 0, 5, 3);
        scene.cell(2, 1, "╭", Color::Rgb(220, 80, 160), false, Departure::None);
        scene.highlight_last(scene.clip);
        let mut renderer = render_scene(&scene);
        let mut initial = Vec::new();
        renderer.paint(&mut initial, &[&scene]).unwrap();
        scene.elapsed_ms = SHIMMER_PERIOD_MS / 2;
        let mut shifted = Vec::new();
        renderer.paint(&mut shifted, &[&scene]).unwrap();
        assert_ne!(initial, shifted);
        // Bright shafts keep the same RGB register while only dim halos move.
        let shaft = format!("#{};2;86;31;63", renderer.pixels[29 * 45 + 26]);
        assert!(
            initial
                .windows(shaft.len())
                .any(|bytes| bytes == shaft.as_bytes())
        );
        assert!(
            shifted
                .windows(shaft.len())
                .any(|bytes| bytes == shaft.as_bytes())
        );
        scene.elapsed_ms = SHIMMER_PERIOD_MS;
        let mut cycled = Vec::new();
        renderer.paint(&mut cycled, &[&scene]).unwrap();
        assert_eq!(initial, cycled);
        scene.reset(true);
        let mut modal = Vec::new();
        renderer.paint(&mut modal, &[&scene]).unwrap();
        assert!(
            modal.is_empty(),
            "modal redraw must not restore old graph pixels"
        );
    }

    #[test]
    fn graph_hit_projection_rounds_outward_and_preserves_fractional_origin() {
        let transform = GraphTransform {
            viewport: Rect::new(10, 5, 20, 10),
            scale: 1.25,
            offset_x: -0.375,
            offset_y: 0.25,
        };
        assert_eq!(
            transform.rect(Rect::new(0, 0, 3, 2)),
            Rect::new(10, 5, 4, 3)
        );
        assert!(transform.rect(Rect::new(30, 0, 3, 2)).is_empty());
        let point = transform.point(4.25, 3.75);
        assert_eq!(transform.inverse(point.0, point.1), (4.25, 3.75));
        let mut scene = Scene::default();
        scene.set_transform(transform);
        assert_eq!(scene.physical_clip(), transform.viewport);
        assert_eq!(scene.graph_transform().unwrap().point(4.25, 3.75), point);
    }
}
