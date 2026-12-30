use std::env;

use anyhow::{Context, Result, anyhow, ensure};
use herdr_trackr::{
    context_client::configured_owner_request,
    inspection::owner::{LiveScope, Operation, OwnerDocument, OwnerKey, OwnerRequest},
    types::{HerdrHierarchy, ProjectList, WorkspaceBindingStatus},
};
use trackr_agent_tools::{ApiClient, PROJECT_ID_ENV, configured_api_url};
use uuid::Uuid;

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("target").required(true).args(["myself", "managed", "native"])))]
pub(super) struct Target {
    /// Match this OMP Bash tool's HERDR_PANE_ID and PI_SESSION_ID. Never follows focus.
    #[arg(long = "self")]
    myself: bool,
    /// Exact managed agent UUID (not a task or pane ID).
    #[arg(long)]
    managed: Option<Uuid>,
    /// Exact native agent pane ID from trackr-hierarchy list --project-id UUID.
    #[arg(long, requires = "occupancy_id")]
    native: Option<String>,
    /// Original occupancy UUID for --native. Never refreshed for you.
    #[arg(long, requires = "native")]
    occupancy_id: Option<Uuid>,
    /// Overrides TASK_TRACKER_PROJECT_ID. Only --self can discover a project without a pin.
    #[arg(long)]
    project_id: Option<Uuid>,
    /// Require this exact OMP session in addition to the owner and any self proof.
    #[arg(long)]
    session_id: Option<String>,
}

pub(super) struct Selection {
    pub origin: String,
    pub project: Uuid,
    pub owner: OwnerKey,
    pub scope: LiveScope,
    pub document: OwnerDocument,
}

fn setting(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(s) if !s.is_empty() && !s.chars().any(char::is_control) => Ok(Some(s)),
        Err(env::VarError::NotPresent) => Ok(None),
        _ => Err(anyhow!("Missing or invalid {name}")),
    }
}

// Public hierarchy only supplies candidate IDs. Neither focus, a name, nor a
// public occupancy is an authorization or evidence of the private OMP session.
fn pane_owner(hierarchy: &HerdrHierarchy, pane: &str) -> Result<Option<OwnerKey>> {
    let mut matches = hierarchy.agents.iter().filter(|a| a.id == pane || a.pane_id == pane);
    let Some(agent) = matches.next() else { return Ok(None) };
    ensure!(matches.next().is_none() && agent.id == pane && agent.pane_id == pane,
        "Ambiguous pane identity; supply an exact project and owner");
    if let Some(agent_id) = agent.managed_agent_id {
        ensure!(!agent_id.is_nil(), "Invalid managed agent identity");
        Ok(Some(OwnerKey::Managed { agent_id }))
    } else if agent.context_eligible {
        let occupancy_id = agent.occupancy_id.filter(|id| !id.is_nil()).context("Missing native occupancy")?;
        Ok(Some(OwnerKey::Native { agent_id: agent.id.clone(), occupancy_id }))
    } else {
        Ok(None)
    }
}

fn read(origin: &str, project: Uuid, owner: OwnerKey) -> Result<OwnerDocument> {
    ensure!(!project.is_nil(), "Invalid project ID");
    configured_owner_request(origin, &OwnerRequest {
        project_id: project, owner, expected_revision: None, expected_scope: None, action: Operation::Read,
    })
}

