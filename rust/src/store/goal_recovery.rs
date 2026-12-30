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

/// Persist only an executor-authenticated observation from the exact published command.
/// Unknown previous turns cannot be exonerated by a later, harmless command.
pub(crate) fn record_checkpoint(path:&Path, task:&Task, attempt:Uuid, runtime:Uuid, run:Uuid, checkpoint:&EffectCheckpoint)->Result<bool,StoreError>{
    if task.execution_attempt != Some(attempt) || !task.supports_goal_report() { return Ok(false) }
    match (&checkpoint.class, &checkpoint.target, &checkpoint.sha256) {
        (EffectClass::CommittedAction, Some(target), Some(digest)) if !target.is_empty() && target.len() <= 4096
            && target.split('/').all(|c| !c.is_empty() && c!="." && c!=".." && !c.contains('\0'))
            && digest.len()==64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => (),
        (EffectClass::PreSend|EffectClass::ConfirmedFailure|EffectClass::UnknownDispatch,None,None) if !checkpoint.changed => (),
        _ => return Err(StoreError::Conflict("Invalid native effect checkpoint".into())),
    }
    let encoded=serde_json::to_string(checkpoint).map_err(crate::execution_support::ExecutionError::from)?;
    let count=connect(path)?.execute("UPDATE connection_task_attempts AS a SET effect_checkpoint_json=
        CASE WHEN worker_prior_turn THEN '{\"class\":\"unknown_dispatch\"}' ELSE ?7 END
        WHERE task_id=?1 AND attempt_id=?2 AND goal_scope_current AND NOT worker_cancelled
        AND (effect_checkpoint_json IS NULL OR effect_checkpoint_json=?7 OR worker_prior_turn AND json_extract(effect_checkpoint_json,'$.class')='unknown_dispatch')
        AND json_extract(worker_dispatch,'$.runtime.identity.id')=?3 AND json_extract(worker_dispatch,'$.run')=?4
        AND json_extract(worker_dispatch,'$.runtime.identity.project')=?5 AND json_extract(worker_dispatch,'$.runtime.identity.slot')=?6
        AND EXISTS(SELECT 1 FROM tasks t WHERE t.id=a.task_id AND t.project_id=?5 AND t.agent_id IS ?8
            AND t.native_source_json IS NULL AND t.status='doing' AND t.execution_state='running')",
        params![task.id.to_string(),attempt.to_string(),runtime.to_string(),run.to_string(),task.project_id.to_string(),
            task.agent_slot(),encoded,task.agent_id.map(|id|id.to_string())])?;
    Ok(count==1)
}

