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
        AND t.id NOT IN (SELECT task_id FROM workspace_supervision_retired)
        AND NOT EXISTS(SELECT 1 FROM tasks a WHERE a.project_id=t.project_id AND a.native_source_json IS NULL AND a.execution_state='running')
        ORDER BY CASE WHEN t.status='doing' THEN 0 WHEN EXISTS(SELECT 1 FROM connection_task_admissions g WHERE g.task_id=t.id) THEN 1 ELSE 2 END,t.ordering_position,t.id LIMIT 1",
        [&project_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((id,generation))=head else {
        tx.execute("DELETE FROM queue_idle_observations WHERE project_id=?1",[project_id])?;tx.commit()?;return Ok(None)
    };
    let task=get_connection_in(&tx,project,stored_uuid(&id)?)?;
    let incident:Option<(String,Option<String>,u64,String,Option<String>,Option<String>)>=tx.query_row(
        "SELECT i.observation,o.state,i.play_generation,i.first_failure,k.question_id,q.status
         FROM task_worker_incidents i LEFT JOIN recovery_owner_turns o USING(task_id,attempt_id)
         LEFT JOIN goal_recovery_permissions k ON k.operation=o.operation LEFT JOIN shared_questions q ON q.id=k.question_id
         WHERE i.task_id=?1 AND i.resolved_ms IS NULL ORDER BY i.first_ms DESC LIMIT 1",
        [&id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
    let prerequisite:Option<String>=tx.query_row(
        "SELECT w.value FROM task_goal_attempts g, json_each(g.wait_prerequisite_ids_json) w
         WHERE g.task_id=?1 AND g.replay_pending AND NOT g.imported AND g.disposition='prerequisite_wait'
         AND NOT EXISTS(SELECT 1 FROM satisfied_prerequisites s JOIN tasks t ON t.id=s.id
             WHERE s.id=w.value AND s.project_id=?2 AND t.execution_state='succeeded') LIMIT 1",
        params![id,project_id],|r|r.get(0)).optional()?;
    let checkpoint:Option<(String,Option<String>,Option<bool>,bool)>=tx.query_row(
        "SELECT g.disposition,COALESCE(json_extract(g.effect_checkpoint_json,'$.class'),json_extract(parent.effect_checkpoint_json,'$.class')),
            g.diagnostic_readback,parent.disposition IS 'diagnostic_scheduled'
         FROM task_goal_attempts g LEFT JOIN task_goal_attempts parent ON parent.task_id=g.task_id AND parent.attempt_id=g.parent_attempt_id
         WHERE g.task_id=?1 AND NOT g.imported ORDER BY g.sequence DESC LIMIT 1",[&id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (stage,reason)=if let Some((issue,owner,enrollment,failure,question,status))=incident {
        if enrollment!=generation {
            ("needs_attention", format!("{failure}. The original recovery enrollment belongs to an earlier Play generation. Inspect this attempt and its effects before explicitly starting a new cycle; Play alone cannot repeat it."))
        } else if let (Some(q),Some("pending"))=(question.as_deref(),status.as_deref()) {
            ("recovery_decision",format!("{failure}. Answer recovery question {q}; the queue rechecks its attempt, owner and scope before acting."))
        } else if task.assigned_agent.as_ref().is_some_and(|a|a.paused) {
            ("owner_paused",format!("{failure}. Recovery waits for this exact owner's explicit resume."))
        } else if owner.as_deref()==Some("held") {
            ("needs_attention",format!("{failure}. Recovery did not verify an effect; inspect this attempt's worker-recovery receipt before deciding how to proceed. No repeat was authorized."))
        } else {("recovering",format!("{failure}. Rechecking {issue} against the original attempt; no new execution is authorized by this observation."))}
    } else if let Some(id)=prerequisite {
        ("awaiting_success",format!("The last repair observed an unmet prerequisite: {id}. Rechecking for verified success of every captured prerequisite; a manual Done, Play, or elapsed time cannot admit another attempt."))
    } else if !task.blocked_by.is_empty() {
        match validate_task_prerequisites_db(&tx,&task) {
            Err(StoreError::Validation(_))=>("invalid_dependencies","Invalid prerequisite topology. Review these requirements; no edges were removed.".into()),
            Err(e)=>return Err(e),Ok(())=>("awaiting_success",format!("Requires success from {}. Failed or partial goals do not qualify.",task.blocked_by[0]))
        }
    } else if task.assigned_agent.as_ref().is_some_and(|a|a.paused) {("owner_paused","The selected owner is paused; wait for explicit owner permission.".into())}
    else if let Some((disposition,Some(class),readback,diagnosed))=checkpoint.as_ref() {
        if disposition=="diagnostic_scheduled" && task.execution_state==ExecutionState::Idle {
            ("recovering",format!("Checkpoint {class}. Only a fresh, restricted read-only inspect by the original owner is queued. Check playback and original traversal eligibility; this is not a replay grant."))
        } else if task.execution_state==ExecutionState::Failed && (*diagnosed || class=="unknown_dispatch") {
            ("needs_attention",format!("Checkpoint {class}; independent match: {}. Compare the original target and external receipt to the remaining objective. Supply the missing verified fact or an explicit scoped decision; no repeated effect is authorized.",
                readback.map_or("not recorded",|m|if m {"confirmed"} else {"not confirmed"})))
        } else {("admission_barrier","Inspect the latest scoped goal disposition, dependencies and owner availability. No new authority is inferred.".into())}
    } else if task.execution_state==ExecutionState::Failed {("failed_attempt","Inspect the last attempt and recovery disposition. Project Play does not release a goal hold.".into())}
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
