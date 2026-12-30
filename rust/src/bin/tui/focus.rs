use herdr_trackr::types::{AvailableAgent, FocusNativeAgent, HerdrHierarchy, Project, WorkspaceBindingStatus};
use uuid::Uuid;

use super::{App, KanbanAgent, Work, roster::NativeRequest};

#[derive(Default)]
pub(super) struct Sync {
    pub epoch: u64,
    pending: Option<Pane>,
    pub awaiting_board: bool,
    pub latest_response: u64,
    observed: Option<Pane>,
}

// Pane IDs are ephemeral across Herdr incarnations. A name is not an identity.
struct Pane {
    project: Uuid,
    endpoint: String,
    incarnation: String,
    durable: Option<Uuid>,
    workspace: String,
    tab: String,
    pane: String,
    occupancy: Option<Uuid>,
}

impl Pane {
    fn current_project(&self, project: &Project) -> bool {
        let binding = &project.workspace_binding;
        self.project == project.id
            && binding.status == WorkspaceBindingStatus::Ready
            && binding.endpoint.as_deref() == Some(self.endpoint.as_str())
            && binding.server_incarnation.as_deref() == Some(self.incarnation.as_str())
            && binding.workspace_id.as_deref() == Some(self.workspace.as_str())
            && binding.durable_id == self.durable
    }

    fn matches(&self, project: &Project, live: &AvailableAgent) -> bool {
        self.current_project(project)
            && self.workspace == live.workspace_id && self.tab == live.tab_id && self.pane == live.pane_id
            && self.occupancy == live.occupancy_id
    }

    fn new(project: &Project, live: &AvailableAgent) -> Self {
        let binding = &project.workspace_binding;
        Self { project: project.id, endpoint: binding.endpoint.clone().expect("matched workspace"),
            incarnation: binding.server_incarnation.clone().expect("matched workspace"),
            durable: binding.durable_id, workspace: live.workspace_id.clone(),
            tab: live.tab_id.clone(), pane: live.pane_id.clone(), occupancy: live.occupancy_id }
    }
}

pub(super) fn same_source(old: &Project, new: &Project) -> bool {
    let (left, right) = (&old.workspace_binding, &new.workspace_binding);
    old.id == new.id
        && left.status == right.status
        && left.workspace_id == right.workspace_id
        && left.durable_id == right.durable_id
        && left.endpoint == right.endpoint
        && left.server_incarnation == right.server_incarnation
}

pub(super) fn workspace<'a>(project: &Project, hierarchy: &'a HerdrHierarchy) -> Option<&'a str> {
    let binding = &project.workspace_binding;
    if binding.status != WorkspaceBindingStatus::Ready { return None; }
    hierarchy.workspaces.iter().find(|workspace| {
        binding.workspace_id.as_deref() == Some(workspace.id.as_str())
            && binding.endpoint.as_deref() == Some(workspace.endpoint.as_str())
            && binding.server_incarnation.as_deref() == Some(workspace.server_incarnation.as_str())
    }).map(|workspace| workspace.id.as_str())
}

