use super::{App, DashboardView, KanbanAgent, roster, view};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use herdr_trackr::types::NativeAgentTarget;
use std::collections::HashMap;
use uuid::Uuid;
use ratatui::{Frame, layout::Rect};

#[derive(Clone, PartialEq)]
pub(super) struct Owner {
    project: Uuid,
    key: KanbanAgent,
    // A pane ID alone can be reused after a server restart.
    native: Option<NativeIdentity>,
}

#[derive(Clone, PartialEq)]
struct NativeIdentity {
    endpoint: String,
    incarnation: String,
    durable_workspace: Option<Uuid>,
    target: NativeAgentTarget,
    occupancy_id: Option<Uuid>,
}

struct Menu {
    owner: Owner,
    anchor: Rect,
    selected: usize,
    panel: Rect,
}

#[derive(Default)]
pub(super) struct State {
    pub orders: HashMap<Uuid, Vec<KanbanAgent>>,
    selected: Option<Owner>,
    drag: Option<((u16, u16), (u16, u16))>,
    menu: Option<Menu>,
}

impl State {
    pub fn captured(&self) -> bool {
        self.drag.is_some()
    }
    pub fn release_pointer(&mut self) {
        self.drag = None;
    }

    pub fn clear(&mut self) {
        self.selected = None;
        self.drag = None;
        self.menu = None;
    }
    pub fn selected(&self, key: &KanbanAgent) -> bool {
        self.selected.as_ref().is_some_and(|o| &o.key == key)
    }
    pub(super) fn selected_owner(&self, owner: &Owner) -> bool {
        self.selected.as_ref() == Some(owner)
    }
    pub(super) fn set_keyboard_lane(&mut self, owner: &Owner) {
        self.drag = None;
        self.selected = Some(owner.clone());
    }
    pub fn displacement(&self) -> Option<(i32, i32)> {
        let (start, current) = self.drag?;
        (current != start).then(|| {
            (
                i32::from(current.0) - i32::from(start.0),
                i32::from(current.1) - i32::from(start.1),
            )
        })
    }

    pub(super) fn draw_menu(&mut self, frame: &mut Frame, geometry: &mut view::Geometry,
        scene: &mut super::graphics::Scene) {
        let Some(menu) = &mut self.menu else { return };
        let (panel, _) = view::context_menu(frame, geometry, scene, menu.anchor, menu.selected, None, 0);
        menu.panel = panel;
    }
}

impl App {
    pub(super) fn lane_owner(&self, key: &KanbanAgent) -> Option<Owner> {
        let project = self
            .projects
            .iter()
            .find(|p| Some(p.id) == self.project_id && !self.provisional_project(p.id))?;
        let native = match key {
            KanbanAgent::Managed(id)
                if !self
                    .managed_agents
                    .iter()
                    .any(|a| a.id == *id && a.project_id == project.id) =>
            {
                return None;
            }
            KanbanAgent::Native(id) => {
                if !self.roster.hierarchy_available() || self.project_watch_error.is_some() {
                    return None;
                }
                let binding = &project.workspace_binding;
                let workspace = self.hierarchy.workspaces.iter().find(|workspace| {
                    binding.status == herdr_trackr::types::WorkspaceBindingStatus::Ready
                        && binding.workspace_id.as_deref() == Some(workspace.id.as_str())
                        && binding.endpoint.as_deref() == Some(workspace.endpoint.as_str())
                        && binding.server_incarnation.as_deref() == Some(workspace.server_incarnation.as_str())
                })?;
                // Mutation inventory follows the roster, not focus's stricter pane-ID rule.
                let live = self.hierarchy.agents.iter().find(|live| {
                    &live.id == id && live.workspace_id == workspace.id
                        && live.managed_agent_id.is_none()
                })?;
                Some(NativeIdentity {
                    endpoint: binding.endpoint.clone()?,
                    incarnation: binding.server_incarnation.clone()?,
                    durable_workspace: binding.durable_id,
                    occupancy_id: live.occupancy_id,
                    target: NativeAgentTarget {
                        workspace_id: live.workspace_id.clone(),
                        tab_id: live.tab_id.clone(),
                        expected_name: live.name.clone(),
                    },
                })
            }
            _ => None,
        };
        Some(Owner {
            project: project.id,
            key: key.clone(),
            native,
        })
    }

