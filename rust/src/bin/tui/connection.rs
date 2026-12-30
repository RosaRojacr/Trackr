use std::sync::mpsc::Sender;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::{
    routing::MAX_CONNECTIONS_PER_SIDE,
    types::{HerdrHierarchy, Project, TaskKind},
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Widget, Wrap},
};
use reqwest::Method;
use serde_json::{Value, json};

use super::{
    Clipboard,
    form::{Field, Form},
    graphics::Scene,
    input::Input,
    keycaps, menu, menu_layout,
    models::Model,
    network::Work,
    view,
};

const KINDS: [&str; 4] = [
    "Human-in-the-loop",
    "Link to code file",
    "LLM Pre-coded",
    "LLM as Judge",
];
const KIND_WIRE: [&str; 5] = [
    "human",
    "linked_code",
    "pre_coded",
    "llm_judge",
    "unconditional",
];
const LANGUAGES: [&str; 13] = [
    "python",
    "javascript",
    "typescript",
    "rust",
    "c",
    "cpp",
    "go",
    "ruby",
    "php",
    "perl",
    "shell",
    "lua",
    "r",
];
fn kind_palette(kind: usize) -> TaskKind {
    [
        TaskKind::PromptUserToCompleteTask,
        TaskKind::AgenticLoop,
        TaskKind::Standard,
        TaskKind::AskUser,
    ][kind]
}

fn kind_style(kind: usize) -> (Color, view::MenuTextAnimation) {
    if kind == 4 {
        return (
            view::MAUVE,
            view::MenuTextAnimation::TaskKind(TaskKind::AskUser),
        );
    }
    if kind == 2 {
        (Color::Cyan, view::MenuTextAnimation::Cyan)
    } else {
        let palette = kind_palette(kind);
        (
            view::task_kind_base(palette),
            view::MenuTextAnimation::TaskKind(palette),
        )
    }
}

#[derive(Clone, Debug)]
pub enum Purpose {
    Connections,
    Decisions,
    Generations,
    Defaults,
    Generate(String),
    Poll(String),
    CancelGeneration,
    Save,
    Delete(String),
    Receipt,
}
pub struct Request {
    pub purpose: Purpose,
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
}
pub struct Response {
    pub purpose: Purpose,
    pub result: Result<Value, super::network::Failure>,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub reference: Value,
    pub label: String,
    pub native_observation: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub reference: Value,
    pub rect: WorldRect,
    pub column: usize,
}

/// Unclipped graph coordinates. Screen rectangles are only produced for painting/hits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorldRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WorldRect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(self) -> i32 {
        self.y + self.height
    }
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    fn inner(self) -> Self {
        Self::new(
            self.x + 1,
            self.y + 1,
            (self.width - 2).max(0),
            (self.height - 2).max(0),
        )
    }
}

impl From<Rect> for WorldRect {
    fn from(rect: Rect) -> Self {
        Self::new(
            i32::from(rect.x),
            i32::from(rect.y),
            i32::from(rect.width),
            i32::from(rect.height),
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RouteViewport {
    pub area: Rect,
    /// Translation from world coordinates into the destination buffer.
    pub offset_x: i32,
    pub offset_y: i32,
}

impl RouteViewport {
    pub fn screen_point(self, x: i32, y: i32) -> Option<(u16, u16)> {
        let x = x + self.offset_x;
        let y = y + self.offset_y;
        WorldRect::from(self.area)
            .contains(x, y)
            .then_some((x as u16, y as u16))
    }

    pub fn clipped_rect(self, rect: WorldRect) -> Rect {
        let left = (rect.x + self.offset_x).max(i32::from(self.area.x));
        let top = (rect.y + self.offset_y).max(i32::from(self.area.y));
        let right = (rect.right() + self.offset_x).min(i32::from(self.area.right()));
        let bottom = (rect.bottom() + self.offset_y).min(i32::from(self.area.bottom()));
        if left >= right || top >= bottom {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldEdge {
    pub source: Value,
    pub target: Value,
    pub id: String,
    pub key: String,
}

#[derive(Clone, Copy, Debug, Default)]
struct RoutePlan {
    source_offset: i32,
    target_offset: i32,
    exit_lane: usize,
    entry_lane: usize,
    exit_y: i32,
    entry_y: i32,
    crossing_y: Option<i32>,
    exit_corridor: Option<(i32, usize)>,
    entry_corridor: Option<(i32, usize)>,
    right_entry: bool,
    left_exit: bool,
    compact: bool,
}

fn port_offset(rank: usize, degree: usize, height: i32) -> i32 {
    let capacity = MAX_CONNECTIONS_PER_SIDE.min(height.max(1) as usize);
    let count = degree.min(capacity);
    let rank = rank.min(count.saturating_sub(1)) as i32;
    if count % 2 == 0 {
        rank - count as i32 / 2 + i32::from(rank >= count as i32 / 2)
    } else {
        rank - count as i32 / 2
    }
}

pub const ROUTE_ROW_GUTTER: i32 = MAX_CONNECTIONS_PER_SIDE as i32 + 2;

pub fn port_height(degree: usize) -> i32 {
    match degree.min(MAX_CONNECTIONS_PER_SIDE) {
        0 | 1 => 3,
        2 | 3 => 5,
        _ => 7,
    }
}

fn max_degree_refs<'a>(edges: impl Iterator<Item = (&'a Value, &'a Value)>) -> usize {
    let mut counts = std::collections::HashMap::new();
    for (source, target) in edges {
        for (outgoing, reference) in [(true, source), (false, target)] {
            *counts.entry((outgoing, reference)).or_insert(0usize) += 1;
        }
    }
    counts.values().copied().max().unwrap_or(0)
}

/// One corridor is shared by the right ports of one column and left ports of
/// the next. The outer margins have the same bounded five-lane capacity.
/// Also serves standalone routes without prepared corridor values.
fn corridor(rect: WorldRect, anchors: &[Anchor], outgoing: bool) -> (i32, usize) {
    let left = if outgoing {
        rect.right()
    } else {
        anchors
            .iter()
            .map(|a| a.rect.right())
            .filter(|&x| x < rect.x)
            .max()
            .unwrap_or(rect.x - MAX_CONNECTIONS_PER_SIDE as i32 - 3)
    };
    let right = anchors
        .iter()
        .map(|a| a.rect.x)
        .filter(|&x| x > left)
        .min()
        .unwrap_or(left + MAX_CONNECTIONS_PER_SIDE as i32 + 3);
    (
        left + 1,
        (right - left - 3)
            .max(1)
            .min(MAX_CONNECTIONS_PER_SIDE as i32) as usize,
    )
}

struct PreparedRoutes {
    endpoints: Vec<Option<(usize, usize)>>,
    order: Vec<usize>,
    outgoing: Vec<Vec<usize>>,
    incoming: Vec<Vec<usize>>,
    corridors: Vec<[(i32, usize); 2]>,
}

impl PreparedRoutes {
    fn new(edges: &[WorldEdge], anchors: &[Anchor]) -> Self {
        let mut identities = std::collections::HashMap::with_capacity(anchors.len());
        for (index, anchor) in anchors.iter().enumerate() {
            // Match the first anchor, just as the original linear lookup did.
            identities.entry(&anchor.reference).or_insert(index);
        }
        let endpoints: Vec<_> = edges
            .iter()
            .map(|edge| {
                identities
                    .get(&edge.source)
                    .copied()
                    .zip(identities.get(&edge.target).copied())
            })
            .collect();
        let spans: Vec<_> = endpoints
            .iter()
            .map(|endpoints| {
                endpoints.map_or(0, |(source, target)| {
                    let source = anchors[source].rect;
                    let target = anchors[target].rect;
                    (source.y + source.height / 2).abs_diff(target.y + target.height / 2)
                })
            })
            .collect();
        let mut order: Vec<_> = (0..edges.len()).collect();
        // Stable sorting preserves combined native/saved/preview input order
        // when both span and key tie, including legacy duplicate branches.
        order.sort_by(|&a, &b| {
            spans[a]
                .cmp(&spans[b])
                .then_with(|| edges[a].key.cmp(&edges[b].key))
        });
        let mut outgoing = vec![Vec::new(); anchors.len()];
        let mut incoming = vec![Vec::new(); anchors.len()];
        for &index in &order {
            if let Some((source, target)) = endpoints[index] {
                outgoing[source].push(index);
                incoming[target].push(index);
            }
        }
        // Find strict predecessor/successor boundaries without rescanning every anchor.
        let mut left_edges: Vec<_> = anchors.iter().map(|anchor| anchor.rect.x).collect();
        let mut right_edges: Vec<_> = anchors.iter().map(|anchor| anchor.rect.right()).collect();
        left_edges.sort_unstable();
        left_edges.dedup();
        right_edges.sort_unstable();
        right_edges.dedup();
        let indexed_corridor = |rect: WorldRect, outgoing| {
            let left = if outgoing {
                rect.right()
            } else {
                right_edges
                    .partition_point(|&x| x < rect.x)
                    .checked_sub(1)
                    .map(|index| right_edges[index])
                    .unwrap_or(rect.x - MAX_CONNECTIONS_PER_SIDE as i32 - 3)
            };
            let right = left_edges
                .get(left_edges.partition_point(|&x| x <= left))
                .copied()
                .unwrap_or(left + MAX_CONNECTIONS_PER_SIDE as i32 + 3);
            (
                left + 1,
                (right - left - 3)
                    .max(1)
                    .min(MAX_CONNECTIONS_PER_SIDE as i32) as usize,
            )
        };
        let corridors = anchors
            .iter()
            .map(|anchor| {
                [
                    indexed_corridor(anchor.rect, true),
                    indexed_corridor(anchor.rect, false),
                ]
            })
            .collect();
        Self {
            endpoints,
            order,
            outgoing,
            incoming,
            corridors,
        }
    }
}

fn plan_routes(
    edges: &[WorldEdge],
    geometry: &RoutingGeometry,
    dag: bool,
    prepared: &PreparedRoutes,
) -> Vec<RoutePlan> {
    let anchors = &geometry.anchors;
    let mut plans = vec![RoutePlan::default(); edges.len()];
    for (node, anchor) in anchors.iter().enumerate() {
        for outgoing in [true, false] {
            let attached = if outgoing {
                &prepared.outgoing[node]
            } else {
                &prepared.incoming[node]
            };
            for (rank, index) in attached.iter().copied().enumerate() {
                let offset = if dag || anchor.rect.height > 1 {
                    port_offset(
                        rank,
                        attached.len(),
                        anchor.rect.height.saturating_sub(2).max(1),
                    )
                } else {
                    0
                };
                if outgoing {
                    plans[index].source_offset = offset;
                } else {
                    plans[index].target_offset = offset;
                }
            }
        }
    }
    let mut corridor_ranks: std::collections::HashMap<i32, usize> =
        std::collections::HashMap::new();
    let mut portal_slots = std::collections::HashSet::new();
    let mut crossing_ranks: std::collections::HashMap<(i32, i32), usize> =
        std::collections::HashMap::new();
    for &index in &prepared.order {
        let Some((source_index, target_index)) = prepared.endpoints[index] else {
            continue;
        };
        let source_anchor = &anchors[source_index];
        let target_anchor = &anchors[target_index];
        let source = source_anchor.rect;
        let target = target_anchor.rect;
        let sy = source.y + source.height / 2 + plans[index].source_offset;
        let ty = target.y + target.height / 2 + plans[index].target_offset;
        if dag && geometry.ordinary_graph {
            if source_anchor.column.abs_diff(target_anchor.column) > 1 {
                continue; // Portal fragments need port offsets, not corridors.
            }
            // Ordinary Graph has independent agent lanes. Only the endpoint's
            // own checklist/loop footprint may push its rail outwards; a wide
            // card in another lane must not send every link around the world.
            let rail = |rect: WorldRect| {
                geometry
                    .protected
                    .iter()
                    .filter(|obstacle| {
                        obstacle.y < source.bottom().max(target.bottom())
                            && obstacle.bottom() > source.y.min(target.y)
                            && obstacle.x < rect.right()
                            && obstacle.right() > rect.x
                    })
                    .fold(rect.right(), |right, obstacle| right.max(obstacle.right()))
                    + 2
            };
            plans[index].compact = true;
            plans[index].left_exit = source_anchor.column != target_anchor.column
                && target.right() + 2 < source.x;
            plans[index].right_entry = target.x < source.right() + 2;
            if source == target && plans[index].source_offset == plans[index].target_offset {
                plans[index].source_offset = 1;
                plans[index].target_offset = -1;
            }
            let mut exit = if plans[index].left_exit { source.x - 3 } else { rail(source) };
            let mut entry = if plans[index].right_entry {
                rail(target)
            } else {
                target.x - 3
            };
            if plans[index].right_entry && source_anchor.column == target_anchor.column {
                exit = exit.max(entry);
                entry = exit;
            }
            let rank = corridor_ranks.entry(exit).or_default();
            let lane = (*rank).min(MAX_CONNECTIONS_PER_SIDE - 1);
            *rank = rank.saturating_add(1);
            plans[index].exit_corridor = Some((exit, MAX_CONNECTIONS_PER_SIDE));
            plans[index].entry_corridor = Some((entry, MAX_CONNECTIONS_PER_SIDE));
            plans[index].exit_lane = lane;
            plans[index].entry_lane = lane;
            continue;
        }
        let portals = if !dag && source_anchor.column != target_anchor.column {
            geometry
                .columns
                .get(source_anchor.column)
                .copied()
                .zip(geometry.columns.get(target_anchor.column).copied())
        } else {
            None
        };
        let exit = prepared.corridors[source_index][0];
        let entry = prepared.corridors[target_index][1];
        plans[index].exit_corridor = Some(exit);
        plans[index].entry_corridor = Some(entry);
        for outgoing in [true, false] {
            if portals.is_none() && !outgoing && exit.0 == entry.0 {
                plans[index].entry_lane = plans[index].exit_lane;
                continue;
            }
            let portal = portals.map(|(source_column, target_column)| {
                if outgoing {
                    (sy, source_column.right() - 1, source_column)
                } else {
                    (ty, target_column.x, target_column)
                }
            });
            let (base, capacity) = if let Some((_, far, _)) = portal {
                let (base, end) = if outgoing {
                    (
                        (source.right() + 1).min(far - 1).max(source.right()),
                        far - 1,
                    )
                } else {
                    ((far + 1).min(target.x - 3).max(far), target.x - 3)
                };
                (
                    base,
                    (end - base + 1).max(1).min(MAX_CONNECTIONS_PER_SIDE as i32) as usize,
                )
            } else if outgoing {
                exit
            } else {
                entry
            };
            // Ranking never recycles a left lane for a longer span, even when
            // that lane happens to be free. Overflow shares the rightmost lane.
            let rank = corridor_ranks.entry(base).or_default();
            let lane = (*rank).min(capacity - 1);
            *rank = rank.saturating_add(1);
            let portal_y = if let Some((row, far, column)) = portal {
                let preferred = row + 2 + lane as i32;
                let low = column.y + 1;
                let height = (column.height - 2).max(1);
                (0..height)
                    .map(|offset| low + (preferred - low + offset).rem_euclid(height))
                    .find(|&y| !portal_slots.contains(&(far, y)))
                    .unwrap_or_else(|| low + (preferred - low).rem_euclid(height))
            } else {
                0
            };
            if let Some((_, far, _)) = portal {
                portal_slots.insert((far, portal_y));
            }
            if outgoing {
                plans[index].exit_lane = lane;
                plans[index].exit_y = portal_y;
            } else {
                plans[index].entry_lane = lane;
                plans[index].entry_y = portal_y;
            }
        }
        if portals.is_none() {
            let exit_x = exit.0 + plans[index].exit_lane as i32;
            let entry_x = entry.0 + plans[index].entry_lane as i32;
            let left = exit_x.min(target.x - 2);
            let right = exit_x.max(target.x - 2);
            let crosses_column = anchors.iter().any(|anchor| {
                let rect = anchor.rect;
                ty >= rect.y && ty < rect.bottom() && left < rect.right() && right >= rect.x
            });
            if crosses_column {
                let across = |rect: WorldRect| {
                    rect.x <= exit_x.max(entry_x) && rect.right() > exit_x.min(entry_x)
                };
                let (low, high) = if target.y + target.height / 2 < source.y + source.height / 2 {
                    let previous = anchors
                        .iter()
                        .map(|anchor| anchor.rect)
                        .filter(|&rect| rect.bottom() <= source.y && across(rect))
                        .map(WorldRect::bottom)
                        .max()
                        .unwrap_or(geometry.bounds.y);
                    (previous + 1, source.y - 2)
                } else {
                    let next = anchors
                        .iter()
                        .map(|anchor| anchor.rect)
                        .filter(|&rect| rect.y >= source.bottom() && across(rect))
                        .map(|rect| rect.y)
                        .min()
                        .unwrap_or(geometry.bounds.bottom());
                    (source.bottom() + 1, next - 2)
                };
                if low <= high {
                    let capacity = ((high - low + 1) as usize).min(MAX_CONNECTIONS_PER_SIDE);
                    let rank = crossing_ranks.entry((low, high)).or_default();
                    plans[index].crossing_y = Some(low + (*rank).min(capacity - 1) as i32);
                    *rank = rank.saturating_add(1);
                }
            }
        }
    }
    plans
}

#[derive(Default)]
pub struct RoutingGeometry {
    pub anchors: Vec<Anchor>,
    pub columns: Vec<WorldRect>,
    pub bounds: WorldRect,
    pub viewport: RouteViewport,
    /// Independent Kanban scrolling is applied only after whole-world planning.
    pub column_viewports: Vec<RouteViewport>,
    /// Actual heads of the underlying graph, including those outside the viewport.
    pub protected: Vec<WorldRect>,
    /// Presentation metadata indexed by the same lane as each graph anchor.
    pub agent_lanes: Vec<(std::sync::Arc<str>, Color)>,
    /// Starts of lanes 1..N on the cross-flow axis, in the divider renderer's world coordinates.
    pub graph_dividers: Vec<i32>,
    pub graph_rows: bool,
    pub ordinary_graph: bool,
}

struct EdgeSpec<'a> {
    source: &'a Value,
    target: &'a Value,
    id: &'a str,
    option_id: Option<&'a str>,
}

impl EdgeSpec<'_> {
    fn edge(&self) -> WorldEdge {
        WorldEdge {
            source: self.source.clone(),
            target: self.target.clone(),
            id: self.id.into(),
            key: match self.option_id {
                Some(option) => {
                    format!("group:{}:{}:{}:{option}", self.source, self.target, self.id)
                }
                None => format!("preview:{}:{}", self.source, self.target),
            },
        }
    }
}

// Retain one exact generation, never edge history or a world-sized raster.
// Active-view headroom admits larger graphs; parking a project releases any
// generation beyond the previous count/key limits so this headroom cannot
// accumulate across inactive projects. Oversized generations still stream.
// Key/metadata estimates and exact-sized run payloads are separately bounded;
// allocator overhead, source geometry and cold-planning scratch are additional.
const MAX_PARKED_ROUTE_ANCHORS: usize = 4096;
const MAX_PARKED_ROUTE_EDGES: usize = 16_384;
const MAX_PARKED_ROUTE_KEY_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHED_ROUTE_ANCHORS: usize = 8192;
const MAX_CACHED_ROUTE_EDGES: usize = 32_768;
const MAX_CACHED_ROUTE_RUNS: usize = 262_144;
const MAX_CACHED_ROUTE_KEY_BYTES: usize = 64 * 1024 * 1024;

struct RouteRun {
    start: (i32, i32),
    step: (i32, i32),
    len: u32,
    column: Option<usize>,
    symbol: &'static str,
    departure: bool,
}

impl RouteRun {
    fn point(&self, index: u32) -> (i32, i32) {
        (
            (i64::from(self.start.0) + i64::from(self.step.0) * i64::from(index)) as i32,
            (i64::from(self.start.1) + i64::from(self.step.1) * i64::from(index)) as i32,
        )
    }

    fn push(
        runs: &mut Vec<Self>,
        point: (i32, i32),
        symbol: &'static str,
        column: Option<usize>,
        departure: bool,
    ) {
        if let Some(last) = runs.last_mut() {
            if last.symbol == symbol
                && matches!(symbol, "─" | "│")
                && last.column == column
                && last.departure == departure
                && last.len < u32::MAX
            {
                let end = last.point(last.len - 1);
                let step = (point.0 - end.0, point.1 - end.1);
                if matches!(step, (1, 0) | (-1, 0) | (0, 1) | (0, -1))
                    && (last.len == 1 || last.step == step)
                {
                    last.step = step;
                    last.len += 1;
                    return;
                }
            }
        }
        runs.push(Self {
            start: point,
            step: (0, 0),
            len: 1,
            column,
            symbol,
            departure,
        });
    }

    fn visible_range(&self, viewport: RouteViewport, fringe: i32) -> std::ops::Range<u32> {
        let mut first = 0i64;
        let mut end = i64::from(self.len);
        for (origin, step, low, high) in [
            (
                self.start.0,
                self.step.0,
                i64::from(viewport.area.x) - i64::from(viewport.offset_x) - i64::from(fringe),
                i64::from(viewport.area.right()) - i64::from(viewport.offset_x) + i64::from(fringe),
            ),
            (
                self.start.1,
                self.step.1,
                i64::from(viewport.area.y) - i64::from(viewport.offset_y) - i64::from(fringe),
                i64::from(viewport.area.bottom()) - i64::from(viewport.offset_y)
                    + i64::from(fringe),
            ),
        ] {
            let origin = i64::from(origin);
            match step {
                1 => {
                    first = first.max(low - origin);
                    end = end.min(high - origin);
                }
                -1 => {
                    first = first.max(origin - high + 1);
                    end = end.min(origin - low + 1);
                }
                _ if origin < low || origin >= high => return 0..0,
                _ => {}
            }
        }
        if first >= end {
            0..0
        } else {
            first as u32..end as u32
        }
    }
}

struct CachedRoute {
    edge: usize,
    source: usize,
    target: usize,
    portals: Option<[(i32, i32); 2]>,
    selectable: bool,
    runs: Box<[RouteRun]>,
}

#[derive(Default)]
struct RoutePaint {
    emblems: Vec<(u16, u16, &'static str, Color, bool)>,
    // None records a visited nonvertical cell, not an unexamined original glyph.
    vertical_colors: std::collections::HashMap<(u16, u16), Option<Color>>,
    preserve_existing_vertical: bool,
    transform: Option<super::graphics::GraphTransform>,
}

struct WorldRoutes {
    anchors: Box<[Anchor]>,
    columns: Box<[WorldRect]>,
    graph_dividers: Box<[i32]>,
    graph_rows: bool,
    protected: Box<[WorldRect]>,
    bounds: WorldRect,
    dag: bool,
    ordinary_graph: bool,
    edges: Box<[WorldEdge]>,
    option_ids: Box<[Option<String>]>,
    routes: Box<[CachedRoute]>,
    key_bytes: usize,
    // Reused only for native-free ordinary boards after exact authored-key validation.
    task_degree: usize,
}

impl WorldRoutes {
    fn matches(
        &self,
        state: &State,
        geometry: &RoutingGeometry,
        dag: bool,
    ) -> bool {
        if self.dag != dag
            || self.ordinary_graph != geometry.ordinary_graph
            || self.bounds != geometry.bounds
            || self.anchors.as_ref() != geometry.anchors
            || self.columns.as_ref() != geometry.columns
            || self.graph_rows != geometry.graph_rows
            || self.graph_dividers.as_ref() != geometry.graph_dividers
            || self.protected.as_ref() != geometry.protected
        {
            return false;
        }
        self.matches_authored(state)
    }

    fn matches_authored(&self, state: &State) -> bool {
        let mut authored = state.edge_specs();
        for (edge, option) in self.edges
            .iter()
            .zip(self.option_ids.iter())
        {
            let Some(spec) = authored.next() else {
                return false;
            };
            if spec.source != &edge.source
                || spec.target != &edge.target
                || spec.id != edge.id
                || spec.option_id != option.as_deref()
            {
                return false;
            }
        }
        authored.next().is_none()
    }

    fn can_park(&self) -> bool {
        self.anchors.len() <= MAX_PARKED_ROUTE_ANCHORS
            && self.columns.len() <= MAX_PARKED_ROUTE_ANCHORS
            && self.protected.len() <= MAX_PARKED_ROUTE_EDGES * 2
            && self.edges.len() <= MAX_PARKED_ROUTE_EDGES
            && self.key_bytes <= MAX_PARKED_ROUTE_KEY_BYTES
    }

    fn key_bytes(
        geometry: &RoutingGeometry,
        edges: &[WorldEdge],
        option_ids: &[Option<String>],
    ) -> Option<usize> {
        if geometry.anchors.len() > MAX_CACHED_ROUTE_ANCHORS
            || geometry.columns.len() > MAX_CACHED_ROUTE_ANCHORS
            || geometry.protected.len() > MAX_CACHED_ROUTE_EDGES * 2
            || edges.len() > MAX_CACHED_ROUTE_EDGES
        {
            return None;
        }
        // Include allocation/node overhead, not just serialized JSON length.
        // The depth guard also declines pathological non-endpoint JSON values.
        fn value_bytes(value: &Value, depth: usize) -> usize {
            if depth > 32 {
                return MAX_CACHED_ROUTE_KEY_BYTES + 1;
            }
            let heap = match value {
                Value::String(value) => value.capacity(),
                Value::Array(values) => values.iter().fold(0usize, |sum, value| {
                    sum.saturating_add(value_bytes(value, depth + 1))
                }),
                Value::Object(values) => values.iter().fold(0usize, |sum, (key, value)| {
                    sum.saturating_add(256)
                        .saturating_add(key.capacity())
                        .saturating_add(value_bytes(value, depth + 1))
                }),
                Value::Number(value) => value.to_string().len(),
                _ => 0,
            };
            64usize.saturating_add(heap)
        }
        let mut bytes = geometry.anchors.len() * (std::mem::size_of::<Anchor>() + 64)
            + std::mem::size_of_val(geometry.graph_dividers.as_slice())
            + (geometry.columns.len() + geometry.protected.len())
                * std::mem::size_of::<WorldRect>()
            + edges.len()
                * (std::mem::size_of::<WorldEdge>() + std::mem::size_of::<CachedRoute>() + 128)
            + option_ids.len() * (std::mem::size_of::<Option<String>>() + 64);
        for anchor in &geometry.anchors {
            bytes = bytes.saturating_add(value_bytes(&anchor.reference, 0));
            if bytes > MAX_CACHED_ROUTE_KEY_BYTES {
                return None;
            }
        }
        for edge in edges {
            bytes = bytes
                .saturating_add(value_bytes(&edge.source, 0))
                .saturating_add(value_bytes(&edge.target, 0))
                .saturating_add(edge.id.capacity())
                .saturating_add(edge.key.capacity());
            if bytes > MAX_CACHED_ROUTE_KEY_BYTES {
                return None;
            }
        }
        for option in option_ids.iter().flatten() {
            bytes = bytes.saturating_add(option.capacity());
        }
        (bytes <= MAX_CACHED_ROUTE_KEY_BYTES).then_some(bytes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Field(usize),
    Kind(usize),
    Combine(bool),
    Save,
    Cancel,
    Close,
    Add,
    Remove(usize),
    Select(String),
    Decision(String, bool),
    Resolve(String),
    Retry(String),
    CancelDecision(String),
    History,
    Delete,
    Acknowledge,
    Recover,
    Arrow(usize, bool),
    Expand(usize),
    ExpandEvidence,
}
#[derive(Clone, Debug)]
struct OptionDraft {
    id: String,
    target: Value,
    label: Input,
}
#[derive(Clone, Debug)]
struct ConditionDraft {
    description: Input,
    generated_message: bool,
    model: Option<String>,
    language: String,
    directory: Input,
    file: Input,
    normal_returns: Vec<Value>,
    options: Vec<(String, Input, Input)>,
}

#[derive(Clone, Debug)]
struct Draft {
    token: String,
    id: Option<String>,
    title_icon: super::graphics::IconKind,
    revision: Option<u64>,
    source: Value,
    source_name: String,
    kind: usize,
    enabled: [bool; 4],
    conjunction: bool,
    conditions: [ConditionDraft; KIND_WIRE.len()],
    normal_label: Input,
    context: Form,
    options: Vec<OptionDraft>,
    max_traversals: u64,
    timeout: u64,
    generation: Option<Value>,
    validation_error: Option<String>,
    save_after_generation: bool,
    cancel_requested: bool,
    focus: usize,
    editing: bool,
    component: i8,
    header_close: bool,
    scroll: usize,
    default_directory: Option<String>,
    follow_focus: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorField {
    HumanMode,
    Description(usize),
    NormalLabel,
    Model(usize),
    Directory(usize),
    File(usize),
    Language(usize),
    Combine,
    Destination(usize),
    Label(usize),
    Condition(usize, usize),
    ReturnValue(usize),
    Add,
    Save,
    Cancel,
}

impl EditorField {
    fn condition_kind(self) -> Option<usize> {
        match self {
            Self::HumanMode => Some(0),
            Self::Description(kind)
            | Self::Model(kind)
            | Self::Directory(kind)
            | Self::File(kind)
            | Self::Language(kind)
            | Self::Condition(kind, _) => Some(kind),
            Self::ReturnValue(_) => Some(1),
            _ => None,
        }
    }

    fn multiline(self) -> bool {
        matches!(self, Self::Description(_) | Self::Condition(_, _))
    }
}
#[derive(Clone, Debug)]
struct Receipt {
    decision: Value,
    action: String,
    evidence: Input,
}
/// An endpoint retains its owning border even when several routes share a row.
#[derive(Clone, Debug)]
pub struct PortalEndpoint {
    pub column: usize,
    pub border_x: i32,
    pub row: i32,
    pub hit: Option<Rect>,
}

#[derive(Clone, Debug)]
pub struct PortalPair {
    pub key: String,
    pub id: String,
    pub source: Value,
    pub target: Value,
    pub source_endpoint: PortalEndpoint,
    pub target_endpoint: PortalEndpoint,
}

#[derive(Default)]
pub struct State {
    pub scene: super::graphics::Scene,
    pub connections: Vec<Value>,
    pub decisions: Vec<Value>,
    pub intervention_requested: Option<String>,
    pub selected: Option<String>,
    pub hovered_route: Option<String>,
    pub route_focus: bool,
    pub(super) route_emphasis_visible: bool,
    portal_pairs: Vec<PortalPair>,
    selected_portal: Option<String>,
    hovered_portal: Option<String>,
    portal_pointer: Option<(u16, u16)>,
    generations: Vec<Value>,
    pub picking: bool,
    pub source: Option<Value>,
    pub hovered: Option<Value>,
    draft: Option<Draft>,
    project: Option<Project>,
    receipt: Option<Receipt>,
    pub candidates: Vec<Candidate>,
    pending: usize,
    writing: bool,
    uncertain: bool,
    pub message: String,
    dragging: bool,
    code_directory: Option<String>,
    hits: Vec<(Rect, Action)>,
    focus_stops: Vec<(Rect, Action)>,
    tab_order: Vec<Action>,
    receipt_editing: bool,
    receipt_focus: Option<Action>,
    receipt_scroll: u16,
    receipt_follow: bool,
    input_area: Rect,
    input_first: usize,
    editor_hits: Vec<view::Hit>,
    hovered_action: Option<Action>,
    pub(super) pressed: Option<Action>,
    scrollbar: Rect,
    maximum_scroll: u16,
    pub arrow_hits: Vec<(Rect, String)>,
    decision_id: Option<String>,
    history: bool,
    pub inspect_task: bool,
    world_routes: Option<WorldRoutes>,
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
fn items<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}
fn panel(title: impl Into<String>) -> Block<'static> {
    Block::default()
        .title(title.into())
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(view::normal())
}
fn upsert(values: &mut Vec<Value>, value: Value) {
    if let Some(old) = values.iter_mut().find(|old| old["id"] == value["id"]) {
        *old = value;
    } else {
        values.push(value);
    }
}
pub fn task_ref(id: uuid::Uuid) -> Value {
    json!({"kind":"task","task_id":id})
}

fn known_degree(
    reference: &Value,
    outgoing: bool,
    excluded: Option<&str>,
    records: &[Value],
) -> usize {
    records
        .iter()
        .filter(|record| record["enabled"] != false && Some(text(record, "id")) != excluded)
        .map(|record| {
            let config = &record["configuration"];
            if outgoing {
                if &config["source"] == reference {
                    items(config, "options").len()
                } else {
                    0
                }
            } else {
                items(config, "options")
                    .iter()
                    .filter(|option| &option["target"] == reference)
                    .count()
            }
        })
        .sum::<usize>()
}

fn capacity_error(draft: &Draft, records: &[Value]) -> Option<String> {
    if draft.options.len() + known_degree(&draft.source, true, draft.id.as_deref(), records)
        > MAX_CONNECTIONS_PER_SIDE
    {
        return Some("Remove choices from this draft. Each task can have up to five outgoing arrows, excluding FIFO links. Saved records and history are unchanged.".into());
    }
    for option in &draft.options {
        let proposed = draft
            .options
            .iter()
            .filter(|other| other.target == option.target)
            .count();
        if proposed + known_degree(&option.target, false, draft.id.as_deref(), records)
            > MAX_CONNECTIONS_PER_SIDE
        {
            return Some("Choose another destination or remove an arrow. Each task can have up to five incoming arrows, excluding FIFO links. Saved records and history are unchanged.".into());
        }
    }
    None
}

impl Draft {
    fn focused_action(&self) -> Action {
        if self.header_close { return Action::Close; }
        if self.focus == usize::MAX { return Action::Kind(self.kind); }
        match self.field(self.focus) {
            Some(EditorField::Destination(i)) if self.component == 2 => Action::Remove(i),
            Some(EditorField::Combine) => Action::Combine(self.component == 0),
            Some(EditorField::Add) => Action::Add,
            Some(EditorField::Save) => Action::Save,
            Some(EditorField::Cancel) => Action::Cancel,
            _ => Action::Field(self.focus),
        }
    }

    /// Set presentation state only. Dispatch (including Remove/Save) is separate.
    fn focus_action(&mut self, action: &Action) {
        let field = match action {
            Action::Close => { self.header_close = true; self.editing = false; return; }
            Action::Kind(kind) => { self.kind = *kind; usize::MAX }
            Action::Combine(_) => 0,
            Action::Field(index) => *index,
            Action::Add => self.fields() - 3,
            Action::Save => self.fields() - 2,
            Action::Cancel => self.fields() - 1,
            Action::Remove(option) => {
                let Some(index) = self.field_iter().position(|f| f == EditorField::Destination(*option)) else { return };
                index
            }
            _ => return,
        };
        self.header_close = false;
        self.editing = false;
        self.focus = field;
        self.component = match action { Action::Combine(false) => 1, Action::Remove(_) => 2, _ => 0 };
        self.follow_focus = true;
    }

    fn toggle(&mut self, kind: usize) {
        self.enabled[kind] = !self.enabled[kind];
        self.kind = kind;
        self.invalidate();
        self.focus = usize::MAX;
        self.follow_focus = true;
    }

    fn condition_count(&self) -> usize {
        self.enabled.iter().filter(|enabled| **enabled).count()
    }

    fn option_input(&self, kind: usize, index: usize, scalar: bool) -> &Input {
        let id = &self.options[index].id;
        let (_, criterion, value) = self.conditions[kind]
            .options
            .iter()
            .find(|(option, _, _)| option == id)
            .expect("condition option draft");
        if scalar { value } else { criterion }
    }

    fn option_input_mut(&mut self, kind: usize, index: usize, scalar: bool) -> &mut Input {
        let id = &self.options[index].id;
        let (_, criterion, value) = self.conditions[kind]
            .options
            .iter_mut()
            .find(|(option, _, _)| option == id)
            .expect("condition option draft");
        if scalar { value } else { criterion }
    }

    fn synchronize_options(&mut self) {
        for condition in &mut self.conditions {
            condition
                .options
                .retain(|(id, _, _)| self.options.iter().any(|option| &option.id == id));
            for option in &self.options {
                if !condition.options.iter().any(|(id, _, _)| id == &option.id) {
                    condition
                        .options
                        .push((option.id.clone(), Input::default(), Input::default()));
                }
            }
        }
    }

    fn replay_native_tasks(&self, candidates: &[Candidate]) -> bool {
        candidates.iter().any(|candidate| {
            candidate.native_observation
                && (candidate.reference == self.source
                    || self
                        .options
                        .iter()
                        .any(|option| option.target == candidate.reference))
        })
    }

    fn uses_model(&self, kind: usize) -> bool {
        matches!(kind, 2 | 3) || kind == 0 && self.conditions[0].generated_message
    }

    fn configuration(&self) -> Result<Value, String> {
        let kinds: Vec<_> = (0..4).filter(|kind| self.enabled[*kind]).collect();
        if kinds.len() < 2 {
            return self.single_configuration(kinds.first().copied().unwrap_or(4));
        }
        let mut configuration = Value::Null;
        let mut conditions = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let single = self.single_configuration(kind)?;
            let criteria: serde_json::Map<String, Value> = items(&single, "options")
                .iter()
                .filter_map(|option| {
                    option
                        .get("condition")
                        .map(|criterion| (text(option, "id").to_owned(), criterion.clone()))
                })
                .collect();
            conditions.push(json!({
                "kind":single["kind"],"description":single["description"],"model":single["model"],
                "human_message_mode":single["human_message_mode"],"code":single["code"],"criteria":criteria,
            }));
            if configuration.is_null() {
                configuration = single;
            }
        }
        configuration["kind"] = json!("composite");
        configuration["description"] = json!("");
        configuration["model"] = Value::Null;
        configuration["code"] = Value::Null;
        configuration["human_message_mode"] = json!("written");
        for option in configuration["options"]
            .as_array_mut()
            .expect("serialized options")
        {
            option
                .as_object_mut()
                .expect("serialized option")
                .remove("condition");
        }
        configuration["composition"] = json!({
            "operator":if self.conjunction {"and"} else {"or"},
            "conditions":conditions,
        });
        Ok(configuration)
    }

    fn single_configuration(&self, kind: usize) -> Result<Value, String> {
        let condition = &self.conditions[kind];
        if self.uses_model(kind) {
            if condition.model.is_none() {
                return Err(format!(
                    "{}: choose a model you can access with your credentials.",
                    KINDS[kind]
                ));
            }
            if let Some(error) = self.context.validation() {
                return Err(error.into());
            }
        }
        let code = if matches!(kind, 1 | 2) {
            self.code_configuration(kind)?
        } else {
            Value::Null
        };
        let configuration = json!({
            "source":self.source,"kind":KIND_WIRE[kind],
            "description":condition.description.text.trim(),
            "normal_label":if self.normal_label.text.trim().is_empty() {None} else {Some(self.normal_label.text.trim())},
            "human_message_mode":if kind == 0 && condition.generated_message {"generated"} else {"written"},
            "model":if self.uses_model(kind) {condition.model.as_deref()} else {None},
            "options":self.options.iter().enumerate().map(|(index, option)| {
                let mut value = json!({"id":option.id,"target":option.target,"label":option.label.text.trim()});
                if matches!(kind, 2 | 3) {
                    value["condition"] = json!(self.option_input(kind, index, false).text.trim());
                }
                value
            }).collect::<Vec<_>>(),
            "code":code,"max_traversals":self.max_traversals,"timeout_seconds":self.timeout,
        });
        let parsed: herdr_trackr::routing::Configuration =
            serde::Deserialize::deserialize(&configuration).map_err(|error| error.to_string())?;
        parsed.validate().map_err(|error| error.to_string())?;
        Ok(configuration)
    }

    fn code_kind(&self) -> bool {
        self.enabled[1] || self.enabled[2]
    }

    fn code_configuration(&self, kind: usize) -> Result<Value, String> {
        let condition = &self.conditions[kind];
        let mut values = Vec::with_capacity(self.options.len() + 1);
        let mut mappings = Vec::with_capacity(self.options.len() + 1);
        if kind == 2 {
            if condition.directory.text.trim().is_empty() {
                return Err("Enter a code directory or wait for the default to load.".into());
            }
            values.push(json!(0));
            mappings.push(json!({"value":0,"choice":"normal"}));
        } else if condition.file.text.trim().is_empty() {
            return Err("Enter the path to an existing code file.".into());
        }
        for (index, option) in self.options.iter().enumerate() {
            let value = if kind == 2 {
                json!(index + 1)
            } else {
                let value: Value = serde_json::from_str(self.option_input(kind, index, true).text.trim())
                    .map_err(|_| format!("Enter a JSON return value for destination {}, such as true, 1, or \"approved\".", index + 1))?;
                if !matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_)) {
                    return Err(format!(
                        "For destination {}, use a boolean, number, or quoted string.",
                        index + 1
                    ));
                }
                value
            };
            if values.contains(&value) {
                return Err("Use a different return value for each destination.".into());
            }
            mappings.push(json!({"value":value,"choice":option.id}));
            values.push(value);
        }
        if kind == 1 {
            for value in &condition.normal_returns {
                if !values.contains(value) {
                    values.push(value.clone());
                    mappings.push(json!({"value":value,"choice":"normal"}));
                }
            }
        }
        Ok(json!({
            "language":condition.language,"entrypoint":"program",
            "directory":if kind == 2 {Some(condition.directory.text.trim())} else {None},
            "file":if kind == 1 {json!({"path":condition.file.text.trim(),"sha256":""})} else {Value::Null},
            "repair_from":null,"returns":values,"mappings":mappings,
        }))
    }

    fn field_iter(&self) -> impl Iterator<Item = EditorField> + '_ {
        use EditorField::*;
        let conditions = (0..KIND_WIRE.len())
            .filter(move |&kind| self.enabled.get(kind).copied().unwrap_or_else(|| self.condition_count() == 0))
            .flat_map(move |kind| [
                (kind == 0).then_some(HumanMode),
                Some(Description(kind)),
                self.uses_model(kind).then_some(Model(kind)),
                match kind { 1 => Some(File(kind)), 2 => Some(Directory(kind)), _ => None },
                matches!(kind, 1 | 2).then_some(Language(kind)),
            ].into_iter().flatten());
        let options = (0..self.options.len()).flat_map(move |index| [
            Some(Destination(index)),
            Some(Label(index)),
            self.enabled[1].then_some(ReturnValue(index)),
            self.enabled[2].then_some(Condition(2, index)),
            self.enabled[3].then_some(Condition(3, index)),
        ].into_iter().flatten());
        std::iter::once(Combine).chain(conditions).chain([NormalLabel]).chain(options).chain([Add, Save, Cancel])
    }

    fn editor_fields(&self) -> Vec<EditorField> {
        self.field_iter().collect()
    }

    fn fields(&self) -> usize {
        self.field_iter().count()
    }

    fn field(&self, index: usize) -> Option<EditorField> {
        self.field_iter().nth(index)
    }

    fn input_at(&self, index: usize) -> Option<&Input> {
        match self.field(index)? {
            EditorField::Description(kind) => Some(&self.conditions[kind].description),
            EditorField::NormalLabel => Some(&self.normal_label),
            EditorField::Label(index) => Some(&self.options[index].label),
            EditorField::Directory(kind) => Some(&self.conditions[kind].directory),
            EditorField::File(kind) => Some(&self.conditions[kind].file),
            EditorField::Condition(kind, index) => Some(self.option_input(kind, index, false)),
            EditorField::ReturnValue(index) => Some(self.option_input(1, index, true)),
            _ => None,
        }
    }

    fn input(&mut self) -> Option<&mut Input> {
        match self.field(self.focus)? {
            EditorField::Description(kind) => Some(&mut self.conditions[kind].description),
            EditorField::NormalLabel => Some(&mut self.normal_label),
            EditorField::Label(index) => Some(&mut self.options[index].label),
            EditorField::Directory(kind) => Some(&mut self.conditions[kind].directory),
            EditorField::File(kind) => Some(&mut self.conditions[kind].file),
            EditorField::Condition(kind, index) => Some(self.option_input_mut(kind, index, false)),
            EditorField::ReturnValue(index) => Some(self.option_input_mut(1, index, true)),
            _ => None,
        }
    }

    fn input_options(&self) -> (usize, bool) {
        match self.field(self.focus) {
            Some(EditorField::Description(_) | EditorField::Condition(_, _)) => (16_000, true),
            Some(EditorField::Directory(_) | EditorField::File(_)) => (4096, false),
            _ => (1000, false),
        }
    }

    fn apply_defaults(&mut self, root: &str) {
        if self.default_directory.is_none() {
            let directory = format!("{}/{}", root.trim_end_matches('/'), self.token);
            for retained in &mut self.conditions {
                if retained.directory.text.is_empty() {
                    retained.directory = Input::new(&directory);
                }
                if retained.file.text.is_empty() {
                    retained.file = Input::new(format!(
                        "{directory}/connection.{}",
                        Self::language_extension(&retained.language)
                    ));
                }
            }
            self.default_directory = Some(directory);
        }
    }

    fn language_extension(language: &str) -> &str {
        match language {
            "python" => "py",
            "javascript" => "js",
            "typescript" => "ts",
            "rust" => "rs",
            "cpp" => "cpp",
            "shell" => "sh",
            "ruby" => "rb",
            "perl" => "pl",
            language => language,
        }
    }

    fn invalidate(&mut self) {
        self.generation = None;
        self.validation_error = None;
        self.save_after_generation = false;
    }

    fn keyboard_hint(&self, width: u16) -> &'static str {
        let field = if self.header_close || self.focus == usize::MAX {
            None
        } else {
            self.field(self.focus)
        };
        let hint = if self.focus == usize::MAX && !self.header_close {
            "Arrows Focus · Space Toggle · Ctrl+S Save · Esc Cancel"
        } else if field.is_some_and(EditorField::multiline) {
            if self.input_at(self.focus).is_some_and(|input| input.expanded) {
                "Tab Focus · Ctrl+E Retract · Alt+↑/↓ Resize · Ctrl+S Save · Esc Cancel"
            } else {
                "Tab Focus · Ctrl+E Expand · Alt+↑/↓ Resize · Ctrl+S Save · Esc Cancel"
            }
        } else if matches!(
            field,
            Some(EditorField::HumanMode | EditorField::Model(_) | EditorField::Language(_)
                | EditorField::Destination(_))
        ) && self.component != 2 {
            "Arrows Focus · Shift←/→ Adjust · Enter Select · Ctrl+S Save · Esc Cancel"
        } else {
            "Arrows Focus · Enter Select · Ctrl+S Save · Esc Cancel"
        };
        let compact = "Tab Focus · Enter Select · Ctrl+S Save · Esc Cancel";
        if keycaps::hint_width(hint) <= usize::from(width) {
            hint
        } else if keycaps::hint_width(compact) <= usize::from(width) {
            compact
        } else if width >= 29 {
            "Ctrl+S Save · Esc Cancel"
        } else {
            "Ctrl+S · Esc"
        }
    }

    fn running(&self) -> bool {
        self.generation
            .as_ref()
            .is_some_and(|generation| text(generation, "status") == "running")
    }

    fn completed_generation(&self) -> Option<&Value> {
        self.generation.as_ref().filter(|generation| {
            text(generation, "status") == "succeeded" && generation["code"].is_string()
        })
    }
}

impl State {
    pub fn inherit_project(&mut self, project: Option<&Project>) {
        self.project = project.cloned();
        if let Some(draft) = &mut self.draft {
            draft.context.inherit_project(project);
        }
    }

