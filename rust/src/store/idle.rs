//! Classification only, after the real scheduler declined an admission. Nothing
//! here claims work, edits requirements, selects a route or recovers a worker.
use super::*;
use crate::types::QueueIdleWait;

pub(super) fn initialize(db:&Connection)->rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS queue_idle_observations(
        project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, stage TEXT NOT NULL,
        generation INTEGER NOT NULL, since_ms INTEGER NOT NULL);")
}

pub(crate) fn observe(path:&Path,project:Uuid)->Result<Option<QueueIdleWait>,StoreError>{
    let mut db=connect(path)?;let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project_id=project.to_string();
    let head:Option<(String,u64)>=tx.query_row("SELECT t.id,p.generation FROM tasks t JOIN project_playback_intent p ON p.project_id=t.project_id
        WHERE t.project_id=?1 AND p.playing AND t.native_source_json IS NULL AND t.status!='done'
        AND NOT EXISTS(SELECT 1 FROM tasks a WHERE a.project_id=t.project_id AND a.native_source_json IS NULL AND a.execution_state='running')
        ORDER BY CASE WHEN t.status='doing' THEN 0 WHEN EXISTS(SELECT 1 FROM connection_task_admissions g WHERE g.task_id=t.id) THEN 1 ELSE 2 END,t.ordering_position,t.id LIMIT 1",
        [&project_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((id,generation))=head else {
        tx.execute("DELETE FROM queue_idle_observations WHERE project_id=?1",[project_id])?;tx.commit()?;return Ok(None)
    };
    let task=get_connection_in(&tx,project,stored_uuid(&id)?)?;
    let incident:Option<(String,Option<String>)>=tx.query_row("SELECT i.observation,o.state FROM task_worker_incidents i LEFT JOIN recovery_owner_turns o USING(task_id,attempt_id)
        WHERE i.task_id=?1 AND i.resolved_ms IS NULL ORDER BY i.first_ms DESC LIMIT 1",[&id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let (stage,reason)=if let Some((issue,owner))=incident {
        if owner.as_deref()==Some("waiting_input") {("recovery_decision","Waiting for the bound text decision; a committed answer wakes the recovery owner.".to_owned())}
        else if owner.as_deref()==Some("held") {("needs_attention",format!("{issue}: the scoped recovery action was refused or its proof is incomplete. Read the incident's original diagnostic before acting."))}
        else {("recovering",format!("{issue}: read the original incident and its next readback; ownership is retained."))}
    } else if !task.blocked_by.is_empty() {
        match validate_task_prerequisites_db(&tx,&task) {
            Err(StoreError::Validation(_))=>("invalid_dependencies","Invalid prerequisite topology. Review these requirements; no edges were removed.".into()),
            Err(e)=>return Err(e),Ok(())=>("awaiting_success",format!("Requires success from {}. Failed or partial goals do not qualify.",task.blocked_by[0]))
        }
    } else if task.assigned_agent.as_ref().is_some_and(|a|a.paused) {("owner_paused","The selected owner is paused; wait for explicit owner permission.".into())}
    else if task.execution_state==ExecutionState::Failed {("failed_attempt","Inspect the last attempt and recovery disposition. Project Play does not release a goal hold.".into())}
    else if has_connection_admission_db(&tx,&task)? {("selected_grant","The selected grant remains unconsumed. Recheck owner, capacity and ordered barriers; do not select again.".into())}
    else if !task.trigger_mode.fifo_entry() {("awaiting_selection","Connection-only task: waiting for an authored selection, not a FIFO wakeup.".into())}
    else if crate::presence::get_db(&tx)?.mode==crate::types::UserMode::Afk && crate::presence::human_dependent(&task) {("human_wait","Waiting for user presence or an authorized response.".into())}
    else if !crate::routing::eligible_before_barrier_db(&tx,project,task.id)? || !queue_admission_permitted_db(&tx,&task,false)? {("admission_barrier","Waiting for an existing admission barrier; no manual Play or topology change is inferred.".into())}
    else {("unknown","No safe admission was confirmed. Review the exact task and queue diagnostic; the existing five-minute reconciliation will recheck.".into())};
    let now=crate::execution_support::now_ms();
    tx.execute("INSERT INTO queue_idle_observations VALUES(?1,?2,?3,?4,?5) ON CONFLICT(project_id) DO UPDATE SET task_id=excluded.task_id,stage=excluded.stage,generation=excluded.generation,since_ms=excluded.since_ms
        WHERE task_id!=excluded.task_id OR stage!=excluded.stage OR generation!=excluded.generation",params![project_id,id,stage,generation,now])?;
    let since_ms=tx.query_row("SELECT since_ms FROM queue_idle_observations WHERE project_id=?1",[project_id],|r|r.get(0))?;
    tx.commit()?;Ok(Some(QueueIdleWait{task_id:task.id,owner_id:task.agent_id,stage:stage.into(),since_ms,next_readback:reason}))
}
