//! One bounded native advisory turn per escalated attempt. The agent can request
//! the queue's original reconciliation, never a new execution or an unguarded close.
use super::*;

pub(super) const SLOT: &str = "recovery-owner";
const NAME: &str = "Trackr Orchestrator";
const MAX_TOOL_CALLS: u64 = 6;
const MANDATE: &str = "You own recovery of this graph. A diagnosis, a command for the user to run, or a Play acknowledgement is not a recovery. Use your scoped tools to inspect the current attempt, take the next safe authorized action yourself, and read back its effect. If a tool refuses, find out why; use another supported path only if it preserves the same ownership and safety checks. Do not turn “I haven't checked” into a request for the user to check. Do not bypass a guard, fabricate success, or repeat an action with uncertain effects. Honor explicit Pause, review gates and retry budgets. For a restart, verify a fresh attempt and matching live worker; for a recovered completion, verify settlement and the permitted successor or the specific remaining wait. Keep the incident until recovery is verified or a real boundary is recorded.\n\nSpeak to the user when only they can supply a decision, permission or missing fact. Say what you checked, why your tools cannot safely decide, and ask the smallest question they can answer in text. Do not ask them to inspect a pane, click Play, run a command or copy a log you can access. After an answer, revalidate ownership and perform the authorized work yourself. A known external wait is yours to watch on its wake condition, not an errand for the user.";

pub(super) struct Case {
    operation: Uuid,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
    wake: Arc<tokio::sync::Notify>,
}

struct CaseReadback {
    phase: Option<String>,
    resolved: bool,
    disposition: Option<String>,
    inspected: bool,
    reconcile_hold: Option<String>,
}

impl Case {
    pub(super) fn prompt(&self) -> String {
        format!("{MANDATE}\n\nCase {} for project {}, task {}, attempt {}. Use recover_attempt inspect first. Its reconcileAuthority describes whether you can request the owning queue's reconciliation now, not a grant or a prediction. Respect the reported hold; if available, request reconciliation and verify its observed effect.", self.operation, self.project, self.task, self.attempt)
    }