    pub fn modal(&self) -> bool {
        self.draft.is_some() || self.receipt.is_some()
    }
    pub fn catalog(&mut self, models: &[Model], hierarchy: &HerdrHierarchy) {
        if self.writing || self.generating() {
            return;
        }
        if let Some(draft) = &mut self.draft {
            draft.context.merge_hierarchy(hierarchy.clone());
            draft.context.inherit_project(self.project.as_ref());
            if draft.context.model.is_none() {
                draft.context.model = models.first().map(|model| model.selector.clone());
            }
        }
    }

    pub fn advance_save(&mut self, work: &Sender<Work>) {
        if !self.writing
            && !self.uncertain
            && self
                .draft
                .as_ref()
                .is_some_and(|draft| draft.cancel_requested && draft.running())
        {
            self.cancel(work);
            return;
        }
        if !self.writing
            && !self.uncertain
            && self.draft.as_ref().is_some_and(|draft| {
                draft.save_after_generation && draft.completed_generation().is_some()
            })
        {
            self.save(work);
        }
    }
    pub fn generating(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|d| d.running() || (self.writing && d.kind == 2))
    }
    pub fn selected_record(&self) -> Option<&Value> {
        self.connections
            .iter()
            .find(|c| Some(text(c, "id")) == self.selected.as_deref())
    }
    pub fn clear_selection(&mut self) {
        self.selected = None;
        self.route_focus = false;
        self.selected_portal = None;
        self.decision_id = None;
    }

    pub(super) fn animated_route_visible(&self) -> bool {
        self.route_emphasis_visible && (self.selected.is_some() || self.hovered_route.is_some())
    }

    pub(super) fn unchanged_listing(&self, response: &Response) -> bool {
        let Ok(value) = &response.result else { return false };
        match response.purpose {
            Purpose::Connections => value["connections"].as_array() == Some(&self.connections)
                && (self.selected.is_none() || self.selected_record().is_some()),
            Purpose::Decisions => value["decisions"].as_array() == Some(&self.decisions),
            _ => false,
        }
    }