/// Select mode by the spent grant, never by a label, prompt, or a query for the
/// "latest" task. If a diagnostic lost custody it cannot fall back to ordinary tools.
pub(crate) fn diagnostic_checkpoint(path:&Path,task:&Task)->Result<Option<(Uuid,EffectCheckpoint)>,StoreError>{
    let Some(attempt)=task.execution_attempt else {return Ok(None)};
    let db=connect(path)?;
    let grant:Option<(String,String,bool)>=db.query_row("SELECT g.attempt_id,g.effect_checkpoint_json,
        a.attempt_id IS ?2 AND a.goal_scope_current AND NOT a.worker_cancelled AND t.agent_id IS ?4
        AND t.status='doing' AND t.execution_state='running' AND t.native_source_json IS NULL
        AND (a.source_decision_id IS NULL OR EXISTS(SELECT 1 FROM goal_retry_traversals v WHERE v.task_id=t.id AND v.attempt_id=a.attempt_id))
        FROM task_goal_attempts g JOIN tasks t ON t.id=g.task_id LEFT JOIN connection_task_attempts a ON a.task_id=t.id
        WHERE g.task_id=?1 AND g.replay_attempt_id=?2 AND t.project_id=?3 AND NOT g.imported AND g.disposition='diagnostic_scheduled'",
        params![task.id.to_string(),attempt.to_string(),task.project_id.to_string(),task.agent_id.map(|id|id.to_string())],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    match grant {
        Some((id,encoded,true))=>Ok(Some((stored_uuid(&id)?,serde_json::from_str(&encoded).map_err(crate::execution_support::ExecutionError::from)?))),
        Some(_)=>Err(StoreError::Conflict("Original diagnostic scope or custody was revoked".into())),
        None=>Ok(None),
    }
}

pub(crate) fn confirm_diagnostic(path:&Path,task:&Task,attempt:Uuid,parent:Uuid,runtime:Uuid,run:Uuid,matched:bool)->Result<bool,StoreError>{
    if task.execution_attempt!=Some(attempt) { return Ok(false) }
    let count=connect(path)?.execute("UPDATE connection_task_attempts AS a SET diagnostic_readback=?5
        WHERE task_id=?1 AND attempt_id=?2 AND goal_scope_current AND NOT worker_cancelled
          AND (diagnostic_readback IS NULL OR diagnostic_readback=?5)
          AND json_extract(worker_dispatch,'$.runtime.identity.id')=?6 AND json_extract(worker_dispatch,'$.run')=?7
          AND json_extract(worker_dispatch,'$.runtime.identity.project')=?4 AND json_extract(worker_dispatch,'$.runtime.identity.slot')=?8
          AND EXISTS(SELECT 1 FROM task_goal_attempts g JOIN tasks t ON t.id=g.task_id
              WHERE t.id=?1 AND t.project_id=?4 AND g.attempt_id=?3 AND g.replay_attempt_id=?2 AND NOT g.imported
              AND g.disposition='diagnostic_scheduled' AND t.native_source_json IS NULL AND t.status='doing' AND t.execution_state='running')",
        params![task.id.to_string(),attempt.to_string(),parent.to_string(),task.project_id.to_string(),matched,runtime.to_string(),run.to_string(),task.agent_slot()])?;
    Ok(count==1)
}

/// Budget only the connected, non-imported lineage. Files other than the
/// earliest observed committed target cannot earn another execution turn.
#[derive(Default)]
pub(super) struct ProgressBudget {
    pub repairs: usize,
    pub missing_probed: bool,
    pub novel_target_state: bool,
}

pub(super) fn progress_budget(db:&Connection,task:&str,attempt:&str,checkpoint:Option<&EffectCheckpoint>)->Result<ProgressBudget,StoreError>{
    let committed=checkpoint.filter(|c|c.class==EffectClass::CommittedAction && c.changed);
    Ok(db.query_row("WITH RECURSIVE lineage(seq,id,parent,source,missing,target,digest) AS (
        SELECT sequence,attempt_id,parent_attempt_id,disposition,report_json='null',json_extract(effect_checkpoint_json,'$.target'),json_extract(effect_checkpoint_json,'$.sha256')
        FROM task_goal_attempts WHERE task_id=?1 AND replay_attempt_id=?2 AND NOT imported
        UNION ALL
        SELECT g.sequence,g.attempt_id,g.parent_attempt_id,g.disposition,g.report_json='null',json_extract(g.effect_checkpoint_json,'$.target'),json_extract(g.effect_checkpoint_json,'$.sha256')
        FROM lineage l JOIN task_goal_attempts g ON g.task_id=?1 AND g.attempt_id=l.parent AND NOT g.imported AND g.sequence<l.seq)
        SELECT count(*) FILTER (WHERE source='repair_scheduled'),
          count(*) FILTER (WHERE source='diagnostic_scheduled' AND missing)>0,
          ?3 IS NOT NULL AND ?4 IS NOT NULL AND ?3 IS (SELECT target FROM lineage WHERE target IS NOT NULL ORDER BY seq LIMIT 1)
          AND count(*) FILTER (WHERE target=?3 AND digest=?4)=0 FROM lineage",
        params![task,attempt,committed.and_then(|c|c.target.as_deref()),committed.and_then(|c|c.sha256.as_deref())],
        |r|Ok(ProgressBudget{repairs:r.get(0)?,missing_probed:r.get(1)?,novel_target_state:r.get(2)?}))?)
}

pub(super) fn record(db:&Connection,task:&str,attempt:&str,project:Uuid,detail:&str,reason:&str)->Result<(),StoreError>{
    let now=crate::execution_support::now_ms();
    db.execute("INSERT INTO task_worker_incidents(task_id,attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,progress,play_generation,retry_spent,escalated_ms)
       SELECT ?1,?2,?3,?3,?3,?5,'goal_decision',?6,'Verified native return; goal not achieved',p.generation,
          EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=?1 AND replay_attempt_id=?2),?3
       FROM project_playback_intent p JOIN connection_task_attempts a ON a.task_id=?1 AND a.attempt_id=?2
       WHERE p.project_id=?4 AND (p.playing OR a.goal_play_armed)
       ON CONFLICT(task_id,attempt_id) DO UPDATE SET resolved_ms=NULL,disposition=NULL,last_ms=excluded.last_ms,
          observation=excluded.observation,detail=excluded.detail,progress=excluded.progress,escalated_ms=excluded.escalated_ms,
          retry_spent=MAX(task_worker_incidents.retry_spent,excluded.retry_spent)
       WHERE task_worker_incidents.resolved_ms IS NOT NULL AND task_worker_incidents.play_generation=excluded.play_generation
       AND NOT EXISTS(SELECT 1 FROM recovery_owner_turns o WHERE o.task_id=excluded.task_id AND o.attempt_id=excluded.attempt_id)",
       params![task,attempt,now,project.to_string(),reason,detail])?;Ok(())
}