    fn graph_lane_menu_action(&mut self, rename: bool) {
        let Some(menu) = self.graph_lanes.menu.take() else { return };
        if self.busy || self.project_loading || self.roster.editing_or_saving() {
            return;
        }
        if self.lane_owner(&menu.owner.key).as_ref() != Some(&menu.owner) {
            self.message = "Agent identity changed. Right-click its header again.".into();
            return;
        }
        let project = self.projects.iter().find(|p| Some(p.id) == self.project_id);
        self.roster.sync_project(project);
        self.roster.sync_native(project, &self.hierarchy, &self.tasks);
        self.roster.context_action(&menu.owner.key, rename, &self.managed_agents, &self.models, &self.work);
        self.roster.context_origin = Some((menu.anchor.x, menu.anchor.y));
        self.graph_lanes.clear();
    }

    fn open_lane_menu(&mut self, owner: Owner, anchor: Rect) {
        if owner.key != KanbanAgent::Unassigned && !self.busy && !self.project_loading
            && !self.roster.editing_or_saving() && self.lane_owner(&owner.key).as_ref() == Some(&owner)
        {
            self.graph_lanes.menu = Some(Menu { owner, anchor, selected: 0, panel: Rect::default() });
        }
    }

    pub(super) fn graph_lane_menu_key(&mut self, key: KeyEvent) -> bool {
        let Some(menu) = &mut self.graph_lanes.menu else { return false };
        if key.kind != KeyEventKind::Press { return true; }
        match key.code {
            KeyCode::Esc => self.graph_lanes.clear(),
            KeyCode::Home => menu.selected = 0,
            KeyCode::End => menu.selected = 1,
            KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
            KeyCode::Down => menu.selected = (menu.selected + 1).min(1),
            KeyCode::Tab | KeyCode::BackTab => menu.selected ^= 1,
            KeyCode::Enter => {
                let rename = menu.selected == 0;
                self.graph_lane_menu_action(rename);
            }
            KeyCode::Char('r' | 'R') => self.graph_lane_menu_action(true),
            KeyCode::Delete | KeyCode::Char('d' | 'D') => self.graph_lane_menu_action(false),
            _ => {}
        }
        true
    }
    pub(super) fn graph_lane_key(&mut self, key: KeyEvent) -> bool {
        let Some(owner) = self.graph_lanes.selected.as_ref() else {
            return false;
        };
        if key.modifiers.is_empty() && self.graph_lanes.drag.is_none() {
            match key.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down => return false,
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    if let Some((rect, rendered)) = self.geometry.dag_context_headers.iter()
                        .find(|(_, rendered)| rendered == owner)
                    {
                        self.open_lane_menu(rendered.clone(), Rect::new(rect.x, rect.bottom(), 0, 0));
                    }
                    return true;
                }
                _ => {}
            }
        }
        if key.code != KeyCode::Delete || !key.modifiers.is_empty() {
            let cancel =
                key.code == KeyCode::Esc || self.graph_lanes.drag.is_some_and(|(p, q)| p != q);
            self.graph_lanes.clear();
            return cancel;
        }
        if key.kind != KeyEventKind::Press
            || self.busy
            || self.project_loading
            || self.roster.editing_or_saving()
        {
            return true;
        }
        if self.graph_lanes.displacement().is_some() {
            self.graph_lanes.drag = None;
            return true;
        }
        if self.lane_owner(&owner.key).as_ref() != Some(owner) {
            self.message = "Agent identity changed. Select the header again.".into();
        } else {
            match &owner.key {
                KanbanAgent::Unassigned => {
                    self.message =
                        "Unassigned is a task group, not an agent. Nothing deleted.".into();
                    return true;
                }
                KanbanAgent::Managed(id) => {
                    self.roster.send(roster::Request::Delete(*id), &self.work)
                }
                KanbanAgent::Native(id) => {
                    if let Some(identity) = &owner.native
                        && let Some(occupancy) = identity.occupancy_id
                    {
                        self.roster.send_native(
                            owner.project,
                            roster::NativeRequest::Delete(id.clone(), identity.target.clone(), occupancy),
                            &self.work,
                        );
                    } else {
                        self.message = "Native occupancy is unavailable. Nothing deleted.".into();
                    }
                }
            }
        }
        self.graph_lanes.clear();
        true
    }

    pub(super) fn graph_drop_lane_at(&self, x: u16, y: u16) -> Option<&KanbanAgent> {
        if !view::contains(self.geometry.dag, x, y)
            || matches!(
                self.geometry.target(x, y),
                Some((
                    view::Target::DagZoom
                        | view::Target::DagDirection
                        | view::Target::CleanCompleted
                        | view::Target::ProjectPopup,
                    _
                ))
            )
        {
            return None;
        }
        self.geometry.dag_headings.iter().find(|(r, _)| {
            if self.dag_horizontal {
                (r.y..r.bottom()).contains(&y)
            } else {
                (r.x..r.right()).contains(&x)
            }
        }).map(|(_, lane)| lane)
    }

    fn drop_graph_lane(&mut self, x: u16, y: u16) {
        let Some(owner) = &self.graph_lanes.selected else {
            return;
        };
        let Some(dest) = self.graph_drop_lane_at(x, y) else {
            return;
        };
        if &owner.key == dest
            || self.lane_owner(&owner.key).as_ref() != Some(owner)
            || self.lane_owner(dest).is_none()
        {
            return;
        }
        let mut order = self.task_graph.lane_keys();
        if let (Some(a), Some(b)) = (
            order.iter().position(|k| k == &owner.key),
            order.iter().position(|k| k == dest),
        ) {
            order.swap(a, b);
            self.graph_lanes.orders.insert(owner.project, order);
        }
    }

    pub(super) fn graph_lane_mouse(&mut self, e: MouseEvent) -> bool {
        if self.dashboard_view != DashboardView::Dag
            || self.connections.picking
        {
            self.graph_lanes.clear();
            return false;
        }
        let p = (e.column, e.row);
        if let Some(menu) = &mut self.graph_lanes.menu {
            let inner = view::rounded().inner(menu.panel);
            let row = view::contains(inner, p.0, p.1)
                .then(|| usize::from(p.1.saturating_sub(inner.y)))
                .filter(|row| *row < 2);
            match e.kind {
                MouseEventKind::Moved => {
                    if let Some(row) = row { menu.selected = row; }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(row) = row {
                        menu.anchor = Rect::new(p.0, p.1, 0, 0);
                        self.graph_lane_menu_action(row == 0);
                    } else {
                        self.graph_lanes.clear();
                    }
                }
                MouseEventKind::Down(MouseButton::Right) => self.graph_lanes.clear(),
                _ => {}
            }
            return true;
        }
        if e.kind == MouseEventKind::Down(MouseButton::Right) {
            self.graph_lanes.clear();
            if self.busy || self.project_loading || self.roster.editing_or_saving() {
                return true;
            }
            if !self.geometry.dag_heading_at(p.0, p.1) { return false; }
            let Some((_, owner)) = self.geometry.dag_context_headers.iter()
                .find(|(rect, owner)| view::contains(*rect, p.0, p.1)
                    && owner.key != KanbanAgent::Unassigned) else { return false };
            self.open_lane_menu(owner.clone(), Rect::new(p.0, p.1, 0, 0));
            return true;
        }
        if let Some((start, cursor)) = &mut self.graph_lanes.drag {
            match e.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    *cursor = p;
                    return true;
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let moved = *start != p;
                    self.graph_lanes.drag = None;
                    if moved {
                        self.drop_graph_lane(p.0, p.1);
                    }
                    return true;
                }
                MouseEventKind::Moved => return true,
                _ => self.graph_lanes.drag = None,
            }
        }
        if e.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        self.graph_lanes.clear();
        if !self.geometry.dag_heading_at(p.0, p.1) {
            return false;
        }
        let Some((_, key)) = self
            .geometry
            .dag_headings
            .iter()
            .find(|(r, _)| view::contains(*r, p.0, p.1))
        else {
            return true;
        };
        let Some(owner) = self.lane_owner(key) else {
            return true;
        };
        if matches!(&owner.key, KanbanAgent::Native(_)) && !self.geometry.dag_context_headers.iter()
            .any(|(rect, rendered)| view::contains(*rect, p.0, p.1) && rendered == &owner)
        {
            self.message = "Agent identity changed. Select the current header again.".into();
            return true;
        }
        if self.busy || self.project_loading {
            return true;
        }
        self.hide_board_selection();
        self.connections.clear_selection();
        self.native_todos.focus = None;
        self.set_menu_hover(None);
        self.message = if owner.key == KanbanAgent::Unassigned { "Unassigned · Drag header to swap lanes. No agent to delete." } else { "Agent lane · Drag header to swap lanes · Delete removes this agent and lane, not its task history." }.into();
        self.graph_lanes.selected = Some(owner);
        if e.modifiers == KeyModifiers::NONE {
            self.graph_lanes.drag = Some((p, p));
        }
        true
    }
}
