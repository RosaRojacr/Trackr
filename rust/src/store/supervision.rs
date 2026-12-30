//! Workspace progress judgments are observations, not admissions. The final
//! IMMEDIATE transaction repeats the Play, evidence, ownership and decision fences.
use super::*;
use crate::supervision::Reason;

pub(super) fn initialize(db: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    let first_install=!column_exists(db,"projects","supervision_epoch")?;
    if first_install {
        db.execute("ALTER TABLE projects ADD COLUMN supervision_epoch INTEGER NOT NULL DEFAULT 0", [])?;
    }
    db.execute_batch("CREATE TABLE IF NOT EXISTS workspace_supervision_reviews(
        id INTEGER PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        goals_revision INTEGER NOT NULL, graph_epoch INTEGER NOT NULL, evidence_epoch INTEGER NOT NULL,
        binding_revision INTEGER NOT NULL, play_generation INTEGER NOT NULL, reason TEXT NOT NULL,
        outcome TEXT NOT NULL, detail TEXT NOT NULL, remaining TEXT);
        CREATE INDEX IF NOT EXISTS workspace_supervision_scope ON workspace_supervision_reviews(project_id,goals_revision,binding_revision,id);
        CREATE TABLE IF NOT EXISTS workspace_supervision_retired(task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        review_id INTEGER NOT NULL REFERENCES workspace_supervision_reviews(id) ON DELETE CASCADE, original_trigger TEXT NOT NULL);
        CREATE VIEW IF NOT EXISTS queue_current_tasks AS SELECT * FROM tasks
          WHERE id NOT IN (SELECT task_id FROM workspace_supervision_retired);
        CREATE TRIGGER IF NOT EXISTS supervision_task_evidence AFTER UPDATE OF status,execution_state,execution_error,execution_output,
          agent_id,model,trigger_mode,images_json,loop_progress_json ON tasks
        WHEN NEW.native_source_json IS NULL AND (OLD.status IS NOT NEW.status OR OLD.execution_state IS NOT NEW.execution_state
          OR OLD.execution_error IS NOT NEW.execution_error OR OLD.execution_output IS NOT NEW.execution_output OR OLD.agent_id IS NOT NEW.agent_id
          OR OLD.model IS NOT NEW.model OR OLD.trigger_mode IS NOT NEW.trigger_mode OR OLD.images_json IS NOT NEW.images_json
          OR json_extract(OLD.loop_progress_json,'$.iteration') IS NOT json_extract(NEW.loop_progress_json,'$.iteration'))
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=NEW.project_id; END;
        CREATE TRIGGER IF NOT EXISTS supervision_new_attempt AFTER UPDATE OF execution_state ON tasks
        WHEN NEW.execution_state='running' AND OLD.execution_state!='running' AND NEW.native_source_json IS NULL
        BEGIN DELETE FROM queue_idle_observations WHERE project_id=NEW.project_id; END;
        CREATE TRIGGER IF NOT EXISTS supervision_goal_attempt AFTER INSERT ON task_goal_attempts
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM tasks WHERE id=NEW.task_id); END;
        CREATE TABLE IF NOT EXISTS workspace_supervision_lost_history(
          project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, goals_revision INTEGER NOT NULL,
          PRIMARY KEY(project_id,goals_revision));
        CREATE TRIGGER IF NOT EXISTS supervision_deleted_history BEFORE DELETE ON tasks
        WHEN OLD.native_source_json IS NULL AND (OLD.status='done' OR OLD.execution_state!='idle' OR OLD.execution_output IS NOT NULL
          OR EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=OLD.id))
        BEGIN INSERT OR IGNORE INTO workspace_supervision_lost_history SELECT id,goals_revision FROM projects WHERE id=OLD.project_id; END;
        CREATE TABLE IF NOT EXISTS workspace_supervision_created(task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
          review_id INTEGER NOT NULL REFERENCES workspace_supervision_reviews(id) ON DELETE CASCADE);
        CREATE TABLE IF NOT EXISTS workspace_supervision_checked_repairs(
          project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, goals_revision INTEGER NOT NULL,
          candidate_sha256 TEXT NOT NULL, review_id INTEGER NOT NULL UNIQUE REFERENCES workspace_supervision_reviews(id),
          PRIMARY KEY(project_id,goals_revision,candidate_sha256));
        CREATE TRIGGER IF NOT EXISTS supervision_question_insert AFTER INSERT ON shared_questions
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=NEW.project_id; END;
        CREATE TRIGGER IF NOT EXISTS supervision_question_change AFTER UPDATE OF status,proposal_json ON shared_questions
        WHEN OLD.status IS NOT NEW.status OR OLD.proposal_json IS NOT NEW.proposal_json
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=NEW.project_id; END;
        CREATE TRIGGER IF NOT EXISTS supervision_owner_change AFTER UPDATE OF paused,deleted,model ON managed_agents
        WHEN OLD.paused IS NOT NEW.paused OR OLD.deleted IS NOT NEW.deleted OR OLD.model IS NOT NEW.model
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=NEW.project_id; END;
        CREATE TRIGGER IF NOT EXISTS supervision_context_add AFTER INSERT ON task_context_spaces
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM tasks WHERE id=NEW.task_id); END;
        CREATE TRIGGER IF NOT EXISTS supervision_context_drop AFTER DELETE ON task_context_spaces
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM tasks WHERE id=OLD.task_id); END;
        CREATE TRIGGER IF NOT EXISTS supervision_context_edit AFTER UPDATE OF revision,file_sha256 ON context_spaces
        WHEN OLD.revision IS NOT NEW.revision OR OLD.file_sha256 IS NOT NEW.file_sha256
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id IN (SELECT t.project_id FROM tasks t JOIN task_context_spaces c ON c.task_id=t.id WHERE c.context_space_id=NEW.id); END;
        CREATE TRIGGER IF NOT EXISTS supervision_incident AFTER INSERT ON task_worker_incidents
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM tasks WHERE id=NEW.task_id); END;
        CREATE TRIGGER IF NOT EXISTS supervision_incident_resolved AFTER UPDATE OF resolved_ms,escalated_ms ON task_worker_incidents
        WHEN OLD.resolved_ms IS NOT NEW.resolved_ms OR OLD.escalated_ms IS NOT NEW.escalated_ms
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM tasks WHERE id=NEW.task_id); END;
        CREATE TRIGGER IF NOT EXISTS supervision_decision_change AFTER UPDATE OF snapshot,status ON connection_decisions
        WHEN OLD.status IS NOT NEW.status OR OLD.snapshot IS NOT NEW.snapshot
        BEGIN UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=(SELECT project_id FROM connections WHERE id=NEW.connection_id); END;")?;
    if first_install {
        // A legacy empty board with a prior graph epoch cannot prove that no
        // completed effects were cleaned before this journal existed.
        db.execute("INSERT OR IGNORE INTO workspace_supervision_lost_history SELECT p.id,p.goals_revision
            FROM projects p WHERE p.goals_graph_epoch>0 AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.project_id=p.id AND t.native_source_json IS NULL)",[])?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(super) project: Uuid,
    pub(super) goals: u64,
    pub(super) graph: u64,
    pub(super) evidence: u64,
    pub(super) binding: u64,
    pub(super) generation: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Ticket {
    pub(super) scope: Scope,
    pub reason: Reason,
    key: String,
    pub after_hold: bool,
}

pub(crate) fn scope(db: &Connection, project: Uuid) -> Result<Option<Scope>, StoreError> {
    Ok(db.query_row("SELECT p.goals_revision,p.goals_graph_epoch,p.supervision_epoch,json_extract(w.binding,'$.revision'),i.generation
        FROM projects p JOIN project_workspace_bindings w ON w.project_id=p.id JOIN project_playback_intent i ON i.project_id=p.id
        WHERE p.id=?1 AND i.playing AND trim(p.goals)!='' AND p.goals_reviewed_revision=p.goals_revision AND p.goals_invalid_reason IS NULL",
        [project.to_string()], |r| Ok(Scope { project, goals:r.get(0)?, graph:r.get(1)?, evidence:r.get(2)?, binding:r.get(3)?, generation:r.get(4)? })).optional()?)
}

fn quiescent_reason(db: &Connection, project: Uuid, now: u64) -> Result<Option<Reason>, StoreError> {
    let id = project.to_string();
    let (total,open,running): (u64,u64,u64) = db.query_row("SELECT count(*),count(*) FILTER(WHERE status!='done'),count(*) FILTER(WHERE execution_state='running') FROM tasks
        WHERE project_id=?1 AND native_source_json IS NULL AND id NOT IN (SELECT task_id FROM workspace_supervision_retired)", [&id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if running != 0 { return Ok(None); }
    if total == 0 { return Ok(Some(Reason::Empty)); }
    if open == 0 { return Ok(Some(Reason::Finished)); }
    let idle: Option<u64> = db.query_row("SELECT o.since_ms FROM queue_idle_observations o JOIN project_playback_intent i ON i.project_id=o.project_id
        WHERE i.playing AND i.generation=o.generation AND i.project_id=?1", [&id], |r| r.get(0)).optional()?;
    Ok((idle.is_some_and(|since| now.saturating_sub(since) >= 60_000) || drain_pending(db,project)?).then_some(Reason::Idle))
}

fn drain_pending(db: &Connection, project: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_reviews r JOIN projects p ON p.id=r.project_id
        JOIN project_workspace_bindings w ON w.project_id=p.id JOIN project_playback_intent i ON i.project_id=p.id
        WHERE p.id=?1 AND r.outcome='draining' AND r.goals_revision=p.goals_revision AND r.graph_epoch=p.goals_graph_epoch
        AND r.binding_revision=json_extract(w.binding,'$.revision') AND i.playing AND i.generation=r.play_generation
        AND NOT EXISTS(SELECT 1 FROM workspace_supervision_reviews n WHERE n.project_id=p.id AND n.id>r.id AND n.outcome!='planning' AND json_extract(n.reason,'$.kind') IN ('idle','empty','finished')))",
        [project.to_string()], |r| r.get(0))?)
}