/// Rearming can restore observation of an unanswered *incident*, not an
/// already-reserved operation, an old permission, or any task admission.
pub(super) fn rearm_unreserved(db:&Connection,project:Uuid)->Result<(),StoreError>{
    db.execute("UPDATE task_worker_incidents AS i SET play_generation=(
        SELECT generation FROM project_playback_intent WHERE project_id=?1 AND playing)
        WHERE i.observation='goal_decision' AND i.resolved_ms IS NULL
        AND EXISTS(SELECT 1 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
            WHERE t.id=i.task_id AND t.project_id=?1 AND t.status='todo' AND t.execution_state='failed'
            AND a.attempt_id=i.attempt_id AND a.goal_scope_current AND NOT a.worker_cancelled)
        AND NOT EXISTS(SELECT 1 FROM recovery_owner_turns o WHERE o.task_id=i.task_id AND o.attempt_id=i.attempt_id)",
        [project.to_string()])?;
    Ok(())
}

pub(crate) fn candidates(path:&Path,project:Uuid)->Result<Vec<(Task,Uuid)>,StoreError>{
    let db=connect(path)?;
    let mut query=db.prepare("SELECT i.task_id,i.attempt_id FROM task_worker_incidents i JOIN tasks t ON t.id=i.task_id
        JOIN connection_task_attempts a ON a.task_id=i.task_id AND a.attempt_id=i.attempt_id
        LEFT JOIN recovery_owner_turns o ON o.task_id=i.task_id AND o.attempt_id=i.attempt_id
        LEFT JOIN goal_recovery_permissions k ON k.operation=o.operation
        LEFT JOIN shared_questions q ON q.id=k.question_id JOIN project_playback_intent p ON p.project_id=t.project_id
        WHERE t.project_id=?1 AND p.playing AND p.generation=i.play_generation AND i.observation='goal_decision' AND i.resolved_ms IS NULL
          AND NOT a.worker_cancelled AND a.goal_scope_current
          AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE id=t.agent_id AND (paused OR deleted))
          AND t.status='todo' AND t.execution_state='failed' AND (o.operation IS NULL OR o.state IN ('reserved','active')
            OR (o.state='waiting_input' AND NOT o.answer_turn AND NOT o.requested AND k.applied_ms IS NULL
                AND k.task_id=i.task_id AND k.attempt_id=i.attempt_id AND q.project_id=t.project_id AND q.task_id=t.id AND q.status='answered'))
        ORDER BY i.first_ms,t.id")?;
    query.query_map([project.to_string()],|r|Ok((stored_uuid(row_text(r,0)?)?,stored_uuid(row_text(r,1)?)?)))?
        .map(|row| {let (id,attempt)=row?;Ok((get_connection_in(&db,project,id)?,attempt))}).collect()
}