    pub(super) fn settle_listing(&mut self) {
        self.pending = self.pending.saturating_sub(1);
    }
    pub fn toggle(&mut self, candidates: Vec<Candidate>) {
        if self.writing {
            return;
        }
        self.picking = !self.picking;
        self.source = None;
        self.hovered = None;
        self.candidates = candidates;
        self.message = if self.picking { "Pick a source, then a destination. Use the arrow keys and Enter or click. Esc cancels without saving." } else { "Connection cancelled. Nothing was saved." }.into();
    }
    pub fn pick(&mut self, reference: Value, models: &[Model], hierarchy: &HerdrHierarchy) {
        if !self.picking {
            return;
        }
        let Some(source) = self.source.clone() else {
            self.source = Some(reference);
            return;
        };
        if source == reference {
            self.message = "Choose a different destination.".into();
            return;
        }
        let existing = self
            .connections
            .iter()
            .find(|c| c["configuration"]["source"] == source)
            .cloned();
        self.open(
            existing.as_ref(),
            source,
            Some(reference),
            models,
            hierarchy,
        );
        self.picking = false;
        self.source = None;
        self.hovered = None;
    }
    pub fn edit(
        &mut self,
        candidates: Vec<Candidate>,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) {
        if self.writing {
            return;
        }
        let Some(value) = self.selected_record().cloned() else {
            return;
        };
        self.candidates = candidates;
        self.open(
            Some(&value),
            value["configuration"]["source"].clone(),
            None,
            models,
            hierarchy,
        );
    }
    fn open(
        &mut self,
        value: Option<&Value>,
        source: Value,
        append: Option<Value>,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) {
        let config = value.map(|value| &value["configuration"]);
        let source_name = self
            .candidates
            .iter()
            .find(|candidate| candidate.reference == source)
            .map(|candidate| candidate.label.clone())
            .unwrap_or_else(|| source.to_string());
        let mut options: Vec<_> = config
            .map(|config| items(config, "options"))
            .unwrap_or(&[])
            .iter()
            .map(|option| OptionDraft {
                id: text(option, "id").into(),
                target: option["target"].clone(),
                label: Input::new(text(option, "label")),
            })
            .collect();
        let already_used = append
            .as_ref()
            .is_some_and(|target| options.iter().any(|option| &option.target == target));
        let excluded = value.map(|value| text(value, "id"));
        let at_capacity = append.as_ref().is_some_and(|target| {
            options.len()
                + known_degree(
                    &source,
                    true,
                    excluded,
                    &self.connections,
                )
                >= MAX_CONNECTIONS_PER_SIDE
                || known_degree(
                    target,
                    false,
                    excluded,
                    &self.connections,
                ) >= MAX_CONNECTIONS_PER_SIDE
        });
        // Connect may append to a saved route; keep its opener rather than infer from id.
        let title_icon = if append.is_some() || value.is_none() {
            super::graphics::IconKind::Connect
        } else {
            super::graphics::IconKind::Edit
        };
        if let Some(target) = append.filter(|_| !already_used && !at_capacity) {
            let destination = self
                .candidates
                .iter()
                .find(|candidate| candidate.reference == target)
                .map(|candidate| candidate.label.clone())
                .unwrap_or_else(|| target.to_string());
            options.push(OptionDraft {
                id: uuid::Uuid::new_v4().to_string(),
                target,
                label: Input::new(format!("{source_name}->{destination}")),
            });
        }
        let saved_condition = |kind: usize| {
            config.and_then(|config| {
                if text(config, "kind") == "composite" {
                    items(&config["composition"], "conditions")
                        .iter()
                        .find(|condition| text(condition, "kind") == KIND_WIRE[kind])
                } else {
                    (text(config, "kind") == KIND_WIRE[kind]).then_some(config)
                }
            })
        };
        let enabled = std::array::from_fn(|kind| {
            saved_condition(kind).is_some() || config.is_none() && kind == 0
        });
        let kind = enabled.iter().position(|enabled| *enabled).unwrap_or(0);
        let conditions = std::array::from_fn(|kind| {
            let saved = saved_condition(kind);
            ConditionDraft {
                description: Input::new(
                    saved.map(|value| text(value, "description")).unwrap_or(""),
                ),
                generated_message: saved
                    .is_some_and(|value| text(value, "human_message_mode") == "generated"),
                model: saved
                    .and_then(|value| value["model"].as_str())
                    .map(str::to_owned)
                    .or_else(|| models.first().map(|model| model.selector.clone())),
                language: saved
                    .and_then(|value| value["code"]["language"].as_str())
                    .unwrap_or("python")
                    .into(),
                directory: Input::new(
                    saved
                        .and_then(|value| value["code"]["directory"].as_str())
                        .unwrap_or(""),
                ),
                file: Input::new(
                    saved
                        .and_then(|value| value["code"]["file"]["path"].as_str())
                        .unwrap_or(""),
                ),
                normal_returns: saved
                    .map(|value| {
                        items(&value["code"], "mappings")
                            .iter()
                            .filter(|mapping| mapping["choice"] == "normal")
                            .map(|mapping| mapping["value"].clone())
                            .collect()
                    })
                    .unwrap_or_default(),
                options: options
                    .iter()
                    .map(|option| {
                        let criterion = saved
                            .and_then(|value| {
                                value["criteria"]
                                    .get(&option.id)
                                    .and_then(Value::as_str)
                                    .or_else(|| {
                                        items(value, "options")
                                            .iter()
                                            .find(|choice| choice["id"] == option.id)
                                            .and_then(|choice| choice["condition"].as_str())
                                    })
                            })
                            .unwrap_or("");
                        let scalar = saved
                            .and_then(|value| {
                                items(&value["code"], "mappings")
                                    .iter()
                                    .find(|mapping| mapping["choice"] == option.id)
                            })
                            .map(|mapping| mapping["value"].to_string())
                            .unwrap_or_default();
                        (option.id.clone(), Input::new(criterion), Input::new(scalar))
                    })
                    .collect(),
            }
        });
        let mut context = Form::connection_context(None, hierarchy.clone(), models);
        context.inherit_project(self.project.as_ref());
        let mut draft = Draft {
            token: uuid::Uuid::new_v4().to_string(),
            id: value.map(|value| text(value, "id").into()),
            title_icon,
            revision: value.and_then(|value| value["revision"].as_u64()),
            source,
            source_name,
            kind,
            enabled,
            conjunction: config
                .map(|config| text(&config["composition"], "operator") != "or")
                .unwrap_or(true),
            conditions,
            normal_label: Input::new(
                config
                    .map(|config| text(config, "normal_label"))
                    .unwrap_or(""),
            ),
            context,
            options,
            max_traversals: config
                .and_then(|config| config["max_traversals"].as_u64())
                .unwrap_or(300),
            timeout: config
                .and_then(|config| config["timeout_seconds"].as_u64())
                .unwrap_or(1000),
            generation: None,
            validation_error: None,
            save_after_generation: false,
            cancel_requested: false,
            focus: 0,
            editing: false,
            component: 0,
            header_close: false,
            scroll: 0,
            default_directory: None,
            follow_focus: true,
        };
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Description(kind))
            .unwrap_or(0);
        if let Some(root) = &self.code_directory {
            draft.apply_defaults(root);
        }
        self.draft = Some(draft);
        if !self.uncertain {
            self.message = if at_capacity {
                "Destination limit reached. Nothing was added. Existing choices and history are unchanged."
            } else if already_used {
                "That destination is already in this connection."
            } else {
                ""
            }.into();
        }
    }
    fn send(
        &mut self,
        work: &Sender<Work>,
        purpose: Purpose,
        method: Method,
        path: String,
        body: Option<Value>,
    ) {
        let writing = method != Method::GET;
        if writing && (self.writing || self.uncertain) {
            self.message = "A change is pending or unconfirmed. Trackr won't retry it. Refresh and check what was saved before pressing ! to acknowledge.".into();
            return;
        }
        if work
            .send(Work::Connection(Request {
                purpose,
                method,
                path,
                body,
            }))
            .is_err()
        {
            self.message = "The API worker stopped.".into();
        } else {
            self.pending += 1;
            self.writing |= writing;
        }
    }
    pub fn refresh(&mut self, work: &Sender<Work>) {
        if self.pending != 0 {
            return;
        }
        if self.code_directory.is_none() {
            self.send(
                work,
                Purpose::Defaults,
                Method::GET,
                "/api/connection-defaults".into(),
                None,
            );
        }
        self.send(
            work,
            Purpose::Connections,
            Method::GET,
            "/api/connections".into(),
            None,
        );
        if self.uncertain {
            self.send(
                work,
                Purpose::Generations,
                Method::GET,
                "/api/connection-generations".into(),
                None,
            );
        }
        self.send(
            work,
            Purpose::Decisions,
            Method::GET,
            "/api/connection-decisions".into(),
            None,
        );
        if let Some(id) = self
            .draft
            .as_ref()
            .and_then(|d| d.generation.as_ref())
            .filter(|g| text(g, "status") == "running")
            .map(|g| text(g, "id").to_owned())
        {
            self.send(
                work,
                Purpose::Poll(id.clone()),
                Method::GET,
                format!("/api/connection-generations/{id}"),
                None,
            );
        }
    }
    pub fn receive(&mut self, response: Response) {
        self.settle_listing();
        let writing = !matches!(
            response.purpose,
            Purpose::Connections
                | Purpose::Decisions
                | Purpose::Generations
                | Purpose::Defaults
                | Purpose::Poll(_)
        );
        if writing {
            self.writing = false;
        }
        let value = match response.result {
            Ok(value) => value,
            Err(error) => {
                self.uncertain |= writing && error.uncertain;
                if let Some(draft) = &mut self.draft {
                    draft.save_after_generation = false;
                }
                self.message = if writing && error.uncertain {
                    format!(
                        "{} The change is unconfirmed. No retry sent. Refresh and check what was saved before pressing ! to acknowledge.",
                        error.message
                    )
                } else {
                    error.message
                };
                return;
            }
        };
        let valid = match &response.purpose {
            Purpose::Connections => value["connections"].is_array(),
            Purpose::Decisions => value["decisions"].is_array(),
            Purpose::Generations => value["generations"].is_array(),
            Purpose::Defaults => {
                value["code_directory"].is_string()
                    && value["max_traversals"].as_u64() == Some(300)
                    && value["timeout_seconds"].as_u64() == Some(1000)
            }
            Purpose::Delete(_) => true,
            Purpose::Save => {
                value["id"].is_string()
                    && value["revision"].is_u64()
                    && value["configuration"].is_object()
            }
            Purpose::Receipt => value["id"].is_string() && value["status"].is_string(),
            _ => {
                value["id"].is_string()
                    && value["status"].is_string()
                    && value["configuration"].is_object()
                    && (text(&value, "status") != "succeeded"
                        || value["code"].is_string() && value["code_sha256"].is_string())
            }
        };
        if !valid {
            self.uncertain |= writing;
            if let Some(draft) = &mut self.draft {
                draft.save_after_generation = false;
            }
            self.message = "Invalid server response. Your change may have gone through. Refresh and check before retrying.".into();
            return;
        }
        match response.purpose {
            Purpose::Defaults => {
                let root = text(&value, "code_directory").to_owned();
                if let Some(draft) = &mut self.draft {
                    draft.apply_defaults(&root);
                }
                self.code_directory = Some(root);
            }
            Purpose::Connections => {
                self.connections = items(&value, "connections").to_vec();
                if self.selected_record().is_none() {
                    self.clear_selection();
                }
            }
            Purpose::Decisions => self.decisions = items(&value, "decisions").to_vec(),
            Purpose::Generations => {
                self.generations = items(&value, "generations").to_vec();
                self.recover_generation();
            }
            Purpose::Save => {
                self.selected = Some(text(&value, "id").into());
                upsert(&mut self.connections, value);
                self.draft = None;
                self.message = "Connection saved. It takes effect when the source task finishes.".into();
            }
            Purpose::Delete(id) => {
                self.connections
                    .retain(|connection| text(connection, "id") != id);
                self.selected = None;
                self.draft = None;
                self.message =
                    "Connection disabled. Decision history is unchanged.".into();
            }
            Purpose::Receipt => {
                upsert(&mut self.decisions, value);
                self.receipt = None;
                self.message = "Server confirmed the decision receipt.".into();
            }
            purpose @ (Purpose::Generate(_) | Purpose::Poll(_) | Purpose::CancelGeneration) => {
                let Some(draft) = &mut self.draft else { return };
                let owned = match &purpose {
                    Purpose::Generate(token) => draft.token == *token,
                    Purpose::Poll(id) => {
                        text(&value, "id") == id
                            && draft
                                .generation
                                .as_ref()
                                .is_some_and(|generation| text(generation, "id") == id)
                    }
                    Purpose::CancelGeneration => draft
                        .generation
                        .as_ref()
                        .is_some_and(|generation| generation["id"] == value["id"]),
                    _ => false,
                };
                if !owned {
                    return;
                }
                let status = text(&value, "status");
                self.message = match status {
                    "running" => "Generating code with the selected model. This connection isn't active.".into(),
                    "succeeded" if draft.save_after_generation => "Code generated. Saving the approved revision…".into(),
                    "succeeded" => "Generated code kept in the draft. Choose Generate & Save to save it.".into(),
                    _ => format!("Generation {status}: {}", text(&value, "error")),
                };
                if !matches!(status, "running" | "succeeded") {
                    draft.save_after_generation = false;
                }
                draft.generation = Some(value);
            }
        }
    }
    fn save(&mut self, work: &Sender<Work>) {
        if self.writing || self.uncertain {
            return;
        }
        let Some(draft) = &mut self.draft else { return };
        if draft.running() {
            return;
        }
        self.message.clear();
        draft.validation_error = capacity_error(draft, &self.connections);
        if draft.validation_error.is_some() {
            return;
        }
        let mut config = match draft.configuration() {
            Ok(config) => config,
            Err(error) => {
                if draft.enabled[0] && draft.conditions[0].description.text.trim().is_empty() {
                    let field = draft.field_iter().position(|f| f == EditorField::Description(0))
                        .expect("human review has a message field");
                    draft.focus_action(&Action::Field(field));
                    draft.validation_error = Some(if draft.conditions[0].generated_message {
                        "Add instructions for the reviewer’s report."
                    } else {
                        "Enter a message for the person choosing the next destination."
                    }.into());
                } else {
                    draft.validation_error = Some(error);
                }
                return;
            }
        };
        if draft.enabled[2] && draft.completed_generation().is_none() {
            draft.save_after_generation = true;
            draft.cancel_requested = false;
            let token = draft.token.clone();
            let projection = draft
                .single_configuration(2)
                .expect("validated precode condition");
            self.send(
                work,
                Purpose::Generate(token),
                Method::POST,
                "/api/connection-generations".into(),
                Some(json!({"configuration":projection})),
            );
            return;
        }
        let generation = draft.completed_generation();
        if let Some(generation) = generation {
            if config["kind"] == "composite" {
                let conditions = config["composition"]["conditions"]
                    .as_array_mut()
                    .expect("composition");
                let precode = conditions
                    .iter_mut()
                    .find(|condition| condition["kind"] == "pre_coded")
                    .expect("enabled precode");
                precode["code"] = generation["configuration"]["code"].clone();
            } else {
                config = generation["configuration"].clone();
            }
        }
        let generation_id = generation
            .map(|generation| generation["id"].clone())
            .unwrap_or(Value::Null);
        let mut body = json!({"expected_revision":draft.revision,"configuration":config,
            "generation_id":generation_id,"approve_code":draft.code_kind()});
        if draft.replay_native_tasks(&self.candidates) {
            body["replay_native_tasks"] = json!(true);
        }
        draft.save_after_generation = false;
        let (method, path) = draft
            .id
            .as_ref()
            .map(|id| (Method::PUT, format!("/api/connections/{id}")))
            .unwrap_or((Method::POST, "/api/connections".into()));
        self.send(work, Purpose::Save, method, path, Some(body));
    }

    fn cancel(&mut self, work: &Sender<Work>) {
        if let Some(draft) = &mut self.draft {
            draft.save_after_generation = false;
            draft.cancel_requested = true;
        }
        if self.writing {
            return;
        }
        if let Some(id) = self
            .draft
            .as_ref()
            .and_then(|draft| draft.generation.as_ref())
            .filter(|generation| text(generation, "status") == "running")
            .map(|generation| text(generation, "id").to_owned())
        {
            self.send(
                work,
                Purpose::CancelGeneration,
                Method::POST,
                format!("/api/connection-generations/{id}/cancel"),
                Some(json!({})),
            );
            return;
        }
        self.draft = None;
        self.receipt = None;
        self.message = "Draft cancelled. No connection was saved.".into();
    }
    fn change(&mut self, forward: bool, models: &[Model], _hierarchy: &HerdrHierarchy) {
        if self.writing || self.generating() || self.uncertain {
            return;
        }
        let Some(draft) = &mut self.draft else { return };
        let Some(field) = draft.field(draft.focus) else {
            return;
        };
        let cycle = |index: usize, count: usize| {
            if forward {
                (index + 1) % count
            } else {
                (index + count - 1) % count
            }
        };
        match field {
            EditorField::HumanMode => {
                draft.conditions[0].generated_message = !draft.conditions[0].generated_message
            }
            EditorField::Combine => draft.conjunction = !draft.conjunction,
            EditorField::Model(kind) => {
                std::mem::swap(&mut draft.context.model, &mut draft.conditions[kind].model);
                draft.context.change(Field::Model, forward, models);
                std::mem::swap(&mut draft.context.model, &mut draft.conditions[kind].model);
            }
            EditorField::Language(kind) => {
                let condition = &mut draft.conditions[kind];
                let old_default = draft.default_directory.as_ref().map(|directory| {
                    format!(
                        "{directory}/connection.{}",
                        Draft::language_extension(&condition.language)
                    )
                });
                let index = LANGUAGES
                    .iter()
                    .position(|language| *language == condition.language)
                    .unwrap_or(0);
                condition.language = LANGUAGES[cycle(index, LANGUAGES.len())].into();
                if old_default.as_deref() == Some(condition.file.text.as_str()) {
                    condition.file = Input::new(format!(
                        "{}/connection.{}",
                        draft.default_directory.as_deref().unwrap_or(""),
                        Draft::language_extension(&condition.language)
                    ));
                }
            }
            EditorField::Destination(option_index) => {
                let choices: Vec<_> = self
                    .candidates
                    .iter()
                    .filter(|candidate| {
                        candidate.reference != draft.source
                            && !draft.options.iter().enumerate().any(|(index, option)| {
                                index != option_index && option.target == candidate.reference
                            })
                            && known_degree(
                                &candidate.reference,
                                false,
                                draft.id.as_deref(),
                                &self.connections,
                            ) < MAX_CONNECTIONS_PER_SIDE
                    })
                    .collect();
                if choices.is_empty() {
                    return;
                }
                let option = &mut draft.options[option_index];
                let index = choices
                    .iter()
                    .position(|candidate| candidate.reference == option.target)
                    .unwrap_or(choices.len() - 1);
                let candidate = choices[cycle(index, choices.len())];
                option.target = candidate.reference.clone();
            }
            _ => return,
        }
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|candidate| *candidate == field)
            .unwrap_or(0);
        draft.follow_focus = true;
        draft.invalidate();
    }
    pub fn cancel_input_resize(&mut self) {
        if let Some(draft) = &mut self.draft {
            for condition in &mut draft.conditions {
                condition.description.cancel_resize();
                for (_, criterion, _) in &mut condition.options {
                    criterion.cancel_resize();
                }
            }
            draft.context.cancel_input_resize();
        }
        if let Some(receipt) = &mut self.receipt {
            receipt.evidence.cancel_resize();
        }
    }

    pub fn resize(&mut self) {
        if let Some(draft) = &mut self.draft {
            for condition in &mut draft.conditions {
                condition.description.invalidate_expansion_viewport();
                for (_, criterion, _) in &mut condition.options {
                    criterion.invalidate_expansion_viewport();
                }
            }
            draft.follow_focus = true;
        }
        if let Some(receipt) = &mut self.receipt {
            receipt.evidence.invalidate_expansion_viewport();
        }
        self.receipt_follow = true;
        self.input_area = Rect::default();
        self.editor_hits.clear();
        self.focus_stops.clear();
        self.tab_order.clear();
    }

    pub fn paste(&mut self, value: &str) {
        if self.writing || self.generating() || self.uncertain {
            return;
        }
        if self.receipt_focus.is_none() && let Some(r) = &mut self.receipt {
            r.evidence.insert(value, 10_000, true);
            self.receipt_editing = true;
        }
        if let Some(d) = &mut self.draft && !d.header_close {
            let (maximum, multiline) = d.input_options();
            if let Some(input) = d.input() {
                input.insert(value, maximum, multiline);
                d.editing = true;
                d.invalidate();
            }
        }
    }
    pub fn close_focused(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.header_close)
            || self.receipt.is_some() && self.receipt_focus == Some(Action::Close)
    }

    fn navigate(&mut self, key: KeyCode) {
        let current = self.draft.as_ref().map(Draft::focused_action)
            .or_else(|| self.receipt_focus.clone()).unwrap_or(Action::Field(0));
        let target = if matches!(key, KeyCode::Tab | KeyCode::BackTab) {
            let len = self.tab_order.len();
            if len == 0 { return; }
            let i = self.tab_order.iter().position(|a| *a == current);
            &self.tab_order[if key == KeyCode::BackTab {
                i.unwrap_or(0).checked_sub(1).unwrap_or(len - 1)
            } else {
                i.map_or(0, |i| (i + 1) % len)
            }]
        } else {
            let current = self.focus_stops.iter().position(|(_, a)| *a == current);
            let Some(i) = view::directional_index(self.focus_stops.iter().map(|(r, _)| *r), current, key) else { return };
            &self.focus_stops[i].1
        };
        if let Some(draft) = &mut self.draft {
            draft.focus_action(target);
        } else {
            self.receipt_focus = (!matches!(target, Action::Field(_))).then(|| target.clone());
            self.receipt_editing = false;
            self.receipt_follow = self.receipt_focus.is_none();
        }
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        work: &Sender<Work>,
        clipboard: &mut Clipboard,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) {
        let editing_locked = self.writing || self.generating() || self.uncertain;
        if !editing_locked {
            if self.receipt_focus.is_none()
                && self
                    .receipt
                    .as_mut()
                    .is_some_and(|receipt| receipt.evidence.resize_key(key))
            {
                self.receipt_follow = true;
                return;
            }
            if let Some(draft) = &mut self.draft
                && !draft.header_close
                && draft.field(draft.focus).is_some_and(EditorField::multiline)
                && draft.input().is_some_and(|input| input.resize_key(key))
            {
                draft.follow_focus = true;
                return;
            }
        }
        self.cancel_input_resize();
        if key.code == KeyCode::Esc {
            self.cancel(work);
            return;
        }
        if key.code == KeyCode::Char('!') && self.uncertain && self.pending == 0 {
            self.action(Action::Acknowledge, work, models, hierarchy);
            return;
        }
        if key.code == KeyCode::F(5) {
            self.action(Action::Recover, work, models, hierarchy);
            return;
        }
        if Input::expansion_key(key) {
            if !editing_locked {
                if self.receipt.is_some() && self.receipt_focus.is_none() {
                    self.action(Action::ExpandEvidence, work, models, hierarchy);
                } else if let Some(draft) = &self.draft
                    && !draft.header_close
                    && draft.field(draft.focus).is_some_and(EditorField::multiline)
                {
                    self.action(Action::Expand(draft.focus), work, models, hierarchy);
                }
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s' | 'S') => {
                    if self.receipt.is_some() {
                        self.submit_receipt(work);
                    } else {
                        self.save(work);
                    }
                    return;
                }
                KeyCode::Char('d' | 'D') => {
                    self.action(Action::Delete, work, models, hierarchy);
                    return;
                }
                KeyCode::Char('v' | 'V') => {
                    match clipboard.paste() {
                        Ok(s) => self.paste(&s),
                        Err(e) => self.message = e,
                    }
                    return;
                }
                KeyCode::Char('c' | 'C' | 'x' | 'X') => {
                    let input = if let Some(r) = &mut self.receipt {
                        self.receipt_focus.is_none().then_some(&mut r.evidence)
                    } else {
                        self.draft.as_mut().filter(|d| !d.header_close).and_then(Draft::input)
                    };
                    if let Some(input) = input {
                        if let Some(s) = input.selected_text() {
                            match clipboard.copy(&s) {
                                Ok(()) => {
                                    if matches!(key.code, KeyCode::Char('x' | 'X'))
                                        && !editing_locked
                                    {
                                        input.delete_selection();
                                        if let Some(d) = &mut self.draft {
                                            d.invalidate();
                                        }
                                    }
                                }
                                Err(e) => self.message = e,
                            }
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.navigate(key.code);
            return;
        }
        let arrow = key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right);
        let width = usize::from(self.input_area.width.max(1));
        if arrow {
            let retain = !editing_locked && if let Some(d) = &self.draft {
                d.editing && !d.header_close && d.input_at(d.focus)
                    .is_some_and(|input| input.keeps_arrow(key, width, d.input_options().1))
            } else {
                self.receipt_editing && self.receipt_focus.is_none() && self.receipt.as_ref()
                    .is_some_and(|r| r.evidence.keeps_arrow(key, width, true))
            };
            if !retain {
                self.navigate(key.code);
                return;
            }
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            let target = self.draft.as_ref().map(Draft::focused_action)
                .or_else(|| self.receipt_focus.clone()).unwrap_or(Action::Field(0));
            if !self.focus_stops.iter().any(|(_, action)| *action == target) {
                return;
            }
            if !matches!(target, Action::Field(_)) {
                self.action(target, work, models, hierarchy);
                return;
            }
            if let Some(d) = &mut self.draft {
                if d.input_at(d.focus).is_none() {
                    self.change(true, models, hierarchy);
                    return;
                }
                if !d.editing { d.editing = true; return; }
            } else if !self.receipt_editing {
                self.receipt_editing = true;
                return;
            }
        }
        if editing_locked {
            return;
        }
        if self.receipt.is_some() {
            if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                self.receipt_scroll = if key.code == KeyCode::PageDown {
                    self.receipt_scroll.saturating_add(6)
                } else {
                    self.receipt_scroll.saturating_sub(6)
                };
                self.receipt_follow = false;
                return;
            }
            if self.receipt_focus.is_none() {
                self.receipt_editing = true;
                if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    self.receipt
                        .as_mut()
                        .unwrap()
                        .evidence
                        .move_vertical_selecting(
                            key.code == KeyCode::Down,
                            usize::from(self.input_area.width.max(1)),
                            key.modifiers.contains(KeyModifiers::SHIFT),
                        );
                } else {
                    self.receipt
                        .as_mut()
                        .unwrap()
                        .evidence
                        .key(key, 10_000, true);
                }
                self.receipt_follow = true;
            }
            return;
        }
        if key.code == KeyCode::F(2) {
            if let Some(d) = &mut self.draft {
                d.focus_action(&Action::Kind((d.kind + 1) % 4));
            }
            return;
        }
        if key.code == KeyCode::Insert {
            self.action(Action::Add, work, models, hierarchy);
            return;
        }
        let Some(d) = &mut self.draft else {
            return;
        };
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            d.scroll = if key.code == KeyCode::PageDown {
                d.scroll.saturating_add(6)
            } else {
                d.scroll.saturating_sub(6)
            };
            d.follow_focus = false;
            return;
        }
        if d.header_close { return; }
        if let Some(forward) = view::selector_adjustment(key)
            && matches!(
                d.field(d.focus),
                Some(
                    EditorField::HumanMode
                        | EditorField::Model(_)
                        | EditorField::Language(_)
                        | EditorField::Destination(_)
                )
            )
            && !(d.component == 2 && matches!(d.field(d.focus), Some(EditorField::Destination(_))))
        {
            self.change(forward, models, hierarchy);
            return;
        }
        match key.code {
            KeyCode::Char(' ') if d.focus == usize::MAX => {
                let kind = d.kind;
                self.action(Action::Kind(kind), work, models, hierarchy);
            }
            KeyCode::Delete if matches!(d.field(d.focus), Some(EditorField::Destination(_))) => {
                if let Some(EditorField::Destination(index)) = d.field(d.focus) {
                    self.action(Action::Remove(index), work, models, hierarchy);
                }
            }
            KeyCode::Enter if !d.input_options().1 => self.navigate(KeyCode::Tab),
            _ => {
                let width = usize::from(self.input_area.width.max(1));
                let (maximum, multiline) = d.input_options();
                d.editing = true;
                if let Some(input) = d.input() {
                    let before = input.text.clone();
                    if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                        input.move_vertical_selecting(
                            key.code == KeyCode::Down,
                            width,
                            key.modifiers.contains(KeyModifiers::SHIFT),
                        );
                    } else {
                        input.key(key, maximum, multiline);
                    }
                    if input.text != before {
                        d.invalidate();
                    }
                    d.follow_focus = true;
                }
            }
        }
    }
    pub fn action(
        &mut self,
        action: Action,
        work: &Sender<Work>,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) {
        let receipt_mode = match &action {
            Action::Retry(_) => "retry",
            _ => "cancel",
        };
        match action {
            Action::Select(id) => {
                self.selected = Some(id);
                self.selected_portal = None;
                self.route_focus = true;
                self.decision_id = None;
                self.inspect_task = false;
            }
            Action::Decision(id, _) => {
                self.decision_id = Some(id);
            }
            Action::History => self.history = !self.history,
            Action::Acknowledge if self.pending == 0 => {
                self.uncertain = false;
                if let Some(draft) = &mut self.draft {
                    draft.context.uncertain = false;
                }
                self.message = "Review acknowledged. No retry sent.".into();
            }
            Action::Resolve(id) => self.intervention_requested = Some(id),
            Action::Retry(id) | Action::CancelDecision(id) => {
                if let Some(d) = self.decisions.iter().find(|d| text(d, "id") == id) {
                    self.receipt = Some(Receipt {
                        decision: d.clone(),
                        action: receipt_mode.into(),
                        evidence: Input::default(),
                    });
                    self.receipt_scroll = 0;
                    self.receipt_follow = true;
                    self.receipt_focus = None;
                    self.receipt_editing = false;
                }
            }
            Action::Close | Action::Cancel => self.cancel(work),
            Action::Save => {
                if self.receipt.is_some() {
                    self.submit_receipt(work);
                } else {
                    self.save(work);
                }
            }
            Action::Delete if !self.generating() && !self.writing && !self.uncertain => {
                if let Some(id) = self.draft.as_ref().and_then(|d| d.id.clone()).or_else(|| {
                    self.selected_record()
                        .map(|record| text(record, "id").to_owned())
                }) {
                    self.send(
                        work,
                        Purpose::Delete(id.clone()),
                        Method::DELETE,
                        format!("/api/connections/{id}"),
                        None,
                    );
                }
            }
            Action::Recover if self.pending == 0 => {
                self.send(
                    work,
                    Purpose::Generations,
                    Method::GET,
                    "/api/connection-generations".into(),
                    None,
                );
            }
            _ if self.writing || self.generating() || self.uncertain => {}
            Action::Expand(index) => {
                if let Some(draft) = &mut self.draft
                    && draft.field(index).is_some_and(EditorField::multiline)
                {
                    draft.focus = index;
                    draft.editing = true;
                    draft.component = 0;
                    draft.header_close = false;
                    let scroll = draft.scroll;
                    if let Some(input) = draft.input() {
                        let restored = input.toggle_expanded_at(scroll);
                        if let Some(scroll) = restored {
                            draft.scroll = scroll;
                        }
                        draft.follow_focus = restored.is_none();
                    }
                }
            }
            Action::ExpandEvidence => {
                if let Some(receipt) = &mut self.receipt {
                    let restored = receipt
                        .evidence
                        .toggle_expanded_at(usize::from(self.receipt_scroll));
                    self.receipt_focus = None;
                    self.receipt_editing = true;
                    if let Some(scroll) = restored {
                        self.receipt_scroll = scroll.min(usize::from(u16::MAX)) as u16;
                    }
                    self.receipt_follow = restored.is_none();
                }
            }
            Action::Combine(conjunction) => {
                if let Some(draft) = &mut self.draft
                    && draft.condition_count() > 1
                {
                    draft.focus = 0;
                    draft.header_close = false;
                    draft.component = if conjunction { 0 } else { 1 };
                    draft.follow_focus = true;
                    if draft.conjunction != conjunction {
                        draft.conjunction = conjunction;
                        draft.invalidate();
                    }
                }
            }
            Action::Arrow(field, forward) => {
                if let Some(d) = &mut self.draft {
                    d.focus = field;
                    d.header_close = false;
                    d.component = 0;
                    d.follow_focus = true;
                }
                self.change(forward, models, hierarchy);
            }
            Action::Kind(kind) => {
                if let Some(d) = &mut self.draft {
                    d.header_close = false;
                    d.toggle(kind);
                }
            }
            Action::Field(focus) => {
                if let Some(d) = &mut self.draft {
                    let change = d.focus == focus;
                    d.focus = focus;
                    d.header_close = false;
                    d.component = 0;
                    d.follow_focus = true;
                    if change && d.input().is_none() {
                        self.change(true, models, hierarchy);
                    }
                }
            }
            Action::Add => {
                if let Some(d) = &mut self.draft {
                    if d.options.len()
                        + known_degree(
                            &d.source,
                            true,
                            d.id.as_deref(),
                            &self.connections,
                        )
                        >= MAX_CONNECTIONS_PER_SIDE
                    {
                        self.message = "Limit: five outgoing arrows per task. Remove or reconnect a choice. You can still edit older choices.".into();
                        return;
                    }
                    if let Some(c) = self.candidates.iter().find(|c| {
                        c.reference != d.source
                            && !d.options.iter().any(|o| o.target == c.reference)
                            && known_degree(
                                &c.reference,
                                false,
                                d.id.as_deref(),
                                &self.connections,
                            ) < MAX_CONNECTIONS_PER_SIDE
                    }) {
                        d.options.push(OptionDraft {
                            id: uuid::Uuid::new_v4().to_string(),
                            target: c.reference.clone(),
                            label: Input::new(format!("{}->{}", d.source_name, c.label)),
                        });
                        d.synchronize_options();
                        d.focus = d
                            .editor_fields()
                            .iter()
                            .position(|field| {
                                *field == EditorField::Destination(d.options.len() - 1)
                            })
                            .unwrap_or(0);
                        d.follow_focus = true;
                        d.invalidate();
                    } else {
                        self.message = "No other destination can accept an arrow (limit: five incoming). Remove or reconnect a choice.".into();
                    }
                }
            }
            Action::Remove(index) => {
                if let Some(d) = &mut self.draft {
                    if index < d.options.len() {
                        d.options.remove(index);
                        d.synchronize_options();
                        d.focus_action(&Action::Add);
                        d.invalidate();
                    }
                }
            }
            _ => {}
        }
    }
    pub fn mouse(
        &mut self,
        mouse: MouseEvent,
        work: &Sender<Work>,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) -> bool {
        let locked = self.writing || self.generating() || self.uncertain;
        if locked {
            self.cancel_input_resize();
        }
        if let Some(receipt) = &mut self.receipt
            && receipt.evidence.resize_mouse(mouse)
        {
            self.receipt_follow |= receipt.evidence.resize_focused();
            return true;
        }
        if let Some(draft) = &mut self.draft
            && let Some(input) = draft.input()
        {
            let captured = input.resize_mouse(mouse);
            let focused = input.resize_focused();
            if captured {
                draft.follow_focus |= focused;
                return true;
            }
        }
        let editor_hit = self
            .editor_hits
            .iter()
            .rev()
            .find(|hit| view::contains(hit.rect, mouse.column, mouse.row))
            .cloned();
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            self.cancel_input_resize();
            if !locked
                && mouse.modifiers.is_empty()
                && let Some(view::Hit {
                    target: view::Target::ResizeInput(Field::Connection(index)),
                    ..
                }) = &editor_hit
            {
                self.dragging = false;
                if let Some(receipt) = &mut self.receipt {
                    self.receipt_focus = None;
                    self.receipt_editing = true;
                    self.receipt_follow = true;
                    receipt.evidence.begin_resize(mouse.row);
                } else if let Some(draft) = &mut self.draft
                    && draft.field(*index).is_some_and(EditorField::multiline)
                {
                    draft.focus = *index;
                    draft.editing = true;
                    draft.component = 0;
                    draft.header_close = false;
                    draft.follow_focus = true;
                    if let Some(input) = draft.input() {
                        input.begin_resize(mouse.row);
                    }
                }
                return true;
            }
        }
        let action = self
            .hits
            .iter()
            .rev()
            .find(|(rect, _)| view::contains(*rect, mouse.column, mouse.row))
            .map(|(_, action)| action.clone())
            .or_else(|| {
                editor_hit
                    .as_ref()
                    .and_then(|hit| self.editor_action(&hit.target))
            });
        if mouse.kind == MouseEventKind::Moved {
            self.hovered_action = action;
            return self.modal();
        }
        if view::contains(self.scrollbar, mouse.column, mouse.row)
            && matches!(
                mouse.kind,
                MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left)
            )
        {
            let offset = mouse.row.saturating_sub(self.scrollbar.y);
            let scroll = (u32::from(offset) * u32::from(self.maximum_scroll)
                / u32::from(self.scrollbar.height.saturating_sub(1).max(1)))
                as u16;
            if let Some(d) = &mut self.draft {
                d.scroll = usize::from(scroll);
                d.follow_focus = false;
            }
            if self.receipt.is_some() {
                self.receipt_scroll = scroll;
                self.receipt_follow = false;
            }
            return true;
        }
        if !locked
            && (mouse.kind == MouseEventKind::Down(MouseButton::Left)
                || mouse.kind == MouseEventKind::Drag(MouseButton::Left) && self.dragging)
        {
            if let Some(view::Hit {
                rect,
                target:
                    view::Target::Input {
                        field: Field::Connection(index),
                        lines,
                        first_row,
                        left,
                    },
                ..
            }) = editor_hit.as_ref()
            {
                if let Some(d) = &mut self.draft {
                    if mouse.kind == MouseEventKind::Drag(MouseButton::Left) && d.focus != *index {
                        return true;
                    }
                    d.focus = *index;
                    d.header_close = false;
                    d.component = 0;
                    d.editing = true;
                    d.follow_focus = true;
                    if let Some(input) = d.input() {
                        input.place_cursor_selecting(
                            lines,
                            first_row + usize::from(mouse.row - rect.y),
                            left + usize::from(mouse.column - rect.x),
                            mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                                || mouse.modifiers.contains(KeyModifiers::SHIFT),
                        );
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                            && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                        {
                            input.begin_selection();
                        }
                        self.dragging = true;
                        return true;
                    }
                }
            }
        }
        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
            self.dragging = false;
            return self.modal();
        }
        if !locked
            && view::contains(self.input_area, mouse.column, mouse.row)
            && (mouse.kind == MouseEventKind::Down(MouseButton::Left)
                || mouse.kind == MouseEventKind::Drag(MouseButton::Left) && self.dragging)
        {
            self.receipt_focus = None;
            self.receipt_editing = true;
            let input = if let Some(r) = &mut self.receipt {
                Some(&mut r.evidence)
            } else {
                self.draft.as_mut().and_then(Draft::input)
            };
            if let Some(input) = input {
                let lines = input.lines(self.input_area.width.max(1) as usize);
                let selecting = mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                    || mouse.modifiers.contains(KeyModifiers::SHIFT);
                input.place_cursor_selecting(
                    &lines,
                    self.input_first + usize::from(mouse.row - self.input_area.y),
                    usize::from(mouse.column - self.input_area.x),
                    selecting,
                );
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    if !mouse.modifiers.contains(KeyModifiers::SHIFT) {
                        input.begin_selection();
                    }
                    self.dragging = true;
                }
                return true;
            }
        }
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
        ) && self.modal()
        {
            if let Some(d) = &mut self.draft {
                let down = mouse.kind == MouseEventKind::ScrollDown;
                d.scroll = if down {
                    d.scroll.saturating_add(3)
                } else {
                    d.scroll.saturating_sub(3)
                };
                d.follow_focus = false;
            }
            if self.receipt.is_some() {
                self.receipt_scroll = if mouse.kind == MouseEventKind::ScrollDown {
                    self.receipt_scroll.saturating_add(3)
                } else {
                    self.receipt_scroll.saturating_sub(3)
                };
                self.receipt_follow = false;
            }
            return true;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return self.modal();
        }
        if let Some(action) = action {
            if locked && matches!(action, Action::Kind(_) | Action::Combine(_) | Action::Arrow(_, _)
                | Action::Field(_) | Action::Add | Action::Remove(_) | Action::Save)
            {
                return true;
            }
            if self.receipt.is_some() && action == Action::Field(0) {
                self.receipt_focus = None;
                self.receipt_editing = true;
                self.receipt_follow = true;
                return true;
            }
            if self.receipt.is_some() && matches!(action, Action::Save | Action::Acknowledge | Action::Recover) {
                self.receipt_focus = Some(action.clone());
            } else if action == Action::Save && let Some(draft) = &mut self.draft {
                draft.focus = draft.fields() - 2;
                draft.header_close = false;
                draft.component = 0;
                draft.follow_focus = true;
            }
            // Disappearing rows (e.g. Remove) must not highlight their successor.
            if matches!(action, Action::Kind(_) | Action::Combine(_) | Action::Arrow(_, _)
                | Action::Field(_) | Action::Add | Action::Save | Action::Acknowledge | Action::Recover)
            {
                self.pressed = Some(action.clone());
            }
            self.action(action, work, models, hierarchy);
            return true;
        }
        false
    }
    fn submit_receipt(&mut self, work: &Sender<Work>) {
        if self.writing || self.uncertain { return; }
        let Some(r) = &self.receipt else {
            return;
        };
        let id = text(&r.decision, "id");
        let current = self.decisions.iter().find(|d| text(d, "id") == id);
        if current.is_none_or(|d| {
            d["revision"] != r.decision["revision"]
                || d["status"] != r.decision["status"]
                || d["source_attempt_id"] != r.decision["source_attempt_id"]
        }) {
            self.message="This decision changed. The draft still refers to the old receipt. Press Esc and review the new receipt.".into();
            return;
        }
        if r.action == "retry" && !matches!(text(&r.decision, "status"), "failed" | "interrupted") {
            self.message="Only failed or interrupted decisions can be retried. Cancellation is final.".into();
            return;
        }
        if r.action == "retry" && r.evidence.text.trim().is_empty() {
            self.message =
                "Add reconciliation evidence for this decision before retrying.".into();
            return;
        }
        let path = format!("/api/connection-decisions/{id}/control");
        let body = json!({"action":r.action,"evidence":if r.evidence.text.trim().is_empty(){None}else{Some(&r.evidence.text)}});
        self.send(work, Purpose::Receipt, Method::POST, path, Some(body));
    }
    fn recover_generation(&mut self) {
        let Some(draft) = &mut self.draft else {
            return;
        };
        if draft.kind != 2 {
            return;
        }
        let config = draft.configuration().ok();
        let matches: Vec<_> = self
            .generations
            .iter()
            .filter(|generation| config.as_ref() == Some(&generation["configuration"]))
            .collect();
        if matches.is_empty() {
            self.message = "No saved generation matches these settings.".into();
            return;
        }
        let current = draft
            .generation
            .as_ref()
            .map(|generation| text(generation, "id"));
        let next = matches
            .iter()
            .position(|generation| Some(text(generation, "id")) == current)
            .map(|index| (index + 1) % matches.len())
            .unwrap_or(0);
        draft.generation = Some((*matches[next]).clone());
        draft.save_after_generation = false;
        self.message = format!(
            "Recovered matching generation {} · {}. Nothing was activated.",
            text(matches[next], "id"),
            text(matches[next], "status")
        );
    }
    pub fn cycle_arrow(&mut self, source: Option<&Value>) {
        let Some(source) = source else {
            self.navigate_routes(true);
            return;
        };
        let list: Vec<_> = self
            .connections
            .iter()
            .filter(|connection| &connection["configuration"]["source"] == source)
            .collect();
        if list.is_empty() {
            self.navigate_routes(true);
            return;
        }
        let i = list
            .iter()
            .position(|c| Some(text(c, "id")) == self.selected.as_deref())
            .map(|i| (i + 1) % list.len())
            .unwrap_or(0);
        self.selected = Some(text(list[i], "id").into());
        self.selected_portal = self
            .portal_pairs
            .iter()
            .find(|pair| Some(&pair.id) == self.selected.as_ref())
            .map(|pair| pair.key.clone());
        self.route_focus = true;
        self.decision_id = None;
        self.inspect_task = false;
    }
    pub fn navigate_routes(&mut self, forward: bool) {
        let mut routes: Vec<_> = self
            .portal_pairs
            .iter()
            .filter(|pair| pair.source_endpoint.hit.is_some() || pair.target_endpoint.hit.is_some())
            .map(|pair| (pair.id.clone(), Some(pair.key.clone())))
            .collect();
        for (_, id) in &self.arrow_hits {
            if !routes.iter().any(|(route, _)| route == id) {
                routes.push((id.clone(), None));
            }
        }
        if routes.is_empty() {
            return;
        }
        let current = routes.iter().position(|(id, key)| {
            Some(id) == self.selected.as_ref() && *key == self.selected_portal
        });
        let next = current.map_or(0, |index| {
            if forward {
                (index + 1) % routes.len()
            } else {
                (index + routes.len() - 1) % routes.len()
            }
        });
        self.selected = Some(routes[next].0.clone());
        self.selected_portal = routes[next].1.clone();
        self.hovered_portal = None;
        self.hovered_route = None;
        self.route_focus = true;
        self.decision_id = None;
        self.inspect_task = false;
    }
    pub fn inspector_key(
        &mut self,
        key: KeyCode,
        source: Option<&Value>,
        work: &Sender<Work>,
        models: &[Model],
        hierarchy: &HerdrHierarchy,
    ) -> bool {
        if self.inspect_task {
            return false;
        }
        if key == KeyCode::Char('[') || key == KeyCode::Char(']') {
            let list: Vec<_> = self
                .decisions
                .iter()
                .filter(|d| {
                    self
                            .selected
                            .as_ref()
                            .is_some_and(|id| text(d, "connection_id") == id)
                            || source.is_some_and(|s| &d["source"] == s)
                })
                .collect();
            if !list.is_empty() {
                let i = list
                    .iter()
                    .position(|d| Some(text(d, "id")) == self.decision_id.as_deref())
                    .unwrap_or(0);
                let n = if key == KeyCode::Char(']') {
                    (i + 1) % list.len()
                } else {
                    (i + list.len() - 1) % list.len()
                };
                self.decision_id = Some(text(list[n], "id").into());
            }
            return true;
        }
        let Some(d) = self.current_decision(source).cloned() else {
            return false;
        };
        let action = match key {
            KeyCode::Char('j' | 'J') => Action::Resolve(text(&d, "id").into()),
            KeyCode::Char('y' | 'Y') => Action::Retry(text(&d, "id").into()),
            KeyCode::Char('x' | 'X') => Action::CancelDecision(text(&d, "id").into()),
            KeyCode::Char('h' | 'H') => Action::History,
            _ => return false,
        };
        self.action(action, work, models, hierarchy);
        true
    }
    fn current_decision(&self, source: Option<&Value>) -> Option<&Value> {
        self.decisions
            .iter()
            .find(|d| Some(text(d, "id")) == self.decision_id.as_deref())
            .or_else(|| {
                self.decisions
                    .iter()
                    .rev()
                    .find(|d| {
                        self.selected
                            .as_ref()
                            .is_some_and(|id| text(d, "connection_id") == id)
                            || source.is_some_and(|s| &d["source"] == s)
                    })
            })
    }
    pub fn hide_inspector(&mut self) {
        self.hits.clear();
        self.editor_hits.clear();
        self.input_area = Rect::default();
        self.scrollbar = Rect::default();
        self.dragging = false;
    }
    pub fn draw_inspector(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        source: Option<&Value>,
        scroll: u16,
        hits: &mut Vec<view::Hit>,
    ) -> bool {
        self.hide_inspector();
        if area.width < 8 || area.height < 4 {
            return false;
        }
        if self.inspect_task {
            return false;
        }
        let decision = self.current_decision(source).cloned();
        let connection = self.selected_record()
            .or_else(|| {
                source.and_then(|s| {
                    self.connections
                        .iter()
                        .find(|c| &c["configuration"]["source"] == s)
                })
            })
            .cloned();
        if decision.is_none() && connection.is_none() {
            return false;
        }
        let mut content = String::new();
        if let Some(d) = &decision {
            content.push_str(&format!(
                "{} · decision {} · revision {}\n{}\n",
                text(d, "status"),
                text(d, "id"),
                d["revision"],
                text(d, "message")
            ));
            content.push_str(&format!(
                "Source {} · attempt {}\nChoice: {}\n",
                d["source"], d["source_attempt_id"], d["choice"]
            ));
            for option in decision_options(d) {
                content.push_str(&format!(
                    "{} → {}\n",
                    text(option, "label"),
                    text(option, "id")
                ));
            }
            content.push_str("normal → continue with the queue\n");
            if !d["error"].is_null() {
                content.push_str(&format!("Error: {}\n", text(d, "error")));
            }
            if self.history {
                content.push_str(&serde_json::to_string_pretty(d).unwrap_or_default());
            }
        }
        if let Some(c) = &connection {
            let traversals = self
                .connections
                .iter()
                .find(|live| live["id"] == c["id"])
                .and_then(|live| live["traversals"].as_u64())
                .unwrap_or_else(|| {
                    self.decisions
                        .iter()
                        .filter(|receipt| {
                            receipt["connection_id"] == c["id"]
                                && text(receipt, "status") == "resolved"
                                && receipt["choice"]
                                    .as_str()
                                    .is_some_and(|choice| choice != "normal")
                        })
                        .count() as u64
                });
            content.push_str(&format!(
                "\nSaved {} · revision {} · route traversals {}/{}\n",
                text(&c["configuration"], "kind"),
                c["revision"],
                traversals,
                c["configuration"]["max_traversals"]
            ));
            if decision.is_none() {
                let source = &c["configuration"]["source"];
                if let Some(candidate) = self.candidates.iter().find(|c| &c.reference == source) {
                    content.push_str(&format!("Source: {}\n", candidate.label));
                } else {
                    content.push_str(&format!("Source: {source}\n"));
                }
                for option in items(&c["configuration"], "options") {
                    content.push_str(&format!(
                        "{} → {}\n",
                        text(option, "label"),
                        text(option, "id")
                    ));
                }
                content.push_str("normal → continue with the queue\n");
            }
        }
        let block = panel(" Routing · [ ] receipts · H context · F7 task ");
        let inner = block.inner(area);
        frame.render_widget(ratatui::widgets::Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(content)
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0)),
            Rect::new(
                inner.x,
                inner.y,
                inner.width,
                inner.height.saturating_sub(2),
            ),
        );
        if let Some(d) = &decision {
            let related: Vec<_> = self
                .decisions
                .iter()
                .filter(|record| text(record, "connection_id") == text(d, "connection_id"))
                .collect();
            let index = related
                .iter()
                .position(|record| text(record, "id") == text(d, "id"))
                .unwrap_or(0);
            let previous = related
                .get((index + related.len().saturating_sub(1)) % related.len().max(1))
                .map(|record| text(record, "id"))
                .unwrap_or("");
            let next = related
                .get((index + 1) % related.len().max(1))
                .map(|record| text(record, "id"))
                .unwrap_or("");
            for (row, actions) in [
                vec![
                    ("[ Previous", Action::Decision(previous.into(), false)),
                    ("] Next", Action::Decision(next.into(), true)),
                    ("H Context", Action::History),
                ],
                vec![
                    ("J Decide", Action::Resolve(text(d, "id").into())),
                    ("Y Retry", Action::Retry(text(d, "id").into())),
                    ("X Cancel", Action::CancelDecision(text(d, "id").into())),
                ],
            ]
            .into_iter()
            .enumerate()
            {
                let mut x = inner.x;
                let y = inner.bottom().saturating_sub(2) + row as u16;
                for (label, action) in actions {
                    let width = (label.len() as u16 + 2).min(inner.right().saturating_sub(x));
                    let rect = Rect::new(x, y, width, 1);
                    frame.render_widget(
                        Paragraph::new(label).style(view::normal().fg(view::FOCUS)),
                        rect,
                    );
                    if !rect.is_empty() {
                        hits.push(view::Hit::plain(rect, view::Target::Dock(super::inspector::Action::Routing(action))));
                    }
                    x = x.saturating_add(width);
                }
            }
        }
        true
    }
    fn editor_action(&self, target: &view::Target) -> Option<Action> {
        Self::target_action(target, self.draft.as_ref().map(|draft| draft.fields() - 3))
    }

    fn target_action(target: &view::Target, add_index: Option<usize>) -> Option<Action> {
        match target {
            view::Target::Field(Field::Connection(index)) if *index > usize::MAX / 2 => {
                Some(Action::Remove(usize::MAX - *index))
            }
            view::Target::TaskKind(kind) => (0..4)
                .find(|index| kind_palette(*index) == *kind)
                .map(Action::Kind),
            view::Target::Arrow(Field::Connection(0), conjunction) => {
                Some(Action::Combine(*conjunction))
            }
            view::Target::Arrow(Field::Connection(index), forward) => {
                Some(Action::Arrow(*index, *forward))
            }
            view::Target::Field(Field::Connection(index)) => {
                Some(if Some(*index) == add_index { Action::Add } else { Action::Field(*index) })
            }
            _ => None,
        }
    }

    fn draw_header(
        &mut self,
        frame: &mut Frame,
        title: &str,
        icon: Option<super::graphics::IconKind>,
    ) -> Rect {
        menu::editor_header(frame, &mut self.scene, Line::raw(title), icon, Some(true))
    }

    fn draw_editor(&mut self, frame: &mut Frame, elapsed: u128, body_scene: &mut Scene) {
        let title_icon = self.draft.as_ref().map(|draft| draft.title_icon);
        let inner = self.draw_header(frame, "Connection", title_icon);
        let replay = self
            .draft
            .as_ref()
            .is_some_and(|draft| draft.replay_native_tasks(&self.candidates));
        if inner.width < 18 || inner.height < 5 {
            frame.render_widget(
                Paragraph::new(if replay {
                    "Create replay connection\nEnlarge the terminal to edit."
                } else {
                    "Ctrl+S Save · Esc Cancel\nEnlarge terminal to edit."
                }).wrap(Wrap { trim: false }),
                inner,
            );
            return;
        }
        let Some(draft) = &mut self.draft else { return };
        let field_count = draft.fields();
        let save_label = if replay {
            "Create replay connection"
        } else if draft.enabled[2] {
            "Generate & Save"
        } else {
            "Save"
        };
        let busy = self.writing || draft.running();
        let blocked = busy || self.uncertain;
        let feedback = if self.uncertain || !self.message.is_empty() {
            self.message.as_str()
        } else if let Some(error) = &draft.validation_error {
            error.as_str()
        } else if draft.code_kind() && !busy {
            "Saving allows local code to run without a sandbox when the source finishes. It does not run now."
        } else {
            ""
        };
        let failed = self.uncertain || (self.message.is_empty() && draft.validation_error.is_some());
        let keyboard_hint = if self.uncertain {
            "! Acknowledge after review · Esc Cancel"
        } else if busy {
            "Esc Stop remaining steps"
        } else {
            draft.keyboard_hint(inner.width.saturating_sub(4))
        };
        let footer_layout = menu::editor_footer(inner, save_label, feedback, keyboard_hint);
        let compact = footer_layout.compact;
        let area = footer_layout.body;
        let accent = kind_style(draft.kind).0;
        if busy {
            frame.render_widget(
                Paragraph::new(vec![
                    view::orchestrate_line("Saving connection…", elapsed),
                    Line::from("Editing a connection doesn't run its routing code."),
                ])
                .wrap(Wrap { trim: false }),
                area,
            );
        } else {
            let count = draft.condition_count();
            let heading = view::normal().fg(view::MAUVE).add_modifier(Modifier::BOLD);
            let muted = view::normal().fg(view::MUTED);
            fn paragraph(text: &str) -> Paragraph<'_> {
                Paragraph::new(text).style(view::normal().fg(view::MUTED)).wrap(Wrap { trim: false })
            }
            let rows = |text: &Paragraph<'_>, width| {
                text.line_count(width).min(usize::from(u16::MAX)) as u16
            };
            let source_x = if area.width >= 48 { 8 } else { 0 };
            let source_y = u16::from(source_x == 0);
            let source = paragraph(draft.source_name.as_str()).style(view::normal());
            let source_width = area.width - source_x;
            let source_height = rows(&source, source_width);
            let context = paragraph(draft.context.inherited_context.as_str());
            let context_y = source_y + source_height;
            let context_height = rows(&context, area.width);
            let explanation = match count {
                0 => Some("When the source finishes, each destination can run if it meets its entry conditions."),
                1 if draft.enabled[1] => Some("Routing continues normally on errors or unrecognized return values."),
                1 if draft.enabled[2] => Some("Routing uses the first matching destination. If none match, it continues normally."),
                1 if draft.enabled[3] => Some("The model picks the first match. Routing continues normally on errors or no match."),
                1 => None,
                _ => Some("Each condition picks one destination or none. Timeouts apply separately."),
            }.map(paragraph);
            let explanation_height = explanation.as_ref().map_or(0, |p| rows(p, area.width));
            let mut human_help = draft.enabled[0].then(|| paragraph(
                if draft.conditions[0].generated_message {
                    "The model summarizes the evidence before the reviewer chooses."
                } else {
                    "The reviewer sees this message as written, then chooses a destination."
                },
            ));
            let human_help_height = human_help.as_ref().map_or(0, |p| rows(p, area.width));
            let control_height = if compact {
                1
            } else {
                view::MENU_CONTROL_HEIGHT
            };
            let field_height = |index: usize, field: EditorField| -> u16 {
                if field.multiline() {
                    1 + draft.input_at(index).map_or(5, |input| {
                        input.presentation_height(5, area.height.saturating_sub(1).max(3))
                    })
                } else {
                    match field {
                        EditorField::HumanMode => 1 + control_height + human_help_height,
                        EditorField::Combine | EditorField::Save | EditorField::Cancel => 0,
                        EditorField::Add => control_height,
                        _ if draft.input_at(index).is_some() => 4,
                        _ => 1 + control_height,
                    }
                }
            };
            let columns: u16 = if area.width >= 80 { 4 } else { 2 };
            let grid_height = if area.width < 17 { 1 } else { control_height };
            let selector_labels = if area.width < 25 {
                ["Ask", "File", "Gen", "LLM"]
            } else if area.width < 36 {
                ["Human", "File", "Generate", "Judge"]
            } else {
                ["Human review", "Code file", "Generate code", "LLM judge"]
            };
            let tabs_label_y = context_y + context_height + 1;
            let tabs_y = tabs_label_y + 1;
            let grid_rect = |index: u16, columns: u16, top: u16| {
                let column = index % columns;
                let edge = |i| (area.width + 1) * i / columns;
                let x = edge(column);
                Rect::new(
                    x,
                    top + index / columns * (grid_height + 1),
                    edge(column + 1) - x - 1,
                    grid_height,
                )
            };
            let selector = |index| grid_rect(index, columns, tabs_y);
            let combine_y = selector(3).bottom();
            let combine_height = if count > 1 { 1 + grid_height } else { 0 };
            let explanation_y = combine_y + combine_height;
            let fields_y = explanation_y + explanation_height + 1;

            // Lay out each field once, sharing its bounds across paint, scrolling and hits.
            let mut y = fields_y;
            let mut field_rows = Vec::with_capacity(field_count - 3);
            for (index, field) in draft.field_iter().enumerate() {
                if matches!(field, EditorField::Combine | EditorField::Save | EditorField::Cancel) {
                    continue;
                }
                let section = match field {
                    EditorField::HumanMode if count > 1 => Some("Human review"),
                    EditorField::Description(kind) if count > 1 && kind != 0 => Some(KINDS[kind]),
                    EditorField::NormalLabel => Some("Destinations & continuation"),
                    _ => None,
                };
                y = y.saturating_add(u16::from(section.is_some()));
                let height = field_height(index, field);
                field_rows.push((index, field, section, y, height));
                y = y.saturating_add(height).saturating_add(1);
            }
            let mut body = view::Body::new(area.width, y);
            body.scene.enabled = body_scene.enabled;
            Paragraph::new("Source").style(heading)
                .render(Rect::new(0, 0, area.width, 1), &mut body.buffer);
            source.render(
                Rect::new(source_x, source_y, source_width, source_height),
                &mut body.buffer,
            );
            context.render(Rect::new(0, context_y, area.width, context_height), &mut body.buffer);
            let summary = if count < 2 && area.width >= 48 {
                format!(" · {count} active · Combine 2+ with AND / OR")
            } else if area.width >= 21 {
                format!(" · {count} active")
            } else {
                format!(" · {count}")
            };
            Line::from(vec![Span::styled("Conditions", heading), Span::styled(summary, muted)])
                .render(Rect::new(0, tabs_label_y, area.width, 1), &mut body.buffer);
            body.fields.push((Field::Mode, selector(draft.kind as u16)));
            for (index, label) in selector_labels.iter().enumerate() {
                let rect = selector(index as u16);
                let focused = !draft.header_close && draft.focus == usize::MAX && draft.kind == index;
                let animation = (!blocked
                    && (focused || self.hovered_action.as_ref() == Some(&Action::Kind(index))))
                .then_some(kind_style(index).1);
                let active = draft.enabled[index];
                let label = format!("{} {label}", if active { "✓" } else { "○" });
                let color = if active || focused { kind_style(index).0 } else { view::MUTED };
                menu::buffer_scene_button(
                    &mut body.buffer,
                    &mut body.scene,
                    view::menu_control_line(&label, color, animation, elapsed),
                    rect,
                    menu::ButtonState::new(focused, active || self.pressed == Some(Action::Kind(index))),
                    !blocked,
                    grid_height == 1,
                    view::normal().fg(view::MENU_BORDER),
                    false,
                );
                if !blocked {
                    body.hits.push(view::Hit::plain(
                        rect,
                        view::Target::TaskKind(kind_palette(index)),
                    ));
                }
            }
            if count > 1 {
                body.fields.push((
                    Field::Connection(0),
                    Rect::new(0, combine_y, area.width, combine_height),
                ));
                Paragraph::new("Combine").style(muted)
                    .render(Rect::new(0, combine_y, area.width, 1), &mut body.buffer);
                let labels = if area.width >= 31 { ["AND · all", "OR · any"] } else { ["AND", "OR"] };
                for (index, label) in labels.into_iter().enumerate() {
                    let conjunction = index == 0;
                    let rect = grid_rect(index as u16, 2, combine_y + 1);
                    let focused = !draft.header_close && draft.focus == 0 && draft.component == index as i8;
                    let active = draft.conjunction == conjunction;
                    let animation = (!blocked
                        && (focused
                            || self.hovered_action.as_ref() == Some(&Action::Combine(conjunction))))
                    .then_some(kind_style(draft.kind).1);
                    let label = format!("{} {label}", if active { "✓" } else { "○" });
                    menu::buffer_scene_button(
                        &mut body.buffer,
                        &mut body.scene,
                        view::menu_control_line(
                            &label,
                            if active { Color::Reset } else { view::MUTED },
                            animation,
                            elapsed,
                        ),
                        rect,
                        menu::ButtonState::new(focused, active || self.pressed == Some(Action::Combine(conjunction))),
                        !blocked,
                        grid_height == 1,
                        view::normal().fg(view::MENU_BORDER),
                        false,
                    );
                    if !blocked {
                        body.hits.push(view::Hit::plain(
                            rect,
                            view::Target::Arrow(Field::Connection(0), conjunction),
                        ));
                    }
                }
            }
            if let Some(explanation) = explanation {
                explanation.render(
                    Rect::new(0, explanation_y, area.width, explanation_height),
                    &mut body.buffer,
                );
            }
            for (index, editor_field, section, y, height) in field_rows {
                if let Some(section) = section {
                    Paragraph::new(section).style(heading)
                        .render(Rect::new(0, y - 1, area.width, 1), &mut body.buffer);
                }
                let condition_kind = editor_field.condition_kind();
                let row_kind = condition_kind.unwrap_or(draft.kind);
                let accent = kind_style(row_kind).0;
                let (mut label, value, placeholder): (String, String, &str) = match editor_field {
                    EditorField::HumanMode => (
                        "Human message mode".into(),
                        if draft.conditions[0].generated_message {
                            "Generated report"
                        } else {
                            "Written message"
                        }
                        .into(),
                        "",
                    ),
                    EditorField::Description(kind) => (
                        match kind {
                            0 if draft.conditions[0].generated_message => "Report instructions",
                            0 => "Message for the reviewer",
                            2 => "Code-generation instructions",
                            3 => "Judge instructions",
                            _ => "Connection description",
                        }
                        .into(),
                        String::new(),
                        match kind {
                            0 if draft.conditions[0].generated_message => {
                                "What evidence should the report summarize for the reviewer?"
                            }
                            0 => "What should the reviewer consider before choosing a destination?",
                            2 | 3 => {
                                "Additional instructions for evaluating the destination conditions"
                            }
                            _ => "Describe this connection. This won't enable a condition.",
                        },
                    ),
                    EditorField::NormalLabel => (
                        "Normal continuation label".into(),
                        String::new(),
                        "Label for continuing normally. Used only when a condition is enabled.",
                    ),
                    EditorField::Label(option) => (
                        format!("Option label for Destination {}", option + 1),
                        String::new(),
                        "The exact choice shown to the reviewer",
                    ),
                    EditorField::Model(kind) => (
                        "Model Selection".into(),
                        draft.conditions[kind]
                            .model
                            .as_deref()
                            .unwrap_or("Select a model")
                            .to_owned(),
                        "",
                    ),
                    EditorField::Directory(_) => (
                        "Code directory".into(),
                        String::new(),
                        "Managed directory for generated code",
                    ),
                    EditorField::File(_) => (
                        "Code-file path".into(),
                        String::new(),
                        "Absolute path to an existing code file",
                    ),
                    EditorField::Language(kind) => (
                        "Language".into(),
                        draft.conditions[kind].language.clone(),
                        "",
                    ),
                    EditorField::Destination(option) => {
                        let target = &draft.options[option].target;
                        let value = self
                            .candidates
                            .iter()
                            .find(|candidate| &candidate.reference == target)
                            .map(|candidate| candidate.label.clone())
                            .unwrap_or_else(|| target.to_string());
                        (format!("Destination {}", option + 1), value, "")
                    }
                    EditorField::Condition(_, option) => (
                        format!("Routing condition for Destination {}", option + 1),
                        String::new(),
                        "Route here when the source result…",
                    ),
                    EditorField::ReturnValue(option) => (
                        format!("Return value for Destination {}", option + 1),
                        String::new(),
                        "JSON scalar: true, 1, or \"approved\"",
                    ),
                    EditorField::Add => (
                        String::new(),
                        format!(
                            "Add destination · {}/{}",
                            draft.options.len(),
                            MAX_CONNECTIONS_PER_SIDE
                        ),
                        "",
                    ),
                    _ => unreachable!(),
                };
                if let Some(kind) = condition_kind.filter(|_| {
                    count > 1 && matches!(editor_field, EditorField::Condition(_, _) | EditorField::ReturnValue(_))
                }) {
                    label = format!("{} · {label}", KINDS[kind]);
                }
                let label_width = area.width.saturating_sub(
                    if matches!(editor_field, EditorField::Destination(_)) {
                        4
                    } else {
                        0
                    },
                );
                if !label.is_empty() {
                    let requirement = match editor_field {
                        EditorField::Description(0)
                        | EditorField::Label(_)
                        | EditorField::Directory(_)
                        | EditorField::File(_)
                        | EditorField::Destination(_)
                        | EditorField::Condition(_, _)
                        | EditorField::ReturnValue(_) => Some("Required"),
                        EditorField::Description(_) | EditorField::NormalLabel => Some("Optional"),
                        _ => None,
                    };
                    let counter = draft.input_at(index).map(|input| match editor_field {
                        EditorField::Description(_) | EditorField::Condition(_, _) => {
                            (input.text.len(), 16_000)
                        }
                        EditorField::NormalLabel | EditorField::Label(_) => {
                            (input.text.len(), 1000)
                        }
                        EditorField::Directory(_) | EditorField::File(_) => {
                            (input.text.chars().count(), 4096)
                        }
                        _ => (input.text.chars().count(), 1000),
                    });
                    label = view::menu_label(
                        &label,
                        requirement,
                        counter.map(|(used, maximum)| {
                            (
                                used,
                                maximum,
                                if matches!(
                                    editor_field,
                                    EditorField::Description(_)
                                        | EditorField::Condition(_, _)
                                        | EditorField::NormalLabel
                                        | EditorField::Label(_)
                                ) {
                                    "bytes"
                                } else {
                                    ""
                                },
                            )
                        }),
                        label_width,
                    );
                }
                let multiline = editor_field.multiline();
                let field = Field::Connection(index);
                body.fields
                    .push((field, Rect::new(0, y, area.width, height)));
                let label_height = u16::from(!label.is_empty());
                if label_height > 0 {
                    let focused = !draft.header_close && draft.focus == index;
                    let style = view::normal().fg(if focused { accent } else { view::MUTED });
                    view::editor_label(&mut body.buffer, Rect::new(0, y, label_width, 1), &label, style);
                }
                if let EditorField::Destination(option) = editor_field {
                    let remove = Rect::new(area.width.saturating_sub(3), y, 3.min(area.width), 1);
                    menu::buffer_button(
                        &mut body.buffer,
                        view::menu_control_line(
                            "[×]",
                            Color::Reset,
                            (!draft.header_close && draft.focus == index && draft.component == 2)
                                .then_some(view::MenuTextAnimation::Neutral),
                            elapsed,
                        ),
                        remove,
                        !draft.header_close && draft.focus == index && draft.component == 2,
                        !blocked,
                        true,
                        view::normal().fg(view::MENU_BORDER),
                    );
                    body.hits.push(view::Hit::plain(
                        remove,
                        view::Target::Field(Field::Connection(usize::MAX - option)),
                    ));
                }
                let help_height = if editor_field == EditorField::HumanMode {
                    human_help_height
                } else {
                    0
                };
                let control = Rect::new(
                    0,
                    y + label_height,
                    area.width,
                    height - label_height - help_height,
                );
                let focused = !blocked && !draft.header_close && draft.focus == index && draft.component != 2;
                if let Some(input) = draft.input_at(index) {
                    view::editor_input_with_border(
                        &mut body,
                        input,
                        field,
                        control,
                        focused && draft.editing,
                        multiline,
                        placeholder,
                        elapsed,
                        true,
                        view::button_border(focused),
                    );
                } else {
                    let action = editor_field == EditorField::Add;
                    let control = Rect::new(control.x, control.y, area.width, control_height);
                    let [left, middle, right] = view::editor_selector(control);
                    let middle = if action { control } else { middle };
                    let row_action = if action {
                        Action::Add
                    } else {
                        Action::Field(index)
                    };
                    let middle_animation = (!blocked
                        && (focused || self.hovered_action.as_ref() == Some(&row_action)))
                    .then_some(kind_style(row_kind).1);
                    menu::buffer_scene_button(
                        &mut body.buffer,
                        &mut body.scene,
                        view::menu_control_line(
                            &value,
                            if blocked { view::MUTED } else { accent },
                            middle_animation,
                            elapsed,
                        ),
                        middle,
                        menu::ButtonState::new(focused, self.pressed.as_ref() == Some(&row_action)),
                        !blocked,
                        compact,
                        view::normal().fg(view::MENU_BORDER),
                        false,
                    );
                    body.hits
                        .push(view::Hit::boxed(middle, view::Target::Field(field)));
                    if !action {
                        for (rect, label, forward) in [(left, "‹", false), (right, "›", true)] {
                            let hovered = self.hovered_action.as_ref()
                                == Some(&Action::Arrow(index, forward));
                            let animation = (!blocked && (focused || hovered))
                                .then_some(kind_style(row_kind).1);
                            menu::buffer_scene_button(
                                &mut body.buffer,
                                &mut body.scene,
                                view::menu_control_line(
                                    label,
                                    if blocked { view::MUTED } else { accent },
                                    animation,
                                    elapsed,
                                ),
                                rect,
                                menu::ButtonState::new(focused, self.pressed == Some(Action::Arrow(index, forward))),
                                !blocked,
                                compact,
                                view::normal().fg(view::MENU_BORDER),
                                false,
                            );
                            if !blocked {
                                body.hits.push(view::Hit::boxed(
                                    rect,
                                    view::Target::Arrow(field, forward),
                                ));
                            }
                        }
                    }
                }
                if editor_field == EditorField::HumanMode && let Some(help) = human_help.take() {
                    help.render(
                        Rect::new(0, y + height - help_height, area.width, help_height),
                        &mut body.buffer,
                    );
                }
            }
            if !blocked && !area.is_empty() {
                self.tab_order.extend(body.hits.iter()
                    .filter(|hit| !hit.rect.is_empty())
                    .filter_map(|hit| Self::target_action(&hit.target, Some(field_count - 3)))
                    .filter(|action| !matches!(action, Action::Arrow(_, _))));
            }
            let mut scroll = draft.scroll.min(u16::MAX as usize) as u16;
            self.maximum_scroll = view::editor_mount_scene(
                frame,
                body,
                area,
                &mut scroll,
                &mut draft.follow_focus,
                if draft.focus == usize::MAX {
                    Field::Mode
                } else {
                    Field::Connection(draft.focus)
                },
                blocked,
                &mut self.editor_hits,
                body_scene,
            );
            draft.scroll = usize::from(scroll);
            if let Some(hit) = self.editor_hits.iter().find(|hit| {
                matches!(hit.target,
                view::Target::Input { field: Field::Connection(index), .. } if index == draft.focus)
            }) {
                self.input_area = hit.rect;
                if let view::Target::Input { first_row, .. } = hit.target {
                    self.input_first = first_row;
                }
            }
            self.scrollbar = Rect::new((area.right() + 1).min(inner.right() - 1), area.y, 1, area.height);
            if self.maximum_scroll > 0 {
                view::editor_scrollbar(frame, self.scrollbar, self.maximum_scroll, scroll);
            }
        }
        if footer_layout.divider.height > 0 {
            view::menu_divider_at(
                frame,
                &mut self.scene,
                footer_layout.divider,
                u32::from(footer_layout.divider.y) * 2 + 1,
            );
        }
        frame.render_widget(
            Paragraph::new(feedback)
                .style(view::normal().fg(if failed { view::RED } else { view::MUTED }))
                .wrap(Wrap { trim: false }),
            footer_layout.text,
        );
        keycaps::draw_scene_hint(frame, &mut self.scene, footer_layout.hint, keyboard_hint);
        let save = footer_layout.save;
        let cancel = footer_layout.cancel;
        let focused = !draft.header_close && draft.focus == field_count - 2;
        let color = if failed { view::RED } else { accent };
        let animation = (!blocked
            && (focused || self.hovered_action.as_ref() == Some(&Action::Save)))
        .then_some(kind_style(draft.kind).1);
        menu::scene_button(
            frame,
            &mut self.scene,
            view::menu_control_line(save_label, color, animation, elapsed),
            save,
            menu::ButtonState::new(focused, self.pressed == Some(Action::Save)),
            !blocked,
            compact,
        );
        let focused = !draft.header_close && draft.focus == field_count - 1;
        menu::scene_button(
            frame,
            &mut self.scene,
            view::menu_control_line(
                "Cancel",
                Color::Gray,
                (focused || self.hovered_action.as_ref() == Some(&Action::Cancel))
                    .then_some(view::MenuTextAnimation::Neutral),
                elapsed,
            ),
            cancel,
            focused,
            true,
            compact,
        );
        if !blocked { self.hits.push((save, Action::Save)); }
        self.hits.push((cancel, Action::Cancel));
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        _models: &[Model],
        _hierarchy: &HerdrHierarchy,
        elapsed: u128,
        body_scene: &mut Scene,
    ) {
        self.hits.clear();
        self.focus_stops.clear();
        self.tab_order.clear();
        self.editor_hits.clear();
        self.input_area = Rect::default();
        self.scrollbar = Rect::default();
        if self.draft.is_some() {
            self.draw_editor(frame, elapsed, body_scene);
            self.hits
                .push((view::editor_close(frame.area()), Action::Close));
            self.collect_focus_stops();
            return;
        }
        let title_icon = self
            .receipt
            .as_ref()
            .filter(|receipt| receipt.action == "retry")
            .map(|_| super::graphics::IconKind::Refresh);
        let inner = self.draw_header(frame, "Connection Receipt", title_icon);
        self.hits
            .push((view::editor_close(frame.area()), Action::Close));
        if inner.width < 12 || inner.height < 5 {
            self.collect_focus_stops();
            return;
        }
        let hint = "Ctrl+S Submit · Esc Cancel · Ctrl+E Expand/Retract · Alt+↑/↓ Resize · Drag bottom grip · PgUp/PgDn Scroll · ↑↓←→ Focus";
        let feedback_rows = if self.message.is_empty() {
            0
        } else {
            Paragraph::new(self.message.as_str())
                .wrap(Wrap { trim: false })
                .line_count(inner.width.max(1))
                .min(3) as u16
        };
        let minimum_body_rows = 1 + menu::LABEL_CONTROL_BLANK_ROWS + view::MENU_CONTROL_HEIGHT;
        let footer = menu_layout::action_bar(
            inner,
            feedback_rows,
            keycaps::hint_rows(hint, inner.width),
            minimum_body_rows,
        );
        if footer.divider.height > 0 {
            view::menu_divider_at(
                frame,
                &mut self.scene,
                footer.divider,
                u32::from(footer.divider.y) * 2 + 1,
            );
        }
        frame.render_widget(
            Paragraph::new(self.message.as_str())
                .style(view::normal().fg(if self.uncertain {
                    view::RED
                } else {
                    view::MUTED
                }))
                .wrap(Wrap { trim: false }),
            footer.feedback,
        );
        keycaps::draw_scene_hint(frame, &mut self.scene, footer.hints, hint);
        let buttons = footer.actions;
        let body = Rect::new(
            footer.body.x.saturating_add(1),
            footer.body.y,
            footer.body.width.saturating_sub(2),
            footer.body.height,
        );
        if let Some(r) = &mut self.receipt {
            let cancellation = if r.action == "cancel" {
                "\nCancelling ends this decision without choosing the normal route. The queue stays paused until you press Play to resume ordinary work."
            } else {
                ""
            };
            let receipt = format!(
                "{} DECISION\nDecision: {}  revision: {}\nSource: {}\nAttempt: {}\n{}{}",
                r.action.to_uppercase(),
                text(&r.decision, "id"),
                r.decision["revision"],
                r.decision["source"],
                r.decision["source_attempt_id"],
                text(&r.decision, "message"),
                cancellation
            );
            let receipt = Paragraph::new(receipt).wrap(Wrap { trim: false });
            let header_height = receipt.line_count(body.width.max(1)).min(u16::MAX as usize) as u16;
            let control_height = r
                .evidence
                .presentation_height(5, body.height.saturating_sub(1).max(3));
            let evidence_y = header_height.saturating_add(2);
            let mut content =
                view::Body::new(body.width, evidence_y.saturating_add(1 + control_height));
            receipt.render(
                Rect::new(0, 0, body.width, header_height),
                &mut content.buffer,
            );
            let retry = r.action == "retry";
            let label = view::menu_label(
                "Reconciliation evidence",
                Some(if retry { "Required" } else { "Optional" }),
                Some(if retry {
                    (r.evidence.text.len(), 5000, "bytes")
                } else {
                    (r.evidence.text.chars().count(), 10_000, "")
                }),
                body.width,
            );
            Paragraph::new(label)
                .style(view::normal().fg(view::MUTED))
                .render(Rect::new(0, evidence_y, body.width, 1), &mut content.buffer);
            let control = Rect::new(0, evidence_y + 1, body.width, control_height);
            content.fields.push((
                Field::Connection(0),
                Rect::new(0, evidence_y, body.width, 1 + control_height),
            ));
            let focused = self.receipt_focus.is_none() && !self.writing && !self.uncertain;
            view::editor_input_with_border(
                &mut content,
                &r.evidence,
                Field::Connection(0),
                control,
                focused && self.receipt_editing,
                true,
                "Describe what you verified for this receipt…",
                elapsed,
                true,
                view::button_border(focused),
            );
            if !body.is_empty() && !self.writing && !self.uncertain {
                self.tab_order.push(Action::Field(0));
            }
            self.maximum_scroll = view::editor_mount(
                frame,
                content,
                body,
                &mut self.receipt_scroll,
                &mut self.receipt_follow,
                Field::Connection(0),
                self.writing || self.uncertain,
                &mut self.editor_hits,
            );
            if let Some(hit) = self
                .editor_hits
                .iter()
                .find(|hit| matches!(hit.target, view::Target::Input { .. }))
            {
                self.input_area = hit.rect;
                if let view::Target::Input { first_row, .. } = hit.target {
                    self.input_first = first_row;
                }
            }
            self.scrollbar = Rect::new(
                footer.body.right().saturating_sub(1),
                body.y,
                1,
                body.height,
            );
            if self.maximum_scroll > 0 {
                view::editor_scrollbar(
                    frame,
                    self.scrollbar,
                    self.maximum_scroll,
                    self.receipt_scroll,
                );
            }
        }
        let mut actions = vec![("Submit", Action::Save), ("Cancel", Action::Cancel)];
        if self.uncertain {
            actions.push(("! Reconciled", Action::Acknowledge));
            actions.push(("F5 Recover", Action::Recover));
        }
        let action_count = actions.len() as u16;
        let width = buttons.width / action_count;
        for (index, (label, action)) in actions.into_iter().enumerate() {
            let x = buttons.x + index as u16 * width;
            let rect = Rect::new(
                x,
                buttons.y,
                if index + 1 == action_count as usize {
                    buttons.right().saturating_sub(x)
                } else {
                    width
                },
                buttons.height,
            );
            let enabled = match action {
                Action::Save => !self.writing && !self.uncertain,
                Action::Acknowledge | Action::Recover => self.pending == 0,
                _ => true,
            };
            let selected = self.receipt_focus.as_ref() == Some(&action);
            menu::scene_button(
                frame,
                &mut self.scene,
                view::menu_control_line(
                    label,
                    view::GREEN,
                    (self.hovered_action.as_ref() == Some(&action))
                        .then_some(view::MenuTextAnimation::Neutral),
                    elapsed,
                ),
                rect,
                menu::ButtonState::new(selected, self.pressed.as_ref() == Some(&action)),
                enabled,
                footer.compact,
            );
            if enabled { self.hits.push((rect, action)); }
        }
        self.collect_focus_stops();
    }

    fn collect_focus_stops(&mut self) {
        if !self.writing && !self.generating() && !self.uncertain {
            let add_index = self.draft.as_ref().map(|draft| draft.fields() - 3);
            for hit in &self.editor_hits {
                // Only the outer input/selector is a stop. Arrows remain independent
                // pointer hits but enlarge the centre control's keyboard footprint.
                let Some(action) = Self::target_action(&hit.target, add_index) else { continue };
                if hit.rect.is_empty() { continue; }
                if let Action::Arrow(index, _) = action {
                    if let Some((rect, _)) = self.focus_stops.iter_mut().rev()
                        .find(|(_, a)| *a == Action::Field(index)) {
                        *rect = rect.union(hit.rect);
                    }
                } else {
                    self.focus_stops.push((hit.rect, action));
                }
            }
        }
        self.tab_order.extend(self.hits.iter().filter(|(rect, _)| !rect.is_empty()).map(|(_, action)| action.clone()));
        self.focus_stops.extend(self.hits.iter().filter(|(rect, _)| !rect.is_empty()).cloned());
    }
}

