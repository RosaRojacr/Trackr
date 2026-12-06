//! Repair a derived decision index, never create a grant or evaluate a choice.
//! The current revision, immutable terminal event, source attempt and still-unconsumed
//! selected grant must independently agree. Invalid or stale evidence stays held.
use super::*;

pub(super) fn initialize(db: &Db) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS routing_projection_recoveries(
        decision_id TEXT PRIMARY KEY REFERENCES connection_decisions(id) ON DELETE CASCADE,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, attempt_id TEXT NOT NULL,
        connection_id TEXT NOT NULL, revision INTEGER NOT NULL, event INTEGER NOT NULL,
        prior_status TEXT NOT NULL, repaired_ms INTEGER, UNIQUE(task_id,attempt_id));")
}

/// This is a witness, not another routing algorithm. Never reconstruct a choice,
/// even an unconditional one, from the current board or a missing grant.
fn witness(db: &Db, project: Uuid, decision: &str) -> Result<Option<(String,String,String,i64,i64,String)>> {
    Ok(db.query_row("SELECT t.id,a.attempt_id,c.id,c.revision,e.sequence,d.status
        FROM connection_decisions d JOIN connections c ON c.id=d.connection_id
        JOIN connection_decision_events e ON e.sequence=(SELECT MAX(sequence) FROM connection_decision_events WHERE decision_id=d.id)
        JOIN connection_revisions v ON v.id=c.id AND v.revision=c.revision
        JOIN tasks t ON t.id=json_extract(d.snapshot,'$.source.task_id') AND t.project_id=c.project_id
        JOIN connection_task_attempts a ON a.task_id=t.id AND a.attempt_id=json_extract(d.snapshot,'$.source_attempt_id')
        WHERE c.project_id=?1 AND d.id=?2 AND c.enabled AND c.revision=json_extract(d.snapshot,'$.revision')
        AND json_extract(v.snapshot,'$.configuration.source.task_id')=t.id AND json_extract(c.source,'$.task_id')=t.id
        AND e.snapshot=d.snapshot AND json_extract(d.snapshot,'$.id')=d.id AND json_extract(d.snapshot,'$.connection_id')=c.id
        AND d.returned_evaluation IS NULL AND d.status IN ('waiting','evaluating') AND json_extract(d.snapshot,'$.status')='resolved'
        AND t.native_source_json IS NULL AND t.status='done' AND t.execution_state='succeeded'
        AND EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=t.id AND g.attempt_id=a.attempt_id AND g.disposition='achieved' AND NOT g.imported)
        AND EXISTS(SELECT 1 FROM connection_task_admissions g JOIN tasks dest ON dest.id=g.task_id
            WHERE g.decision_id=d.id AND g.choice_id=json_extract(d.snapshot,'$.choice') AND dest.project_id=c.project_id AND dest.status IN ('todo','doing') AND dest.execution_state='idle')
        AND NOT EXISTS(SELECT 1 FROM connection_decisions other JOIN connections k ON k.id=other.connection_id
            WHERE k.project_id=c.project_id AND other.id!=d.id AND other.status NOT IN ('resolved','cancelled'))
        AND NOT EXISTS(SELECT 1 FROM tasks busy WHERE busy.project_id=c.project_id AND busy.native_source_json IS NULL AND busy.execution_state='running')",
        params![project.to_string(),decision],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?)
}

pub(crate) fn observe(path: &Path, project: Uuid, decision: Uuid) -> Result<Option<(Task,Uuid)>> {
    let mut conn=connect(path)?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let decision=decision.to_string();
    let Some((task,attempt,connection,revision,event,status))=witness(&tx,project,&decision)? else {return Ok(None)};
    let now=crate::execution_support::now_ms();
    tx.execute("INSERT INTO task_worker_incidents(task_id,attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,progress,play_generation,retry_spent,escalated_ms)
        SELECT ?1,?2,?3,?3,?3,'Resolved decision conflicts with its lookup index','routing_projection','Original event and selected grant remain durable; no new choice authorized.',
            'Waiting for revision-checked index repair',generation,0,?3 FROM project_playback_intent WHERE project_id=?4 AND playing
        ON CONFLICT(task_id,attempt_id) DO NOTHING",params![task,attempt,now,project.to_string()])?;
    tx.execute("INSERT INTO routing_projection_recoveries(decision_id,task_id,attempt_id,connection_id,revision,event,prior_status)
        SELECT ?1,?2,?3,?4,?5,?6,?7 WHERE EXISTS(SELECT 1 FROM task_worker_incidents WHERE task_id=?2 AND attempt_id=?3 AND observation='routing_projection' AND resolved_ms IS NULL)
        ON CONFLICT DO NOTHING",params![decision,task,attempt,connection,revision,event,status])?;
    let id=task.parse().map_err(|_|invalid("Invalid routing recovery task identity"))?;
    let result=store::get_connection_in(&tx,project,id).map_err(|e|conflict(e.to_string()))?;
    let attempt=attempt.parse().map_err(|_|invalid("Invalid routing recovery attempt identity"))?;
    tx.commit()?;Ok(Some((result,attempt)))
}

/// Called within the authenticated owner's already-fenced action transaction.
pub(crate) fn repair(db:&Db,project:Uuid,task:Uuid,attempt:Uuid) -> Result<bool> {
    let record=db.query_row("SELECT decision_id,connection_id,revision,event,prior_status FROM routing_projection_recoveries
        WHERE task_id=?1 AND attempt_id=?2 AND repaired_ms IS NULL",params![task.to_string(),attempt.to_string()],|r|
        Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,String>(4)?))).optional()?;
    let Some((id,connection,revision,event,status))=record else{return Ok(false)};
    if witness(db,project,&id)?!=Some((task.to_string(),attempt.to_string(),connection,revision,event,status.clone())) {
        return Err(conflict("Routing revision, terminal event, selected grant or source custody changed; no repair applied"));
    }
    let now=crate::execution_support::now_ms();
    if db.execute("UPDATE connection_decisions SET status='resolved' WHERE id=?1 AND status=?2",params![id,status])?!=1 {return Err(conflict("Routing index changed"))}
    db.execute("UPDATE routing_projection_recoveries SET repaired_ms=?2 WHERE decision_id=?1",params![id,now])?;
    db.execute("UPDATE task_worker_incidents SET resolved_ms=?3,disposition='routing_index_restored',detail=?4
        WHERE task_id=?1 AND attempt_id=?2 AND observation='routing_projection' AND resolved_ms IS NULL",params![task.to_string(),attempt.to_string(),now,
        format!("Decision {id} revision {revision}, event {event}: restored lookup status {status} → resolved; original grant and topology unchanged.")])?;
    Ok(true)
}