pub(super) fn blocks_claim(db:&Connection, project:Uuid)->Result<bool,StoreError> {
    if planner_owned_db(db,project)? { return Ok(true); }
    if drain_pending(db,project)? { return Ok(true); }
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_reviews r JOIN projects p ON p.id=r.project_id JOIN project_workspace_bindings w ON w.project_id=p.id
        WHERE p.id=?1 AND r.goals_revision=p.goals_revision AND r.graph_epoch=p.goals_graph_epoch
        AND r.evidence_epoch=p.supervision_epoch AND r.binding_revision=json_extract(w.binding,'$.revision')
        AND r.outcome='met' AND (NOT ?2 OR r.play_generation=(SELECT generation FROM project_playback_intent WHERE project_id=p.id)))",
        params![project.to_string(),completion_checks::configured(db,project)?], |r| r.get(0))?)
}

fn same_reason(db:&Connection, scope: Scope, reason:&Reason, now:u64)->Result<bool,StoreError> {
    let project = scope.project;
    match reason {
        Reason::Hourly { task,attempt,.. } | Reason::LoopHourly { task,attempt,.. } => {
            let iteration = match reason { Reason::LoopHourly {iteration,..} => Some(iteration), _ => None };
            Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id WHERE t.project_id=?1 AND t.id=?2 AND a.attempt_id=?3
                AND t.native_source_json IS NULL AND t.status='doing' AND t.execution_state='running' AND a.worker_cancelled=0 AND a.goal_scope_current
                AND a.worker_result IS NULL AND ((?4 IS NULL AND t.task_kind='standard')
                    OR (t.task_kind='agentic_loop' AND json_extract(t.loop_progress_json,'$.iteration')=?4
                        AND json_type(t.loop_progress_json,'$.iteration_elapsed_ms')='integer')))",
                params![project.to_string(),task.to_string(),attempt.to_string(),iteration],|r|r.get(0))?)
        }
        _ => Ok(quiescent_reason(db,project,now)?.as_ref().is_some_and(|current| std::mem::discriminant(current)==std::mem::discriminant(reason))),
    }
}

pub(super) fn current(db:&Connection,t:&Ticket,now:u64)->Result<bool,StoreError> {
    Ok(scope(db,t.scope.project)? == Some(t.scope) && crate::maintenance::get_db(db)?.operation_id.is_none()
        && crate::project_binding::require_ready_db(db,t.scope.project).is_ok() && same_reason(db,t.scope,&t.reason,now)?)
}