fn decision_options(decision: &Value) -> &[Value] {
    decision
        .pointer("/context/options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub fn rainbow(id: &str) -> Color {
    let hash = id
        .bytes()
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
    [
        Color::LightRed,
        Color::LightYellow,
        Color::LightGreen,
        Color::LightCyan,
        Color::LightBlue,
        Color::LightMagenta,
    ][hash as usize % 6]
}
/// A cell joins only its incoming and outgoing directions, never unused arms.
pub(super) fn elbow(before: (i32, i32), at: (i32, i32), after: (i32, i32)) -> &'static str {
    let left = before.0 < at.0 || after.0 < at.0;
    let right = before.0 > at.0 || after.0 > at.0;
    let up = before.1 < at.1 || after.1 < at.1;
    let down = before.1 > at.1 || after.1 > at.1;
    match (left, right, up, down) {
        (true, true, false, false) => "─",
        (false, false, true, true) => "│",
        (true, false, true, false) => "╯",
        (true, false, false, true) => "╮",
        (false, true, true, false) => "╰",
        (false, true, false, true) => "╭",
        (_, _, true, _) | (_, _, _, true) => "│",
        _ => "─",
    }
}

/// Preserve every occupied arm without inventing arms at rounded bends.
/// Group ownership is tracked separately: a crossing is not a branch.
pub(super) fn crossing_symbol<'a>(existing: &str, incoming: &'a str) -> &'a str {
    let arms = |symbol| match symbol {
        "─" => 3,
        "│" => 12,
        "╯" => 5,
        "╮" => 9,
        "╰" => 6,
        "╭" => 10,
        "┴" => 7,
        "┬" => 11,
        "┤" => 13,
        "├" => 14,
        "┼" => 15,
        _ => 0,
    };
    let old = arms(existing);
    let new = arms(incoming);
    if old == 0 || new == 0 {
        return incoming;
    }
    match old | new {
        3 => "─",
        12 => "│",
        5 => "╯",
        9 => "╮",
        6 => "╰",
        10 => "╭",
        7 => "┴",
        11 => "┬",
        13 => "┤",
        14 => "├",
        _ => "┼",
    }
}