pub(super) fn repair_step(repeated_evidence:bool)->&'static str {
    if repeated_evidence {
        "Both attempts returned the same evidence. Do not repeat their operation. Read the target through an independent source and test a different cause before changing anything. If you cannot distinguish the cause or verify effects, report the missing prerequisite."
    } else {
        "Compare both recorded results against the target's current state. Isolate the remaining failure with a different read-only check, then apply only a newly supported fix. Report the missing prerequisite if no distinct safe fix is supported."
    }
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
    let authority:Option<(bool,bool,String,String)>=db.query_row("SELECT g.disposition='waiting' AND NOT i.retry_spent
        AND json_extract(g.effect_checkpoint_json,'$.class') IS NOT 'confirmed_failure',a.source_decision_id IS NULL,
        g.disposition,json_extract(g.report_json,'$.reason')
        FROM task_worker_incidents i JOIN tasks t ON t.id=i.task_id JOIN connection_task_attempts a ON a.task_id=t.id AND a.attempt_id=i.attempt_id
        JOIN task_goal_attempts g ON g.task_id=t.id AND g.attempt_id=i.attempt_id JOIN recovery_owner_turns o ON o.task_id=i.task_id AND o.attempt_id=i.attempt_id
        WHERE t.id=?1 AND t.project_id=?2 AND a.attempt_id=?3 AND i.observation='goal_decision' AND i.resolved_ms IS NULL AND o.operation=?4
          AND o.state='active' AND NOT o.requested AND o.play_generation=i.play_generation
          AND EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=t.project_id AND playing AND generation=o.play_generation)
          AND g.execution_succeeded AND NOT g.imported AND NOT g.replay_pending AND a.goal_scope_current
          AND g.report_json!='null' AND g.disposition IN ('waiting','escalated') AND g.replay_attempt_id IS NULL
          AND NOT a.worker_cancelled AND t.status='todo' AND t.execution_state='failed'",
        params![task_id.to_string(),project.to_string(),attempt.to_string(),operation.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let Some((unspent,fifo_claim,disposition,reason))=authority else{return Ok(Action::NotGoal)};
    let task=get_connection_in(db,project,task_id)?;
    let retry=task.trigger_mode.fifo_entry() && fifo_claim && unspent;
    // Never reinterpret a routed destination as a FIFO task or silently drop authored context/attachments.
    let follow=task.trigger_mode==crate::types::TaskTriggerMode::Fifo && fifo_claim && task.task_config.is_none() && task.images.is_empty() && task.context_spaces.is_empty();
    let scope=fingerprint(&task)?;
    let source=QuestionSource::Recovery{task_id,attempt_id:attempt,operation_id:operation};
    // A missing or spent question is not permission to create a new decision.
    let existing:Option<(String,Option<String>)>=db.query_row(
        "SELECT k.scope,q.snapshot FROM goal_recovery_permissions k LEFT JOIN shared_questions q
           ON q.id=k.question_id AND q.project_id=?2 AND q.task_id=?3 AND k.task_id=q.task_id AND k.attempt_id=?4
           AND k.applied_ms IS NULL AND json_extract(q.snapshot,'$.id')=q.id AND json_extract(q.snapshot,'$.status')=q.status
         WHERE k.operation=?1",
        params![operation.to_string(),project.to_string(),task_id.to_string(),attempt.to_string()],
        |r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((original,snapshot))=existing else {
        let request=if disposition=="escalated" {
            format!("Latest goal report: {reason}. Review the evidence before deciding whether to keep the task on hold or close it as failed.")
        } else {
            format!("Latest goal report: {reason}. Review the evidence and check what changed before authorizing more work.")
        };
        let question=crate::questions::recovery_permission(db,project,source,task_id,&task.title,&request,retry,follow)?;
        db.execute("INSERT INTO goal_recovery_permissions(operation,task_id,attempt_id,scope,question_id) VALUES(?1,?2,?3,?4,?5)",params![operation.to_string(),task_id.to_string(),attempt.to_string(),scope,question.to_string()])?;
        return Ok(Action::Waiting);
    };
    if scope!=original{return Err(StoreError::Conflict("Task scope changed after the recovery question; permission is stale".into()))}
    let snapshot=snapshot.ok_or_else(||StoreError::Conflict("Recovery permission is missing, stale or already applied".into()))?;
    let question:crate::questions::Question=serde_json::from_str(&snapshot).map_err(crate::execution_support::ExecutionError::from)?;
    if question.project_id!=Some(project) || question.source!=source {
        return Err(StoreError::Conflict("Recovery answer belongs to another operation".into()))
    }
    if question.status!=crate::questions::QuestionStatus::Answered {return Ok(Action::Waiting)}
    let answer=question.answer.as_ref().ok_or_else(||StoreError::Conflict("Missing confirmed recovery answer".into()))?;
    answer.validate(&question)?;
    let QuestionAnswer::Submit{results}=answer else{return Err(StoreError::Conflict("Invalid recovery permission".into()))};
    let reply=results.first().and_then(|r|r.custom_input.as_deref().or_else(||r.selected_options.first().map(String::as_str))).ok_or_else(||StoreError::Conflict("Empty recovery permission".into()))?;
    let mut replacement=None;
    let (disposition,detail)=if reply=="Leave held" {("left_held","The operator kept the original goal on hold.".to_owned())}
    else if reply=="Authorize one retry" && retry {
        if db.execute("UPDATE task_goal_attempts SET replay_pending=1 WHERE task_id=?1 AND attempt_id=?2 AND replay_pending=0 AND replay_attempt_id IS NULL",params![task_id.to_string(),attempt.to_string()])? != 1 {
            return Err(StoreError::Conflict("The original retry budget is no longer available".into()))
        }
        db.execute("UPDATE tasks SET execution_state='idle' WHERE id=?1",[task_id.to_string()])?;
        ("retry_authorized","One retry was authorized. Check separately whether it entered the queue and whether it started.".into())
    } else if reply=="Close as failed" || (follow && reply.strip_prefix("Follow up: ").is_some_and(|s|!s.trim().is_empty() && s.len()<=1000)) {
        let mut detail="The operator confirmed that the original goal can't be met. Its history and prerequisites for success are unchanged.".to_owned();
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