    fn reserve(db: &Path, task: &Task, attempt: Uuid, wake: Arc<tokio::sync::Notify>) -> Result<Option<Self>> {
        let mut case = Self { operation: Uuid::new_v4(), project: task.project_id, task: task.id, attempt, wake };
        let mut conn = runtime_database(db)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        let boot = ProcessIdentity::read(std::process::id()).and_then(|p| p.incarnation()).ok_or("Cannot enroll recovery backend")?;
        let previous: Option<String> = tx.query_row("SELECT backend_incarnation FROM recovery_owner_turns WHERE task_id=?1 AND attempt_id=?2
            AND backend_incarnation IS NOT NULL AND resumptions=0 AND state IN ('reserved','active')",
            params![case.task.to_string(),case.attempt.to_string()],|r|r.get(0)).optional().map_err(|e|e.to_string())?;
        let resume = previous.as_deref().filter(|p| *p != boot).map(source_incarnation_gone).transpose()?.unwrap_or(false);
        let count = tx.execute("INSERT INTO recovery_owner_turns(operation,task_id,attempt_id,play_generation,state,backend_incarnation)
          SELECT ?1,t.id,i.attempt_id,p.generation,'reserved',?5 FROM task_worker_incidents i
          JOIN tasks t ON t.id=i.task_id JOIN connection_task_attempts a ON a.task_id=t.id AND a.attempt_id=i.attempt_id
          JOIN project_playback_intent p ON p.project_id=t.project_id
          WHERE t.project_id=?2 AND t.id=?3 AND i.attempt_id=?4 AND i.escalated_ms IS NOT NULL AND i.resolved_ms IS NULL
            AND ((t.status='todo' AND t.execution_state='failed' AND i.observation='goal_decision') OR
              (t.status='doing' AND t.execution_state='running') OR (t.status='done' AND t.execution_state='succeeded' AND i.observation='routing_projection'
              AND EXISTS(SELECT 1 FROM routing_projection_recoveries s WHERE s.task_id=t.id AND s.attempt_id=a.attempt_id AND s.repaired_ms IS NULL)))
            AND t.native_source_json IS NULL AND NOT a.worker_cancelled
            AND p.playing AND p.generation=i.play_generation
            AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE id=t.agent_id AND (paused OR deleted))
            AND NOT EXISTS(SELECT 1 FROM shared_questions WHERE task_id=t.id AND status='pending')
            AND NOT EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL)
            AND NOT EXISTS(SELECT 1 FROM usage_guard u,json_each(u.windows_json) w WHERE u.enabled AND json_extract(w.value,'$.blocking'))
            AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE slot_key='recovery-owner')
          ON CONFLICT(task_id,attempt_id) DO UPDATE SET backend_incarnation=excluded.backend_incarnation,
             resumptions=resumptions+CASE WHEN ?6 THEN 1 ELSE 0 END,
             answer_turn=CASE WHEN state='waiting_input' THEN 1 ELSE answer_turn END,state='reserved'
             WHERE recovery_owner_turns.play_generation=excluded.play_generation AND
               ((?6 AND state IN ('reserved','active') AND resumptions=0) OR (state='waiting_input' AND answer_turn=0 AND EXISTS(
                  SELECT 1 FROM goal_recovery_permissions k JOIN shared_questions q ON q.id=k.question_id
                  WHERE k.operation=recovery_owner_turns.operation AND k.applied_ms IS NULL AND q.status='answered')))",
            params![case.operation.to_string(),case.project.to_string(),case.task.to_string(),case.attempt.to_string(),boot,resume]).map_err(|e| e.to_string())?;
        if count==1 {
            let id:String=tx.query_row("SELECT operation FROM recovery_owner_turns WHERE task_id=?1 AND attempt_id=?2",
                params![case.task.to_string(),case.attempt.to_string()],|r|r.get(0)).map_err(|e|e.to_string())?;
            case.operation=id.parse::<Uuid>().map_err(|e|e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok((count == 1).then_some(case))
    }

    /// An authenticated inspect records the inspection and reports the gate for the *next*
    /// call. Reconcile evaluates the same gate for the current call, in its write transaction.
    fn read_case(&self, tx: &rusqlite::Transaction<'_>, runtime: Uuid, pid: u32,
        session: Option<&str>, inspecting: bool, seq: u64) -> rusqlite::Result<CaseReadback> {
        let operation = self.operation.to_string();
        let readback = tx.query_row(
            "SELECT i.cleanup_phase,i.resolved_ms IS NOT NULL,i.disposition,(o.inspected OR ?8),
                CASE
                  WHEN ?9 THEN 'refused: no recovery tool calls remain this turn'
                  WHEN NOT (o.inspected OR ?8) THEN 'refused: inspect the original case first'
                  WHEN o.requested THEN 'previously requested; read back, never reissue'
                  WHEN i.resolved_ms IS NOT NULL THEN 'refused: incident already resolved'
                  WHEN p.playing IS NOT TRUE THEN 'refused: playback is not active'
                  WHEN p.generation IS NOT o.play_generation THEN 'refused: playback generation changed'
                  WHEN a.attempt_id IS NOT i.attempt_id THEN 'refused: no current custody of this attempt'
                  WHEN ((t.status='todo' AND t.execution_state='failed' AND i.observation='goal_decision') OR
                    (t.status='doing' AND t.execution_state='running') OR (t.status='done' AND t.execution_state='succeeded' AND i.observation='routing_projection'
                    AND EXISTS(SELECT 1 FROM routing_projection_recoveries s WHERE s.task_id=t.id AND s.attempt_id=a.attempt_id AND s.repaired_ms IS NULL))) IS NOT TRUE
                    THEN 'refused: task is not in a recoverable state for this incident'
                  WHEN a.worker_cancelled IS NOT FALSE THEN 'refused: worker is not enrolled for continued execution'
                  WHEN EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL) THEN 'refused: maintenance is active'
                  WHEN EXISTS(SELECT 1 FROM managed_agents WHERE id=t.agent_id AND (paused OR deleted)) THEN 'refused: assigned agent paused or deleted'
                  WHEN EXISTS(SELECT 1 FROM shared_questions WHERE task_id=t.id AND status='pending') THEN 'refused: awaiting an answer to a pending question'
                  WHEN EXISTS(SELECT 1 FROM usage_guard u,json_each(u.windows_json) w WHERE u.enabled AND json_extract(w.value,'$.blocking')) THEN 'refused: usage guard is blocking'
                END
             FROM recovery_owner_turns o JOIN task_worker_incidents i USING(task_id,attempt_id) JOIN tasks t ON t.id=i.task_id
             JOIN project_playback_intent p ON p.project_id=t.project_id LEFT JOIN connection_task_attempts a ON a.task_id=t.id
             WHERE o.operation=?1 AND t.project_id=?2 AND t.id=?3 AND i.attempt_id=?4 AND o.state='active'
               AND EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=t.project_id AND runtime_id=?5 AND slot_key='recovery-owner'
                   AND json_extract(evidence,'$.phase')='running' AND json_extract(evidence,'$.root.pid')=?6 AND json_extract(evidence,'$.session')=?7)",
            params![operation,self.project.to_string(),self.task.to_string(),self.attempt.to_string(),runtime.to_string(),pid,session,inspecting,
                inspecting && seq == MAX_TOOL_CALLS],
            |r| Ok(CaseReadback { phase: r.get(0)?, resolved: r.get(1)?, disposition: r.get(2)?, inspected: r.get(3)?, reconcile_hold: r.get(4)? }),
        )?;
        if inspecting {
            tx.execute("UPDATE recovery_owner_turns SET inspected=1 WHERE operation=?1",[operation])?;
        }
        Ok(readback)
    }

    /// Tool arguments never select a path, workspace, project, task or process.
    /// Receipt fields only progress from NULL/false. A duplicate request is a read.
    pub(super) async fn service(&self, db: &Path, agent: &SpaceAgent, run: &str, occupancy: Option<Uuid>) -> Result<()> {
        let path = agent.directory.join(format!("recovery-{run}.json"));
        let Some(req) = read_receipt(&path)? else { return Ok(()) };
        let seq = req["sequence"].as_u64().filter(|n| (1..=MAX_TOOL_CALLS).contains(n)).ok_or("Invalid recovery tool sequence")?;
        let reply = agent.directory.join(format!("recovery-{run}-{seq}.reply"));
        if reply.try_exists().map_err(|e|e.to_string())? { return Ok(()); }
        let native = agent.runtime.as_ref().ok_or("Missing recovery enrollment")?;
        if native.slot != SLOT || native.project != self.project || req["runId"] != run || req["caseId"] != self.operation.to_string()
            || req["pid"].as_u64() != agent.root.as_ref().map(|p|u64::from(p.pid)) || req["sessionId"].as_str() != agent.session.as_deref() {
            return Err("Recovery tool does not own this native seat, command and incident.".into());
        }
        use tokio::io::AsyncWriteExt;
        let root = agent.root.as_ref().ok_or("Missing native recovery root")?;
        let nonce = Uuid::new_v4();
        let challenge = json!({"v":WATCH_PROTOCOL,"nonce":nonce,"op":"owner_action","action":req["action"],"sequence":seq,
            "task":self.operation,"run":run,"runtime":native.id,"occupancy":occupancy,"session":agent.session});
        let exchange = async {
            let mut stream = tokio::net::UnixStream::connect(agent.directory.join("watch.sock")).await.map_err(|_|"Recovery peer unavailable")?;
            let cred = stream.peer_cred().map_err(|_|"Missing recovery peer credentials")?;
            if cred.pid()!=i32::try_from(root.pid).ok() || cred.uid()!=unsafe{libc::geteuid()} || !root.alive() {
                return Err("Recovery peer is not the enrolled process");
            }
            let mut data=challenge.to_string().into_bytes(); data.push(b'\n');
            stream.write_all(&data).await.map_err(|_|"Recovery peer unavailable")?;
            data.clear();stream.take(513).read_to_end(&mut data).await.map_err(|_|"Recovery peer response lost")?;
            let ack:Value=serde_json::from_slice(&data).map_err(|_|"Invalid recovery peer response")?;
            if data.len()>512 || ack["v"]!=WATCH_PROTOCOL || ack["nonce"]!=challenge["nonce"] || ack["status"]!="authorized" || !root.alive() {
                return Err("Recovery tool action not authenticated");
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(3),exchange).await.map_err(|_|"Recovery peer timed out")??;
        let mut conn=runtime_database(db)?;
        let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
        let op=req["action"].as_str().ok_or("Missing recovery action")?;
        let CaseReadback { phase, resolved, disposition, inspected, reconcile_hold } =
            self.read_case(&tx, native.id, root.pid, agent.session.as_deref(), op == "inspect", seq).map_err(|e|e.to_string())?;
        // A written dispatch is intent, not evidence that the new worker ran.
        let retry:Option<(String,Option<String>)>=tx.query_row("SELECT g.replay_attempt_id,n.disposition FROM task_goal_attempts g
            LEFT JOIN task_goal_attempts n ON n.task_id=g.task_id AND n.attempt_id=g.replay_attempt_id AND NOT n.imported
            WHERE g.task_id=?1 AND g.attempt_id=?2 AND g.replay_attempt_id IS NOT NULL AND g.replay_attempt_id!=g.attempt_id",
            params![self.task.to_string(),self.attempt.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|e|e.to_string())?;
        let original:(String,String)=tx.query_row("SELECT status,execution_state FROM tasks WHERE id=?1 AND project_id=?2",
            params![self.task.to_string(),self.project.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|e|e.to_string())?;
        let follow:Option<(String,Option<String>)>=tx.query_row("SELECT k.replacement_id,
            (SELECT n.disposition FROM task_goal_attempts n JOIN tasks dest ON dest.id=n.task_id
             WHERE n.task_id=k.replacement_id AND dest.project_id=?2 AND dest.recovery_origin_attempt=k.attempt_id AND NOT n.imported ORDER BY n.sequence DESC LIMIT 1)
            FROM goal_recovery_permissions k WHERE k.operation=?1 AND k.replacement_id IS NOT NULL",
            params![self.operation.to_string(),self.project.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|e|e.to_string())?;
        let mut notify=false;
        let status=match op {
            "inspect" => "inspected",
            "reconcile" => match reconcile_hold.as_deref() {
                Some(reason) => reason,
                None => match store::goal_recovery::act(&tx,self.project,self.task,self.attempt,self.operation).map_err(|e|e.to_string())? {
                    store::goal_recovery::Action::Waiting => "Waiting for one scoped text decision. Stop this turn; a committed answer wakes recovery.",
                    action => {
                        tx.execute("UPDATE recovery_owner_turns SET requested=1 WHERE operation=?1",[self.operation.to_string()]).map_err(|e|e.to_string())?;
                        let repaired=crate::routing::recovery::repair(&tx,self.project,self.task,self.attempt).map_err(|e|e.to_string())?;
                        notify=true;
                        if repaired {"restored recorded decision index; verify the original grant and successor"} else if matches!(action,store::goal_recovery::Action::Applied) {
                            "Applied the exact authorized goal disposition; independently verify original and subsequent work."
                        } else {"reconciliation requested; not proof of progress"}
                    }
                },
            },
            "verify" if disposition.as_deref()==Some("retry_authorized") && !retry.as_ref().is_some_and(|(_,outcome)|outcome.is_some()) => "retry authorized; no independent terminal receipt for the fresh attempt yet",
            "verify" if disposition.as_deref()==Some("closed_failed") && !(original.0=="done" && original.1=="failed") => "held: original failed goal closure not confirmed",
            "verify" if follow.as_ref().is_some_and(|(_,result)|result.as_deref()!=Some("achieved")) => "original closed as failed; separate follow-up has not achieved its goal",
            "verify" if disposition.as_deref()==Some("routing_index_restored") && !tx.query_row("SELECT EXISTS(
                SELECT 1 FROM routing_projection_recoveries s JOIN connection_task_attempts a ON a.source_decision_id=s.decision_id
                JOIN task_goal_attempts g ON g.task_id=a.task_id AND g.attempt_id=a.attempt_id AND NOT g.imported
                WHERE s.task_id=?1 AND s.attempt_id=?2 AND s.repaired_ms IS NOT NULL)",
                params![self.task.to_string(),self.attempt.to_string()],|r|r.get::<_,bool>(0)).map_err(|e|e.to_string())? =>
                "index restored; selected successor terminal receipt not yet confirmed",
            "verify" if inspected && resolved => { tx.execute("UPDATE recovery_owner_turns SET verified=1 WHERE operation=?1",[self.operation.to_string()]).map_err(|e|e.to_string())?; "settled" }
            "verify" if inspected => "still held; await matching terminal evidence and verified custody, then verify again",
            "verify" => "refused: inspect the original case first",
            _ => return Err("Unsupported recovery action".into()),
        };
        let outcome:Option<String>=tx.query_row("SELECT disposition FROM task_goal_attempts WHERE task_id=?1 AND attempt_id=?2",params![self.task.to_string(),self.attempt.to_string()],|r|r.get(0)).optional().map_err(|e|e.to_string())?;
        let successors:Vec<(String,String,String)>=tx.prepare("SELECT t.id,t.status,t.execution_state FROM tasks t WHERE t.project_id=?1
            AND (EXISTS(SELECT 1 FROM json_each(t.prerequisite_ids_json) dep WHERE dep.value=?2)
              OR EXISTS(SELECT 1 FROM goal_recovery_permissions k WHERE k.task_id=?2 AND k.attempt_id=?3 AND k.replacement_id=t.id)
              OR EXISTS(SELECT 1 FROM routing_projection_recoveries s WHERE s.task_id=?2 AND s.attempt_id=?3 AND
                 (EXISTS(SELECT 1 FROM connection_task_admissions g WHERE g.task_id=t.id AND g.decision_id=s.decision_id)
                   OR EXISTS(SELECT 1 FROM connection_task_attempts a WHERE a.task_id=t.id AND a.source_decision_id=s.decision_id))))
            ORDER BY t.ordering_position,t.id LIMIT 16").map_err(|e|e.to_string())?
            .query_map(params![self.project.to_string(),self.task.to_string(),self.attempt.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
            .map_err(|e|e.to_string())?.collect::<std::result::Result<_,_>>().map_err(|e|e.to_string())?;
        tx.commit().map_err(|e|e.to_string())?;
        if notify { self.wake.notify_one(); }
        let evidence=store::worker_recoveries(db,self.project,self.task).map_err(|e|e.to_string())?.into_iter().find(|r|r.attempt_id==self.attempt).ok_or("Recovery incident disappeared")?;
        // No original prompts, tool arguments/output, model diagnostics or private reasoning cross the role boundary.
        let mut result=json!({"caseId":self.operation,"attemptId":self.attempt,"sequence":seq,"status":status,"cleanupPhase":phase,
            "elapsedMs":evidence.elapsed_ms,"observation":evidence.observation,"actions":evidence.recent_actions,"capabilities":evidence.capabilities,
            "nextReadback":evidence.next_readback,"resolved":resolved,"disposition":disposition,"original":original,"retry":retry,"followUp":follow,"goal":outcome,"successors":successors});
        if op == "inspect" {
            result["reconcileAuthority"] = json!({
                "canRequest": reconcile_hold.is_none(), "remainingToolCalls": MAX_TOOL_CALLS - seq,
                "reason": reconcile_hold.as_deref().unwrap_or("The owning queue can accept a guarded reconciliation request; authority is rechecked on the call.")
            });
        }
        let tmp=reply.with_extension("pending");private_write(&tmp,result.to_string().as_bytes())?;fs::rename(tmp,reply).map_err(|e|e.to_string())
    }
}

impl VerifiedOmpExecutor {
    pub(super) fn offer_owner(&self, task: &Task, attempt: Uuid, wake: Arc<tokio::sync::Notify>, cancel: Cancellation) -> Result<Option<CloseFuture>> {
        let Ok(permit)=self.owner_gate.clone().try_lock_owned() else {return Ok(None)};
        if self.usage.snapshot().paused || self.dispatch_gate(task.project_id,task.agent_id)?.paused() {return Ok(None)}
        let Some(case)=Case::reserve(&self.database, task, attempt, wake)? else {return Ok(None)};
        let mut executor=self.clone();let mut command=task.clone();
        Ok(Some(Box::pin(async move {
            let _permit=permit;
            let result=async {
                let project=crate::project_binding::authorize(&executor.database,&executor.herdr,case.project).await.map_err(|e|e.to_string())?;
                let b=&project.workspace_binding;
                executor.herdr=executor.bound_source(&project)?;
                let model=command.assigned_agent.as_ref().map(|a|a.model.as_str()).or(command.model.as_deref()).ok_or("No authorized model on this incident")?.to_owned();
                check_cancel(&cancel)?;executor.provision_slot(&project,SLOT.into(),&model,NAME,None).await?;
                let key=(case.project,b.workspace_id.clone().ok_or("Missing recovery workspace")?,SLOT.to_owned());
                let slot=executor.agents.lock().await.get(&key).cloned().ok_or("Recovery owner lost its enrolled slot")?;
                let mut agent=slot.lock().await;
                command.id=case.operation;command.execution_attempt=None;command.images.clear();command.context_spaces.clear();command.task_config=None;command.description=None;command.title=NAME.into();
                let outcome=async {
                    {
                        let mut db=runtime_database(&executor.database)?;
                        let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
                        let operation=case.operation.to_string();
                        let runtime=agent.runtime.as_ref().ok_or("Recovery enrollment disappeared before publication")?;
                        if tx.execute("UPDATE recovery_owner_turns SET state='active' WHERE operation=?1 AND state='reserved'",
                            [&operation]).map_err(|e|e.to_string())? != 1 {return Err("Recovery reservation changed before dispatch".into())}
                        // Native task projection authenticates the journal marker by its exact runtime
                        // and session. This is read-only provenance, not an ordinary task binding.
                        if tx.execute("INSERT INTO project_managed_prompt_sources(project_id,task_id,runtime_id,evidence)
                            SELECT project_id,?1,runtime_id,evidence FROM project_managed_runtimes
                            WHERE project_id=?2 AND slot_key=?3 AND runtime_id=?4 AND json_extract(evidence,'$.phase')='running'",
                            params![operation,case.project.to_string(),SLOT,runtime.id.to_string()]).map_err(|e|e.to_string())? != 1 {
                            return Err("Recovery command could not be bound to its native journal".into())
                        }
                        tx.commit().map_err(|e|e.to_string())?;
                    }
                    let ended=tokio::time::timeout(Duration::from_secs(180),executor.turn(&agent,&command,None,TurnMode::Recovery(&case),&[],&cancel)).await.map_err(|_|"Recovery turn deadline reached")??;
                    if !ended.success {return Err(ended.error.unwrap_or_else(||"Recovery turn ended without verified native completion".into()));}
                    let verified:bool=runtime_database(&executor.database)?.query_row("SELECT inspected AND verified FROM recovery_owner_turns
                        WHERE operation=?1 AND state='active'",[case.operation.to_string()],|r|r.get(0)).map_err(|e|e.to_string())?;
                    if verified { Ok(()) } else { Err("Attempt still held: no verified settlement readback. Do not replay an uncertain action.".into()) }
                }.await;
                let cleanup=executor.cleanup_slot(&key,&slot,&mut agent).await;cleanup.and(outcome)
            }.await;
            let (state,reason)=match &result {Ok(())=>("finished",None),Err(e)=>("held",Some(e.as_str()))};
            runtime_database(&executor.database)?.execute("UPDATE recovery_owner_turns SET state=CASE WHEN ?2='held' AND answer_turn=0 AND EXISTS(
                SELECT 1 FROM goal_recovery_permissions k WHERE k.operation=?1 AND k.applied_ms IS NULL) THEN 'waiting_input' ELSE ?2 END,
                diagnostic=substr(?3,1,500) WHERE operation=?1",params![case.operation.to_string(),state,reason]).map_err(|e|e.to_string())?;
            case.wake.notify_one();result
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_reports_reconcile_gate_without_spending_or_caching_authority() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sqlite3");
        store::initialize(&path).unwrap();
        let mut db = runtime_database(&path).unwrap();
        let case = Case {
            operation: Uuid::new_v4(), project: Uuid::new_v4(), task: Uuid::new_v4(),
            attempt: Uuid::new_v4(), wake: Arc::new(tokio::sync::Notify::new()),
        };
        let runtime = Uuid::new_v4();
        db.execute_batch(&format!("
            INSERT INTO projects(id,name) VALUES('{project}','Test');
            INSERT INTO tasks(id,title,status,execution_state,project_id) VALUES('{task}','Test','doing','running','{project}');
            INSERT INTO project_playback_intent(project_id,playing,generation) VALUES('{project}',1,1);
            INSERT INTO connection_task_attempts(task_id,attempt_id) VALUES('{task}','{attempt}');
            INSERT INTO task_worker_incidents(task_id,attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,progress,play_generation,retry_spent)
                VALUES('{task}','{attempt}',1,1,1,'lost','lost','','',1,0);
            INSERT INTO recovery_owner_turns(operation,task_id,attempt_id,play_generation,state) VALUES('{operation}','{task}','{attempt}',1,'active');
            INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
                VALUES('{project}','recovery-owner','{runtime}','{{\"phase\":\"running\",\"root\":{{\"pid\":123}},\"session\":\"owner\"}}','[]');",
            project=case.project, task=case.task, attempt=case.attempt, operation=case.operation)).unwrap();

        let read = |db: &mut Connection, session, inspecting, seq| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            let snapshot = case.read_case(&tx, runtime, 123, Some(session), inspecting, seq)?;
            tx.commit()?;
            rusqlite::Result::Ok(snapshot.reconcile_hold)
        };
        assert!(matches!(read(&mut db, "other", true, 1), Err(rusqlite::Error::QueryReturnedNoRows)));
        let gate = |db: &mut Connection, inspecting, seq| read(db, "owner", inspecting, seq).unwrap();
        assert_eq!(gate(&mut db, false, 1).as_deref(), Some("refused: inspect the original case first"));
        assert_eq!(gate(&mut db, true, 2), None);
        db.execute("UPDATE project_playback_intent SET playing=0 WHERE project_id=?1",[case.project.to_string()]).unwrap();
        assert_eq!(gate(&mut db, false, 3).as_deref(), Some("refused: playback is not active"));
        assert_eq!(gate(&mut db, true, 4), gate(&mut db, false, 5));
        db.execute("UPDATE project_playback_intent SET playing=1 WHERE project_id=?1",[case.project.to_string()]).unwrap();
        assert_eq!(gate(&mut db, true, MAX_TOOL_CALLS).as_deref(), Some("refused: no recovery tool calls remain this turn"));
        assert_eq!(gate(&mut db, false, MAX_TOOL_CALLS), None); // The last call itself is usable.
        db.execute("UPDATE recovery_owner_turns SET requested=1 WHERE operation=?1",[case.operation.to_string()]).unwrap();
        assert_eq!(gate(&mut db, true, 1).as_deref(), Some("previously requested; read back, never reissue"));
    }
}