pub(super) fn reviewed(db:&Connection,t:&Ticket)->Result<bool,StoreError> {
    let s=t.scope;
    let hourly=matches!(t.reason,Reason::Hourly{..}|Reason::LoopHourly{..});
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_reviews WHERE project_id=?1 AND goals_revision=?2 AND binding_revision=?3 AND outcome!='assessing_hold'
        AND ((outcome='met' AND graph_epoch=?4 AND evidence_epoch=?5 AND (NOT ?9 OR play_generation=?7))
          OR (reason=?6 AND play_generation=?7 AND (?8 OR (graph_epoch=?4 AND evidence_epoch=?5)))))",
        params![s.project.to_string(),s.goals,s.binding,s.graph,s.evidence,t.key,s.generation,hourly,completion_checks::configured(db,s.project)?],|r|r.get(0))?)
}

// A hold grants no task authority. It can prompt one independent review of
// still-unmet goals, not another planner call after a failed or lost proposal.
// The original reason remains the live quiescence and external-check fence.
fn can_reassess(db:&Connection,t:&Ticket)->Result<bool,StoreError> {
    if !matches!(t.reason,Reason::Empty | Reason::Finished | Reason::Idle) { return Ok(false); }
    let s=t.scope;
    let original=serde_json::to_string(&t.reason).expect("supervision reason serializes");
    let eligible:bool=db.query_row("SELECT
        count(*) FILTER (WHERE play_generation=?6 AND reason=?7 AND outcome='held' AND remaining IS NULL)>0
        AND count(*) FILTER (WHERE outcome='assessing_hold' OR remaining IS NOT NULL)=0
        FROM workspace_supervision_reviews WHERE project_id=?1 AND goals_revision=?2 AND binding_revision=?3
        AND graph_epoch=?4 AND evidence_epoch=?5",
        params![s.project.to_string(),s.goals,s.binding,s.graph,s.evidence,s.generation,original],|r|r.get(0))?;
    Ok(eligible && (!protected(db,s.project)? ||
        (matches!(t.reason,Reason::Idle) && reconciliation_allowed(db,s.project)?)))
}

/// Spend the one read-only reassessment before dispatch, including across a
/// restart or another Play. Losing the answer creates no new authority.
pub(crate) fn begin_reassessment(path:&Path,t:&Ticket,now:u64)->Result<bool,StoreError> {
    let mut db=connect(path)?;
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !t.after_hold || !current(&tx,t,now)? || reviewed(&tx,t)? || planner_owned_db(&tx,t.scope.project)?
        || !can_reassess(&tx,t)? { return Ok(false); }
    append(&tx,t,"assessing_hold","Requested a read-only review of the remaining goals. No new work was queued.",None)?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn candidate(path:&Path,project:Uuid,clock:Option<Reason>,now:u64)->Result<Option<(Ticket,ProjectGoals)>,StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction()?;
    let Some(s) = scope(&tx,project)? else { return Ok(None) };
    if planner_owned_db(&tx,project)? {return Ok(None)}
    let Some(reason) = (match clock { Some(clock)=>Some(clock), None=>quiescent_reason(&tx,project,now)? }) else {return Ok(None)};
    let key = serde_json::to_string(&reason).expect("supervision reason serializes");
    let mut t = Ticket { scope:s, reason, key, after_hold:false };
    if reviewed(&tx,&t)? {
        if !can_reassess(&tx,&t)? { return Ok(None); }
        t.key=serde_json::to_string(&Reason::AfterHold).expect("supervision reason serializes");
        t.after_hold=true;
        if reviewed(&tx,&t)? { return Ok(None); }
    }
    if !current(&tx,&t,now)? { return Ok(None); }
    let goals=tx.query_row("SELECT goals FROM projects WHERE id=?1",[project.to_string()],|r|r.get(0))?;
    Ok(Some((t,ProjectGoals{goals,revision:s.goals})))
}