impl Target {
    pub(super) fn select(self) -> Result<Selection> {
        let origin = configured_api_url()?;
        let project = match self.project_id {
            Some(id) => Some(id),
            None => setting(PROJECT_ID_ENV)?.map(|s| Uuid::parse_str(&s)).transpose()
                .context("TASK_TRACKER_PROJECT_ID must be a UUID")?,
        };
        if self.myself {
            let pane = setting("HERDR_PANE_ID")?.context("--self needs HERDR_PANE_ID from Herdr")?;
            let session = setting("PI_SESSION_ID")?.context("--self needs PI_SESSION_ID from the OMP Bash tool")?;
            ensure!(self.session_id.is_none_or(|s| s == session), "Session pin conflicts with PI_SESSION_ID");
            return discover(origin, project, &pane, &session);
        }
        let project = project.context("Specify --project-id or TASK_TRACKER_PROJECT_ID for another agent")?;
        let owner = match (self.managed, self.native, self.occupancy_id) {
            (Some(agent_id), None, None) if !agent_id.is_nil() => OwnerKey::Managed { agent_id },
            (None, Some(agent_id), Some(occupancy_id)) if !agent_id.is_empty() && !occupancy_id.is_nil() =>
                OwnerKey::Native { agent_id, occupancy_id },
            _ => anyhow::bail!("Specify one exact managed or native agent identity"),
        };
        let document = read(&origin, project, owner.clone())?;
        let scope = document.live_scope.clone().context("No unique connected owner session")?;
        ensure!(self.session_id.is_none_or(|s| s == scope.session_id), "Owner session changed");
        Ok(Selection { origin, project, owner, scope, document })
    }
}

fn discover(origin: String, project: Option<Uuid>, pane: &str, session: &str) -> Result<Selection> {
    let api = ApiClient::new(&origin)?;
    let projects = match project {
        Some(id) => vec![id],
        None => {
            let listing: ProjectList = serde_json::from_value(api.get("/api/projects")?)
                .map_err(|_| anyhow!("Invalid project inventory"))?;
            listing.projects.into_iter().filter(|p| p.workspace_binding.status == WorkspaceBindingStatus::Ready)
                .map(|p| p.id).collect()
        }
    };
    let mut found = None;
    for project in projects {
        let hierarchy: HerdrHierarchy = serde_json::from_value(api.get(&format!("/api/hierarchy?project_id={project}"))
            .context("Cannot establish the project hierarchy; pin --project-id explicitly")?)
            .map_err(|_| anyhow!("Invalid project hierarchy"))?;
        let Some(owner) = pane_owner(&hierarchy, pane)? else { continue };
        let document = read(&origin, project, owner.clone())?;
        let scope = document.live_scope.as_ref().context("Cannot attest the pane's owner session")?;
        if scope.session_id != session { continue; }
        ensure!(found.is_none(), "Ambiguous pane and session; specify --project-id");
        found = Some((project, owner, scope.clone(), document));
    }
    let (project, owner, scope, document) = found.context("No authorized pane owner matches this OMP session")?;
    Ok(Selection { origin, project, owner, scope, document })
}

impl Selection {
    pub(super) fn reread(&self) -> Result<OwnerDocument> {
        read(&self.origin, self.project, self.owner.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_trackr::types::AvailableAgent;

    #[test]
    fn no_name_focus_ambiguous_or_unenrolled_pane_fallback() {
        let occupancy_id = Uuid::new_v4();
        let agent = AvailableAgent {
            id: "pane".into(), pane_id: "pane".into(), name: "other".into(),
            workspace_id: "ws".into(), tab_id: "tab".into(), managed_agent_id: None,
            occupancy_id: Some(occupancy_id), context_eligible: false, native_mutable: true,
            native_session_file: None,
        };
        let mut hierarchy = HerdrHierarchy {
            focused_agent_id: Some("pane".into()), agents: vec![agent.clone()], ..Default::default()
        };
        assert!(pane_owner(&hierarchy, "pane").unwrap().is_none());
        hierarchy.agents[0].context_eligible = true;
        assert!(pane_owner(&hierarchy, "other").unwrap().is_none());
        assert_eq!(pane_owner(&hierarchy, "pane").unwrap(),
            Some(OwnerKey::Native { agent_id: "pane".into(), occupancy_id }));
        let agent_id = Uuid::new_v4();
        hierarchy.agents[0].managed_agent_id = Some(agent_id);
        assert_eq!(pane_owner(&hierarchy, "pane").unwrap(), Some(OwnerKey::Managed { agent_id }));
        hierarchy.agents.push(agent);
        assert!(pane_owner(&hierarchy, "pane").is_err());
    }
}
