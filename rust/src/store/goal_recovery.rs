//! A human supplies authority, not playback. The actor may apply the bound
//! answer once after independently rechecking the original goal and its scope.
use super::*;
use crate::questions::{QuestionAnswer, QuestionSource};
use sha2::{Digest, Sha256};

pub(super) fn initialize(db:&Connection)->rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS goal_recovery_permissions(
        operation TEXT PRIMARY KEY REFERENCES recovery_owner_turns(operation) ON DELETE CASCADE,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, attempt_id TEXT NOT NULL,
        scope TEXT NOT NULL, question_id TEXT NOT NULL UNIQUE, applied_ms INTEGER, replacement_id TEXT,
        UNIQUE(task_id,attempt_id));")
}

pub(super) fn record(db:&Connection,task:&str,attempt:&str,project:Uuid,disposition:&str,reason:&str)->Result<(),StoreError>{
    let now=crate::execution_support::now_ms();
    db.execute("INSERT INTO task_worker_incidents(task_id,attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,progress,play_generation,retry_spent,escalated_ms)
       SELECT ?1,?2,?3,?3,?3,?5,'goal_decision',?6,'Verified native return; goal not achieved',p.generation,
          EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=?1 AND replay_attempt_id=?2),?3 FROM project_playback_intent p WHERE p.project_id=?4 AND p.playing
       ON CONFLICT(task_id,attempt_id) DO UPDATE SET resolved_ms=NULL,disposition=NULL,last_ms=excluded.last_ms,
          observation=excluded.observation,detail=excluded.detail,progress=excluded.progress,escalated_ms=excluded.escalated_ms,
          retry_spent=MAX(task_worker_incidents.retry_spent,excluded.retry_spent)
       WHERE task_worker_incidents.resolved_ms IS NOT NULL AND task_worker_incidents.play_generation=excluded.play_generation
       AND NOT EXISTS(SELECT 1 FROM recovery_owner_turns o WHERE o.task_id=excluded.task_id AND o.attempt_id=excluded.attempt_id)",
       params![task,attempt,now,project.to_string(),reason,disposition])?;Ok(())
}