pub(crate) fn standard_clocks(path:&Path,project:Uuid,now:u64,hour_ms:u64)->Result<Vec<(Uuid,Uuid,u64)>,StoreError> {
    let db=connect(path)?;
    let mut stmt=db.prepare("SELECT t.id,a.attempt_id,(?2-t.attempt_started_ms)/?3 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
        WHERE t.project_id=?1 AND t.native_source_json IS NULL AND t.task_kind='standard' AND t.status='doing' AND t.execution_state='running'
        AND t.attempt_started_ms<=?2-?3 ORDER BY t.ordering_position")?;
    Ok(stmt.query_map(params![project.to_string(),now,hour_ms],|r|Ok((stored_uuid(row_text(r,0)?)?,stored_uuid(row_text(r,1)?)?,r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn require_current_task(db:&Connection,id:Uuid)->Result<(),StoreError> {
    if db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_retired WHERE task_id=?1)",[id.to_string()],|r|r.get::<_,bool>(0))? {
        return Err(StoreError::Conflict("A newer plan replaced this task. Create a new task for a new goal.".into()))
    }
    Ok(())
}

pub(crate) fn provisioning_candidates(path:&Path,project:Uuid)->Result<Vec<Task>,StoreError> {
    let db=connect(path)?;
    let mut stmt=db.prepare("SELECT id FROM queue_current_tasks WHERE project_id=?1 AND native_source_json IS NULL
        AND status!='done' AND task_kind IN ('standard','agentic_loop') ORDER BY ordering_position")?;
    stmt.query_map([project.to_string()],|r|stored_uuid(row_text(r,0)?))?
        .map(|id|get_connection_in(&db,project,id?)).collect()
}

pub(crate) fn hold_detail(path:&Path,t:&Ticket)->Result<Option<String>,StoreError>{
    let db=connect(path)?;
    let s=t.scope;
    if scope(&db,s.project)?!=Some(s) {return Ok(None)}
    Ok(db.query_row("SELECT detail FROM workspace_supervision_reviews WHERE project_id=?1 AND goals_revision=?2 AND binding_revision=?3
        AND graph_epoch=?4 AND evidence_epoch=?5 AND play_generation=?6 AND reason=?7 AND outcome='held' ORDER BY id DESC LIMIT 1",
        params![s.project.to_string(),s.goals,s.binding,s.graph,s.evidence,s.generation,t.key],|r|r.get(0)).optional()?)
}

pub(crate) fn suspend_idle(path:&Path,project:Uuid)->Result<(),StoreError> {
    connect(path)?.execute("DELETE FROM queue_idle_observations WHERE project_id=?1",[project.to_string()])?;
    Ok(())
}

pub(super) fn planner_owned_db(db:&Connection,p:Uuid)->Result<bool,StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_reviews WHERE project_id=?1 AND outcome IN ('planning','custody'))",[p.to_string()],|r|r.get(0))?)
}

pub(crate) fn planner_owned(path:&Path,p:Uuid)->Result<bool,StoreError> {planner_owned_db(&connect(path)?,p)}

pub(crate) fn uncertain_planner(path:&Path,id:i64,why:&str)->Result<(),StoreError> {
    connect(path)?.execute("UPDATE workspace_supervision_reviews SET outcome='custody',detail=?2 WHERE id=?1 AND outcome='planning'",params![id,why])?;
    Ok(())
}

/// Only after the executor acknowledges its existing project/global close.
/// The spent reservation remains history; this does not replay it or start Play.
pub(crate) fn planner_closed(path:&Path,p:Option<Uuid>)->Result<(),StoreError> {
    connect(path)?.execute("UPDATE workspace_supervision_reviews SET outcome='held',detail='Planner ownership closed without graph admission; reservation remains spent.'
        WHERE outcome IN ('planning','custody') AND (?1 IS NULL OR project_id=?1)",[p.map(|p|p.to_string())])?;
    Ok(())
}

pub(super) fn protected(db:&Connection,p:Uuid)->Result<bool,StoreError> {
    let id=p.to_string();
    if admission_barrier(db,p,false)? { return Ok(true); }
    // Both model and external-check paths must recheck the dispatch history
    // at commitment, including the exact parent of a diagnostic readback.
    if db.query_row("SELECT
        EXISTS(SELECT 1 FROM connection_task_attempts a JOIN tasks t ON t.id=a.task_id
            WHERE t.project_id=?1 AND t.native_source_json IS NULL AND json_extract(a.effect_checkpoint_json,'$.class')='unknown_dispatch')
        OR EXISTS(SELECT 1 FROM task_goal_attempts g JOIN tasks t ON t.id=g.task_id
            WHERE t.project_id=?1 AND t.native_source_json IS NULL AND (g.imported OR g.replay_pending
            OR json_extract(g.effect_checkpoint_json,'$.class')='unknown_dispatch'
            OR (json_extract(g.effect_checkpoint_json,'$.class')='committed_action' AND (g.disposition!='achieved' OR NOT g.execution_succeeded)
                AND NOT (g.disposition='diagnostic_scheduled' AND EXISTS(SELECT 1 FROM task_goal_attempts child
                    WHERE child.task_id=g.task_id AND child.parent_attempt_id=g.attempt_id AND NOT child.imported
                    AND child.diagnostic_readback AND child.execution_succeeded AND child.disposition='achieved'
                    AND json_extract(child.report_json,'$.outcome')='succeeded')))))", [&id], |r|r.get::<_,bool>(0))? {
        return Ok(true);
    }
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM queue_current_tasks t WHERE t.project_id=?1 AND t.native_source_json IS NULL
          AND ((t.status='done' AND (t.execution_state='failed' OR EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=t.id
              AND g.sequence=(SELECT max(sequence) FROM task_goal_attempts WHERE task_id=t.id) AND (g.imported OR g.disposition!='achieved'))))
          OR (t.status!='done' AND (t.status!='todo' OR t.execution_state!='idle' OR t.task_kind!='standard' OR t.trigger_mode!='fifo' OR t.agent_id IS NOT NULL OR t.task_config_json IS NOT NULL
            OR t.images_json!='[]' OR t.prerequisite_ids_json!='[]' OR t.execution_output IS NOT NULL OR t.execution_error IS NOT NULL
            OR EXISTS(SELECT 1 FROM connections WHERE project_id=?1) OR EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=t.id)
            OR EXISTS(SELECT 1 FROM tasks dependent,json_each(dependent.prerequisite_ids_json) edge
                      WHERE dependent.project_id=t.project_id AND edge.value=t.id)
            OR EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=t.id) OR EXISTS(SELECT 1 FROM task_context_spaces WHERE task_id=t.id)
            OR EXISTS(SELECT 1 FROM native_runtime_task_deletions WHERE task_id=t.id) OR EXISTS(SELECT 1 FROM presence_deferred_tasks WHERE task_id=t.id)
            OR EXISTS(SELECT 1 FROM connection_queue_skips WHERE task_id=t.id)))))",[id],|r|r.get(0))?)
}

fn admission_barrier(db:&Connection,p:Uuid,readback:bool)->Result<bool,StoreError> {
    if exclusive_work_db(db,p)? || crate::routing::has_pending_db_in(db,p)? { return Ok(true); }
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM shared_questions WHERE project_id=?1 AND status='pending')
        OR EXISTS(SELECT 1 FROM queue_idle_observations o JOIN project_playback_intent i ON i.project_id=o.project_id AND i.generation=o.generation
            WHERE o.project_id=?1 AND o.stage NOT IN ('unknown','admission_barrier') AND i.playing
              AND NOT (?2 AND o.stage='needs_attention'))
        OR EXISTS(SELECT 1 FROM queue_current_tasks t JOIN managed_agents m ON m.id=t.agent_id AND m.project_id=t.project_id
            WHERE t.project_id=?1 AND t.native_source_json IS NULL AND (m.paused OR m.deleted))
        OR EXISTS(SELECT 1 FROM workspace_supervision_lost_history l JOIN projects p ON p.id=l.project_id WHERE p.id=?1 AND
            (p.goals_revision=l.goals_revision OR NOT EXISTS(SELECT 1 FROM tasks t WHERE t.project_id=p.id AND t.native_source_json IS NULL)))
        OR EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=?1)
        OR EXISTS(SELECT 1 FROM tasks t JOIN task_worker_incidents i ON i.task_id=t.id WHERE t.project_id=?1 AND i.resolved_ms IS NULL)
        OR EXISTS(SELECT 1 FROM tasks t JOIN connection_task_admissions a ON a.task_id=t.id WHERE t.project_id=?1)
        ",params![p.to_string(),readback],|r|r.get(0))?)
}

