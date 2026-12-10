//! Revision-bound workspace-goal judgments. Neither saving text nor accepting an
//! inference grants playback. Only a verdict for the still-current evidence can pause it.
use super::*;
use crate::{queue::WorkspaceGoalOutcome, types::WorkspaceGoalReview};

pub(super) fn initialize(db: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    if !column_exists(db, "projects", "goals_graph_epoch")? {
        db.execute_batch(
            "ALTER TABLE projects ADD COLUMN goals_graph_epoch INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE projects ADD COLUMN goals_reviewed_revision INTEGER;
            ALTER TABLE projects ADD COLUMN goals_invalid_reason TEXT;
            ALTER TABLE projects ADD COLUMN goals_no_evidence_epoch INTEGER;",
        )?;
    }
    // Bump on changes to the semantic graph, not worker activity/usage polling.
    for (name, event, table, row, condition) in [
        (
            "task_add",
            "INSERT",
            "tasks",
            "NEW",
            "NEW.native_source_json IS NULL",
        ),
        (
            "task_remove",
            "DELETE",
            "tasks",
            "OLD",
            "OLD.native_source_json IS NULL",
        ),
        (
            "task_edit",
            "UPDATE OF title,description,prerequisite_ids_json,task_kind,task_config_json,native_source_json",
            "tasks",
            "NEW",
            "(NEW.native_source_json IS NULL OR OLD.native_source_json IS NULL) AND (OLD.title IS NOT NEW.title OR OLD.description IS NOT NEW.description OR OLD.prerequisite_ids_json IS NOT NEW.prerequisite_ids_json OR OLD.task_kind IS NOT NEW.task_kind OR OLD.task_config_json IS NOT NEW.task_config_json OR OLD.native_source_json IS NOT NEW.native_source_json)",
        ),
        ("edge_add", "INSERT", "connections", "NEW", "1"),
        ("edge_remove", "DELETE", "connections", "OLD", "1"),
        (
            "edge_edit",
            "UPDATE OF revision,enabled",
            "connections",
            "NEW",
            "OLD.revision IS NOT NEW.revision OR OLD.enabled IS NOT NEW.enabled",
        ),
    ] {
        db.execute_batch(&format!("CREATE TRIGGER IF NOT EXISTS workspace_goal_{name} AFTER {event} ON {table} WHEN {condition}
            BEGIN UPDATE projects SET goals_graph_epoch=goals_graph_epoch+1 WHERE id={row}.project_id; END;"))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    project: Uuid,
    pub revision: u64,
    graph: u64,
    binding: Option<u64>,
}

pub(crate) struct Snapshot {
    pub stamp: Stamp,
    pub goals: ProjectGoals,
    pub reviewed: bool,
    pub reason: Option<String>,
    pub graph_available: bool,
}

impl Snapshot {
    pub fn needs_review(&self) -> bool {
        !self.reviewed && (!self.goals.goals.trim().is_empty() || self.graph_available)
    }
}

fn read_db(db: &Connection, project: Uuid) -> Result<Snapshot, StoreError> {
    db.query_row(
        "SELECT p.goals_revision,p.goals_graph_epoch,json_extract(w.binding,'$.revision'),p.goals,
        p.goals_reviewed_revision IS p.goals_revision,p.goals_invalid_reason,
        p.goals_no_evidence_epoch IS NOT p.goals_graph_epoch AND EXISTS(
        SELECT 1 FROM tasks WHERE project_id=p.id AND native_source_json IS NULL)
        FROM projects p LEFT JOIN project_workspace_bindings w ON w.project_id=p.id WHERE p.id=?1",
        [project.to_string()],
        |row| {
            let revision = row.get(0)?;
            Ok(Snapshot {
                stamp: Stamp {
                    project,
                    revision,
                    graph: row.get(1)?,
                    binding: row.get(2)?,
                },
                goals: ProjectGoals {
                    revision,
                    goals: row.get(3)?,
                },
                reviewed: row.get(4)?,
                reason: row.get(5)?,
                graph_available: row.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or(StoreError::ProjectNotFound)
}

pub(crate) fn snapshot(path: &Path, project: Uuid) -> Result<Snapshot, StoreError> {
    read_db(&connect(path)?, project)
}

pub(crate) fn review(path: &Path, project: Uuid) -> Result<WorkspaceGoalReview, StoreError> {
    connect(path)?
        .query_row(
            "SELECT goals_revision, goals_invalid_reason FROM projects WHERE id=?1",
            [project.to_string()],
            |row| {
                let reason: Option<String> = row.get(1)?;
                Ok(WorkspaceGoalReview {
                    revision: row.get(0)?,
                    decision_required: reason.is_some(),
                    reason,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::ProjectNotFound)
}

pub(crate) fn decision_conflict(reason: &str) -> StoreError {
    StoreError::ProjectConflict(format!(
        "Workspace goals need a decision: {reason}. Rewrite the goals or choose Auto-fill."
    ))
}

fn comparable(text: &str) -> impl Iterator<Item = char> + '_ {
    // Cosmetic changes must not dismiss a decision. Preserve meaningful
    // symbols within a goal (e.g. a C# parser versus a C++ parser).
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?'))
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
}

/// Recheck inside the actual claim/preemption transaction, not only on a
/// prior actor snapshot. Blank inference never grants or revokes execution.
pub(super) fn admission_allowed(db: &Connection, project: Uuid) -> Result<bool, StoreError> {
    db.query_row("SELECT goals_invalid_reason IS NULL,
        CASE WHEN goals_reviewed_revision IS goals_revision THEN '' ELSE goals END FROM projects WHERE id=?1",
        [project.to_string()], |row| Ok(row.get::<_, bool>(0)? && row.get::<_, String>(1)?.trim().is_empty()))
        .optional()?.ok_or(StoreError::ProjectNotFound)
}

pub(crate) fn save(
    path: &Path,
    project: Uuid,
    input: UpdateProjectGoals,
    planner_binding: Option<u64>,
) -> Result<ProjectGoals, StoreError> {
    crate::types::validate_project_goals(&input.goals)?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = read_db(&tx, project)?;
    if input.expected_revision != current.stamp.revision {
        return Err(StoreError::ProjectConflict(
            "Workspace goals changed. Read the current goals before saving again.".into(),
        ));
    }
    if (planner_binding.is_none() || input.goals != current.goals.goals)
        && super::completion_checks::configured(&tx, project)?
    {
        return Err(StoreError::ProjectConflict(
            "Operator-enrolled completion criteria bind this exact goals revision; the goals cannot be edited.".into(),
        ));
    }
    if let Some(reason) = &current.reason {
        if planner_binding.is_some()
            || (!input.goals.trim().is_empty()
                && comparable(&input.goals).eq(comparable(&current.goals.goals)))
        {
            return Err(decision_conflict(reason));
        }
    }
    if let Some(binding) = planner_binding {
        crate::maintenance::require_available_db(&tx)?;
        if current.stamp.binding != Some(binding)
            || exclusive_work_db(&tx, project)?
            || crate::routing::has_pending_db_in(&tx, project)?
        {
            return Err(StoreError::ProjectConflict(
                "Workspace ownership changed before orchestration.".into(),
            ));
        }
    }
    // Submitting the preloaded goals is a CAS, not a new edit or a reason
    // to run the model again. An explicit PUT retains its editing semantics.
    let revision = if planner_binding.is_some() && input.goals == current.goals.goals {
        current.stamp.revision
    } else {
        tx.execute("UPDATE projects SET goals=?2, goals_revision=goals_revision+1,
            goals_reviewed_revision=NULL,goals_invalid_reason=NULL,goals_no_evidence_epoch=NULL WHERE id=?1",
            params![project.to_string(), input.goals])?;
        current.stamp.revision + 1
    };
    if planner_binding.is_some() {
        set_playback_intent_db(&tx, project, false)?;
    }
    tx.commit()?;
    Ok(ProjectGoals {
        goals: input.goals,
        revision,
    })
}

/// The invalid decision and the real playback transition share one commit. A
/// losing review must not touch either goals or playback, even after restart.
pub(crate) fn finish(
    path: &Path,
    project: Uuid,
    expected: Stamp,
    outcome: &WorkspaceGoalOutcome,
) -> Result<bool, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = read_db(&tx, project)?;
    if current.stamp != expected || !current.needs_review() {
        return Ok(false);
    }
    let id = project.to_string();
    let blank = current.goals.goals.trim().is_empty();
    match outcome {
        WorkspaceGoalOutcome::Valid if !blank => {
            tx.execute(
                "UPDATE projects SET goals_reviewed_revision=goals_revision WHERE id=?1",
                [id],
            )?;
        }
        WorkspaceGoalOutcome::Invalid(reason) if !blank && !reason.trim().is_empty() => {
            tx.execute("UPDATE projects SET goals_reviewed_revision=goals_revision,goals_invalid_reason=?2 WHERE id=?1", params![id, reason])?;
            set_playback_intent_db(&tx, project, false)?;
        }
        WorkspaceGoalOutcome::Inferred(goals) if blank && !goals.trim().is_empty() => {
            crate::types::validate_project_goals(goals)?;
            tx.execute("UPDATE projects SET goals=?2,goals_revision=goals_revision+1,goals_reviewed_revision=goals_revision+1 WHERE id=?1", params![id, goals])?;
        }
        WorkspaceGoalOutcome::NoEvidence if blank => {
            tx.execute(
                "UPDATE projects SET goals_no_evidence_epoch=goals_graph_epoch WHERE id=?1",
                [id],
            )?;
        }
        _ => {
            return Err(StoreError::Conflict(
                "Workspace goals review returned an incompatible verdict.".into(),
            ));
        }
    }
    tx.commit()?;
    Ok(true)
}
