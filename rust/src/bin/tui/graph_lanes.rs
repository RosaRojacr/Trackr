use super::{App, DashboardView, KanbanAgent, roster, view};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use herdr_trackr::types::NativeAgentTarget;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, PartialEq)]
struct Owner {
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

#[derive(Default)]
pub(super) struct State {
    pub orders: HashMap<Uuid, Vec<KanbanAgent>>,
    selected: Option<Owner>,
    drag: Option<((u16, u16), (u16, u16))>,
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
    }
    pub fn selected(&self, key: &KanbanAgent) -> bool {
        self.selected.as_ref().is_some_and(|o| &o.key == key)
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
}

impl App {
    fn lane_owner(&self, key: &KanbanAgent) -> Option<Owner> {
        let project = self
            .projects
            .iter()
            .find(|p| Some(p.id) == self.project_id)?;
        let native = match key {
            KanbanAgent::Managed(id)
                if !self
                    .managed_agents
                    .iter()
                    .any(|a| a.id == *id && a.project_id == project.id) =>
            {
                return None;
            }
            KanbanAgent::Native(_) => {
                if !self.roster.hierarchy_available() || self.project_watch_error.is_some() {
                    return None;
                }
                let live = self.live_focus_target(project, key)?;
                let binding = &project.workspace_binding;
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

    pub(super) fn graph_lane_key(&mut self, key: KeyEvent) -> bool {
        let Some(owner) = self.graph_lanes.selected.as_ref() else {
            return false;
        };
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

    fn drop_graph_lane(&mut self, x: u16, y: u16) {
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
            return;
        }
        let Some(owner) = &self.graph_lanes.selected else {
            return;
        };
        let Some((_, dest)) = self.geometry.dag_headings.iter().find(|(r, _)| {
            if self.dag_horizontal {
                (r.y..r.bottom()).contains(&y)
            } else {
                (r.x..r.right()).contains(&x)
            }
        }) else {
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
            || self.workflow.active
            || self.connections.picking
        {
            self.graph_lanes.clear();
            return false;
        }
        let p = (e.column, e.row);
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
