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
        "SELECT prerequisite_id FROM unmet_goal_prerequisites WHERE task_id=?1 LIMIT 1",
        [&id],|r|r.get(0)).optional()?;
    let checkpoint:Option<(String,Option<String>,Option<bool>,bool)>=tx.query_row(
        "SELECT g.disposition,COALESCE(json_extract(g.effect_checkpoint_json,'$.class'),json_extract(parent.effect_checkpoint_json,'$.class')),
            g.diagnostic_readback,parent.disposition IS 'diagnostic_scheduled'
         FROM task_goal_attempts g LEFT JOIN task_goal_attempts parent ON parent.task_id=g.task_id AND parent.attempt_id=g.parent_attempt_id
         WHERE g.task_id=?1 AND NOT g.imported ORDER BY g.sequence DESC LIMIT 1",[&id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (stage,reason)=if let Some((issue,owner,enrollment,failure,question,status))=incident {
        if enrollment!=generation {
            ("needs_attention", format!("{failure}. Recovery was set up during an earlier playback session. Check this attempt and what it changed before manually starting another cycle. Play won't repeat it."))
        } else if let (Some(q),Some("pending"))=(question.as_deref(),status.as_deref()) {
            ("recovery_decision",format!("{failure}. Answer recovery question {q}. Trackr will check the attempt, owner and scope again before acting."))
        } else if task.assigned_agent.as_ref().is_some_and(|a|a.paused) {
            ("owner_paused",format!("{failure}. Resume the assigned agent to continue recovery."))
        } else if owner.as_deref()==Some("held") {
            ("needs_attention",format!("{failure}. Trackr couldn't verify what changed. Check the worker recovery receipt for this attempt before deciding what to do. No retry was authorized."))
        } else {("recovering",format!("{failure}. Trackr is checking {issue} against the original attempt. This check doesn't authorize a new run."))}
    } else if let Some(id)=prerequisite {
        ("awaiting_success",format!("The last repair found an unmet prerequisite: {id}. Trackr must verify that all prerequisites succeeded. Marking a task Done, selecting Play or waiting won't bypass this check."))
    } else if !task.blocked_by.is_empty() {
        match validate_task_prerequisites_db(&tx,&task) {
            Err(StoreError::Validation(_))=>("invalid_dependencies","Check the prerequisite links for this task. Some are invalid, but Trackr hasn't removed any.".into()),
            Err(e)=>return Err(e),Ok(())=>("awaiting_success",format!("Requires success from {}. Failed or partial goals do not qualify.",task.blocked_by[0]))
        }
    } else if task.assigned_agent.as_ref().is_some_and(|a|a.paused) {("owner_paused","The assigned agent is paused. Resume that agent to continue.".into())}
    else if let Some((disposition,Some(class),readback,diagnosed))=checkpoint.as_ref() {
        if disposition=="diagnostic_scheduled" && task.execution_state==ExecutionState::Idle {
            ("recovering",format!("Checkpoint {class}. Only a new read-only check by the original owner is queued. Check playback and whether the original Connection still permits this step. The check doesn't authorize a retry."))
        } else if task.execution_state==ExecutionState::Failed && (*diagnosed || class=="unknown_dispatch") {
            ("needs_attention",format!("Checkpoint {class}. Independent match: {}. Check the original target and external receipt against what's left to do. Provide the missing evidence or a decision specific to this attempt. Don't repeat the action.",
                readback.map_or("not recorded",|m|if m {"confirmed"} else {"not confirmed"})))
        } else {("admission_barrier","Check the latest goal result, prerequisites and assigned agent's availability. No new work has been authorized.".into())}
    } else if task.execution_state==ExecutionState::Failed {("failed_attempt","Review the last attempt and recovery decision. Selecting Play won't release a goal hold.".into())}
    else if has_connection_admission_db(&tx,&task)? {("selected_grant","A Connection already selected this task. Check the assigned agent, project capacity and earlier blockers. Don't select it again.".into())}
    else if !task.trigger_mode.fifo_entry() {("awaiting_selection","This task must be selected by a Connection. It won't start automatically in FIFO order.".into())}
    else if crate::presence::get_db(&tx)?.mode==crate::types::UserMode::Afk && crate::presence::human_dependent(&task) {("human_wait","Waiting for user presence or an authorized response.".into())}
    else if !crate::routing::eligible_before_barrier_db(&tx,project,task.id)? || !queue_admission_permitted_db(&tx,&task,false)? {("admission_barrier","A queue rule is blocking this task. Trackr hasn't assumed a manual start or a change to the task links.".into())}
    else {("unknown","Trackr couldn't confirm it's safe to start. Review the task and queue details. Trackr checks again every five minutes.".into())};
    let now=crate::execution_support::now_ms();
    tx.execute("INSERT INTO queue_idle_observations VALUES(?1,?2,?3,?4,?5) ON CONFLICT(project_id) DO UPDATE SET task_id=excluded.task_id,stage=excluded.stage,generation=excluded.generation,since_ms=excluded.since_ms
        WHERE task_id!=excluded.task_id OR stage!=excluded.stage OR generation!=excluded.generation",params![project_id,id,stage,generation,now])?;
    let since_ms=tx.query_row("SELECT since_ms FROM queue_idle_observations WHERE project_id=?1",[project_id],|r|r.get(0))?;
    tx.commit()?;Ok(Some(QueueIdleWait{task_id:task.id,owner_id:task.agent_id,stage:stage.into(),since_ms,next_readback:reason}))
}