pub(crate) fn candidate(path:&Path,project:Uuid)->Result<Option<(Task,Uuid)>,StoreError>{
    let db=connect(path)?;
    let row:Option<(String,String)>=db.query_row("SELECT i.task_id,i.attempt_id FROM task_worker_incidents i JOIN tasks t ON t.id=i.task_id
        LEFT JOIN recovery_owner_turns o USING(task_id,attempt_id) LEFT JOIN goal_recovery_permissions k ON k.operation=o.operation
        LEFT JOIN shared_questions q ON q.id=k.question_id JOIN project_playback_intent p ON p.project_id=t.project_id
        WHERE t.project_id=?1 AND p.playing AND p.generation=i.play_generation AND i.observation='goal_decision' AND i.resolved_ms IS NULL
          AND t.status='todo' AND t.execution_state='failed' AND (o.operation IS NULL OR o.state IN ('reserved','active') OR (o.state='waiting_input' AND q.status='answered'))
        ORDER BY i.first_ms,t.id LIMIT 1",[project.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    row.map(|(id,attempt)|Ok((get_connection_in(&db,project,stored_uuid(&id)?)?,stored_uuid(&attempt)?))).transpose()
}

pub(crate) fn fingerprint(task:&Task)->Result<String,crate::execution_support::ExecutionError>{
    let scope=(task.id,task.project_id,&task.title,&task.description,task.agent_id,&task.model,task.task_kind,
        &task.task_config,task.trigger_mode,&task.prerequisite_ids,&task.context_spaces,&task.images);
    let mut hash=Sha256::new();
    serde_json::to_writer(&mut hash,&scope)?;
    Ok(format!("{:x}",hash.finalize()))
}

pub(crate) enum Action { NotGoal, Waiting, Applied }

pub(crate) fn act(db:&Connection,project:Uuid,task_id:Uuid,attempt:Uuid,operation:Uuid)->Result<Action,StoreError>{
    let authority:Option<(bool,bool)>=db.query_row("SELECT g.disposition='waiting' AND NOT i.retry_spent,a.source_decision_id IS NULL
        FROM task_worker_incidents i JOIN tasks t ON t.id=i.task_id JOIN connection_task_attempts a ON a.task_id=t.id AND a.attempt_id=i.attempt_id
        JOIN task_goal_attempts g ON g.task_id=t.id AND g.attempt_id=i.attempt_id JOIN recovery_owner_turns o ON o.task_id=i.task_id AND o.attempt_id=i.attempt_id
        WHERE t.id=?1 AND t.project_id=?2 AND a.attempt_id=?3 AND i.observation='goal_decision' AND i.resolved_ms IS NULL AND o.operation=?4
          AND g.execution_succeeded AND NOT g.imported AND NOT g.replay_pending AND t.status='todo' AND t.execution_state='failed'",
        params![task_id.to_string(),project.to_string(),attempt.to_string(),operation.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((unspent,fifo_claim))=authority else{return Ok(Action::NotGoal)};
    let task=get_connection_in(db,project,task_id)?;
    let retry=task.trigger_mode.fifo_entry() && fifo_claim && unspent;
    // Never reinterpret a routed destination as a FIFO task or silently drop authored context/attachments.
    let follow=task.trigger_mode==crate::types::TaskTriggerMode::Fifo && fifo_claim && task.task_config.is_none() && task.images.is_empty() && task.context_spaces.is_empty();
    let scope=fingerprint(&task)?;
    let existing:Option<(String,String,Option<String>)>=db.query_row("SELECT k.scope,q.status,json_extract(q.snapshot,'$.answer') FROM goal_recovery_permissions k JOIN shared_questions q ON q.id=k.question_id WHERE k.operation=?1 AND k.applied_ms IS NULL",[operation.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((original,status,answer))=existing else {
        let source=QuestionSource::Recovery{task_id,attempt_id:attempt,operation_id:operation};
        let question=crate::questions::recovery_permission(db,project,source,task_id,&task.title,retry,follow)?;
        db.execute("INSERT INTO goal_recovery_permissions(operation,task_id,attempt_id,scope,question_id) VALUES(?1,?2,?3,?4,?5)",params![operation.to_string(),task_id.to_string(),attempt.to_string(),scope,question.to_string()])?;
        return Ok(Action::Waiting);
    };
    if scope!=original{return Err(StoreError::Conflict("Task scope changed after the recovery question; permission is stale".into()))}
    if status!="answered" {return Ok(Action::Waiting)}
    let answer=answer.ok_or_else(||StoreError::Conflict("Missing confirmed recovery answer".into()))?;
    let QuestionAnswer::Submit{results}=serde_json::from_str(&answer).map_err(crate::execution_support::ExecutionError::from)? else{return Err(StoreError::Conflict("Invalid recovery permission".into()))};
    let reply=results.first().and_then(|r|r.custom_input.as_deref().or_else(||r.selected_options.first().map(String::as_str))).ok_or_else(||StoreError::Conflict("Empty recovery permission".into()))?;
    let mut replacement=None;
    let (disposition,detail)=if reply=="Leave held" {("left_held","Operator chose to retain the original goal hold.".to_owned())}
    else if reply=="Authorize one retry" && retry {
        if db.execute("UPDATE task_goal_attempts SET replay_pending=1 WHERE task_id=?1 AND attempt_id=?2 AND replay_pending=0 AND replay_attempt_id IS NULL",params![task_id.to_string(),attempt.to_string()])? != 1 {
            return Err(StoreError::Conflict("The original retry budget is no longer available".into()))
        }
        db.execute("UPDATE tasks SET execution_state='idle' WHERE id=?1",[task_id.to_string()])?;
        ("retry_authorized","One explicit retry authorized; admission and live dispatch are separate readbacks.".into())
    } else if reply=="Close as failed" || (follow && reply.strip_prefix("Follow up: ").is_some_and(|s|!s.trim().is_empty() && s.len()<=1000)) {
        let mut detail="Operator confirmed the original goal cannot be completed. Original goal history and success prerequisites remain unchanged.".to_owned();
        if let Some(text)=reply.strip_prefix("Follow up: ") {
            let input:CreateTask=serde_json::from_value(serde_json::json!({"title":"Authorized recovery follow-up","description":format!("Separately authorized goal, not satisfaction of task {task_id} (attempt {attempt}):\n{text}"),"agent_id":task.agent_id,"model":if task.agent_id.is_none(){task.model.as_deref()}else{None},"prerequisite_ids":task.prerequisite_ids,"trigger_mode":task.trigger_mode})).map_err(crate::execution_support::ExecutionError::from)?;
            let mut new=pending_task(project,input.normalize()?);new.space_id=task.space_id.clone();new.space_name=task.space_name.clone();resolve_managed_agent_db(db,&mut new)?;insert_task(db,&new)?;
            db.execute("UPDATE tasks SET recovery_origin_attempt=?2 WHERE id=?1",params![new.id.to_string(),attempt.to_string()])?;
            detail.push_str(&format!(" Linked follow-up {} has its own goal.",new.id));replacement=Some(new.id.to_string());
        }
        db.execute("UPDATE tasks SET status='done',execution_state='failed',execution_error=COALESCE(execution_error || '. ','') || ?2 WHERE id=?1",params![task_id.to_string(),detail])?;
        ("closed_failed",detail)
    } else {return Err(StoreError::Conflict("Answer no longer permits this operation".into()))};
    let now=crate::execution_support::now_ms();
    db.execute("UPDATE goal_recovery_permissions SET applied_ms=?2,replacement_id=?3 WHERE operation=?1 AND applied_ms IS NULL",params![operation.to_string(),now,replacement])?;
    db.execute("UPDATE task_worker_incidents SET disposition=?3,resolved_ms=?4,detail=?5 WHERE task_id=?1 AND attempt_id=?2 AND resolved_ms IS NULL",params![task_id.to_string(),attempt.to_string(),disposition,now,detail])?;
    Ok(Action::Applied)
}