impl App {
    fn focus_location<'a>(&self, hierarchy: &'a HerdrHierarchy) -> Option<(usize, &'a AvailableAgent)> {
        let id = hierarchy.focused_agent_id.as_deref()?;
        let mut agents = hierarchy.agents.iter().filter(|agent| agent.id == id && agent.pane_id == id);
        let agent = agents.next()?;
        if agents.next().is_some() { return None; }
        let mut projects = self.projects.iter().enumerate().filter(|(_, project)| {
            !self.provisional_project(project.id) && workspace(project, hierarchy) == Some(agent.workspace_id.as_str())
        });
        let (index, _) = projects.next()?;
        projects.next().is_none().then_some((index, agent))
    }

    /// A newer local choice supersedes queued focus writes and any older hierarchy read.
    pub(super) fn supersede_focus(&mut self) {
        self.focus_sync.awaiting_board = false;
        // A deferred observation is not a fresh external change after explicit navigation.
        if let Some((index, live)) = self.focus_location(&self.hierarchy)
            && !self.focus_sync.observed.as_ref().is_some_and(|last| last.matches(&self.projects[index], live))
        {
            self.focus_sync.observed = Some(Pane::new(&self.projects[index], live));
        }
        self.focus_sync.epoch = self.focus_sync.epoch.wrapping_add(1);
        if self.focus_sync.pending.take().is_some() {
            self.send(Work::FocusEpoch(self.focus_sync.epoch));
        }
    }

    pub(super) fn invalidate_focus_source(&mut self) {
        self.supersede_focus();
        // Reads started under another membership may neither navigate nor set a baseline.
        self.focus_sync.latest_response = self.focus_sync.epoch;
        self.roster.hierarchy_received(false);
    }

    pub(super) fn remember_superseded_focus(&mut self, epoch: u64, hierarchy: &HerdrHierarchy) {
        if epoch < self.focus_sync.latest_response || self.focus_sync.awaiting_board {
            return;
        }
        self.focus_sync.latest_response = epoch;
        self.focus_sync.observed = self.focus_location(hierarchy)
            .map(|(index, live)| Pane::new(&self.projects[index], live));
    }

    pub(super) fn reflect_header_in_roster(&mut self) {
        let Some(owner) = self.kanban_agent.as_ref() else { return };
        let project = self.projects.iter().find(|p| Some(p.id) == self.project_id && !self.provisional_project(p.id));
        self.roster.sync_project(project);
        self.roster.sync_native(project, &self.hierarchy, &self.tasks);
        self.roster.reflect_owner(owner);
    }

    pub(super) fn live_focus_target(&self, project: &Project, owner: &KanbanAgent) -> Option<&AvailableAgent> {
        let workspace = workspace(project, &self.hierarchy)?;
        let managed = |live: &AvailableAgent| super::roster::live_display_agent(
            project, &self.hierarchy, &self.managed_agents, live,
        );
        let mut matches = self.hierarchy.agents.iter().filter(|live| {
            live.id == live.pane_id && live.workspace_id == workspace && match owner {
                KanbanAgent::Native(id) => &live.id == id && live.managed_agent_id.is_none(),
                KanbanAgent::Managed(id) => managed(live).is_some_and(|agent| &agent.id == id),
                KanbanAgent::Unassigned => false,
            }
        });
        let first = matches.next()?;
        if self.hierarchy.focused_agent_id.as_deref() == Some(first.pane_id.as_str()) {
            return Some(first);
        }
        let Some(second) = matches.next() else { return Some(first) };
        // Never guess between concurrent runtimes of a named agent.
        std::iter::once(second).chain(matches)
            .find(|live| self.hierarchy.focused_agent_id.as_deref() == Some(live.pane_id.as_str()))
    }

    pub(super) fn pick_owner(&mut self, owner: KanbanAgent) {
        self.supersede_focus();
        if self.roster.hierarchy_available() && self.project_watch_error.is_none()
            && let Some(project) = self.projects.iter().find(|p| Some(p.id) == self.project_id && !self.provisional_project(p.id))
            && let Some(live) = self.live_focus_target(project, &owner)
        {
            if let Some(expected_occupancy_id) = live.occupancy_id {
                let request = NativeRequest::Focus(self.focus_sync.epoch, live.id.clone(), FocusNativeAgent {
                    workspace_id: live.workspace_id.clone(),
                    tab_id: live.tab_id.clone(),
                    expected_name: live.name.clone(),
                    expected_occupancy_id,
                });
                let pane = Pane::new(project, live);
                let project_id = pane.project;
                self.focus_sync.pending = Some(pane);
                self.send(Work::NativeAgent(project_id, request));
            } else {
                self.message = "Selected in Trackr only. Herdr could not verify the agent in this pane, so Trackr did not request focus.".into();
                if self.roster.active {
                    self.roster.feedback(&self.message);
                }
            }
        }
        self.set_kanban_agent(Some(owner));
        self.reflect_header_in_roster();
    }

    pub(super) fn receive_focus_reply(
        &mut self,
        epoch: u64,
        result: Result<HerdrHierarchy, super::network::Failure>,
    ) {
        if epoch != self.focus_sync.epoch {
            // An already in-flight superseded write may have committed. Its
            // observed pane is a baseline, not fresh external navigation.
            if let Ok(hierarchy) = result {
                self.remember_superseded_focus(epoch, &hierarchy);
            }
            return;
        }
        let Some(sent) = self.focus_sync.pending.take() else { return };
        self.focus_sync.latest_response = epoch;
        if !self.projects.iter().any(|project| {
            Some(project.id) == self.project_id && sent.current_project(project)
        }) {
            return;
        }
        let result = result.and_then(|hierarchy| {
            if self.focus_location(&hierarchy)
                .is_some_and(|(index, live)| sent.matches(&self.projects[index], live))
            {
                Ok(hierarchy)
            } else {
                Err(super::network::Failure {
                    message: "Herdr did not confirm focus on the selected agent. Trackr did not retry.".into(),
                    uncertain: true,
                })
            }
        });
        match result {
            Ok(hierarchy) => self.accept_hierarchy(hierarchy, true),
            Err(error) => {
                self.focus_sync.observed = None;
                self.message = format!("Agent focus: {}", error.message);
                if self.roster.active {
                    self.roster.feedback(&self.message);
                }
                self.refresh();
            }
        }
    }

    pub(super) fn follow_herdr_focus(&mut self) -> bool {
        let Some((index, live)) = self.focus_location(&self.hierarchy) else {
            // Dashboard, Trace Helper, shell, absent or unattributable focus: retain local navigation.
            self.focus_sync.observed = None;
            self.focus_sync.awaiting_board = false;
            return false;
        };
        let project = &self.projects[index];
        if self.focus_sync.observed.as_ref().is_some_and(|last| last.matches(project, live))
            || self.focus_sync.pending.is_some()
            || self.project_watch_error.is_some()
        {
            return false;
        }
        // Never destroy an editor, dismiss a guarded mutation, or retarget a drag/pick.
        if self.busy
            || self.project_creation_pending()
            || self.roster.editing_or_saving()
            || self.form.is_some()
            || self.deleting.is_some()
            || self.project_action.is_some()
            || self.project_files.dialog.is_some()
            || self.inspector.modal()
            || self.interventions.modal()
            || self.todos.active
            || self.connections.picking
            || self.connections.modal()
            || self.task_drag.is_some()
            || self.dag_drag.is_some()
        {
            return false;
        }
        if self.project_id != Some(project.id) {
            let roster_open = self.roster.active;
            self.select_project(index);
            self.focus_sync.observed = None;
            self.focus_sync.awaiting_board = true;
            if roster_open {
                self.roster.open();
            }
            // Wait for the destination's board/owner evidence before resolving its row.
            return true;
        }
        if self.project_loading {
            self.focus_sync.awaiting_board = true;
            return false;
        }
        let owner = if let Some(agent) = self.live_agent_managed_agent(live) {
            KanbanAgent::Managed(agent.id)
        } else if live.managed_agent_id.is_none() {
            KanbanAgent::Native(live.id.clone())
        } else {
            return false; // An annotated but missing owner is not an unmanaged agent.
        };
        self.focus_sync.observed = Some(Pane::new(project, live));
        self.focus_sync.awaiting_board = false;
        let changed = self.kanban_agent.as_ref() != Some(&owner);
        if changed {
            let toolbar = self.toolbar_selected;
            self.set_kanban_agent(Some(owner));
            self.toolbar_selected = toolbar;
        }
        self.reflect_header_in_roster();
        changed
    }
}