/// Cross-column connectors terminate at paired rims. No segment crosses an intervening card.
fn route_points(vertices: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut points = Vec::new();
    for segment in vertices.windows(2) {
        let (mut at, end) = (segment[0], segment[1]);
        let step = ((end.0 - at.0).signum(), (end.1 - at.1).signum());
        while at != end {
            if points.last() != Some(&at) {
                points.push(at);
            }
            at = (at.0 + step.0, at.1 + step.1);
        }
    }
    if let Some(&last) = vertices.last() {
        if points.last() != Some(&last) {
            points.push(last);
        }
    }
    points
}

fn route_cells(points: &[(i32, i32)]) -> Vec<(i32, i32, &'static str)> {
    points
        .iter()
        .enumerate()
        .map(|(i, &(x, y))| {
            let before = i.checked_sub(1).map_or((x - 1, y), |i| points[i]);
            let after = points.get(i + 1).copied().unwrap_or((x + 1, y));
            (x, y, elbow(before, (x, y), after))
        })
        .collect()
}

/// Build two independent shafts. A divider is the *leading edge* of its
/// indexed cell, not the center of that cell and not the edge of a card.
fn graph_portals(
    a: &Anchor,
    b: &Anchor,
    geometry: &RoutingGeometry,
    plan: &RoutePlan,
    occupied: &mut std::collections::BTreeSet<(i32, i32)>,
) -> ([(i32, i32); 2], Vec<(i32, i32, &'static str)>) {
    let rows = geometry.graph_rows;
    let mut cells = Vec::new();
    let mut ends = [(0, 0); 2];
    for (end, (owner, other, offset)) in [
        (a, b, plan.source_offset), (b, a, plan.target_offset),
    ].into_iter().enumerate() {
        let forward = owner.column < other.column;
        let divider = geometry.graph_dividers[if forward { owner.column } else { owner.column - 1 }];
        let inward = if forward { -1 } else { 1 };
        let rect = owner.rect;
        // In a row lane, leave via the clear left side before turning toward
        // the divider; the checklist below and the loop rail at right stay free.
        let card_x = if !rows && forward { rect.right() } else { rect.x - 1 };
        let card_y = rect.y + rect.height / 2 + offset;
        let along = if rows { card_x - 1 } else { card_y };
        let spacing = if rows { 5 } else { 3 };
        let mut slot = along;
        while let Some(&(_, near)) = occupied
            .range((divider, slot - spacing + 1)..=(divider, slot + spacing - 1))
            .next_back()
        {
            slot = near + spacing;
        }
        occupied.insert((divider, slot));
        let gate = if rows { (slot, divider) } else { (divider, slot) };
        ends[end] = gate;
        let turn = divider + inward;
        let start = (card_x, card_y);
        let waypoints = if rows {
            [start, (along, card_y), (along, turn), (slot, turn), gate]
        } else {
            [start, start, (turn, card_y), (turn, slot), gate]
        };
        let mut previous = start;
        for segment in waypoints.windows(2) {
            let (mut p, dest) = (segment[0], segment[1]);
            let step = ((dest.0 - p.0).signum(), (dest.1 - p.1).signum());
            while p != dest {
                let next = (p.0 + step.0, p.1 + step.1);
                let symbol = if p != start {
                    elbow(previous, p, next)
                } else if end == 0 {
                    "─"
                } else if !rows && forward {
                    "◀"
                } else {
                    "▶"
                };
                cells.push((p.0, p.1, symbol));
                previous = p;
                p = next;
            }
        }
        // Only a shaft approaching from below/right occupies the cell
        // beginning at the seam. The opposite shaft ends at its leading edge.
        if !forward {
            cells.push((gate.0, gate.1, if rows { "│" } else { "─" }));
        }
        cells.push((gate.0, gate.1, "⬮"));
    }
    (ends, cells)
}

fn portal_segments(
    source: WorldRect,
    target: WorldRect,
    source_column: WorldRect,
    target_column: WorldRect,
    exit_y: i32,
    entry_y: i32,
    plan: &RoutePlan,
) -> Vec<(i32, i32, &'static str)> {
    let sy = source.y + source.height / 2 + plan.source_offset;
    let ty = target.y + target.height / 2 + plan.target_offset;
    let exit = source_column.right() - 1;
    let entry = target_column.x;
    let exit_lane = (source.right() + 1 + plan.exit_lane as i32)
        .min(exit - 1)
        .max(source.right());
    let entry_lane = (entry + 1 + plan.entry_lane as i32)
        .min(target.x - 3)
        .max(entry);
    let mut cells = route_cells(&route_points(&[
        (source.right(), sy),
        (exit_lane, sy),
        (exit_lane, exit_y),
        (exit, exit_y),
    ]));
    cells.extend(route_cells(&route_points(&[
        (entry, entry_y),
        (entry_lane, entry_y),
        (entry_lane, ty),
        (target.x - 2, ty),
    ])));
    cells.retain(|&(x, y, _)| (x, y) != (exit, exit_y) && (x, y) != (entry, entry_y));
    cells.push((exit, exit_y, "╴"));
    cells.push((entry, entry_y, "╶"));
    cells.push((exit, exit_y, "⬮"));
    cells.push((entry, entry_y, "⬮"));
    cells.push((target.x - 1, ty, "▶"));
    cells
}

// A conservative broad phase for the repeated point/segment probes of one route.
// Keep original rectangle order and exact boundary tests inside candidate blocks.
struct RouteObstacleIndex<'a> {
    rectangles: &'a [WorldRect],
    bounds: Vec<[i32; 4]>,
}

impl<'a> RouteObstacleIndex<'a> {
    const BLOCK: usize = 16;