// Only an exhausted, exact diagnostic lineage can justify an independent
// readback. It cannot retire, reassign, retry or satisfy the blocked graph.
pub(crate) fn reconciliation_allowed(db:&Connection,p:Uuid)->Result<bool,StoreError> {
    if completion_checks::configured(db,p)? || admission_barrier(db,p,true)? { return Ok(false); }
    Ok(db.query_row("SELECT EXISTS(
        SELECT 1 FROM queue_idle_observations o
        JOIN project_playback_intent i ON i.project_id=o.project_id AND i.generation=o.generation AND i.playing
        JOIN queue_current_tasks t ON t.project_id=o.project_id AND t.id=o.task_id
        JOIN task_goal_attempts d ON d.task_id=t.id AND d.sequence=(SELECT max(sequence) FROM task_goal_attempts WHERE task_id=t.id)
        JOIN task_goal_attempts g ON g.task_id=t.id AND g.attempt_id=d.parent_attempt_id AND g.replay_attempt_id=d.attempt_id
        JOIN connection_task_attempts a ON a.task_id=t.id AND a.attempt_id=d.attempt_id
        WHERE o.project_id=?1 AND o.stage='needs_attention' AND t.status='todo' AND t.execution_state='failed'
          AND a.goal_scope_current AND a.goal_play_armed AND a.goal_play_generation=i.generation AND NOT a.worker_cancelled
          AND g.disposition='diagnostic_scheduled' AND NOT g.imported AND NOT g.replay_pending
          AND json_extract(g.effect_checkpoint_json,'$.class')='unknown_dispatch'
          AND d.disposition='waiting' AND NOT d.imported AND NOT d.replay_pending AND d.diagnostic_readback=0)
        AND NOT EXISTS(SELECT 1 FROM connections WHERE project_id=?1)
        AND NOT EXISTS(SELECT 1 FROM queue_current_tasks t WHERE t.project_id=?1 AND t.native_source_json IS NULL
          AND (t.status='doing' OR t.execution_state='running' OR t.task_kind!='standard' OR t.trigger_mode!='fifo'
            OR EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=t.id AND (g.imported OR g.replay_pending))
            OR EXISTS(SELECT 1 FROM presence_deferred_tasks WHERE task_id=t.id)
            OR EXISTS(SELECT 1 FROM connection_queue_skips WHERE task_id=t.id)))
        AND NOT EXISTS(SELECT 1 FROM workspace_supervision_reviews r JOIN projects p ON p.id=r.project_id
          WHERE r.project_id=?1 AND r.goals_revision=p.goals_revision AND r.outcome='appended')",
        [p.to_string()],|r|r.get(0))?)
}

fn append_allowed(db:&Connection,t:&Ticket)->Result<bool,StoreError> {
    Ok(t.after_hold && matches!(t.reason,Reason::Idle) && reconciliation_allowed(db,t.scope.project)?)
}

// Derive the tool restriction from durable admission, never from model text.
pub(crate) fn readback_task(path:&Path,task:&Task)->Result<bool,StoreError> {
    Ok(connect(path)?.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_created c
        JOIN workspace_supervision_reviews r ON r.id=c.review_id
        WHERE c.task_id=?1 AND r.project_id=?2 AND r.outcome='appended')",
        params![task.id.to_string(),task.project_id.to_string()],|r|r.get(0))?)
}

pub(super) fn append(db:&Connection,t:&Ticket,outcome:&str,detail:&str,remaining:Option<&str>)->Result<i64,StoreError> {
    let s=t.scope;
    db.execute("INSERT INTO workspace_supervision_reviews(project_id,goals_revision,graph_epoch,evidence_epoch,binding_revision,play_generation,reason,outcome,detail,remaining)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![s.project.to_string(),s.goals,s.graph,s.evidence,s.binding,s.generation,t.key,outcome,detail,remaining])?;
    Ok(db.last_insert_rowid())
}

pub(crate) fn finish(path:&Path,t:&Ticket,mut outcome:&str,mut detail:&str)->Result<bool,StoreError>{
    let mut db=connect(path)?; let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if reviewed(&tx,t)? || !current(&tx,t,crate::execution_support::now_ms())? {return Ok(false)}
    if t.after_hold && outcome!="held" {
        outcome="held"; detail="A post-hold review may only propose new remaining work or retain the hold.";
    }
    // A progress model cannot settle an externally checked objective, even on
    // another trigger (idle, empty or hourly) or through an earlier assessment.
    if matches!(outcome, "met" | "draining") && completion_checks::configured(&tx,t.scope.project)? {
        outcome="held"; detail="Only the enrolled external completion checker can settle this objective.";
    }
    if outcome=="met" && protected(&tx,t.scope.project)? { outcome="held"; detail="Existing authority, decisions or unverified effects prevent settlement."; }
    append(&tx,t,outcome,detail,None)?; tx.commit()?; Ok(true)
}

pub(super) fn checked_repair_spent(db: &Connection, project: Uuid, goals: u64, digest: &str) -> Result<bool, StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_checked_repairs
        WHERE project_id=?1 AND goals_revision=?2 AND candidate_sha256=?3)",
        params![project.to_string(),goals,digest], |r|r.get(0))?)
}