    fn new(rectangles: &'a [WorldRect]) -> Self {
        let bounds = if rectangles.len() > Self::BLOCK {
            rectangles
                .chunks(Self::BLOCK)
                .map(|block| {
                    block.iter().fold(
                        [i32::MAX, i32::MAX, i32::MIN, i32::MIN],
                        |[left, top, right, bottom], rect| {
                            [
                                left.min(rect.x),
                                top.min(rect.y),
                                right.max(rect.right()),
                                bottom.max(rect.bottom()),
                            ]
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Self { rectangles, bounds }
    }

    fn intersects(&self, left: i32, top: i32, right: i32, bottom: i32) -> bool {
        let overlaps = |rect: &WorldRect| {
            right >= rect.x && left < rect.right() && bottom >= rect.y && top < rect.bottom()
        };
        if self.bounds.is_empty() {
            return self.rectangles.iter().any(overlaps);
        }
        self.bounds
            .iter()
            .zip(self.rectangles.chunks(Self::BLOCK))
            .any(|(&[x0, y0, x1, y1], block)| {
                right >= x0 && left < x1 && bottom >= y0 && top < y1 && block.iter().any(overlaps)
            })
    }
}

fn orthogonal_route(
    source: WorldRect,
    target: WorldRect,
    cards: &[Anchor],
    area: WorldRect,
    protected: &[WorldRect],
    plan: &RoutePlan,
) -> Vec<(i32, i32, &'static str)> {
    use std::collections::VecDeque;
    if area.width == 0 || area.height == 0 {
        return vec![];
    }
    if (!plan.right_entry && target.x < area.x.saturating_add(2))
        || (plan.left_exit && source.x <= area.x)
        || (!plan.left_exit && source.right() >= area.right())
    {
        return vec![];
    }
    let width = area.width as usize;
    let index = |(x, y): (i32, i32)| (y - area.y) as usize * width + (x - area.x) as usize;
    let point = |i: usize| (area.x + (i % width) as i32, area.y + (i / width) as i32);
    let obstacles: Vec<_> = cards
        .iter()
        .map(|card| card.rect)
        .chain(protected.iter().copied())
        .collect();
    let obstacle_index = RouteObstacleIndex::new(&obstacles);
    let blocked_point = |x, y| obstacle_index.intersects(x, y, x, y);
    let Some(start) = (source.y..source.bottom())
        .map(|y| {
            (
                if plan.left_exit {
                    source.x - 1
                } else {
                    source.right()
                },
                y,
            )
        })
        .filter(|&(x, y)| area.contains(x, y) && !blocked_point(x, y))
        .min_by_key(|&(_, y)| y.abs_diff(source.y + source.height / 2 + plan.source_offset))
    else {
        return vec![];
    };
    let approach = if plan.right_entry { 1 } else { -1 };
    let tip_x = if plan.right_entry {
        target.right()
    } else {
        target.x - 1
    };
    let Some(tip) = (target.y..target.bottom())
        .map(|y| (tip_x, y))
        .filter(|&(x, y)| area.contains(x, y) && area.contains(x + approach, y))
        .filter(|&(x, y)| !blocked_point(x, y) && !blocked_point(x + approach, y))
        .min_by_key(|&(_, y)| y.abs_diff(target.y + target.height / 2 + plan.target_offset))
    else {
        return vec![];
    };
    let end = (tip.0 + approach, tip.1);
    let (exit_base, exit_capacity) = plan
        .exit_corridor
        .unwrap_or_else(|| corridor(source, cards, true));
    let (entry_base, entry_capacity) = plan
        .entry_corridor
        .unwrap_or_else(|| corridor(target, cards, false));
    let exit_x = if plan.left_exit {
        (exit_base - (plan.exit_lane % exit_capacity) as i32).clamp(area.x, source.x - 1)
    } else {
        (exit_base + (plan.exit_lane % exit_capacity) as i32)
            .clamp(source.right(), area.right() - 1)
    };
    let entry_x = if plan.right_entry {
        (entry_base + (plan.entry_lane % entry_capacity) as i32)
            .clamp(target.right() + 1, area.right() - 1)
    } else {
        (entry_base + (plan.entry_lane % entry_capacity) as i32).clamp(area.x, target.x - 2)
    };
    let clear = |points: &[(i32, i32)]| {
        points.iter().all(|&(x, y)| area.contains(x, y))
            && points.windows(2).all(|segment| {
                let left = segment[0].0.min(segment[1].0);
                let right = segment[0].0.max(segment[1].0);
                let top = segment[0].1.min(segment[1].1);
                let bottom = segment[0].1.max(segment[1].1);
                !(tip.0 >= left && tip.0 <= right && tip.1 >= top && tip.1 <= bottom)
                    && !obstacle_index.intersects(left, top, right, bottom)
            })
    };
    let crossover = |y| {
        [
            start,
            (exit_x, start.1),
            (exit_x, y),
            (entry_x, y),
            (entry_x, end.1),
            end,
        ]
    };
    let mut points = if let Some(y) = plan.crossing_y {
        crossover(y).to_vec()
    } else {
        vec![start, (exit_x, start.1), (exit_x, end.1), end]
    };
    if plan.compact {
        // Compare real orthogonal paths, not a global outside corridor.
        // Include the final arrow approach when rejecting reversals: a path
        // that reaches its head then doubles back produces an erased kink.
        points.clear();
        let mut best = None;
        let mut consider = |candidate: &[(i32, i32)]| -> bool {
            if !clear(candidate) {
                return false;
            }
            let mut distance = 0u64;
            let mut bends = 0u64;
            let mut direction = (0, 0);
            let mut previous = candidate[0];
            for at in candidate.iter().copied().skip(1).chain([tip]) {
                let next = ((at.0 - previous.0).signum(), (at.1 - previous.1).signum());
                if next == (0, 0) {
                    continue;
                }
                if next.0 != 0 && next.1 != 0 || next == (-direction.0, -direction.1) {
                    return false;
                }
                distance +=
                    u64::from(at.0.abs_diff(previous.0)) + u64::from(at.1.abs_diff(previous.1));
                bends += u64::from(direction != (0, 0) && direction != next);
                direction = next;
                previous = at;
            }
            let score = (distance + bends * 4, bends, distance);
            if best.is_none_or(|current| score < current) {
                best = Some(score);
                points.clear();
                points.extend_from_slice(candidate);
            }
            true
        };
        let mut found = false;
        if start.1 == end.1 {
            found |= consider(&[start, end]);
        }
        if !found {
            for x in [exit_x, entry_x] {
                found |= consider(&[start, (x, start.1), (x, end.1), end]);
            }
        }
        if !found {
            // Neighbor cards can block both endpoint rails while the gutter
            // between their rims remains clear. Try those two-bend lanes first.
            for x in obstacles.iter().flat_map(|rect| [rect.x - 1, rect.right()]) {
                found |= consider(&[start, (x, start.1), (x, end.1), end]);
            }
        }
        if !found {
            for y in obstacles
                .iter()
                .flat_map(|rect| [rect.y - 1, rect.bottom()])
            {
                consider(&crossover(y));
            }
        }
    }
    if !clear(&points) {
        // Crossing a card column uses a real inter-card gap; no viewport
        // boundary influences this world-space choice.
        let mut crossings: Vec<_> = obstacles
            .iter()
            .flat_map(|rect| [rect.y - 1, rect.bottom()])
            .chain([area.y, area.bottom() - 1])
            .filter(|y| *y >= area.y && *y < area.bottom())
            .collect();
        let preferred = plan.crossing_y.unwrap_or_else(|| {
            if end.1 < start.1 {
                source.y - 2
            } else {
                source.bottom() + 1
            }
        });
        crossings.push(preferred.clamp(area.y, area.bottom() - 1));
        crossings.sort_by_key(|&y| (y.abs_diff(preferred), y));
        crossings.dedup();
        points.clear();
        for y in crossings {
            let candidate = crossover(y);
            if clear(&candidate) {
                points.extend_from_slice(&candidate);
                break;
            }
        }
    }
    let clear_crossing = !points.is_empty() && clear(&points);
    if clear_crossing {
        points = route_points(&points);
    } else {
        points.clear();
        let mut blocked = vec![false; width * area.height as usize];
        for rect in &obstacles {
            for y in rect.y.max(area.y)..rect.bottom().min(area.bottom()) {
                for x in rect.x.max(area.x)..rect.right().min(area.right()) {
                    blocked[index((x, y))] = true;
                }
            }
        }
        // A head is approached horizontally, never visited and doubled back over.
        blocked[index(tip)] = true;
        let mut vertical_lanes = vec![false; width];
        for x in [exit_x, entry_x].into_iter().chain(
            obstacles
                .iter()
                .filter(|_| plan.compact)
                .flat_map(|rect| [rect.x - 1, rect.right()]),
        ) {
            if x >= area.x && x < area.right() {
                vertical_lanes[(x - area.x) as usize] = true;
            }
        }
        let mut previous = vec![usize::MAX; blocked.len()];
        let mut pending = VecDeque::from([index(start)]);
        previous[index(start)] = index(start);
        while let Some(current) = pending.pop_front() {
            if current == index(end) {
                break;
            }
            let (x, y) = point(current);
            for next in [
                (x.saturating_add(1), y),
                (x, y.saturating_add(1)),
                (x.saturating_sub(1), y),
                (x, y.saturating_sub(1)),
            ] {
                if !area.contains(next.0, next.1) {
                    continue;
                }
                // Ordinary multi-agent Graph may use obstacle rims as extra
                // rails; Kanban keeps its bounded planned corridors.
                if next.1 != y && !vertical_lanes[(x - area.x) as usize] {
                    continue;
                }
                let next = index(next);
                if previous[next] != usize::MAX || blocked[next] {
                    continue;
                }
                previous[next] = current;
                pending.push_back(next);
            }
        }
        if previous[index(end)] == usize::MAX {
            return vec![];
        }
        points.push(end);
        let mut current = index(end);
        while current != index(start) {
            current = previous[current];
            points.push(point(current));
        }
        points.reverse();
    }
    points.push(tip);
    let mut cells = route_cells(&points);
    if plan.left_exit && points.len() > 1 {
        cells[0].2 = elbow((start.0 + 1, start.1), start, points[1]);
    }
    if let Some(cell) = cells.last_mut() {
        cell.2 = if plan.right_entry { "◀" } else { "▶" };
    }
    cells
}
impl State {
    /// Pointer evidence is local to the displayed layout; explicit selection is not.
    pub(super) fn clear_pointer_hover(&mut self) {
        self.hovered = None;
        self.hovered_route = None;
        self.hovered_portal = None;
        self.portal_pointer = None;
    }

    pub fn focused_portal(&self) -> Option<&PortalPair> {
        self.hovered_portal_end()
            .map(|(pair, _, _)| pair)
            .or_else(|| {
                self.portal_pairs.iter().find(|pair| {
                    self.selected.as_ref() == Some(&pair.id)
                        && self
                            .selected_portal
                            .as_ref()
                            .is_none_or(|key| key == &pair.key)
                })
            })
    }

    pub fn portal_overlap_count(&self, pair: &PortalPair) -> usize {
        self.portal_pairs
            .iter()
            .filter(|other| {
                [&pair.source_endpoint, &pair.target_endpoint]
                    .iter()
                    .any(|endpoint| {
                        [&other.source_endpoint, &other.target_endpoint]
                            .iter()
                            .any(|other| {
                                endpoint
                                    .hit
                                    .zip(other.hit)
                                    .is_some_and(|(a, b)| !a.intersection(b).is_empty())
                            })
                    })
            })
            .count()
    }

    fn portal_contains(pair: &PortalPair, x: u16, y: u16) -> bool {
        [&pair.source_endpoint, &pair.target_endpoint]
            .iter()
            .any(|endpoint| endpoint.hit.is_some_and(|hit| view::contains(hit, x, y)))
    }

    pub(super) fn route_hit_at(&self, x: u16, y: u16) -> bool {
        self.arrow_hits.iter().any(|(rect, _)| view::contains(*rect, x, y))
            || self.portal_pairs.iter().any(|pair| Self::portal_contains(pair, x, y))
    }

    pub(super) fn hovered_portal_end(&self) -> Option<(&PortalPair, bool, Rect)> {
        let key = self.hovered_portal.as_ref()?;
        let (x, y) = self.portal_pointer?;
        let pair = self.portal_pairs.iter().find(|pair| &pair.key == key && self.hovered_route.as_ref() == Some(&pair.id))?;
        [(true, &pair.source_endpoint), (false, &pair.target_endpoint)].into_iter()
            .find_map(|(exit, end)| end.hit.filter(|r| view::contains(*r, x, y)).map(|hit| (pair, exit, hit)))
    }

    pub fn hover_routes(&mut self, x: u16, y: u16) {
        self.portal_pointer = Some((x, y));
        let pair = self
            .portal_pairs
            .iter()
            .find(|pair| {
                Self::portal_contains(pair, x, y)
                    && self.selected_portal.as_ref() == Some(&pair.key)
            })
            .or_else(|| {
                self.portal_pairs
                    .iter()
                    .rev()
                    .find(|pair| Self::portal_contains(pair, x, y))
            });
        self.hovered_portal = pair.map(|pair| pair.key.clone());
        self.hovered_route = pair.map(|pair| pair.id.clone()).or_else(|| {
            self.arrow_hits
                .iter()
                .rev()
                .find(|(rect, _)| view::contains(*rect, x, y))
                .map(|(_, id)| id.clone())
        });
    }

    /// Repeated clicks cycle every endpoint underneath the generous hit target.
    pub fn select_portal_at(&mut self, x: u16, y: u16) -> bool {
        let mut matching = self
            .portal_pairs
            .iter()
            .filter(|pair| Self::portal_contains(pair, x, y));
        let Some(first) = matching.next() else {
            return false;
        };
        let current = self.selected_portal.as_deref();
        let mut next = first;
        if current == Some(first.key.as_str()) {
            next = matching.next().unwrap_or(first);
        } else {
            while let Some(pair) = matching.next() {
                if current == Some(pair.key.as_str()) {
                    next = matching.next().unwrap_or(first);
                    break;
                }
            }
        }
        self.selected = Some(next.id.clone());
        self.selected_portal = Some(next.key.clone());
        self.hovered_portal = Some(next.key.clone());
        self.hovered_route = Some(next.id.clone());
        self.route_focus = true;
        self.inspect_task = false;
        self.decision_id = None;
        true
    }

    fn edge_specs(&self) -> impl Iterator<Item = EdgeSpec<'_>> {
        let saved = self
            .connections
            .iter()
            .filter(|record| record["enabled"] != false)
            .filter_map(|record| {
                let configuration = &record["configuration"];
                let options = items(configuration, "options");
                (!options.is_empty())
                    .then(|| (&configuration["source"], text(record, "id"), options))
            })
            .flat_map(|(source, id, options)| {
                options.iter().map(move |option| EdgeSpec {
                    source,
                    target: &option["target"],
                    id,
                    option_id: Some(text(option, "id")),
                })
            });
        let preview = self
            .source
            .as_ref()
            .zip(self.hovered.as_ref())
            .filter(|(source, target)| self.picking && source != target)
            .map(|(source, target)| EdgeSpec {
                source,
                target,
                id: "",
                option_id: None,
            });
        saved.chain(preview)
    }

    pub fn world_edges(&self) -> Vec<WorldEdge> {
        self.edge_specs().map(|spec| spec.edge()).collect()
    }

    /// Keep only the old-sized route tier when this project becomes inactive.
    pub fn release_expanded_routes(&mut self) {
        if self
            .world_routes
            .as_ref()
            .is_some_and(|routes| !routes.can_park())
        {
            self.world_routes = None;
        }
    }

    pub fn task_max_degree(&self) -> usize {
        if let Some(routes) = self.world_routes.as_ref()
            && routes.matches_authored(self)
        {
            return routes.task_degree;
        }
        max_degree_refs(
            self.edge_specs()
                .map(|edge| (edge.source, edge.target)),
        )
    }

    pub fn draw_arrows(
        &mut self,
        buffer: &mut Buffer,
        geometry: &RoutingGeometry,
        dag: bool,
        elapsed: u128,
    ) {
        self.draw_projected_arrows(buffer, geometry, dag, elapsed, None);
    }

    pub(super) fn draw_projected_arrows(
        &mut self,
        buffer: &mut Buffer,
        geometry: &RoutingGeometry,
        dag: bool,
        elapsed: u128,
        transform: Option<super::graphics::GraphTransform>,
    ) {
        self.arrow_hits.clear();
        self.route_emphasis_visible = false;
        let anchors = &geometry.anchors;
        let columns = &geometry.columns;
        let area = geometry.viewport.area;
        self.scene.clip = area;
        self.scene.elapsed_ms = elapsed;
        // Rasterize the actual column strokes with the same pixel-center
        // convention as routes and portals, rather than trusting font glyphs.
        if !dag {
            for (column_index, column) in columns.iter().enumerate() {
                for world_x in [column.x, column.right() - 1] {
                    let viewport = geometry
                        .column_viewports
                        .get(column_index)
                        .copied()
                        .unwrap_or(geometry.viewport);
                    let x = world_x + viewport.offset_x;
                    if x < i32::from(area.x) || x >= i32::from(area.right()) {
                        continue;
                    }
                    for y in viewport.area.y..viewport.area.bottom() {
                        if let Some(cell) = buffer.cell((x as u16, y)) {
                            if cell.symbol() == "│" {
                                self.scene.cell(
                                    x,
                                    i32::from(y),
                                    "│",
                                    cell.fg,
                                    false,
                                    super::graphics::Departure::None,
                                );
                            }
                        }
                    }
                }
            }
        }
        let selected_route = self.connections.iter()
            .find(|record| self.selected.as_deref() == Some(text(record, "id")));
        let focused_pair = self
            .portal_pairs
            .iter()
            .find(|pair| {
                self.hovered_portal.as_ref() == Some(&pair.key)
                    && self.hovered_route.as_ref() == Some(&pair.id)
            })
            .or_else(|| {
                self.portal_pairs.iter().find(|pair| {
                    self.selected.as_ref() == Some(&pair.id)
                        && self
                            .selected_portal
                            .as_ref()
                            .is_none_or(|key| key == &pair.key)
                })
            });
        for anchor in anchors {
            let retained_source = focused_pair.map_or_else(
                || {
                    selected_route
                        .is_some_and(|record| record["configuration"]["source"] == anchor.reference)
                },
                |pair| pair.source == anchor.reference,
            );
            let retained_target = focused_pair.map_or_else(
                || {
                    selected_route.is_some_and(|record| {
                        items(&record["configuration"], "options")
                            .iter()
                            .any(|option| option["target"] == anchor.reference)
                    })
                },
                |pair| pair.target == anchor.reference,
            );
            let source = self.source.as_ref() == Some(&anchor.reference) || retained_source;
            if source
                || retained_target
                || (self.picking && self.hovered.as_ref() == Some(&anchor.reference))
            {
                let viewport = geometry
                    .column_viewports
                    .get(anchor.column)
                    .copied()
                    .unwrap_or(geometry.viewport);
                self.scene.border(
                    buffer,
                    WorldRect::new(
                        anchor.rect.x + viewport.offset_x,
                        anchor.rect.y + viewport.offset_y,
                        anchor.rect.width,
                        anchor.rect.height,
                    ),
                    viewport.area,
                    if retained_source || retained_target {
                        view::button_border(true)
                    } else if source {
                        Color::Magenta
                    } else {
                        Color::Cyan
                    },
                );
            }
        }
        self.portal_pairs.clear();
        let cached = self
            .world_routes
            .take()
            .filter(|routes| routes.matches(self, geometry, dag));
        let mut paint = RoutePaint {
            preserve_existing_vertical: dag,
            transform,
            ..Default::default()
        };
        if let Some(cached) = cached {
            for route in cached.routes.iter() {
                self.paint_world_route(
                    buffer,
                    geometry,
                    &cached.edges[route.edge],
                    route,
                    &mut paint,
                );
            }
            self.world_routes = Some(cached);
        } else {
            let mut edges = Vec::new();
            let mut option_ids = Vec::new();
            for spec in self.edge_specs() {
                edges.push(spec.edge());
                option_ids.push(spec.option_id.map(str::to_owned));
            }
            let prepared = PreparedRoutes::new(&edges, anchors);
            let plans = plan_routes(&edges, geometry, dag, &prepared);
            let mut retained = WorldRoutes::key_bytes(geometry, &edges, &option_ids)
                .map(|bytes| (bytes, Vec::with_capacity(edges.len())));
            let mut run_count = 0usize;
            // Later routes depend on every earlier head, even outside the
            // viewport. Never cache or plan individual edges independently.
            let mut protected = geometry.protected.clone();
            let mut graph_portal_slots = std::collections::BTreeSet::new();
            for &index in &prepared.order {
                let Some((source, target)) = prepared.endpoints[index] else {
                    continue;
                };
                let edge = &edges[index];
                let plan = &plans[index];
                let a = &anchors[source];
                let b = &anchors[target];
                let kanban_portals = !dag && a.column != b.column && a.column < columns.len() && b.column < columns.len();
                let mut portals = None;
                let cells = if geometry.ordinary_graph && dag && a.column.abs_diff(b.column) > 1 {
                    let (ends, cells) = graph_portals(a, b, geometry, plan, &mut graph_portal_slots);
                    portals = Some(ends);
                    cells
                } else if kanban_portals {
                    portals = Some([(columns[a.column].right() - 1, plan.exit_y), (columns[b.column].x, plan.entry_y)]);
                    portal_segments(
                        a.rect,
                        b.rect,
                        columns[a.column],
                        columns[b.column],
                        plan.exit_y,
                        plan.entry_y,
                        plan,
                    )
                } else {
                    let route_area = if !dag && a.column == b.column && a.column < columns.len() {
                        columns[a.column].inner()
                    } else {
                        geometry.bounds
                    };
                    let tip = WorldRect::new(
                        if plan.right_entry {
                            b.rect.right()
                        } else {
                            b.rect.x - 1
                        },
                        b.rect.y + b.rect.height / 2 + plan.target_offset,
                        1,
                        1,
                    );
                    // Overflow shares a planned port, except protected FIFO heads.
                    protected.retain(|head| *head != tip || geometry.protected.contains(head));
                    orthogonal_route(a.rect, b.rect, anchors, route_area, &protected, plan)
                };
                let departure_point = cells.first().map(|&(x, y, _)| (x, y));
                let mut runs = Vec::new();
                for (x, y, symbol) in cells {
                    // Orthogonal paths already reject every card in their
                    // obstacle grid, including the chosen start and tip.
                    if kanban_portals
                        && anchors.iter().any(|other| {
                            other.reference != edge.source
                                && other.reference != edge.target
                                && other.rect.contains(x, y)
                        })
                    {
                        continue;
                    }
                    if dag && matches!(symbol, "⬮" | "▶" | "◀") {
                        protected.push(WorldRect::new(x, y, 1, 1));
                    }
                    let column = columns
                        .iter()
                        .position(|column| x >= column.x && x < column.right());
                    RouteRun::push(
                        &mut runs,
                        (x, y),
                        symbol,
                        column,
                        departure_point == Some((x, y)),
                    );
                }
                let route = CachedRoute {
                    edge: index,
                    source,
                    target,
                    portals,
                    selectable: !edge.id.is_empty(),
                    runs: runs.into_boxed_slice(),
                };
                self.paint_world_route(buffer, geometry, edge, &route, &mut paint);
                run_count = run_count.saturating_add(route.runs.len());
                if run_count > MAX_CACHED_ROUTE_RUNS {
                    retained = None;
                }
                if let Some((_, routes)) = &mut retained {
                    routes.push(route);
                }
            }
            if let Some((key_bytes, routes)) = retained {
                self.world_routes = Some(WorldRoutes {
                    anchors: anchors.clone().into_boxed_slice(),
                    columns: columns.clone().into_boxed_slice(),
                    graph_dividers: geometry.graph_dividers.clone().into_boxed_slice(),
                    graph_rows: geometry.graph_rows,
                    protected: geometry.protected.clone().into_boxed_slice(),
                    bounds: geometry.bounds,
                    dag,
                    ordinary_graph: geometry.ordinary_graph,
                    task_degree: max_degree_refs(edges.iter().map(|edge| (&edge.source, &edge.target))),
                    edges: edges.into_boxed_slice(),
                    option_ids: option_ids.into_boxed_slice(),
                    key_bytes,
                    routes: routes.into_boxed_slice(),
                });
            }
        }
        paint
            .emblems
            .sort_by_key(|(_, _, _, _, emphasis)| *emphasis);
        for (x, y, symbol, color, emphasis) in paint.emblems {
            let cell = &mut buffer[(x, y)];
            cell.set_symbol(symbol);
            cell.set_style(view::normal().fg(color).add_modifier(if emphasis {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }));
        }
    }

    fn paint_world_route(
        &mut self,
        buffer: &mut Buffer,
        geometry: &RoutingGeometry,
        edge: &WorldEdge,
        route: &CachedRoute,
        paint: &mut RoutePaint,
    ) {
        let preview = edge.id.is_empty();
        let emphasis = preview
            || (self.selected.as_ref() == Some(&edge.id)
                && self
                    .selected_portal
                    .as_ref()
                    .is_none_or(|key| key == &edge.key))
            || (self.hovered_route.as_ref() == Some(&edge.id)
                && self
                    .hovered_portal
                    .as_ref()
                    .is_none_or(|key| key == &edge.key));
        let color = if self.scene.graph_grid && !emphasis {
            view::DAG_EDGE
        } else {
            rainbow(if preview { "preview" } else { &edge.id })
        };
        if let Some([exit, entry]) = route.portals.filter(|_| !preview) {
            let a = &geometry.anchors[route.source];
            let b = &geometry.anchors[route.target];
            let endpoint = |column: usize, border_x: i32, row: i32| {
                let viewport = geometry
                    .column_viewports
                    .get(column)
                    .copied()
                    .unwrap_or(geometry.viewport);
                let hit = viewport.screen_point(border_x, row).map(|(x, y)| {
                    let (width, height) = if geometry.graph_rows { (5, 3) } else { (3, 3) };
                    Rect::new(x.saturating_sub(width / 2), y.saturating_sub(height / 2), width, height)
                        .intersection(geometry.viewport.area)
                });
                PortalEndpoint {
                    column,
                    border_x,
                    row,
                    hit,
                }
            };
            self.portal_pairs.push(PortalPair {
                key: edge.key.clone(),
                id: edge.id.clone(),
                source: edge.source.clone(),
                target: edge.target.clone(),
                source_endpoint: endpoint(a.column, exit.0, exit.1),
                target_endpoint: endpoint(b.column, entry.0, entry.1),
            });
        }
        for run in route.runs.iter() {
            let viewport = run
                .column
                .and_then(|column| geometry.column_viewports.get(column))
                .copied()
                .unwrap_or(geometry.viewport);
            // Scene::cell accepts a one-cell overhang at the global clip. In
            // independently scrolling columns the original pre-clip was strict.
            let fringe = i32::from(geometry.column_viewports.is_empty());
            for index in run.visible_range(viewport, fringe) {
                let (world_x, world_y) = run.point(index);
                let own_symbol = run.symbol;
                let color = if own_symbol == "⬮" && geometry.ordinary_graph {
                    let exit = route.portals.is_some_and(|p| p[0] == (world_x, world_y));
                    let remote = if exit { route.target } else { route.source };
                    geometry.agent_lanes.get(geometry.anchors[remote].column).map_or(color, |lane| lane.1)
                } else { color };
                let departure = if run.departure {
                    if run.start.0 < geometry.anchors[route.source].rect.x {
                        super::graphics::Departure::Left
                    } else {
                        super::graphics::Departure::Right
                    }
                } else {
                    super::graphics::Departure::None
                };
                let painted = self.scene.cell(
                    world_x + viewport.offset_x,
                    world_y + viewport.offset_y,
                    own_symbol,
                    color,
                    false,
                    departure,
                );
                if painted && emphasis {
                    self.scene.highlight_last(viewport.area);
                }
                let Some((x, y)) = viewport.screen_point(world_x, world_y) else {
                    continue;
                };
                // Track the painted option, not its group's other routes or
                // only its portal endpoints. Check the final viewport at zoom.
                if emphasis && !preview && !self.route_emphasis_visible {
                    let cell = Rect::new(x, y, 1, 1);
                    self.route_emphasis_visible = paint.transform
                        .is_none_or(|transform| !transform.rect(cell).is_empty());
                }
                if matches!(own_symbol, "⬮" | "▶" | "◀") {
                    paint.emblems.push((x, y, own_symbol, color, emphasis));
                }
                let cell = &mut buffer[(x, y)];
                let vertical = matches!(own_symbol, "│" | "┼" | "┤" | "├");
                let preserve_original = paint.preserve_existing_vertical
                    && view::contains(geometry.viewport.area, x, y);
                let color = if preserve_original || vertical {
                    let saved = paint.vertical_colors.entry((x, y)).or_insert_with(|| {
                        (preserve_original && matches!(cell.symbol(), "│" | "┼" | "┤" | "├"))
                            .then_some(cell.fg)
                    });
                    if vertical && saved.is_none() {
                        *saved = Some(color);
                    }
                    saved.unwrap_or(color)
                } else {
                    paint
                        .vertical_colors
                        .get(&(x, y))
                        .copied()
                        .flatten()
                        .unwrap_or(color)
                };
                cell.set_symbol(crossing_symbol(cell.symbol(), own_symbol));
                cell.set_style(view::normal().fg(color).add_modifier(if emphasis {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }));
                if route.selectable {
                    self.arrow_hits
                        .push((Rect::new(x, y, 1, 1), edge.id.clone()));
                }
            }
        }
    }

    pub fn transform_arrow_hits(&mut self, transform: super::graphics::GraphTransform) {
        self.arrow_hits.retain_mut(|(rect, _)| {
            *rect = transform.rect(*rect);
            rect.width > 0 && rect.height > 0
        });
        for pair in &mut self.portal_pairs {
            for endpoint in [&mut pair.source_endpoint, &mut pair.target_endpoint] {
                endpoint.hit = endpoint
                    .hit
                    .map(|hit| transform.rect(hit))
                    .filter(|hit| !hit.is_empty());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc;

    fn candidates() -> Vec<Candidate> {
        (1..=3)
            .map(|id| Candidate {
                reference: task_ref(uuid::Uuid::from_u128(id)),
                label: format!("Task {id}"),
                native_observation: false,
            })
            .collect()
    }

    #[test]
    fn replay_opt_in_tracks_native_source_or_destination_only() {
        for native in [None, Some(0), Some(1)] {
            let mut choices = candidates();
            if let Some(index) = native {
                choices[index].native_observation = true;
            }
            let mut state = State::default();
            state.toggle(choices.clone());
            state.pick(choices[0].reference.clone(), &[], &Default::default());
            state.pick(choices[1].reference.clone(), &[], &Default::default());
            state.draft.as_mut().unwrap().conditions[0].description = Input::new("Choose next");
            let (work, requests) = mpsc::channel();
            state.save(&work);
            let Work::Connection(request) = requests.try_recv().unwrap() else {
                panic!("explicit connection submission");
            };
            let body = request.body.unwrap();
            assert_eq!(
                body.get("replay_native_tasks").and_then(Value::as_bool),
                native.map(|_| true)
            );
            assert_eq!(body["configuration"]["source"], choices[0].reference);
            assert_eq!(
                body["configuration"]["options"][0]["target"],
                choices[1].reference
            );
            assert!(
                state.connections.is_empty(),
                "server acceptance owns the resulting managed references"
            );
        }
    }

    #[test]
    fn degree_counts_equal_references_without_merging_port_directions() {
        let a = task_ref(uuid::Uuid::from_u128(1));
        let b = task_ref(uuid::Uuid::from_u128(2));
        let c = task_ref(uuid::Uuid::from_u128(3));
        let edges = [(a.clone(), b.clone()), (a.clone(), c.clone()), (b, a)];
        assert_eq!(max_degree_refs(edges.iter().map(|(a, b)| (a, b))), 2);
    }

    #[test]
    fn authored_crossing_does_not_become_an_original_vertical_owner() {
        for native in [false, true] {
            for original in [" ", "│"] {
                let area = Rect::new(3, 4, 1, 1);
                let mut buffer = Buffer::empty(area);
                let original_color = Color::Rgb(7, 11, 13);
                buffer[(3, 4)].set_symbol(original).set_fg(original_color);
                let mut state = State::default();
                state.scene.reset(native);
                state.scene.graph_grid = true;
                state.scene.clip = area;
                state.selected = Some("selected".into());
                let geometry = RoutingGeometry {
                    viewport: RouteViewport {
                        area,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut paint = RoutePaint {
                    preserve_existing_vertical: true,
                    ..Default::default()
                };
                for (id, symbol) in [("first", "╯"), ("second", "╮"), ("selected", "─")] {
                    let edge = WorldEdge {
                        source: Value::Null,
                        target: Value::Null,
                        id: id.into(),
                        key: id.into(),
                    };
                    let route = CachedRoute {
                        edge: 0,
                        source: 0,
                        target: 0,
                        portals: None,
                        selectable: false,
                        runs: vec![RouteRun {
                            start: (3, 4),
                            step: (0, 0),
                            len: 1,
                            column: None,
                            symbol,
                            departure: false,
                        }]
                        .into_boxed_slice(),
                    };
                    state.paint_world_route(&mut buffer, &geometry, &edge, &route, &mut paint);
                }
                assert_eq!(buffer[(3, 4)].symbol(), "┼");
                assert_eq!(
                    buffer[(3, 4)].fg,
                    if original == "│" {
                        original_color
                    } else {
                        rainbow("selected")
                    },
                    "native={native}, original={original:?}"
                );
            }
        }
    }

    #[test]
    fn task_port_capacity_refreshes_after_same_count_endpoint_edit_and_preview() {
        let references: Vec<_> = (1..=6)
            .map(|id| task_ref(uuid::Uuid::from_u128(id)))
            .collect();
        let mut state = State::default();
        for (id, (from, to)) in [(0, 1), (2, 3), (4, 5)].into_iter().enumerate() {
            state.connections.push(json!({
                "id":format!("edge-{id}"),
                "configuration":{"source":references[from],
                    "options":[{"id":"next","target":references[to]}]}
            }));
        }
        let area = Rect::new(0, 0, 80, 60);
        let geometry = RoutingGeometry {
            anchors: references
                .iter()
                .enumerate()
                .map(|(index, reference)| Anchor {
                    reference: reference.clone(),
                    rect: WorldRect::new(12, 4 + index as i32 * 8, 20, 3),
                    column: 0,
                })
                .collect(),
            bounds: WorldRect::new(0, 0, 80, 60),
            viewport: RouteViewport {
                area,
                offset_x: 0,
                offset_y: 0,
            },
            ..Default::default()
        };
        let mut buffer = Buffer::empty(area);
        state.draw_arrows(&mut buffer, &geometry, true, 0);
        assert_eq!(port_height(state.task_max_degree()), 3);
        state.connections[2]["configuration"]["options"][0]["target"] = references[3].clone();
        assert_eq!(
            port_height(state.task_max_degree()),
            5,
            "same-count edits must refresh port clearance before rerouting"
        );
        state.draw_arrows(&mut buffer, &geometry, true, 0);
        assert_eq!(state.task_max_degree(), 2);
        state.picking = true;
        state.source = Some(references[0].clone());
        state.hovered = Some(references[3].clone());
        assert_eq!(
            state.task_max_degree(),
            3,
            "preview endpoint participates immediately"
        );
    }

    #[test]
    fn route_obstacle_index_preserves_exact_scan_boundaries() {
        let rectangles: Vec<_> = (0..70)
            .map(|i| {
                WorldRect::new(
                    (i * 17) % 53 - 26,
                    (i * 31) % 71 - 35,
                    i % 9 - 1,
                    i % 13 - 1,
                )
            })
            .collect();
        for count in [0, 1, 15, 16, 17, 31, 32, 33, 70] {
            let rectangles = &rectangles[..count];
            let index = RouteObstacleIndex::new(rectangles);
            for x in -40..40 {
                for y in -45..45 {
                    for (width, height) in [(0, 0), (0, 19), (17, 0), (23, 29)] {
                        let (right, bottom) = (x + width, y + height);
                        let expected = rectangles.iter().any(|rect| {
                            !(right < rect.x
                                || x >= rect.right()
                                || bottom < rect.y
                                || y >= rect.bottom())
                        });
                        assert_eq!(
                            index.intersects(x, y, right, bottom),
                            expected,
                            "count={count} bounds=({x},{y},{right},{bottom})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn prepared_corridors_match_strict_scan_boundaries() {
        let scan = |rect: WorldRect, anchors: &[Anchor], outgoing| {
            let mut before = None;
            for anchor in anchors {
                let right = anchor.rect.right();
                if right < rect.x {
                    before = Some(before.map_or(right, |previous: i32| previous.max(right)));
                }
            }
            let left = if outgoing {
                rect.right()
            } else {
                before.unwrap_or(rect.x - MAX_CONNECTIONS_PER_SIDE as i32 - 3)
            };
            let mut after = None;
            for anchor in anchors {
                if anchor.rect.x > left {
                    after = Some(after.map_or(anchor.rect.x, |next: i32| next.min(anchor.rect.x)));
                }
            }
            let right = after.unwrap_or(left + MAX_CONNECTIONS_PER_SIDE as i32 + 3);
            (
                left + 1,
                (right - left - 3).clamp(1, MAX_CONNECTIONS_PER_SIDE as i32) as usize,
            )
        };
        for rects in [
            vec![],
            vec![WorldRect::new(-4, 8, 7, 3)],
            // Horizontal cards with touching boundaries, narrow gaps and outer margins.
            vec![
                WorldRect::new(28, 0, 9, 3),
                WorldRect::new(-18, 0, 5, 3),
                WorldRect::new(-13, 0, 8, 3),
                WorldRect::new(-3, 0, 7, 3),
                WorldRect::new(11, 0, 3, 3),
            ],
            // Repeated edges and overlaps must not turn strict comparisons inclusive.
            vec![
                WorldRect::new(-8, 4, 15, 7),
                WorldRect::new(-20, -9, 12, 3),
                WorldRect::new(7, 8, 4, 5),
                WorldRect::new(-8, 19, 3, 3),
                WorldRect::new(-5, 0, 12, 9),
                WorldRect::new(7, -4, 9, 3),
                WorldRect::new(30, 7, 1, 3),
            ],
            // Vertically stacked cards can share x while having different widths.
            vec![
                WorldRect::new(-6, 2, 3, 3),
                WorldRect::new(-6, 9, 11, 5),
                WorldRect::new(-6, 18, 3, 7),
            ],
        ] {
            let anchors: Vec<_> = rects
                .into_iter()
                .enumerate()
                .map(|(index, rect)| Anchor {
                    reference: task_ref(uuid::Uuid::from_u128(index as u128 + 1)),
                    rect,
                    column: index,
                })
                .collect();
            let expected: Vec<_> = anchors
                .iter()
                .map(|anchor| {
                    [
                        scan(anchor.rect, &anchors, true),
                        scan(anchor.rect, &anchors, false),
                    ]
                })
                .collect();
            assert_eq!(
                PreparedRoutes::new(&[], &anchors).corridors,
                expected,
                "anchors: {anchors:?}"
            );
        }
    }

    fn crowded_portals(width: i32, scroll: i32) -> (State, RoutingGeometry, Buffer) {
        let source = task_ref(uuid::Uuid::from_u128(1));
        let target = task_ref(uuid::Uuid::from_u128(2));
        let columns = vec![
            WorldRect::new(2, 2, width, 4),
            WorldRect::new(width + 10, 2, width, 4),
        ];
        let area = Rect::new(0, 0, (width * 2 + 14) as u16, 12);
        let geometry = RoutingGeometry {
            anchors: vec![
                Anchor {
                    reference: source.clone(),
                    rect: WorldRect::new(6, 3, 10, 1),
                    column: 0,
                },
                Anchor {
                    reference: target.clone(),
                    rect: WorldRect::new(width + 16, 3, 10, 1),
                    column: 1,
                },
            ],
            column_viewports: columns
                .iter()
                .map(|column| RouteViewport {
                    area: Rect::new(column.x as u16, 2, width as u16, 4),
                    offset_x: 0,
                    offset_y: -scroll,
                })
                .collect(),
            columns,
            bounds: area.into(),
            viewport: RouteViewport {
                area,
                ..Default::default()
            },
            ..Default::default()
        };
        let options: Vec<_> = (0..8).map(|index| json!({"id":format!("option-{index}"),"target":target})).collect();
        let mut state = State {
            connections: vec![json!({"id":"shared-group","configuration":{"source":source,"options":options}})],
            ..Default::default()
        };
        let mut buffer = Buffer::empty(area);
        state.draw_arrows(&mut buffer, &geometry, false, 0);
        (state, geometry, buffer)
    }

    #[test]
    fn crowded_portals_remain_on_own_borders_and_keep_heads_when_resized_or_scrolled() {
        for width in [20, 24] {
            for scroll in [0, 1] {
                let (state, geometry, buffer) = crowded_portals(width, scroll);
                assert_eq!(state.portal_pairs.len(), 8);
                for pair in &state.portal_pairs {
                    assert_eq!(
                        pair.source_endpoint.border_x,
                        geometry.columns[0].right() - 1
                    );
                    assert_eq!(pair.target_endpoint.border_x, geometry.columns[1].x);
                    for endpoint in [&pair.source_endpoint, &pair.target_endpoint] {
                        let column = geometry.columns[endpoint.column];
                        assert!((column.y + 1..column.bottom() - 1).contains(&endpoint.row));
                        let x = endpoint.border_x as u16;
                        let y = (endpoint.row - scroll) as u16;
                        assert_eq!(buffer[(x, y)].symbol(), "⬮");
                        assert!(view::contains(endpoint.hit.unwrap(), x, y));
                        assert!(endpoint.hit.unwrap().width >= 3);
                    }
                }
                let target = &geometry.anchors[1];
                assert_eq!(
                    buffer[((target.rect.x - 1) as u16, (3 - scroll) as u16)].symbol(),
                    "▶"
                );
                // No connector or portal may leak into the inter-column gap.
                for x in geometry.columns[0].right()..geometry.columns[1].x {
                    for y in 0..buffer.area.height {
                        assert_eq!(buffer[(x as u16, y)].symbol(), " ");
                    }
                }
            }
        }
    }

    #[test]
    fn crowded_portal_pairs_are_individually_reachable_by_keyboard_and_mouse() {
        let (mut state, _, _) = crowded_portals(20, 0);
        let expected: std::collections::HashSet<_> = state
            .portal_pairs
            .iter()
            .map(|pair| pair.key.clone())
            .collect();
        let mut keyboard = std::collections::HashSet::new();
        for _ in 0..expected.len() {
            state.navigate_routes(true);
            let pair = state.focused_portal().unwrap();
            keyboard.insert(pair.key.clone());
            assert_eq!(pair.source, task_ref(uuid::Uuid::from_u128(1)));
            assert_eq!(pair.target, task_ref(uuid::Uuid::from_u128(2)));
            assert_eq!(state.portal_overlap_count(pair), expected.len());
        }
        assert_eq!(keyboard, expected);
        state.clear_selection();
        let mut mouse = std::collections::HashSet::new();
        for _ in 0..expected.len() {
            assert!(state.select_portal_at(21, 3));
            let pair = state.focused_portal().unwrap();
            let key = pair.key.clone();
            let destination = pair.target_endpoint.hit.unwrap();
            state.hover_routes(destination.x + 1, destination.y + 1);
            assert_eq!(state.focused_portal().unwrap().key, key);
            mouse.insert(key);
        }
        assert_eq!(mouse, expected);
        let transform = super::super::graphics::GraphTransform {
            viewport: Rect::new(2, 1, 100, 30),
            scale: 1.5,
            offset_x: 0.25,
            offset_y: 0.5,
        };
        let key = state.focused_portal().unwrap().key.clone();
        state.transform_arrow_hits(transform);
        let hit = state.focused_portal().unwrap().source_endpoint.hit.unwrap();
        state.hover_routes(hit.x + hit.width / 2, hit.y + hit.height / 2);
        assert_eq!(state.focused_portal().unwrap().key, key);
    }

    #[test]
    fn portal_inspection_rechecks_screen_hits_but_keeps_explicit_selection() {
        let (mut state, _, _) = crowded_portals(20, 0);
        let hit = state.portal_pairs[0].source_endpoint.hit.unwrap();
        state.hover_routes(hit.x, hit.y);
        assert!(state.focused_portal().is_some());
        state.transform_arrow_hits(super::super::graphics::GraphTransform {
            viewport: Rect::new(0, 0, 160, 60),
            scale: 2.0,
            offset_x: 0.0,
            offset_y: 0.0,
        });
        assert!(state.focused_portal().is_none());
        let moved = state.portal_pairs[0].source_endpoint.hit.unwrap();
        assert!(state.select_portal_at(moved.x, moved.y));
        let selected = state.focused_portal().unwrap().key.clone();
        state.clear_pointer_hover();
        assert!(state.hovered_portal_end().is_none());
        assert_eq!(state.focused_portal().unwrap().key, selected);
    }

    #[test]
    fn legacy_six_choice_drafts_survive_until_explicitly_repaired() {
        let source = task_ref(uuid::Uuid::from_u128(1));
        let saved = json!({"id":"legacy","revision":1,"configuration":{
            "source":source,"kind":"human","description":"Choose","max_traversals":1,"timeout_seconds":30,
            "options":(2..=7).map(|id| json!({
                "id":uuid::Uuid::from_u128(100 + id),"target":task_ref(uuid::Uuid::from_u128(id)),"label":format!("Task {id}")
            })).collect::<Vec<_>>()
        }});
        let mut state = State::default();
        state.connections.push(saved.clone());
        state.open(Some(&saved), source, None, &[], &Default::default());
        let (work, requests) = mpsc::channel();
        state.save(&work);
        assert!(requests.try_recv().is_err());
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 6);
        assert_eq!(state.connections[0], saved);
        state.action(Action::Remove(5), &work, &[], &Default::default());
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("connection save")
        };
        assert_eq!(
            request.body.unwrap()["configuration"]["options"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            state.connections[0], saved,
            "draft repair cannot rewrite saved history before server acceptance"
        );
    }

    #[test]
    fn full_incoming_destinations_are_skipped_and_rejected_without_losing_the_draft() {
        let choices = candidates();
        let full = choices[1].reference.clone();
        let mut state = State::default();
        for id in 10..15 {
            state
                .connections
                .push(json!({"id":format!("incoming-{id}"),"configuration":{
                    "source":task_ref(uuid::Uuid::from_u128(id)),
                    "options":[{"id":"choice","target":full,"label":"Full target"}]
                }}));
        }
        state.candidates = choices.clone();
        state.open(
            None,
            choices[0].reference.clone(),
            Some(full.clone()),
            &[],
            &Default::default(),
        );
        assert!(state.draft.as_ref().unwrap().options.is_empty());
        let (work, requests) = mpsc::channel();
        state.action(Action::Add, &work, &[], &Default::default());
        assert_eq!(
            state.draft.as_ref().unwrap().options[0].target,
            choices[2].reference
        );
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].description = Input::new("Choose");
        draft.options[0].target = full.clone();
        state.save(&work);
        assert!(requests.try_recv().is_err());
        assert_eq!(state.draft.as_ref().unwrap().options[0].target, full);
    }

    #[test]
    fn duplicate_targets_block_save_without_discarding_choices() {
        let mut state = State::default();
        let choices = candidates();
        let (work, requests) = mpsc::channel();
        let saved = json!({"id":"saved","revision":1,"configuration":{
            "source":choices[0].reference,"kind":"human","description":"Choose",
            "max_traversals":10,"timeout_seconds":60,
            "options":[
                {"id":uuid::Uuid::from_u128(101),"target":choices[1].reference,"label":"First"},
                {"id":uuid::Uuid::from_u128(102),"target":choices[1].reference,"label":"Different label"}
            ]
        }});
        state.candidates = choices.clone();
        state.open(
            Some(&saved),
            choices[0].reference.clone(),
            None,
            &[],
            &Default::default(),
        );
        state.save(&work);
        assert!(requests.try_recv().is_err());
        assert!(state.draft.as_ref().unwrap().configuration().is_err());
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 2);
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Destination(1))
            .unwrap();
        state.change(true, &[], &Default::default());
        assert_eq!(
            state.draft.as_ref().unwrap().options[1].target,
            choices[2].reference
        );
        state.save(&work);
        assert!(matches!(requests.try_recv().unwrap(), Work::Connection(_)));
    }

    #[test]
    fn add_and_reconnect_never_select_an_already_used_target() {
        let mut state = State::default();
        let choices = candidates();
        let (work, _) = mpsc::channel();
        state.candidates = choices.clone();
        state.open(
            None,
            choices[0].reference.clone(),
            Some(choices[1].reference.clone()),
            &[],
            &Default::default(),
        );
        state.draft.as_mut().unwrap().conditions[0].description = Input::new("Choose");
        state.action(Action::Add, &work, &[], &Default::default());
        assert_eq!(
            state.draft.as_ref().unwrap().options[1].target,
            choices[2].reference
        );
        state.action(Action::Add, &work, &[], &Default::default());
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 2);
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Destination(0))
            .unwrap();
        state.change(true, &[], &Default::default());
        assert_eq!(
            state.draft.as_ref().unwrap().options[0].target,
            choices[1].reference
        );
        let configuration = state.draft.as_ref().unwrap().configuration().unwrap();
        let saved = json!({"id":"saved","revision":1,"configuration":configuration});
        state.open(
            Some(&saved),
            choices[0].reference.clone(),
            Some(choices[1].reference.clone()),
            &[],
            &Default::default(),
        );
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 2);
    }

    #[test]
    fn clipped_authored_routes_keep_the_visible_middle_and_only_the_real_head() {
        let choices = candidates();
        let mut geometry = RoutingGeometry {
            anchors: [WorldRect::new(4, 3, 8, 5), WorldRect::new(54, 3, 8, 5)]
                .into_iter()
                .zip(&choices)
                .map(|(rect, choice)| Anchor {
                    reference: choice.reference.clone(),
                    rect,
                    column: 0,
                })
                .collect(),
            bounds: WorldRect::new(0, 0, 70, 12),
            ..Default::default()
        };
        let mut state = State::default();
        state.connections.push(json!({
            "id":"offscreen",
            "configuration":{"source":choices[0].reference,
                "options":[{"target":choices[1].reference}]}
        }));
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        geometry.viewport.area = Rect::new(0, 0, 70, 12);
        terminal
            .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
            .unwrap();
        let full = terminal.backend().buffer().clone();

        // Source visible, neither endpoint visible, and destination visible.
        for pan_x in [0, 25, 45] {
            geometry.viewport = RouteViewport {
                area: Rect::new(3, 2, 20, 10),
                offset_x: 3 - pan_x,
                offset_y: 2,
            };
            terminal
                .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for screen_y in 2..12 {
                for screen_x in 3..23 {
                    let world = ((i32::from(screen_x) - 3 + pan_x) as u16, screen_y - 2);
                    assert_eq!(buffer[(screen_x, screen_y)].symbol(), full[world].symbol());
                }
            }
            let expected_hits: Vec<_> = (12..54)
                .filter_map(|x| geometry.viewport.screen_point(x, 5))
                .collect();
            let hits: Vec<_> = state
                .arrow_hits
                .iter()
                .map(|(rect, id)| {
                    assert_eq!(id, "offscreen");
                    (rect.x, rect.y)
                })
                .collect();
            assert_eq!(hits, expected_hits);
            if pan_x == 25 {
                assert!((3..23).all(|x| buffer[(x, 7)].symbol() == "─"));
            }
            let heads: Vec<_> = (3..23)
                .filter(|&x| buffer[(x, 7)].symbol() == "▶")
                .collect();
            assert_eq!(heads, if pan_x == 45 { vec![11] } else { vec![] });
        }

        // Projection is the only zoom-dependent step, including fractional pan.
        // Neither endpoint is in this canonical slice; the clipped shaft remains selectable.
        geometry.viewport = RouteViewport {
            area: Rect::new(0, 0, 20, 12),
            offset_x: -25,
            offset_y: 0,
        };
        let mut source = Buffer::empty(geometry.viewport.area);
        for zoom in 0..view::DAG_ZOOM_LEVELS {
            source.reset();
            state.selected = (zoom % 2 == 0).then(|| "offscreen".to_owned());
            state.draw_arrows(&mut source, &geometry, true, 0);
            assert!((0..20).all(|x| source[(x, 5)].symbol() == "─"));
            let mut fresh = State {
                connections: state.connections.clone(),
                selected: state.selected.clone(),
                ..Default::default()
            };
            let mut uncached = Buffer::empty(geometry.viewport.area);
            fresh.draw_arrows(&mut uncached, &geometry, true, 0);
            assert_eq!(
                source, uncached,
                "cached pan slice/selection at zoom {zoom}"
            );
            let transform = super::super::graphics::GraphTransform {
                viewport: Rect::new(7, 4, 23, 17),
                scale: view::dag_scale(zoom),
                offset_x: -0.375,
                offset_y: 0.25,
            };
            state.transform_arrow_hits(transform);
            fresh.transform_arrow_hits(transform);
            assert_eq!(
                state.arrow_hits, fresh.arrow_hits,
                "ordered ownership at zoom {zoom}"
            );
            let left = 7;
            let right = (7.0 - 0.375 + 20.0 * transform.scale).ceil().min(30.0) as u16;
            let top = (4.0 + 0.25 + 5.0 * transform.scale).floor() as u16;
            let bottom = (4.0 + 0.25 + 6.0 * transform.scale).ceil().min(21.0) as u16;
            for y in transform.viewport.y..transform.viewport.bottom() {
                for x in transform.viewport.x..transform.viewport.right() {
                    let selected = state
                        .arrow_hits
                        .iter()
                        .any(|(rect, id)| id == "offscreen" && view::contains(*rect, x, y));
                    assert_eq!(selected, x >= left && x < right && y >= top && y < bottom);
                }
            }
        }
        state.selected = Some("offscreen".into());
        for (offset_y, expected) in [(-30, false), (0, true), (-30, false)] {
            geometry.viewport.offset_y = offset_y;
            source.reset();
            state.draw_arrows(&mut source, &geometry, true, 0);
            assert_eq!(state.animated_route_visible(), expected);
            assert_eq!(state.selected.as_deref(), Some("offscreen"));
        }
    }

    #[test]
    fn parking_preserves_routes_but_releases_expanded_generations() {
        let area = Rect::new(0, 0, 90, 24);
        for count in [MAX_PARKED_ROUTE_ANCHORS, MAX_PARKED_ROUTE_ANCHORS + 1] {
            let geometry = RoutingGeometry {
                anchors: (0..count)
                    .map(|index| Anchor {
                        reference: task_ref(uuid::Uuid::from_u128(index as u128 + 1)),
                        rect: WorldRect::new(4, 3 + index as i32 * 10, 8, 5),
                        column: 0,
                    })
                    .collect(),
                bounds: WorldRect::new(0, 0, 90, count as i32 * 10 + 20),
                viewport: RouteViewport {
                    area,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut state = State::default();
            state.connections.push(json!({
                "id": "saved",
                "configuration": {
                    "source": geometry.anchors[0].reference,
                    "options": [{"id": "choice", "target": geometry.anchors[1].reference}]
                }
            }));
            let mut reference = Buffer::empty(area);
            state.draw_arrows(&mut reference, &geometry, true, 0);
            let hits = state.arrow_hits.clone();
            state
                .world_routes
                .as_ref()
                .expect("active generation retained");
            for _ in 0..2 {
                state.release_expanded_routes();
                assert_eq!(
                    state.world_routes.is_some(),
                    count <= MAX_PARKED_ROUTE_ANCHORS,
                    "inactive projects retain only the original-sized route tier"
                );
                let mut after_parking = Buffer::empty(area);
                state.draw_arrows(&mut after_parking, &geometry, true, 0);
                assert_eq!(after_parking, reference);
                assert_eq!(state.arrow_hits, hits);
            }
        }
    }

    #[test]
    fn cached_routes_follow_same_count_geometry_topology_preview_and_configuration_changes() {
        let choices = candidates();
        let area = Rect::new(0, 0, 90, 24);
        let mut geometry = RoutingGeometry {
            anchors: choices
                .iter()
                .enumerate()
                .map(|(column, choice)| Anchor {
                    reference: choice.reference.clone(),
                    rect: WorldRect::new(4 + column as i32 * 30, 3, 8, 5),
                    column,
                })
                .collect(),
            columns: (0..3)
                .map(|column| WorldRect::new(column * 30, 0, 30, 24))
                .collect(),
            bounds: area.into(),
            viewport: RouteViewport {
                area,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut state = State::default();
        state.connections.push(json!({
            "id": "saved",
            "configuration": {"source": choices[0].reference,
                "options": [{"id": "choice", "target": choices[1].reference}]}
        }));
        let mut dag = true;
        for change in 0..14 {
            match change {
                0 => {}
                1 => {
                    state.connections[0]["configuration"]["options"][0]["target"] =
                        choices[2].reference.clone()
                }
                2 => geometry.anchors[2].rect.y += 6,
                3 => state.connections[0]["configuration"]["options"][0]["id"] = json!("revised"),
                4 => state.connections[0]["enabled"] = json!(false),
                5 => {
                    state.picking = true;
                    state.source = Some(choices[0].reference.clone());
                    state.hovered = Some(choices[1].reference.clone());
                }
                6 => state.hovered = Some(choices[2].reference.clone()),
                7 => state.connections[0]["enabled"] = json!(true),
                8 => state.connections[0]["id"] = json!("renamed"),
                9 => geometry.protected.push(WorldRect::new(63, 9, 1, 5)),
                10 => geometry.bounds.height -= 2,
                11 => dag = false,
                12 => geometry.columns[0].width -= 2,
                _ => {
                    // A same-size project replacement must not retain old hits.
                    for (index, anchor) in geometry.anchors.iter_mut().enumerate() {
                        anchor.reference = task_ref(uuid::Uuid::from_u128(100 + index as u128));
                    }
                }
            }
            let mut fresh = State {
                connections: state.connections.clone(),
                picking: state.picking,
                source: state.source.clone(),
                hovered: state.hovered.clone(),
                ..Default::default()
            };
            let mut cached_buffer = Buffer::empty(area);
            let mut fresh_buffer = Buffer::empty(area);
            state.draw_arrows(&mut cached_buffer, &geometry, dag, 0);
            fresh.draw_arrows(&mut fresh_buffer, &geometry, dag, 0);
            assert_eq!(cached_buffer, fresh_buffer, "render after change {change}");
            assert_eq!(
                state.arrow_hits, fresh.arrow_hits,
                "hit ownership after change {change}"
            );
            let portals = |state: &State| {
                state
                    .portal_pairs
                    .iter()
                    .map(|pair| {
                        (
                            pair.key.clone(),
                            pair.id.clone(),
                            pair.source_endpoint.column,
                            pair.source_endpoint.row,
                            pair.source_endpoint.hit,
                            pair.target_endpoint.column,
                            pair.target_endpoint.row,
                            pair.target_endpoint.hit,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                portals(&state),
                portals(&fresh),
                "portals after change {change}"
            );
        }
    }

    #[test]
    fn cached_portals_reproject_independent_column_scroll_and_focus() {
        let (mut state, mut geometry, _) = crowded_portals(24, 0);
        for (source_scroll, target_scroll, index) in [(1, -1, 1), (-1, 2, 5)] {
            geometry.column_viewports[0].offset_y = source_scroll;
            geometry.column_viewports[1].offset_y = target_scroll;
            state.selected = Some("shared-group".into());
            state.selected_portal = Some(state.portal_pairs[index].key.clone());
            let mut fresh = State {
                connections: state.connections.clone(),
                selected: state.selected.clone(),
                selected_portal: state.selected_portal.clone(),
                ..Default::default()
            };
            let mut actual = Buffer::empty(geometry.viewport.area);
            let mut expected = Buffer::empty(geometry.viewport.area);
            state.draw_arrows(&mut actual, &geometry, false, 0);
            fresh.draw_arrows(&mut expected, &geometry, false, 0);
            assert_eq!(actual, expected);
            assert_eq!(state.arrow_hits, fresh.arrow_hits);
            for (cached, cold) in state.portal_pairs.iter().zip(&fresh.portal_pairs) {
                assert_eq!(cached.key, cold.key);
                assert_eq!(cached.source_endpoint.hit, cold.source_endpoint.hit);
                assert_eq!(cached.target_endpoint.hit, cold.target_endpoint.hit);
            }
            for y in geometry.viewport.area.y..geometry.viewport.area.bottom() {
                for x in geometry.viewport.area.x..geometry.viewport.area.right() {
                    state.hover_routes(x, y);
                    fresh.hover_routes(x, y);
                    assert_eq!(state.hovered_route, fresh.hovered_route);
                    assert_eq!(state.hovered_portal, fresh.hovered_portal);
                }
            }
        }
    }

    #[test]
    fn graph_portals_show_the_remote_owner_without_a_middle_lane_hit() {
        let (mut state, mut geometry, _) = crowded_portals(40, 0);
        geometry.column_viewports.clear();
        geometry.columns.clear();
        state.connections[0]["configuration"]["options"].as_array_mut().unwrap().truncate(1);
        geometry.ordinary_graph = true;
        geometry.agent_lanes = vec![("Blue".into(), Color::Blue), ("Middle".into(), Color::Yellow), ("Green".into(), Color::Green)];
        geometry.graph_dividers = vec![25, 47];
        geometry.anchors[1].column = 2;
        for reverse in [false, true] {
            if reverse {
                let a = geometry.anchors[0].rect;
                geometry.anchors[0].rect = geometry.anchors[1].rect;
                geometry.anchors[1].rect = a;
                geometry.anchors[0].column = 2;
                geometry.anchors[1].column = 0;
                geometry.agent_lanes.swap(0, 2);
            }
            let mut buffer = Buffer::empty(geometry.viewport.area);
            state.draw_arrows(&mut buffer, &geometry, true, 0);
            let pair = state.portal_pairs.first().unwrap().clone();
            assert_eq!([pair.source_endpoint.border_x, pair.target_endpoint.border_x], if reverse { [47, 25] } else { [25, 47] });
            assert_eq!(buffer[(23, 3)].symbol(), "─");
            assert_eq!(buffer[(49, 3)].symbol(), "─");
            for (exit, end, color) in [(true, &pair.source_endpoint, Color::Green), (false, &pair.target_endpoint, Color::Blue)] {
                let (x, y) = (end.border_x as u16, end.row as u16);
                assert_eq!((buffer[(x, y)].symbol(), buffer[(x, y)].fg), ("⬮", color));
                state.hover_routes(x, y);
                assert_eq!(state.hovered_portal_end().map(|(_, source, _)| source), Some(exit));
            }
            assert_eq!(buffer[(35, 3)].symbol(), " ");
            state.hover_routes(35, 3);
            assert!(state.hovered_route.is_none());
        }
        // Reordering two owners next to each other replaces both portal hits
        // with a continuous route, in either orientation.
        geometry.anchors[0].column = 1;
        geometry.graph_dividers = vec![25];
        let mut buffer = Buffer::empty(geometry.viewport.area);
        state.draw_arrows(&mut buffer, &geometry, true, 0);
        assert!(state.portal_pairs.is_empty());
        assert_eq!(buffer[(35, 3)].symbol(), "─");
        assert_eq!(buffer[(16, 3)].symbol(), "◀");
        geometry.graph_rows = true;
        geometry.graph_dividers = vec![6];
        geometry.anchors[0].column = 0;
        geometry.anchors[1].column = 1;
        geometry.anchors[0].rect = WorldRect::new(12, 2, 12, 1);
        geometry.anchors[1].rect = WorldRect::new(12, 9, 12, 1);
        let mut buffer = Buffer::empty(geometry.viewport.area);
        state.draw_arrows(&mut buffer, &geometry, true, 0);
        assert!(state.portal_pairs.is_empty());
        assert!((0..geometry.viewport.area.width).any(|x| buffer[(x, 6)].symbol() == "│"));
    }

    #[test]
    fn same_lane_graph_prefers_clear_gutter_over_an_extra_crossing_row() {
        let source = WorldRect::new(10, 10, 20, 7);
        let target = WorldRect::new(80, 45, 20, 7);
        let geometry = RoutingGeometry {
            anchors: [
                source,
                target,
                WorldRect::new(10, 30, 30, 12),
                WorldRect::new(70, 10, 30, 14),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, rect)| Anchor {
                reference: json!(index),
                rect,
                column: 0,
            })
            .collect(),
            ordinary_graph: true,
            bounds: WorldRect::new(0, 0, 120, 70),
            ..Default::default()
        };
        let edges = [WorldEdge {
            source: json!(0),
            target: json!(1),
            id: "gutter".into(),
            key: "gutter".into(),
        }];
        let prepared = PreparedRoutes::new(&edges, &geometry.anchors);
        let plan = plan_routes(&edges, &geometry, true, &prepared)[0];
        let route = orthogonal_route(
            source,
            target,
            &geometry.anchors,
            geometry.bounds,
            &[],
            &plan,
        );
        assert_eq!(
            route.last(),
            Some(&(target.x - 1, target.y + target.height / 2, "▶"))
        );
        let directions: Vec<_> = route
            .windows(2)
            .map(|pair| (pair[1].0 - pair[0].0, pair[1].1 - pair[0].1))
            .collect();
        assert_eq!(
            directions
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .count(),
            2,
            "a clear gutter must not acquire a gratuitous horizontal crossing row"
        );
        assert!(route.iter().all(|&(x, y, _)| {
            geometry
                .anchors
                .iter()
                .all(|anchor| !anchor.rect.contains(x, y))
        }));
    }

    #[test]
    fn same_lane_graph_escapes_blocked_rails_without_crossing_important_controls() {
        let source = WorldRect::new(10, 10, 20, 7);
        let target = WorldRect::new(80, 45, 20, 7);
        let edges = [WorldEdge {
            source: json!("source"),
            target: json!("target"),
            id: "cross-agent".into(),
            key: "choice".into(),
        }];
        let geometry = RoutingGeometry {
            anchors: vec![
                Anchor {
                    reference: json!("source"),
                    rect: source,
                    column: 0,
                },
                Anchor {
                    reference: json!("target"),
                    rect: target,
                    column: 0,
                },
            ],
            protected: vec![
                WorldRect::new(40, 15, 25, 20), // checklist blocks departure rail
                WorldRect::new(67, 25, 45, 5),  // agent heading blocks entry rail
                WorldRect::new(10, 37, 30, 6),  // loop controls below departure
            ],
            ordinary_graph: true,
            bounds: WorldRect::new(0, 0, 165, 65),
            ..Default::default()
        };
        let prepared = PreparedRoutes::new(&edges, &geometry.anchors);
        let plans = plan_routes(&edges, &geometry, true, &prepared);
        let route = orthogonal_route(
            source,
            target,
            &geometry.anchors,
            geometry.bounds,
            &geometry.protected,
            &plans[0],
        );
        assert_eq!(
            route.last(),
            Some(&(target.x - 1, target.y + target.height / 2, "▶"))
        );
        assert!(route.iter().all(|&(x, y, _)| {
            geometry.protected.iter().all(|rect| !rect.contains(x, y))
                && geometry
                    .anchors
                    .iter()
                    .all(|anchor| !anchor.rect.contains(x, y))
        }));
        let directions: Vec<_> = route
            .windows(2)
            .map(|pair| {
                let direction = (pair[1].0 - pair[0].0, pair[1].1 - pair[0].1);
                assert_eq!(direction.0.abs() + direction.1.abs(), 1);
                direction
            })
            .collect();
        assert_eq!(
            directions
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .count(),
            2
        );
        let unique: std::collections::HashSet<_> = route.iter().map(|&(x, y, _)| (x, y)).collect();
        assert_eq!(unique.len(), route.len());
    }

    #[test]
    fn blocked_ports_move_along_the_same_rim_without_breaking_the_shaft() {
        let source = WorldRect::new(24, 10, 8, 5);
        let target = WorldRect::new(6, 3, 8, 5);
        let cards = [
            Anchor {
                reference: json!("source"),
                rect: source,
                column: 1,
            },
            Anchor {
                reference: json!("target"),
                rect: target,
                column: 0,
            },
        ];
        let blocked = [
            WorldRect::new(source.right(), 12, 1, 1),
            WorldRect::new(target.x - 1, 5, 1, 1),
        ];
        let cells = orthogonal_route(
            source,
            target,
            &cards,
            WorldRect::new(0, 0, 40, 20),
            &blocked,
            &Default::default(),
        );
        assert_eq!(cells.first().unwrap().0, source.right());
        let tip = cells.last().unwrap();
        assert_eq!((tip.0, tip.2), (target.x - 1, "▶"));
        assert_eq!(cells[cells.len() - 2], (tip.0 - 1, tip.1, "─"));
        assert!(
            cells
                .iter()
                .all(|&(x, y, _)| blocked.iter().all(|rect| !rect.contains(x, y)))
        );
        assert!(
            cells
                .windows(2)
                .all(|pair| pair[0].0.abs_diff(pair[1].0) + pair[0].1.abs_diff(pair[1].1) == 1)
        );
    }

    #[test]
    fn forward_saved_routes_descend_beside_expanded_or_collapsed_checklists() {
        for expanded in [false, true] {
            let source = WorldRect::new(60, 0, 33, 7);
            let target = WorldRect::new(60, if expanded { 10_020 } else { 20 }, 33, 5);
            let child_group = WorldRect::new(24, 11, 105, 10_000);
            let entry_rail = WorldRect::new(21, 8, 1, 20);
            let edge = WorldEdge {
                source: json!("source"),
                target: json!("target"),
                id: "route".into(),
                key: "option".into(),
            };
            let geometry = RoutingGeometry {
                anchors: vec![
                    Anchor {
                        reference: edge.source.clone(),
                        rect: source,
                        column: 0,
                    },
                    Anchor {
                        reference: edge.target.clone(),
                        rect: target,
                        column: 0,
                    },
                ],
                protected: if expanded {
                    vec![child_group, entry_rail]
                } else {
                    vec![]
                },
                ordinary_graph: true,
                bounds: WorldRect::new(0, -3, 153, target.bottom() + 10),
                ..Default::default()
            };
            let edges = [edge];
            let prepared = PreparedRoutes::new(&edges, &geometry.anchors);
            let plans = plan_routes(&edges, &geometry, true, &prepared);
            let route = orthogonal_route(
                source,
                target,
                &geometry.anchors,
                geometry.bounds,
                &geometry.protected,
                &plans[0],
            );
            assert_eq!(
                route.first().map(|cell| (cell.0, cell.1)),
                Some((source.right(), source.y + source.height / 2))
            );
            assert_eq!(
                route.last(),
                Some(&(target.right(), target.y + target.height / 2, "◀"))
            );
            assert!(route.windows(2).all(|pair| {
                pair[0].0.abs_diff(pair[1].0) + pair[0].1.abs_diff(pair[1].1) == 1
                    && pair[0].1 <= pair[1].1
            }));
            assert!(route.iter().all(|&(x, y, _)| {
                x >= source.right() && geometry.protected.iter().all(|rect| !rect.contains(x, y))
            }));
            if expanded {
                assert!(
                    route
                        .iter()
                        .filter(|&&(_, y, _)| { y >= child_group.y && y < child_group.bottom() })
                        .all(|&(x, _, _)| x > child_group.right())
                );
            }
        }
    }

    #[test]
    fn ordinary_return_and_self_links_stay_outside_the_vertical_stack() {
        let source = WorldRect::new(20, 40, 39, 7);
        for self_link in [false, true] {
            let target = if self_link {
                source
            } else {
                WorldRect::new(20, 0, 39, 7)
            };
            let edge = WorldEdge {
                source: json!("source"),
                target: json!(if self_link { "source" } else { "target" }),
                id: "return".into(),
                key: "option".into(),
            };
            let mut anchors = vec![Anchor {
                reference: edge.source.clone(),
                rect: source,
                column: 0,
            }];
            if !self_link {
                anchors.push(Anchor {
                    reference: edge.target.clone(),
                    rect: target,
                    column: 0,
                });
            }
            let geometry = RoutingGeometry {
                anchors,
                ordinary_graph: true,
                bounds: WorldRect::new(0, -3, 80, 60),
                ..Default::default()
            };
            let edges = [edge];
            let prepared = PreparedRoutes::new(&edges, &geometry.anchors);
            let plans = plan_routes(&edges, &geometry, true, &prepared);
            let route = orthogonal_route(
                source,
                target,
                &geometry.anchors,
                geometry.bounds,
                &[],
                &plans[0],
            );
            let start = route.first().expect("visible departure");
            let tip = route.last().expect("visible target");
            assert_eq!(
                (start.0, tip.0, tip.2),
                (source.right(), target.right(), "◀")
            );
            assert!(start.1 > tip.1, "return direction must remain upward");
            assert!(route.iter().all(|&(x, _, _)| x >= source.right()));
            assert!(route.windows(2).all(|pair| {
                pair[0].0.abs_diff(pair[1].0) + pair[0].1.abs_diff(pair[1].1) == 1
                    && pair[0].1 >= pair[1].1
            }));
        }
    }

    #[test]
    fn backward_portals_keep_right_source_and_left_destination() {
        let source = WorldRect::new(35, 6, 20, 3);
        let target = WorldRect::new(5, 3, 20, 3);
        let cells = portal_segments(
            source,
            target,
            WorldRect::new(30, 0, 30, 20),
            WorldRect::new(0, 0, 30, 20),
            7,
            4,
            &RoutePlan::default(),
        );
        assert!(cells.contains(&(source.right(), 7, "─")));
        assert_eq!(cells.last(), Some(&(target.x - 1, 4, "▶")));
        assert!(
            cells
                .iter()
                .all(|&(x, y, _)| !source.contains(x, y) && !target.contains(x, y))
        );
    }

    #[test]
    fn picking_hover_and_cancel_never_save_and_reconnect_keeps_the_whole_group() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.hovered = Some(choices[1].reference.clone());
        state.toggle(choices.clone());
        assert!(requests.try_recv().is_err());
        assert!(state.connections.is_empty());
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        state.draft.as_mut().unwrap().conditions[0].description = Input::new("Which destination?");
        let config = state.draft.as_ref().unwrap().configuration().unwrap();
        state
            .connections
            .push(json!({"id":"saved","revision":4,"configuration":config,"traversals":2}));
        state.cancel(&work);
        assert!(requests.try_recv().is_err());
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[2].reference.clone(), &[], &Default::default());
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("connection request");
        };
        let body = request.body.unwrap();
        assert_eq!(request.method, Method::PUT);
        assert_eq!(request.path, "/api/connections/saved");
        assert_eq!(body["expected_revision"], 4);
        assert_eq!(body["configuration"]["options"][0], config["options"][0]);
        assert_eq!(
            body["configuration"]["options"][1]["target"],
            choices[2].reference
        );
        assert_ne!(
            body["configuration"]["options"][0]["id"],
            body["configuration"]["options"][1]["id"]
        );
        assert_eq!(state.connections[0]["traversals"], 2);
    }

    #[test]
    fn connection_validation_is_reported_only_for_the_submitted_draft() {
        let mut state = State::default();
        let choices = candidates();
        let hierarchy = HerdrHierarchy::default();
        let (work, requests) = mpsc::channel();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &hierarchy);
        state.pick(choices[1].reference.clone(), &[], &hierarchy);
        let message = "Enter a message for the person choosing the next destination.";
        let mut terminal = Terminal::new(TestBackend::new(130, 44)).unwrap();
        let mut screen = |state: &mut State| {
            terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, &mut Scene::default())).unwrap();
            terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>()
        };

        let initial = screen(&mut state);
        assert!(!initial.contains(message) && !initial.contains("NUL-free"));
        state.draft.as_mut().unwrap().focus_action(&Action::Save);
        state.key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &work, &mut Clipboard::Memory(String::new()), &[], &hierarchy,
        );
        let submitted = screen(&mut state);
        assert!(submitted.contains(message) && !submitted.contains("NUL-free"));
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.field(draft.focus), Some(EditorField::Description(0)));
        assert!(requests.try_recv().is_err());
        state.paste("Choose the next step.");
        assert!(!screen(&mut state).contains(message));
        state.uncertain = true;
        state.message = "WRITE OUTCOME UNKNOWN".into();
        assert!(screen(&mut state).contains("WRITE OUTCOME UNKNOWN"));
        assert!(!state.tab_order.contains(&Action::Save));
    }

    #[test]
    fn replay_condition_buttons_fill_the_viewport_and_scroll_with_their_hits() {
        let mut choices = candidates();
        choices[0].native_observation = true;
        let mut state = State::default();
        let hierarchy = HerdrHierarchy::default();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &hierarchy);
        state.pick(choices[1].reference.clone(), &[], &hierarchy);
        let mut terminal = Terminal::new(TestBackend::new(152, 38)).unwrap();
        let mut scene = Scene::default();
        let mut draw = |state: &mut State, scene: &mut Scene| {
            state.scene.reset(true);
            scene.reset(true);
            terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, scene)).unwrap();
            let transform = scene.graph_transform().unwrap();
            let mut first = None;
            for index in 0..4 {
                let rect = state.editor_hits.iter().find(|hit| {
                    state.editor_action(&hit.target) == Some(Action::Kind(index))
                }).unwrap().rect;
                let button = scene.buttons.iter().find(|button| transform.rect(button.rect) == rect).unwrap();
                assert_eq!(button.background != Color::Reset, index == 0);
                if index == 0 {
                    assert_eq!(rect.x, transform.viewport.x);
                    first = Some(button.rect);
                } else if index == 3 {
                    assert_eq!(rect.right(), transform.viewport.right());
                }
            }
            first.unwrap()
        };

        let first = draw(&mut state, &mut scene);
        assert!(scene.graph_transform().unwrap().viewport.width > 92);
        let draft = state.draft.as_mut().unwrap();
        draft.scroll = usize::from(first.y + 1);
        draft.follow_focus = false;
        let scrolled = draw(&mut state, &mut scene);
        assert_eq!(scene.graph_transform().unwrap().rect(scrolled).height, first.height - 1);
    }

    #[test]
    fn compact_condition_grid_navigates_columns_without_toggling() {
        let choices = candidates();
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let hierarchy = HerdrHierarchy::default();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &hierarchy);
        state.pick(choices[1].reference.clone(), &[], &hierarchy);
        let draft = state.draft.as_mut().unwrap();
        draft.focus_action(&Action::Kind(0));
        let enabled = draft.enabled;
        let mut terminal = Terminal::new(TestBackend::new(64, 48)).unwrap();
        terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, &mut Scene::default())).unwrap();
        assert!(!state.focus_stops.iter().any(|(_, action)| matches!(action, Action::Combine(_))));
        let mut clipboard = Clipboard::Memory(String::new());
        for (key, kind) in [(KeyCode::Down, 2), (KeyCode::Right, 3), (KeyCode::Up, 1)] {
            state.key(KeyEvent::new(key, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
            assert_eq!(state.draft.as_ref().unwrap().focused_action(), Action::Kind(kind));
            assert_eq!(state.draft.as_ref().unwrap().enabled, enabled);
        }
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
        assert_ne!(state.draft.as_ref().unwrap().enabled[1], enabled[1]);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn destination_selector_unifies_arrow_hits_but_not_its_remove_button() {
        let choices = candidates();
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let hierarchy = HerdrHierarchy::default();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &hierarchy);
        state.pick(choices[1].reference.clone(), &[], &hierarchy);
        let draft = state.draft.as_mut().unwrap();
        let field = draft.field_iter().position(|f| f == EditorField::Destination(0)).unwrap();
        draft.focus_action(&Action::Field(field));
        let mut terminal = Terminal::new(TestBackend::new(64, 32)).unwrap();
        terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, &mut Scene::default())).unwrap();
        let bounds = state.editor_hits.iter().filter_map(|hit| match hit.target {
            view::Target::Field(Field::Connection(i)) | view::Target::Arrow(Field::Connection(i), _) if i == field => Some(hit.rect),
            _ => None,
        }).reduce(Rect::union).unwrap();
        assert!(state.focus_stops.contains(&(bounds, Action::Field(field))));
        assert!(!state.tab_order.iter().any(|action| matches!(action, Action::Arrow(_, _))));
        let mut clipboard = Clipboard::Memory(String::new());
        state.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
        assert_eq!(state.draft.as_ref().unwrap().focused_action(), Action::Remove(0));
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 1);
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.options.is_empty());
        assert_eq!(draft.focused_action(), Action::Add);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn locked_receipt_keeps_close_cancel_and_reconcile_distinct() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let hierarchy = HerdrHierarchy::default();
        state.decisions.push(json!({"id":"receipt","revision":1,"status":"failed"}));
        state.action(Action::Retry("receipt".into()), &work, &[], &hierarchy);
        state.uncertain = true;
        state.receipt_focus = Some(Action::Cancel);
        let mut terminal = Terminal::new(TestBackend::new(80, 28)).unwrap();
        terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, &mut Scene::default())).unwrap();
        assert!(!state.close_focused());
        assert!(state.tab_order.contains(&Action::Close));
        assert!(!state.tab_order.contains(&Action::Field(0)));
        assert!(!state.tab_order.contains(&Action::Save));
        let mut clipboard = Clipboard::Memory(String::new());
        state.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
        assert_eq!(state.receipt_focus, Some(Action::Acknowledge));
        assert!(state.uncertain);
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
        assert!(!state.uncertain);
        assert!(state.receipt.is_some());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn clicked_combination_owns_enter_without_committing_arrow_navigation() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        let hierarchy = HerdrHierarchy::default();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &hierarchy);
        state.pick(choices[1].reference.clone(), &[], &hierarchy);
        state.action(Action::Kind(3), &work, &[], &hierarchy);
        state.draft.as_mut().unwrap().header_close = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 45)).unwrap();
        terminal.draw(|frame| state.draw(frame, &[], &hierarchy, 0, &mut Scene::default())).unwrap();
        let rect = state.editor_hits.iter().find(|hit| {
            state.editor_action(&hit.target) == Some(Action::Combine(false))
        }).unwrap().rect;
        state.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), modifiers: KeyModifiers::NONE,
            column: rect.x + 1, row: rect.y + 1,
        }, &work, &[], &hierarchy);
        let mut clipboard = Clipboard::Memory(String::new());
        for (code, conjunction) in [(KeyCode::Enter, false), (KeyCode::Left, false), (KeyCode::Enter, true)] {
            state.key(KeyEvent::new(code, KeyModifiers::NONE), &work, &mut clipboard, &[], &hierarchy);
            assert_eq!(state.draft.as_ref().unwrap().conjunction, conjunction);
        }
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn header_close_cancels_a_scrolled_connection_draft_without_writing() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].description = Input::new("Unsaved routing draft");
        draft.scroll = 18;
        draft.follow_focus = false;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let close = view::editor_close(buffer.area);
        state.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: close.x + close.width / 2,
                row: close.y,
                modifiers: KeyModifiers::NONE,
            },
            &work,
            &[],
            &Default::default(),
        );
        assert!(!state.modal(), "closing must discard the open draft");
        assert!(
            requests.try_recv().is_err(),
            "closing must not save or execute"
        );
    }

    #[test]
    fn destination_criterion_retract_after_resize_keeps_the_draft_visible() {
        let mut state = State::default();
        let (work, _requests) = mpsc::channel();
        let choices = candidates();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.enabled = [true; 4];
        draft.conditions[0].description = Input::new("Review this route");
        *draft.option_input_mut(1, 0, true) = Input::new("true");
        *draft.option_input_mut(2, 0, false) = Input::new("CRITERION_AFTER_RESIZE");
        *draft.option_input_mut(3, 0, false) = Input::new("Other destination criterion");
        let focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Condition(2, 0))
            .unwrap();
        draft.focus = focus;
        let mut wide = Terminal::new(TestBackend::new(160, 50)).unwrap();
        wide.draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default()))
            .unwrap();
        state.action(Action::Expand(focus), &work, &[], &Default::default());
        wide.draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default()))
            .unwrap();

        state.resize();
        let mut compact = Terminal::new(TestBackend::new(40, 16)).unwrap();
        compact
            .draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default()))
            .unwrap();
        state.action(Action::Expand(focus), &work, &[], &Default::default());
        compact
            .draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default()))
            .unwrap();
        let screen: String = compact
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(screen.contains("CRITERION_AFTER_RESIZE"), "{screen}");
    }

    #[test]
    fn shifted_connection_selectors_adjust_without_capturing_authored_text_selection() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.enabled[0] = true;
        draft.conditions[0].generated_message = false;
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::HumanMode)
            .unwrap();
        let mut clipboard = Clipboard::Memory(String::new());
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        assert!(!state.draft.as_ref().unwrap().conditions[0].generated_message);
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        assert!(state.draft.as_ref().unwrap().conditions[0].generated_message);
        state.key(
            KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        assert!(!state.draft.as_ref().unwrap().conditions[0].generated_message);
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Description(0))
            .unwrap();
        draft.conditions[0].description = Input::new("Keep");
        state.key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        assert_eq!(
            state.draft.as_ref().unwrap().conditions[0]
                .description
                .selected_text()
                .as_deref(),
            Some("p")
        );
        assert!(
            requests.try_recv().is_err(),
            "selector adjustment never executes or saves"
        );
    }

    #[test]
    fn repeated_arrows_leave_long_connection_fields_for_cancel_without_pointer_or_tab() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        let mut clipboard = Clipboard::Memory(String::new());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for _ in 0..100 {
            terminal.draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default())).unwrap();
            state.key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &work,
                &mut clipboard,
                &[],
                &Default::default(),
            );
        }
        terminal.draw(|frame| state.draw(frame, &[], &Default::default(), 0, &mut Scene::default())).unwrap();
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        state.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &work,
            &mut clipboard,
            &[],
            &Default::default(),
        );
        assert!(!state.modal());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn arrow_selection_cannot_escape_the_selected_board_source() {
        let source = task_ref(uuid::Uuid::from_u128(1));
        let mut state = State {
            connections: vec![
                json!({"id":"other-task","configuration":{"source":task_ref(uuid::Uuid::from_u128(2))}}),
                json!({"id":"task-source","configuration":{"source":source}}),
            ],
            ..Default::default()
        };
        state.cycle_arrow(None);
        assert!(state.selected_record().is_none());
        state.cycle_arrow(Some(&source));
        assert_eq!(
            state.selected_record().unwrap()["configuration"]["source"],
            source
        );
    }

    #[test]
    fn written_human_connection_accepts_a_discovered_model_without_using_it() {
        let mut state = State::default();
        let choices = candidates();
        let models = vec![Model {
            selector: "provider/model".into(),
            name: "Model".into(),
        }];
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &models, &Default::default());
        state.pick(choices[1].reference.clone(), &models, &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].description = Input::new("Choose the next step.");
        let configuration: herdr_trackr::routing::Configuration =
            serde_json::from_value(draft.configuration().unwrap()).unwrap();
        configuration.validate().unwrap();
    }

    #[test]
    fn switching_conditions_preserves_authored_instructions_and_shared_destinations() {
        let mut state = State::default();
        state.inherit_project(Some(&Project {
            id: uuid::Uuid::from_u128(1),
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: herdr_trackr::types::WorkspaceBindingStatus::Ready,
                workspace_id: Some("workspace".into()),
                cwd: Some("/tmp/connection-test".into()),
                ..Default::default()
            },
        }));
        let choices = candidates();
        let models = vec![
            Model {
                selector: "provider/human".into(),
                name: "Human report".into(),
            },
            Model {
                selector: "provider/judge".into(),
                name: "Judge".into(),
            },
        ];
        let (work, requests) = mpsc::channel();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &models, &Default::default());
        state.pick(choices[1].reference.clone(), &models, &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].description = Input::new("Human report instructions");
        draft.conditions[0].generated_message = true;
        state.action(Action::Kind(3), &work, &models, &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Description(3))
            .unwrap();
        *draft.input().unwrap() = Input::new("Judge evidence, not the human message");
        draft.conditions[3].model = Some("provider/judge".into());
        *draft.option_input_mut(draft.kind, 0, false) = Input::new("Evidence is accepted");
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::NormalLabel)
            .unwrap();
        *draft.input().unwrap() = Input::new("Keep working");
        draft.options[0].label = Input::new("Shared destination label");
        state.action(Action::Kind(0), &work, &models, &Default::default());
        state.action(Action::Add, &work, &models, &Default::default());
        state.save(&work);
        assert!(
            requests.try_recv().is_err(),
            "a newly added destination needs its own judge condition"
        );
        *state.draft.as_mut().unwrap().option_input_mut(3, 1, false) =
            Input::new("Evidence needs repair");
        state.action(Action::Kind(0), &work, &models, &Default::default());
        state.draft.as_mut().unwrap().conditions[4].description = Input::new("inactive\0note");
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("composed save")
        };
        let config = &request.body.unwrap()["configuration"];
        assert_eq!(config["kind"], "composite");
        assert_eq!(config["composition"]["operator"], "and");
        let conditions = &config["composition"]["conditions"];
        assert_eq!(conditions[0]["description"], "Human report instructions");
        assert_eq!(conditions[0]["model"], "provider/human");
        assert_eq!(conditions[0]["human_message_mode"], "generated");
        assert_eq!(
            conditions[1]["description"],
            "Judge evidence, not the human message"
        );
        assert_eq!(conditions[1]["model"], "provider/judge");
        assert_eq!(
            conditions[1]["criteria"][config["options"][1]["id"].as_str().unwrap()],
            "Evidence needs repair"
        );
        assert_eq!(config["normal_label"], "Keep working");
        assert_eq!(config["options"][0]["label"], "Shared destination label");
        assert_eq!(config["options"][1]["target"], choices[2].reference);
        assert!(config["options"][0].get("condition").is_none());
    }

    #[test]
    fn switching_code_conditions_restores_linked_file_and_scalar_contract() {
        let mut state = State::default();
        let choices = candidates();
        let (work, requests) = mpsc::channel();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        state.action(Action::Kind(0), &work, &[], &Default::default());
        state.action(Action::Kind(1), &work, &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].file = Input::new("/authored/route.js");
        draft.conditions[draft.kind].language = "javascript".into();
        draft.conditions[draft.kind].description = Input::new("Authored file context");
        *draft.option_input_mut(draft.kind, 0, true) = Input::new("true");
        draft.conditions[draft.kind].normal_returns = vec![json!(false)];
        state.action(Action::Kind(2), &work, &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.conditions[draft.kind].language = "python".into();
        draft.conditions[draft.kind].file = Input::new("/generated/route.py");
        draft.conditions[draft.kind].description = Input::new("Generate a different program");
        state.action(Action::Kind(2), &work, &[], &Default::default());
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("linked save")
        };
        let config = &request.body.unwrap()["configuration"];
        assert_eq!(config["description"], "Authored file context");
        assert_eq!(config["code"]["file"]["path"], "/authored/route.js");
        assert_eq!(config["code"]["language"], "javascript");
        assert_eq!(config["code"]["returns"], json!([true, false]));
    }

    #[test]
    fn editing_destination_preserves_authored_yes_no_labels() {
        let choices = candidates();
        let saved = json!({"id":"authored","revision":1,"configuration":{
            "source":choices[0].reference,"kind":"human","description":"Approve the deployment?",
            "normal_label":"Yes","max_traversals":10,"timeout_seconds":60,
            "options":[{"id":uuid::Uuid::from_u128(101),"target":choices[1].reference,"label":"No"}]
        }});
        let mut state = State::default();
        state.candidates = choices.clone();
        state.open(
            Some(&saved),
            choices[0].reference.clone(),
            None,
            &[],
            &Default::default(),
        );
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Destination(0))
            .unwrap();
        state.change(true, &[], &Default::default());
        let (work, requests) = mpsc::channel();
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("Expected edited connection");
        };
        let configuration = &request.body.unwrap()["configuration"];
        assert_eq!(configuration["normal_label"], "Yes");
        assert_eq!(configuration["options"][0]["label"], "No");
        assert_eq!(configuration["options"][0]["target"], choices[2].reference);
    }

    #[test]
    fn retargeting_linked_code_keeps_explicit_normal_outcomes_and_message() {
        let choices = candidates();
        let saved = json!({"id":"linked","revision":1,"configuration":{
            "source":choices[0].reference,"kind":"linked_code","description":"Retained routing context",
            "max_traversals":10,"timeout_seconds":60,
            "options":[{"id":uuid::Uuid::from_u128(101),"target":choices[1].reference,"label":"Approved"}],
            "code":{"language":"python","entrypoint":"choose","file":{"path":"/tmp/route.py","sha256":""},
                "returns":[true,false],"mappings":[{"value":true,"choice":uuid::Uuid::from_u128(101)},{"value":false,"choice":"normal"}]}
        }});
        let mut state = State::default();
        state.candidates = choices.clone();
        state.open(
            Some(&saved),
            choices[0].reference.clone(),
            None,
            &[],
            &Default::default(),
        );
        let draft = state.draft.as_mut().unwrap();
        draft.focus = draft
            .editor_fields()
            .iter()
            .position(|field| *field == EditorField::Destination(0))
            .unwrap();
        state.change(true, &[], &Default::default());
        let (work, requests) = mpsc::channel();
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("Expected save");
        };
        let body = request.body.unwrap();
        let configuration = &body["configuration"];
        assert_eq!(configuration["options"][0]["target"], choices[2].reference);
        assert_eq!(configuration["description"], "Retained routing context");
        let false_route = configuration["code"]["mappings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|mapping| mapping["value"] == false)
            .expect("false must remain a declared outcome, not an evaluator error");
        assert_eq!(false_route["choice"], "normal");
    }

    #[test]
    fn generate_and_save_waits_for_owned_source_and_preserves_cancellation() {
        let hierarchy: HerdrHierarchy = serde_json::from_value(json!({
            "workspaces":[{"id":"workspace","name":"Workspace","endpoint":"http://127.0.0.1:7777","server_incarnation":"test-incarnation"}],
            "tabs":[{"id":"tab","workspace_id":"workspace","name":"Tab"}],
            "panes":[],
            "agents":[{"id":"agent","workspace_id":"workspace","tab_id":"tab","pane_id":"pane","name":"Agent"}],
        })).unwrap();
        let models = vec![Model {
            selector: "provider/model".into(),
            name: "Model".into(),
        }];
        let project = Project {
            id: uuid::Uuid::from_u128(1),
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: herdr_trackr::types::WorkspaceBindingStatus::Ready,
                workspace_id: Some("workspace".into()),
                cwd: Some("/tmp/connection-test".into()),
                ..Default::default()
            },
        };
        for cancelled in [false, true] {
            let mut state = State::default();
            state.inherit_project(Some(&project));
            let (work, requests) = mpsc::channel();
            let choices = candidates();
            state.toggle(choices.clone());
            state.pick(choices[0].reference.clone(), &models, &hierarchy);
            state.pick(choices[1].reference.clone(), &models, &hierarchy);
            let draft = state.draft.as_mut().unwrap();
            draft.kind = 2;
            draft.enabled = [false, false, true, false];
            draft.conditions[draft.kind].directory = Input::new("/tmp/connection-test");
            *draft.option_input_mut(draft.kind, 0, false) =
                Input::new("The source result is approved.");
            state.save(&work);
            let Work::Connection(request) = requests.try_recv().unwrap() else {
                panic!("generation request")
            };
            assert_eq!(request.path, "/api/connection-generations");
            let config = request.body.unwrap()["configuration"].clone();
            state.receive(Response {
                purpose: request.purpose,
                result: Ok(json!({
                    "id":"owned","status":"running","configuration":config,
                })),
            });
            if cancelled {
                state.cancel(&work);
                let Work::Connection(cancel) = requests.try_recv().unwrap() else {
                    panic!("cancel request")
                };
                assert_eq!(cancel.path, "/api/connection-generations/owned/cancel");
            }
            state.receive(Response { purpose:Purpose::Poll("other-job".into()), result:Ok(json!({
                "id":"other-job","status":"succeeded","configuration":config,"code":"print(1)","code_sha256":"other",
            })) });
            state.advance_save(&work);
            assert!(
                requests.try_recv().is_err(),
                "another generation cannot authorize a save"
            );
            state.receive(Response { purpose:Purpose::Poll("owned".into()), result:Ok(json!({
                "id":"owned","status":"succeeded","configuration":config,"code":"print(1)","code_sha256":"digest",
            })) });
            state.advance_save(&work);
            if cancelled {
                assert!(
                    requests.try_recv().is_err(),
                    "cancelled flow cannot save a raced completion"
                );
            } else {
                let Work::Connection(saved) = requests.try_recv().unwrap() else {
                    panic!("approved save")
                };
                let body = saved.body.unwrap();
                assert_eq!(saved.path, "/api/connections");
                assert_eq!(body["approve_code"], true);
                assert_eq!(body["generation_id"], "owned");
                assert_eq!(body["configuration"], config);
            }
        }
    }

    #[test]
    fn saved_route_approaches_sideways_tip_through_an_unbroken_shaft() {
        let choices = candidates();
        let anchors: Vec<_> = [WorldRect::new(9, 26, 20, 5), WorldRect::new(9, 36, 20, 5)]
            .into_iter()
            .zip(&choices)
            .map(|(rect, choice)| Anchor {
                reference: choice.reference.clone(),
                rect,
                column: 0,
            })
            .collect();
        let route = orthogonal_route(
            anchors[0].rect,
            anchors[1].rect,
            &anchors,
            WorldRect::new(1, 6, 36, 46),
            // Block the preferred midpoint as well as the sequential tip,
            // forcing the obstacle search that formerly doubled back.
            &[WorldRect::new(19, 33, 1, 1), WorldRect::new(19, 35, 1, 1)],
            &Default::default(),
        );
        assert_eq!(route.last(), Some(&(8, 38, "▶")));
        assert_eq!(route[route.len() - 2], (7, 38, "─"));
        let positions: std::collections::HashSet<_> =
            route.iter().map(|&(x, y, _)| (x, y)).collect();
        assert_eq!(
            positions.len(),
            route.len(),
            "a tip must not erase its incoming bend"
        );
        assert!(
            route
                .windows(2)
                .all(|pair| { pair[0].0.abs_diff(pair[1].0) + pair[0].1.abs_diff(pair[1].1) == 1 })
        );
    }

    #[test]
    fn return_branches_have_separate_horizontal_crossovers_and_preserve_fifo() {
        for count in [2usize, 3, 5] {
            let anchors: Vec<_> = (0..10)
                .map(|index| Anchor {
                    reference: task_ref(uuid::Uuid::from_u128(index as u128 + 1)),
                    rect: WorldRect::new(
                        8 + (index / 5) as i32 * 32,
                        (index % 5) as i32 * 14,
                        8,
                        7,
                    ),
                    column: index / 5,
                })
                .collect();
            let source = anchors[9].rect;
            let previous = anchors[8].rect;
            let fifo_x = source.x + source.width / 2;
            let mut geometry = RoutingGeometry {
                anchors,
                bounds: WorldRect::new(0, 0, 70, 84),
                protected: vec![WorldRect::new(fifo_x, source.y - 1, 1, 1)],
                viewport: RouteViewport {
                    area: Rect::new(0, 0, 70, 84),
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut state = State::default();
            state.connections.push(json!({
                "id":"returns","configuration":{
                    "source":geometry.anchors[9].reference,
                    "options":([8usize,7,6,5,1].into_iter().take(count).map(|index| json!({
                        "id":format!("choice-{index}"),"target":geometry.anchors[index].reference
                    })).collect::<Vec<_>>())
                }
            }));
            let paint = |frame: &mut Frame, state: &mut State, geometry: &RoutingGeometry| {
                for y in previous.bottom()..source.y {
                    if let Some(point) = geometry.viewport.screen_point(fifo_x, y) {
                        frame.buffer_mut()[point]
                            .set_symbol(if y + 1 == source.y { "▼" } else { "│" })
                            .set_fg(view::CYAN);
                    }
                }
                state.draw_arrows(frame.buffer_mut(), geometry, true, 0);
            };
            let mut terminal = Terminal::new(TestBackend::new(70, 84)).unwrap();
            terminal
                .draw(|frame| paint(frame, &mut state, &geometry))
                .unwrap();
            let full = terminal.backend().buffer().clone();
            let crossings: Vec<_> = (previous.bottom()..source.y)
                .filter(|&y| {
                    (source.x..source.right())
                        .all(|x| matches!(full[(x as u16, y as u16)].symbol(), "─" | "┼"))
                })
                .collect();
            assert_eq!(
                crossings.len(),
                count,
                "each returning branch needs a separate full-width horizontal crossover"
            );
            let mut branch_rows: Vec<_> = [8usize, 7, 6, 5, 1]
                .into_iter()
                .take(count)
                .map(|index| {
                    let target = geometry.anchors[index].rect;
                    let target_y = target.y + target.height / 2;
                    let incoming_x = (0..target.x - 1)
                        .rev()
                        .find(|&x| full[(x as u16, target_y as u16)].symbol() == "╭")
                        .expect("target shaft keeps its own rounded incoming bend");
                    let crossing_y = (previous.bottom()..source.y)
                        .find(|&y| full[(incoming_x as u16, y as u16)].symbol() == "╰")
                        .expect("incoming lane has its own horizontal crossover");
                    (
                        (source.y + source.height / 2).abs_diff(target_y),
                        crossing_y,
                    )
                })
                .collect();
            branch_rows.sort_unstable();
            assert!(
                branch_rows
                    .windows(2)
                    .all(|pair| pair[0].0 == pair[1].0 || pair[0].1 < pair[1].1),
                "shorter spans cross above longer spans"
            );
            for y in crossings {
                assert_eq!(full[(fifo_x as u16, y as u16)].symbol(), "┼");
                assert_eq!(full[(fifo_x as u16, y as u16)].fg, view::CYAN);
            }
            assert_eq!(full[(fifo_x as u16, (source.y - 1) as u16)].symbol(), "▼");
            geometry.viewport = RouteViewport {
                area: Rect::new(0, 0, 32, 7),
                offset_x: -25,
                offset_y: -49,
            };
            terminal
                .draw(|frame| paint(frame, &mut state, &geometry))
                .unwrap();
            for y in 0..7 {
                for x in 0..32 {
                    assert_eq!(
                        terminal.backend().buffer()[(x, y)].symbol(),
                        full[(x + 25, y + 49)].symbol()
                    );
                }
            }
        }
    }

    #[test]
    fn branch_ports_are_symmetric_span_ordered_and_vertical_lanes_remain_selectable() {
        for count in [1usize, 2, 3, 5, 8] {
            let source = task_ref(uuid::Uuid::from_u128(1));
            let mut anchors = vec![Anchor {
                reference: source.clone(),
                rect: WorldRect::new(8, 2, 8, 7),
                column: 0,
            }];
            let mut options = Vec::new();
            for index in 0..count {
                let target = task_ref(uuid::Uuid::from_u128(index as u128 + 2));
                anchors.push(Anchor {
                    reference: target.clone(),
                    rect: WorldRect::new(40, 12 + index as i32 * 10, 8, 7),
                    column: 1,
                });
                options.push(json!({"id":format!("option-{index}"),"target":target}));
            }
            // Authored order is deliberately the reverse of vertical-span order.
            options.reverse();
            let mut state = State::default();
            state.connections.push(json!({
                "id":"group", "configuration":{"source":source,"options":options}
            }));
            state.selected = Some("group".into());
            let mut geometry = RoutingGeometry {
                anchors,
                bounds: WorldRect::new(0, 0, 60, 100),
                viewport: RouteViewport {
                    area: Rect::new(0, 0, 60, 100),
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut terminal = Terminal::new(TestBackend::new(60, 100)).unwrap();
            terminal
                .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
                .unwrap();
            let full = terminal.backend().buffer().clone();
            let offsets: &[i32] = match count {
                1 => &[0],
                2 => &[-1, 1],
                3 => &[-1, 0, 1],
                _ => &[-2, -1, 0, 1, 2],
            };
            let departures: Vec<_> = (2..9)
                .filter(|&y| {
                    state
                        .arrow_hits
                        .iter()
                        .any(|(rect, _)| rect.x == 16 && rect.y == y)
                })
                .map(|y| i32::from(y) - 5)
                .collect();
            assert_eq!(departures, offsets);
            for rank in 0..count.min(MAX_CONNECTIONS_PER_SIDE) {
                let x = 17 + rank as u16;
                assert_eq!(full[(x, 10)].symbol(), "│");
                assert_eq!(full[(x, 10)].fg, rainbow("group"));
                assert!(full[(x, 10)].modifier.contains(Modifier::BOLD));
                assert!(
                    state
                        .arrow_hits
                        .iter()
                        .any(|(rect, id)| id == "group" && view::contains(*rect, x, 10))
                );
            }
            assert!((22..39).all(|x| full[(x, 10)].symbol() != "│"));
            for target in &geometry.anchors[1..] {
                assert_eq!(
                    full[((target.rect.x - 1) as u16, (target.rect.y + 3) as u16)].symbol(),
                    "▶"
                );
            }
            // Clipping cannot rerank branches whose endpoints are offscreen.
            geometry.viewport = RouteViewport {
                area: Rect::new(1, 1, 24, 16),
                offset_x: -9,
                offset_y: -9,
            };
            terminal
                .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
                .unwrap();
            for y in 1..17 {
                for x in 1..25 {
                    assert_eq!(
                        terminal.backend().buffer()[(x, y)].symbol(),
                        full[(x + 9, y + 9)].symbol()
                    );
                }
            }
            assert!(state.arrow_hits.iter().all(|(rect, _)| view::contains(
                geometry.viewport.area,
                rect.x,
                rect.y
            )));
        }
    }

    #[test]
    fn five_incoming_groups_keep_symmetric_heads_and_individually_selectable_lanes() {
        let target = task_ref(uuid::Uuid::from_u128(20));
        let mut state = State::default();
        let mut anchors = vec![Anchor {
            reference: target.clone(),
            rect: WorldRect::new(40, 65, 8, 7),
            column: 1,
        }];
        for index in 0..5 {
            let source = task_ref(uuid::Uuid::from_u128(index + 1));
            anchors.push(Anchor {
                reference: source.clone(),
                rect: WorldRect::new(8, 2 + index as i32 * 10, 8, 7),
                column: 0,
            });
            state.connections.push(json!({
                "id":format!("group-{index}"),"configuration":{"source":source,"options":[{"id":"choice","target":target}]}
            }));
        }
        let geometry = RoutingGeometry {
            anchors,
            bounds: WorldRect::new(0, 0, 60, 80),
            viewport: RouteViewport {
                area: Rect::new(0, 0, 60, 80),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(60, 80)).unwrap();
        terminal
            .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        for rank in 0..5u16 {
            let id = format!("group-{}", 4 - rank);
            let point = (17 + rank, 60);
            assert_eq!(buffer[point].symbol(), "│");
            assert_eq!(buffer[point].fg, rainbow(&id));
            assert_eq!(buffer[(39, 66 + rank)].symbol(), "▶");
            assert!(
                state
                    .arrow_hits
                    .iter()
                    .any(|(rect, owner)| owner == &id && view::contains(*rect, point.0, point.1))
            );
        }
    }

    #[test]
    fn a_longer_overlapping_route_never_recycles_a_free_left_lane() {
        let short_source = task_ref(uuid::Uuid::from_u128(1));
        let long_source = task_ref(uuid::Uuid::from_u128(2));
        let mut anchors = vec![
            Anchor {
                reference: short_source.clone(),
                rect: WorldRect::new(8, 0, 8, 7),
                column: 0,
            },
            Anchor {
                reference: long_source.clone(),
                rect: WorldRect::new(8, 27, 8, 7),
                column: 0,
            },
        ];
        let mut options = Vec::new();
        for index in 0..5 {
            let target = task_ref(uuid::Uuid::from_u128(index + 10));
            anchors.push(Anchor {
                reference: target.clone(),
                rect: WorldRect::new(
                    40,
                    if index == 4 {
                        77
                    } else {
                        10 + index as i32 * 10
                    },
                    8,
                    7,
                ),
                column: 1,
            });
            options.push(json!({"id":format!("choice-{index}"),"target":target}));
        }
        let long_option = options.pop().unwrap();
        let mut state = State::default();
        state.connections = vec![
            json!({"id":"short","configuration":{"source":short_source,"options":options}}),
            json!({"id":"long","configuration":{"source":long_source,"options":[long_option]}}),
        ];
        let geometry = RoutingGeometry {
            anchors,
            bounds: WorldRect::new(0, 0, 60, 100),
            viewport: RouteViewport {
                area: Rect::new(0, 0, 60, 100),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(60, 100)).unwrap();
        terminal
            .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, true, 0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let short_x = (17..39)
            .find(|&x| buffer[(x, 35)].symbol() == "│" && buffer[(x, 35)].fg == rainbow("short"))
            .unwrap();
        let long_x = (17..39)
            .find(|&x| buffer[(x, 60)].symbol() == "│" && buffer[(x, 60)].fg == rainbow("long"))
            .unwrap();
        assert!(
            short_x < long_x,
            "the longer route must remain right of the overlapping shorter route"
        );
        assert!(
            state
                .arrow_hits
                .iter()
                .any(|(rect, id)| id == "long" && view::contains(*rect, long_x, 60))
        );
    }

    #[test]
    fn adjacent_one_row_kanban_pairs_do_not_share_overlapping_portal_lanes() {
        let mut state = State::default();
        let mut anchors = Vec::new();
        for index in 0..2 {
            let source = task_ref(uuid::Uuid::from_u128(index + 1));
            let target = task_ref(uuid::Uuid::from_u128(index + 11));
            let y = 5 + index as i32;
            anchors.push(Anchor {
                reference: source.clone(),
                rect: WorldRect::new(8, y, 24, 1),
                column: 0,
            });
            anchors.push(Anchor {
                reference: target.clone(),
                rect: WorldRect::new(48, y, 24, 1),
                column: 1,
            });
            state.connections.push(json!({
                "id":format!("group-{index}"),"configuration":{"source":source,"options":[{"id":"choice","target":target}]}
            }));
        }
        let geometry = RoutingGeometry {
            anchors,
            columns: vec![WorldRect::new(0, 0, 40, 30), WorldRect::new(40, 0, 40, 30)],
            bounds: WorldRect::new(0, 0, 80, 30),
            viewport: RouteViewport {
                area: Rect::new(0, 0, 80, 30),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal
            .draw(|frame| state.draw_arrows(frame.buffer_mut(), &geometry, false, 0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut turns = Vec::new();
        for index in 0..2u16 {
            let id = format!("group-{index}");
            let y = 5 + index;
            let x = (32..39)
                .find(|&x| {
                    matches!(buffer[(x, y)].symbol(), "╮" | "╯")
                        && buffer[(x, y)].fg == rainbow(&id)
                })
                .expect("each portal departure retains its own visible vertical turn");
            assert!(
                state
                    .arrow_hits
                    .iter()
                    .any(|(rect, owner)| owner == &id && view::contains(*rect, x, y))
            );
            turns.push(x);
        }
        assert!(
            turns[0] < turns[1],
            "overlapping portal stubs need distinct, stable lanes"
        );
    }

    #[test]
    fn cross_column_portals_match_without_drawing_through_middle_cards() {
        let choices = candidates();
        let anchors = vec![
            Anchor {
                reference: choices[0].reference.clone(),
                rect: WorldRect::new(2, 4, 24, 3),
                column: 0,
            },
            Anchor {
                reference: choices[1].reference.clone(),
                rect: WorldRect::new(32, 4, 24, 8),
                column: 1,
            },
            Anchor {
                reference: choices[2].reference.clone(),
                rect: WorldRect::new(62, 6, 24, 3),
                column: 2,
            },
        ];
        let mut state = State::default();
        state.connections.push(
            json!({"id":"group","configuration":{"source":choices[0].reference,"options":[
                {"id":"option-a","target":choices[2].reference,"label":"A"},
                {"id":"option-b","target":choices[2].reference,"label":"B"},
            ]}}),
        );
        let columns = [
            WorldRect::new(0, 0, 30, 15),
            WorldRect::new(30, 0, 30, 15),
            WorldRect::new(60, 0, 30, 15),
        ];
        let mut terminal = Terminal::new(TestBackend::new(90, 15)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                state.draw_arrows(
                    frame.buffer_mut(),
                    &RoutingGeometry {
                        anchors: anchors.clone(),
                        columns: columns.to_vec(),
                        bounds: area.into(),
                        viewport: RouteViewport {
                            area,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    false,
                    0,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let color = rainbow("group");
        let rims: Vec<_> = (0..15)
            .flat_map(|y| (0..90).map(move |x| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].symbol() == "⬮" && buffer[(x, y)].fg == color)
            .collect();
        assert_eq!(
            rims.len(),
            4,
            "historic duplicate choices remain visible as separate authored branches"
        );
        assert!(rims.iter().all(|&(x, _)| x == 29 || x == 60));
        assert!(
            state
                .arrow_hits
                .iter()
                .all(|(rect, _)| buffer[(rect.x, rect.y)].fg == color)
        );
        for y in 0..15 {
            for x in 30..60 {
                assert_eq!(
                    buffer[(x, y)].symbol(),
                    " ",
                    "no cross-column line crosses intermediate cards"
                );
            }
        }
        assert!(state.arrow_hits.iter().all(|(_, id)| id == "group"));
        let route = orthogonal_route(
            anchors[0].rect,
            anchors[2].rect,
            &anchors,
            WorldRect::new(0, 0, 90, 15),
            &[],
            &Default::default(),
        );
        assert_eq!(route.last(), Some(&(61, 7, "▶")));
        assert!(
            route
                .iter()
                .all(|&(x, y, _)| !anchors[1].rect.contains(x, y))
        );
    }

    #[test]
    fn same_column_routes_preserve_headers_and_intervening_task_rows() {
        let choices = candidates();
        let anchors: Vec<_> = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| Anchor {
                reference: choice.reference.clone(),
                rect: WorldRect::new(3, 4 + index as i32, 18, 1),
                column: 0,
            })
            .collect();
        for (source, target) in [
            (anchors[0].rect, anchors[2].rect),
            (anchors[2].rect, anchors[0].rect),
        ] {
            let route = orthogonal_route(
                source,
                target,
                &anchors,
                WorldRect::new(0, 3, 24, 8),
                &[],
                &Default::default(),
            );
            assert_eq!(
                route.first().map(|&(x, y, _)| (x, y)),
                Some((source.right(), source.y))
            );
            assert_eq!(route.last(), Some(&(target.x - 1, target.y, "▶")));
            assert!(
                route
                    .iter()
                    .all(|&(x, y, _)| { anchors.iter().all(|anchor| !anchor.rect.contains(x, y)) })
            );
        }
    }

    #[test]
    fn refreshed_receipt_does_not_rebind_a_reconciliation_draft() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let old = json!({"id":"old","revision":1,"status":"failed","source_attempt_id":"a"});
        state.decisions.push(old);
        state.action(Action::Retry("old".into()), &work, &[], &Default::default());
        state.decisions =
            vec![json!({"id":"new","revision":2,"status":"failed","source_attempt_id":"b"})];
        state.submit_receipt(&work);
        assert!(requests.try_recv().is_err());
        assert_eq!(state.receipt.as_ref().unwrap().decision["id"], "old");
    }
    #[test]
    fn reconnecting_linked_code_requires_a_scalar_for_the_added_destination() {
        let mut state = State::default();
        let (work, requests) = mpsc::channel();
        let choices = candidates();
        let saved = json!({"id":"saved","revision":7,"code":"print(true)","traversals":3,
            "configuration":{"source":choices[0].reference,"kind":"linked_code","description":"",
                "max_traversals":17,"timeout_seconds":45,
                "options":[{"id":uuid::Uuid::from_u128(101),"target":choices[1].reference,"label":"old"}],
                "code":{"language":"python","entrypoint":"choose","directory":null,
                    "file":{"path":"/sources/route.py","sha256":"old-digest"},"repair_from":null,
                    "returns":[false,true],"mappings":[{"value":false,"choice":"normal"},{"value":true,"choice":uuid::Uuid::from_u128(101)}]}}});
        state.connections.push(saved.clone());
        state.candidates = choices.clone();
        state.open(
            Some(&saved),
            choices[0].reference.clone(),
            Some(choices[2].reference.clone()),
            &[],
            &Default::default(),
        );
        state.save(&work);
        assert!(requests.try_recv().is_err());
        assert_eq!(state.draft.as_ref().unwrap().options.len(), 2);
        *state.draft.as_mut().unwrap().option_input_mut(1, 1, true) = Input::new("1");
        state.save(&work);
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("linked save")
        };
        let body = request.body.unwrap();
        assert_eq!(
            body["configuration"]["code"]["file"],
            json!({"path":"/sources/route.py","sha256":""})
        );
        assert_eq!(
            body["configuration"]["code"]["returns"],
            json!([true, 1, false])
        );
        assert_eq!(body["configuration"]["max_traversals"], 17);
        assert_eq!(body["configuration"]["timeout_seconds"], 45);
        assert_eq!(body["approve_code"], true);
        assert_eq!(
            state.connections[0], saved,
            "draft edits do not mutate saved history"
        );
    }

    #[test]
    fn linked_scalars_distinguish_boolean_and_number_and_reject_duplicates() {
        let mut state = State::default();
        let choices = candidates();
        let (work, _) = mpsc::channel();
        state.toggle(choices.clone());
        state.pick(choices[0].reference.clone(), &[], &Default::default());
        state.pick(choices[1].reference.clone(), &[], &Default::default());
        state.action(Action::Add, &work, &[], &Default::default());
        let draft = state.draft.as_mut().unwrap();
        draft.kind = 1;
        draft.conditions[draft.kind].file = Input::new("/sources/route.py");
        *draft.option_input_mut(draft.kind, 0, true) = Input::new("true");
        *draft.option_input_mut(draft.kind, 1, true) = Input::new("1");
        let code = draft.code_configuration(draft.kind).unwrap();
        assert_eq!(
            code["mappings"],
            json!([
                {"value":true,"choice":draft.options[0].id},
                {"value":1,"choice":draft.options[1].id},
            ])
        );
        *draft.option_input_mut(draft.kind, 1, true) = Input::new("true");
        assert!(draft.code_configuration(1).is_err());
        *draft.option_input_mut(draft.kind, 1, true) = Input::new("null");
        assert!(draft.code_configuration(1).is_err());
    }
    #[test]
    fn rounded_elbows_connect_only_the_incoming_and_outgoing_legs() {
        let at = (4, 4);
        for (before, after, expected) in [
            ((3, 4), (4, 3), "╯"),
            ((3, 4), (4, 5), "╮"),
            ((5, 4), (4, 3), "╰"),
            ((5, 4), (4, 5), "╭"),
        ] {
            assert_eq!(elbow(before, at, after), expected);
            assert_eq!(elbow(after, at, before), expected);
        }
    }
}