/// Spend the planner call before native dispatch. A lost return is not a fresh grant.
pub(crate) fn reserve(path:&Path,t:&Ticket,remaining:&str)->Result<Option<i64>,StoreError>{
    let mut db=connect(path)?; let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if reviewed(&tx,t)? || !current(&tx,t,crate::execution_support::now_ms())? {return Ok(None)}
    if planner_owned_db(&tx,t.scope.project)? {return Ok(None)}
    let s=t.scope;
    let digest = if completion_checks::configured(&tx, s.project)? {
        let digest = completion_checks::failed_current(&tx,t)?;
        if digest.is_none() && (matches!(t.reason, Reason::Finished) || completion_checks::has_candidate_db(&tx,s.project)?) {
            return Ok(None);
        }
        digest
    } else { None };
    let exhausted:bool=tx.query_row("SELECT count(*)>=3 OR count(*) FILTER (WHERE lower(trim(remaining))=lower(trim(?4)))>0 FROM workspace_supervision_reviews
        WHERE project_id=?1 AND goals_revision=?2 AND binding_revision=?3 AND remaining IS NOT NULL",params![s.project.to_string(),s.goals,s.binding,remaining],|r|r.get(0))?;
    let no_progress:bool=tx.query_row("WITH last AS (SELECT max(id) AS id FROM workspace_supervision_reviews WHERE project_id=?1 AND goals_revision=?2 AND binding_revision=?3 AND outcome IN ('replaced','appended'))
        SELECT id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM workspace_supervision_created c JOIN task_goal_attempts g ON g.task_id=c.task_id
          WHERE c.review_id=last.id AND g.disposition='achieved' AND g.execution_succeeded AND NOT g.imported) FROM last",
        params![s.project.to_string(),s.goals,s.binding],|r|r.get(0))?;
    let spent = match digest.as_deref() {
        Some(digest) => checked_repair_spent(&tx,s.project,s.goals,digest)?,
        None => false,
    };
    let id=if spent || exhausted || no_progress || (protected(&tx,s.project)? && !append_allowed(&tx,t)?) {
        append(&tx,t,"held","Planning is on hold. The work is protected, the candidate or remaining work was already tried, or the three-plan limit was reached.",None)?; None
    } else {
        let id = append(&tx,t,"planning","Requested a proposal only. No new tasks were queued.",Some(remaining))?;
        if let Some(digest) = digest {
            tx.execute("INSERT INTO workspace_supervision_checked_repairs(project_id,goals_revision,candidate_sha256,review_id)
                VALUES (?1,?2,?3,?4)", params![s.project.to_string(),s.goals,digest,id])?;
        }
        Some(id)
    };
    tx.commit()?; Ok(id)
}

pub(crate) fn resolve_plan(path:&Path,t:&Ticket,id:i64,tasks:&[Task],detail:&str)->Result<bool,StoreError>{
    let mut db=connect(path)?; let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let s=t.scope;
    let reserved:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workspace_supervision_reviews WHERE id=?1 AND project_id=?2 AND reason=?3 AND outcome='planning' AND play_generation=?4 AND goals_revision=?5 AND graph_epoch=?6 AND evidence_epoch=?7 AND binding_revision=?8)",
        params![id,s.project.to_string(),t.key,s.generation,s.goals,s.graph,s.evidence,s.binding],|r|r.get(0))?;
    if !reserved {return Ok(false)}
    // Retiring our reservation on stale evidence is not authority to change the board.
    let current=current(&tx,t,crate::execution_support::now_ms())?;
    let additive=current && append_allowed(&tx,t)?;
    let mut held=!current || tasks.is_empty() || if additive {
        tasks.len()!=1 || tasks[0].task_config.is_some()
    } else { protected(&tx,s.project)? };
    let mut titles=HashSet::new();
    let mut descriptions=HashSet::new();
    for task in tasks {
        let duplicate:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM queue_current_tasks WHERE project_id=?1 AND native_source_json IS NULL
            AND (lower(trim(title))=lower(trim(?2)) OR (length(trim(?3))>0 AND lower(trim(description))=lower(trim(?3)))))",
            params![s.project.to_string(),task.title,task.description],|r|r.get(0))?;
        held |= duplicate || !titles.insert(task.title.trim().to_lowercase()) || task.project_id!=s.project || task.task_kind!=TaskKind::Standard || task.native_source.is_some()
            || task.description.as_deref().is_some_and(|d| !d.trim().is_empty() && !descriptions.insert(d.trim().to_lowercase()))
            || task.agent_id.is_some() || !task.prerequisite_ids.is_empty() || task.trigger_mode!=TaskTriggerMode::Fifo || !task.images.is_empty();
    }
    if !held && !additive {
        // Only never-admitted, unprotected FIFO rows reach this branch. Keep
        // them and their history visible; never represent supersession as success.
        tx.execute("INSERT INTO workspace_supervision_retired(task_id,review_id,original_trigger)
            SELECT id,?2,trigger_mode FROM tasks WHERE project_id=?1 AND native_source_json IS NULL AND status!='done' AND id NOT IN (SELECT task_id FROM workspace_supervision_retired)",params![s.project.to_string(),id])?;
        tx.execute("UPDATE tasks SET trigger_mode='connection_only',status='todo',execution_error='Superseded before execution by a verified remaining-goal graph; no work was performed.'
            WHERE id IN (SELECT task_id FROM workspace_supervision_retired WHERE review_id=?1)",[id])?;
    }
    if !held {
        insert_prepared_db(&tx,tasks)?;
        for task in tasks {
            tx.execute("INSERT INTO workspace_supervision_created(task_id,review_id) VALUES(?1,?2)",params![task.id.to_string(),id])?;
        }
    }
    let detail=if !current {"The workspace data or playback state changed. Trackr discarded the outdated proposal."}
        else if held && !tasks.is_empty() {"The proposed plan conflicts with existing work or would start work that isn't allowed."}
        else {detail};
    let outcome=if held {"held"} else if additive {"appended"} else {"replaced"};
    tx.execute("UPDATE workspace_supervision_reviews SET outcome=?2,detail=?3 WHERE id=?1",params![id,outcome,detail])?;
    tx.commit()?; Ok(!held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::WorkspaceGoalOutcome;
    use crate::execution_support::now_ms;
    const P:Uuid=DEFAULT_PROJECT_ID;

    fn fixture()->(tempfile::TempDir,PathBuf) {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("supervision.sqlite");
        test_initialize(&path).unwrap();
        set_project_goals(&path,P,UpdateProjectGoals{goals:"Build and verify the parser".into(),expected_revision:0}).unwrap();
        let stamp=workspace_goals::snapshot(&path,P).unwrap().stamp;
        workspace_goals::finish(&path,P,stamp,&WorkspaceGoalOutcome::Valid).unwrap();
        set_playback_intent(&path,P,true).unwrap(); (dir,path)
    }
    fn input(title:&str)->CreateTask {
        serde_json::from_value(serde_json::json!({"title":title,"model":"provider/model"})).unwrap()
    }
    fn next(p:&Path)->Ticket {candidate(p,P,None,now_ms()).unwrap().unwrap().0}
    fn done(p:&Path,title:&str)->Task {
        let task=create_in(p,P,input(title)).unwrap();
        let claimed=claim_task_in(p,P,false).unwrap().unwrap();
        assert_eq!(claimed.id,task.id);
        let report=GoalReport{outcome:GoalOutcome::Succeeded,reason:"Built".into(),evidence:"Verified build receipt".into(),replay_safe:false};
        finish_queue_execution_in(p,P,task.id,claimed.execution_attempt.unwrap(),true,"build receipt",None,&[],false,false,Some(&report)).unwrap().unwrap()
    }

    #[test]
    fn held_scope_gets_one_repair_only_review_even_across_restart_and_play() {
        let (_dir,p)=fixture();
        let task=done(&p,"Archive once");
        let first=next(&p);
        assert!(!first.after_hold);
        assert!(finish(&p,&first,"held","No verified answer").unwrap());
        let second=next(&p);
        assert!(second.after_hold);
        assert!(begin_reassessment(&p,&second,now_ms()).unwrap());
        assert!(!begin_reassessment(&p,&second,now_ms()).unwrap());
        test_initialize(&p).unwrap();
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        assert!(finish(&p,&second,"met","A changed opinion is not evidence").unwrap());
        assert!(hold_detail(&p,&second).unwrap().is_some());
        assert!(!blocks_claim(&connect(&p).unwrap(),P).unwrap());
        set_playback_intent(&p,P,false).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        let next_play=next(&p);
        assert!(finish(&p,&next_play,"held","No change").unwrap());
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        assert_eq!(goal_attempts_in(&p,P,task.id).unwrap().len(),1);
    }

    #[test]
    fn held_unknown_dispatch_is_not_a_replacement_or_settlement_grant() {
        let (_dir,p)=fixture();
        let task=done(&p,"Publish");
        let ticket=next(&p);
        connect(&p).unwrap().execute("UPDATE task_goal_attempts SET effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}' WHERE task_id=?1",
            [task.id.to_string()]).unwrap();
        assert!(finish(&p,&ticket,"met","Ignore original dispatch").unwrap());
        assert!(hold_detail(&p,&ticket).unwrap().is_some());
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        assert!(!blocks_claim(&connect(&p).unwrap(),P).unwrap());
        assert_eq!(goal_attempts_in(&p,P,task.id).unwrap()[0].checkpoint,Some(EffectClass::UnknownDispatch));
    }

    #[test]
    fn checked_repair_is_spent_before_dispatch_and_not_renewed_by_play_or_digest_aba() {
        use crate::{completion_checks::Verdict, types::SubmitCompletionCandidate};
        use completion_checks::{enroll, submit, prepare, complete, Enrollment, CheckAction};
        let dir=tempfile::tempdir().unwrap();
        let p=dir.path().join("checked.sqlite");
        test_initialize(&p).unwrap();
        set_project_goals(&p,P,UpdateProjectGoals{goals:"Validate the produced artifact".into(),expected_revision:0}).unwrap();
        enroll(&p,&[Enrollment {project_id:P,goals_revision:1,checker_id:"checker".into(),
            criteria:"Exact expected format".into(),authority_sha256:"ab".repeat(32)}]).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        let task=done(&p,"Publish once");
        let receipts=goal_attempts_in(&p,P,task.id).unwrap();
        let a="a".repeat(64);
        let b="b".repeat(64);
        let put=|expected:Option<&str>, digest:&str| submit(&p,P,SubmitCompletionCandidate {expected_goals_revision:1,
            expected_candidate_sha256:expected.map(str::to_owned),candidate_sha256:digest.into()}).unwrap();
        let dispatch=|t:&Ticket| {
            let CheckAction::Dispatch(req)=prepare(&p,t,now_ms()).unwrap() else { panic!("expected checker only") };
            req
        };
        let t=next(&p);
        assert!(matches!(prepare(&p,&t,now_ms()).unwrap(),CheckAction::Wait));
        assert!(finish(&p,&t,"met","Worker says it passed").unwrap());
        assert!(hold_detail(&p,&t).unwrap().is_some());
        put(None,&a);
        let first=next(&p);
        let obsolete=dispatch(&first);
        put(Some(&a),&b);
        put(Some(&b),&a);
        assert!(!complete(&p,&first,&obsolete,Verdict::Passed,"Old pass",now_ms()).unwrap());
        let t=next(&p);
        let req=dispatch(&t);
        assert!(complete(&p,&t,&req,Verdict::Failed,"Bad header",now_ms()).unwrap());
        let id=reserve(&p,&t,"Correct the header only").unwrap().unwrap();
        // A crash/stop or changed evidence is not permission to repeat a planner
        // call or run an old proposal for the same immutable candidate.
        set_playback_intent(&p,P,false).unwrap();
        put(Some(&a),&b);
        put(Some(&b),&a);
        set_playback_intent(&p,P,true).unwrap();
        assert!(!resolve_plan(&p,&t,id,&[prepare_task_in(&p,P,input("Late change")).unwrap()],"Old approval").unwrap());
        let t=next(&p);
        let req=dispatch(&t);
        assert!(complete(&p,&t,&req,Verdict::Failed,"Header still bad",now_ms()).unwrap());
        assert!(reserve(&p,&t,"A paraphrase of the already spent repair").unwrap().is_none());
        assert_eq!(list_in(&p,P).unwrap().len(),1);
        assert_eq!(goal_attempts_in(&p,P,task.id).unwrap(),receipts);
    }
    #[test]
    fn empty_settlement_survives_play_and_stale_turns_cannot_commit() {
        let (_dir,p)=fixture();
        let stale=next(&p);
        assert!(matches!(stale.reason,Reason::Empty));
        let id=reserve(&p,&stale,"Create only missing parser").unwrap().unwrap();
        set_playback_intent(&p,P,false).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        let proposal=prepare_task_in(&p,P,input("obsolete work")).unwrap();
        assert!(!resolve_plan(&p,&stale,id,&[proposal],"late approval").unwrap());
        assert!(list_in(&p,P).unwrap().is_empty());
        assert!(!finish(&p,&stale,"met","late").unwrap());
        let t=next(&p);
        assert!(finish(&p,&t,"met","Independent success").unwrap());
        assert!(!finish(&p,&t,"met","duplicate").unwrap());
        set_playback_intent(&p,P,false).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        assert!(playback_intent(&p,P).unwrap());
        create_in(&p,P,input("User-authored graph change")).unwrap();
        assert!(claim_task_in(&p,P,false).unwrap().is_some());
    }
    #[test]
    fn fresh_remaining_plan_preserves_receipts_and_duplicate_effect_is_rejected() {
        let (_dir,p)=fixture();
        let prev=done(&p,"Publish artifact");
        let history=goal_attempts_in(&p,P,prev.id).unwrap();
        let t=next(&p);
        assert!(matches!(t.reason,Reason::Finished));
        let id=reserve(&p,&t,"Only verify the artifact").unwrap().unwrap();
        let replay=prepare_task_in(&p,P,input("Publish artifact")).unwrap();
        assert!(!resolve_plan(&p,&t,id,&[replay],"incorrect approval").unwrap());
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        set_playback_intent(&p,P,false).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        let t=next(&p);
        let id=reserve(&p,&t,"Check the artifact digest without republishing").unwrap().unwrap();
        let verification=prepare_task_in(&p,P,input("Verify digest")).unwrap();
        assert!(resolve_plan(&p,&t,id,std::slice::from_ref(&verification),"Verified remainder").unwrap());
        assert!(!resolve_plan(&p,&t,id,&[verification.clone()],"second return").unwrap());
        assert_eq!(get_in(&p,P,prev.id).unwrap().execution_output,prev.execution_output);
        assert_eq!(goal_attempts_in(&p,P,prev.id).unwrap(),history);
        assert_eq!(claim_task_in(&p,P,false).unwrap().unwrap().id,verification.id);
    }
    #[test]
    fn continuous_idle_requires_sixty_seconds_and_user_gates_survive_repair() {
        let (_dir,p)=fixture();
        let mut guarded=input("Wait for authored traversal");
        guarded.trigger_mode=TaskTriggerMode::ConnectionOnly;
        let original=create_in(&p,P,guarded).unwrap();
        assert!(claim_task_in(&p,P,false).unwrap().is_none());
        let observation=idle::observe(&p,P).unwrap().unwrap();
        assert!(candidate(&p,P,None,observation.since_ms+59_999).unwrap().is_none());
        let t=candidate(&p,P,None,observation.since_ms+60_000).unwrap().unwrap().0;
        connect(&p).unwrap().execute("UPDATE queue_idle_observations SET since_ms=?1",[now_ms()-60_001]).unwrap();
        assert!(reserve(&p,&t,"Bypass route").unwrap().is_none());
        assert_eq!(get_in(&p,P,original.id).unwrap().trigger_mode,TaskTriggerMode::ConnectionOnly);
        assert!(claim_task_in(&p,P,false).unwrap().is_none());
    }
    #[test]
    fn ledger_rejects_a_loop_total_and_deduplicates_the_current_iteration() {
        let (_dir,p)=fixture();
        let mut work=input("Loop");
        work.task_kind=TaskKind::AgenticLoop;
        work.task_config=Some(TaskConfig::AgenticLoop{
            loop_pattern:crate::types::AgenticLoopPattern::Autonomous,end_condition:"Artifact is ready".into(),
            time_limit_minutes:180,max_iterations:10,poll_interval_seconds:None,verification_command:None,
            verification_timeout_seconds:None,fallback_agent:None,fallback_model:None,escalate_after_iterations:None,
        });
        let task=create_in(&p,P,work).unwrap().id;
        let attempt=claim_task_in(&p,P,false).unwrap().unwrap().execution_attempt.unwrap();
        let sample=|iteration,iteration_elapsed_ms|assert!(save_loop_progress(&p,P,task,attempt,LoopProgress{
            iteration,elapsed_ms:7_200_000,iteration_elapsed_ms
        }).unwrap());
        let ticket=|reason|candidate(&p,P,Some(reason),now_ms()).unwrap();
        let iteration=|iteration|Reason::LoopHourly{task,attempt,iteration,hour:1};
        sample(1,None);
        assert!(ticket(Reason::Hourly{task,attempt,hour:2}).is_none());
        assert!(ticket(iteration(1)).is_none());
        sample(1,Some(3_600_000));
        let t=ticket(iteration(1)).unwrap().0;
        assert!(finish(&p,&t,"continue","On track").unwrap());
        assert!(ticket(iteration(1)).is_none());
        assert!(ticket(Reason::Hourly{task,attempt,hour:2}).is_none());
        sample(2,Some(3_600_000));
        assert!(ticket(iteration(1)).is_none());
        assert!(ticket(iteration(2)).is_some());
    }

    #[test]
    fn hourly_repair_drains_exact_attempt_then_rechecks_before_replacing() {
        let (_dir,p)=fixture();
        let running=create_in(&p,P,input("Stage one")).unwrap();
        let obsolete=create_in(&p,P,input("Old untouched plan")).unwrap();
        let attempt=claim_task_in(&p,P,false).unwrap().unwrap().execution_attempt.unwrap();
        let start=now_ms()-7_200_000;
        connect(&p).unwrap().execute("UPDATE tasks SET attempt_started_ms=?2 WHERE id=?1",params![running.id.to_string(),start]).unwrap();
        assert!(standard_clocks(&p,P,start+3_599_999,3_600_000).unwrap().is_empty());
        assert_eq!(standard_clocks(&p,P,start+7_200_000,3_600_000).unwrap(),[(running.id,attempt,2)]);
        let reason=Reason::Hourly{task:running.id,attempt,hour:2};
        let t=candidate(&p,P,Some(reason.clone()),now_ms()).unwrap().unwrap().0;
        assert!(finish(&p,&t,"draining","Recheck at a safe boundary").unwrap());
        assert!(candidate(&p,P,Some(reason),now_ms()).unwrap().is_none());
        assert!(execution_attempt_current(&p,&running,attempt).unwrap());
        finish_execution(&p,running.id,attempt,true,"First stage receipt",None,&[],false).unwrap();
        assert!(claim_task_in(&p,P,false).unwrap().is_none());
        let t=next(&p);
        assert!(matches!(t.reason,Reason::Idle));
        let id=reserve(&p,&t,"Only the new remaining step").unwrap().unwrap();
        let fresh=prepare_task_in(&p,P,input("New remaining step")).unwrap();
        assert!(resolve_plan(&p,&t,id,std::slice::from_ref(&fresh),"No repeated effects").unwrap());
        let retired=get_in(&p,P,obsolete.id).unwrap();
        assert_ne!(retired.status,Status::Done);
        assert_eq!(retired.execution_state,ExecutionState::Idle);
        assert_eq!(retired.trigger_mode,TaskTriggerMode::ConnectionOnly);
        test_initialize(&p).unwrap();
        assert!(require_current_task(&connect(&p).unwrap(),obsolete.id).is_err());
        assert!(!provisioning_candidates(&p,P).unwrap().iter().any(|t|t.id==obsolete.id));
        assert_eq!(claim_task_in(&p,P,false).unwrap().unwrap().id,fresh.id);
    }

    #[test]
    fn unknown_planner_custody_and_deleted_effects_never_become_new_authority() {
        let (_dir,p)=fixture();
        let empty=next(&p);
        let id=reserve(&p,&empty,"First scoped proposal").unwrap().unwrap();
        uncertain_planner(&p,id,"No native cleanup receipt").unwrap();
        set_playback_intent(&p,P,false).unwrap();
        set_playback_intent(&p,P,true).unwrap();
        assert!(planner_owned(&p,P).unwrap());
        assert!(blocks_claim(&connect(&p).unwrap(),P).unwrap());
        assert!(candidate(&p,P,None,now_ms()).unwrap().is_none());
        planner_closed(&p,Some(P)).unwrap();
        assert!(!planner_owned(&p,P).unwrap());
        let effect=done(&p,"Publish once");
        let finished=next(&p);
        delete_in(&p,P,effect.id).unwrap();
        assert!(!finish(&p,&finished,"met","Deleted evidence").unwrap());
        assert!(reserve(&p,&next(&p),"Publish it again").unwrap().is_none());
        assert!(list_in(&p,P).unwrap().is_empty());
    }
}
