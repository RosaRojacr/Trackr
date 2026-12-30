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
            AND ((t.status='todo' AND t.execution_state='failed' AND i.observation='goal_decision' AND a.goal_scope_current) OR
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
               ((?6 AND state IN ('reserved','active') AND resumptions=0) OR (state='waiting_input' AND answer_turn=0 AND NOT requested AND EXISTS(
                  SELECT 1 FROM goal_recovery_permissions k JOIN shared_questions q ON q.id=k.question_id
                  WHERE k.operation=recovery_owner_turns.operation AND k.task_id=excluded.task_id AND k.attempt_id=excluded.attempt_id
                    AND q.task_id=k.task_id AND q.project_id=?2 AND k.applied_ms IS NULL AND q.status='answered')))",
            params![case.operation.to_string(),case.project.to_string(),case.task.to_string(),case.attempt.to_string(),boot,resume]).map_err(|e| e.to_string())?;
        if count==1 {
            let id:String=tx.query_row("SELECT operation FROM recovery_owner_turns WHERE task_id=?1 AND attempt_id=?2",
                params![case.task.to_string(),case.attempt.to_string()],|r|r.get(0)).map_err(|e|e.to_string())?;
            case.operation=id.parse::<Uuid>().map_err(|e|e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok((count == 1).then_some(case))
    }

    fn activate(&self, db: &Path, agent: &SpaceAgent) -> Result<()> {
        let runtime = agent.runtime.as_ref().ok_or("Recovery enrollment disappeared before publication")?;
        let mut conn = runtime_database(db)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        let operation = self.operation.to_string();
        if tx.execute("UPDATE recovery_owner_turns SET state='active' WHERE operation=?1 AND state='reserved'
            AND EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?2 AND playing AND generation=play_generation)",
            params![operation, self.project.to_string()]).map_err(|e| e.to_string())? != 1 {
            return Err("Recovery reservation changed before dispatch".into());
        }
        // Bind the command to this journal, never to a later occupant of the slot.
        if tx.execute("INSERT INTO project_managed_prompt_sources(project_id,task_id,runtime_id,evidence)
            SELECT project_id,?1,runtime_id,evidence FROM project_managed_runtimes
            WHERE project_id=?2 AND slot_key=?3 AND runtime_id=?4 AND json_extract(evidence,'$.phase')='running'",
            params![operation, self.project.to_string(), SLOT, runtime.id.to_string()]).map_err(|e| e.to_string())? != 1 {
            return Err("Recovery command could not be bound to its native journal".into());
        }
        tx.commit().map_err(|e| e.to_string())
    }

    fn finish(&self, db: &Path, result: &Result<()>) -> Result<()> {
        let (state, reason) = match result { Ok(()) => ("finished", None), Err(e) => ("held", Some(e.as_str())) };
        runtime_database(db)?.execute("UPDATE recovery_owner_turns SET state=CASE WHEN ?2='held' AND answer_turn=0 AND EXISTS(
            SELECT 1 FROM goal_recovery_permissions k WHERE k.operation=?1 AND k.applied_ms IS NULL) THEN 'waiting_input' ELSE ?2 END,
            diagnostic=substr(?3,1,500) WHERE operation=?1 AND state IN ('reserved','active')",
            params![self.operation.to_string(), state, reason]).map_err(|e| e.to_string())?;
        self.wake.notify_one();
        Ok(())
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
                  WHEN p.generation IS NOT o.play_generation OR i.play_generation IS NOT o.play_generation THEN 'refused: playback generation changed'
                  WHEN a.attempt_id IS NOT i.attempt_id THEN 'refused: no current custody of this attempt'
                  WHEN i.observation='goal_decision' AND NOT a.goal_scope_current THEN 'refused: original goal scope changed'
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
               AND EXISTS(SELECT 1 FROM project_managed_runtimes r JOIN project_managed_prompt_sources s USING(project_id,runtime_id)
                   WHERE r.project_id=t.project_id AND r.runtime_id=?5 AND r.slot_key='recovery-owner'
                   AND s.task_id=o.operation AND s.evidence=r.evidence AND json_extract(r.evidence,'$.phase')='running'
                   AND json_extract(r.evidence,'$.root.pid')=?6 AND json_extract(r.evidence,'$.session')=?7)",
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
            || occupancy.is_none_or(|id| id.is_nil()) || occupancy != native.occupancy_id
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
                AND n.parent_attempt_id=g.attempt_id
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
            "verify" if disposition.as_deref()==Some("retry_authorized") && !retry.as_ref().is_some_and(|(_,outcome)|outcome.as_deref()==Some("achieved")) =>
                "retry returned without achieving the goal; check the new attempt's hold",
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

struct OwnerBudget<'a> {
    executor: &'a VerifiedOmpExecutor,
    operation: Uuid,
}

impl OwnerBudget<'_> {
    async fn run<T>(self, turn: impl Future<Output = Result<T>>) -> Result<T> {
        // Keep polling the same turn, including its pause monitor. Only this
        // seat's automatic boundary waits and confirmed native holds stop time.
        execution_timeout(
            Instant::now() + Duration::from_secs(180),
            || self.executor.usage_wait(self.operation).elapsed(),
            turn,
        ).await.map_err(|_| "Recovery turn deadline reached")?
    }
}

impl Drop for OwnerBudget<'_> {
    fn drop(&mut self) {
        // No queue task clears this operation. An answer reuses its ID, but
        // must not inherit suspension credit from the question turn.
        self.executor.usage_waits.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.operation);
    }
}

impl VerifiedOmpExecutor {
    /// A refused close can outlive its turn, including in the live slot cache.
    /// Only the roster's authenticated snapshot may finish that stop; never
    /// call stop() here, signal a process, close a pane or consume an answer.
    pub(super) fn observe_recovery_close(&self, project: &Project, observed: &RuntimeEvidence,
        presence: &NativePresence<'_>, wake: &tokio::sync::Notify) -> Result<()> {
        observed.require_root_scope(project, SLOT)?;
        let (Some(pane), Some(terminal), Some(root), Some(shell)) =
            (&observed.pane, &observed.terminal, &observed.root, &observed.shell)
            else { return Err("Incomplete recovery seat identity; retaining custody.".into()) };
        let retired = |process: &ProcessIdentity| process.pid != 0
            && process.start_ticks().is_some_and(|ticks| ticks != 0) && process.confirmed_gone();
        if !matches!(observed.phase, RuntimePhase::Stopping | RuntimePhase::ClosingPane | RuntimePhase::Cleaned)
            || observed.tab.as_deref().is_none_or(str::is_empty) || terminal.is_empty() || pane.is_empty()
            || observed.identity.boot != boot_identity()? || root.pid == shell.pid || !retired(root) || !retired(shell)
            || presence.panes.contains_key(pane.as_str())
            || presence.pane_records.iter().any(|p| p["terminal_id"].as_str().is_none_or(|id| id.is_empty() || id == terminal))
            || observed.identity.occupancy_id.is_some_and(|id| {
                let occupancy = id.to_string();
                presence.pane_records.iter().chain(presence.agents.values().copied())
                    .any(|record| record["occupancy_id"] == occupancy)
            })
        {
            return Ok(());
        }

        // A still-finishing owner, acquisition or shutdown keeps its own
        // cleanup authority. A later roster read can observe its result.
        let Ok(_owner) = self.owner_gate.try_lock() else { return Ok(()) };
        let Ok(_acquisition) = self.acquisition.try_lock() else { return Ok(()) };
        let Ok(_recovery) = self.recovery.try_lock() else { return Ok(()) };
        let Ok(mut agents) = self.agents.try_lock() else { return Ok(()) };
        let key = (project.id, observed.workspace.clone(), SLOT.to_owned());
        let slot = agents.get(&key).cloned();
        let Ok(mut cached) = slot.as_ref().map(|slot| slot.try_lock()).transpose() else { return Ok(()) };
        let db = runtime_database(&self.database)?;
        let bound = crate::project_binding::require_ready_db(&db, project.id).map_err(|e| e.to_string())?;
        if bound.workspace_binding != project.workspace_binding {
            return Err("Workspace changed during recovery close observation.".into());
        }
        let row: Option<(String, String)> = db.query_row(
            "SELECT r.evidence,r.processes FROM project_managed_runtimes r
             JOIN worker_runtime_cleanup c USING(project_id,runtime_id)
             WHERE r.project_id=?1 AND r.slot_key=?2 AND r.runtime_id=?3
               AND NOT EXISTS(SELECT 1 FROM project_managed_prompt_sources s
                   WHERE s.project_id=r.project_id AND s.runtime_id=r.runtime_id
                     AND s.evidence!=json_set(r.evidence,'$.phase','running'))",
            params![project.id.to_string(), SLOT, observed.identity.id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional().map_err(|e| e.to_string())?;
        let Some((evidence, processes)) = row else { return Ok(()) };
        let current: RuntimeEvidence = serde_json::from_str(&evidence).map_err(|e| e.to_string())?;
        let processes: Vec<ProcessIdentity> = serde_json::from_str(&processes).map_err(|e| e.to_string())?;
        if current != *observed || !processes.contains(root) || !processes.iter().all(retired) {
            return Ok(());
        }
        let mut restored;
        let agent = match cached.as_deref_mut() {
            Some(agent) => {
                if RuntimeEvidence::capture(agent)? != current || !agent.owned.snapshot().contains(root)
                    || !agent.owned.confirmed_gone() { return Ok(()) }
                agent
            }
            None => {
                restored = current.restore(processes)?;
                &mut restored
            }
        };
        if agent.phase != RuntimePhase::Cleaned { self.finish_stop(agent)?; }
        self.release_runtime(agent)?;
        agents.remove(&key);
        // The original actor alone can revalidate the case, reserve its one
        // answer turn and request the bound disposition through the tool.
        wake.notify_one();
        Ok(())
    }

    pub(super) fn offer_owner(&self, task: &Task, attempt: Uuid, wake: Arc<tokio::sync::Notify>, cancel: Cancellation) -> Result<Option<CloseFuture>> {
        let Ok(permit)=self.owner_gate.clone().try_lock_owned() else {return Ok(None)};
        if self.usage.snapshot().paused || self.usage.resources.throttled()
            || self.dispatch_gate(task.project_id,task.agent_id)?.paused() {return Ok(None)}
        let Some(case)=Case::reserve(&self.database, task, attempt, wake)? else {return Ok(None)};
        let mut executor=self.clone();let mut command=task.clone();
        Ok(Some(Box::pin(async move {
            let _permit=permit;
            let _seat = executor.usage.resources.enter(case.operation);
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
                    case.activate(&executor.database, &agent)?;
                    let budget = OwnerBudget { executor: &executor, operation: case.operation };
                    let ended = budget.run(executor.turn(&agent, &command, None, TurnMode::Recovery(&case), &[], &cancel)).await?;
                    if !ended.success {return Err(ended.error.unwrap_or_else(||"Recovery turn ended without verified native completion".into()));}
                    let verified:bool=runtime_database(&executor.database)?.query_row("SELECT inspected AND verified FROM recovery_owner_turns
                        WHERE operation=?1 AND state='active'",[case.operation.to_string()],|r|r.get(0)).map_err(|e|e.to_string())?;
                    if verified { Ok(()) } else { Err("Attempt still held: no verified settlement readback. Do not replay an uncertain action.".into()) }
                }.await;
                let cleanup=executor.cleanup_slot(&key,&slot,&mut agent,RuntimeDisposition::Close).await;cleanup.and(outcome)
            }.await;
            case.finish(&executor.database, &result)?;
            result
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixListener, sync::mpsc};

    #[tokio::test(start_paused = true)]
    async fn recovery_turn_survives_pressure_and_quota_without_redispatch_and_can_cancel() {
        use crate::resources::Pressure;
        let dir = tempfile::tempdir().unwrap();
        let (quota, receiver) = watch::channel(crate::usage::UsageStatus::default());
        let executor = VerifiedOmpExecutor::new(dir.path().join("unused.sqlite"), dir.path().into(),
            UsageGuard::from_receiver(receiver), "http://127.0.0.1:1".into());
        let operation = Uuid::new_v4();
        let gate = &executor.usage.resources;
        for cancel in [false, true] {
            let _seat = gate.enter(operation);
            let (stop, receiver) = watch::channel(false);
            let cancellation = Cancellation::new(receiver);
            let starts = std::cell::Cell::new(0);
            let boundary = tokio::sync::Notify::new();
            let turn = OwnerBudget { executor: &executor, operation }.run(async {
                starts.set(starts.get() + 1);
                boundary.notified().await;
                executor.wait_for_usage(operation, Uuid::new_v4(), None, &cancellation).await
            });
            tokio::pin!(turn);
            assert!(futures_util::poll!(turn.as_mut()).is_pending());
            gate.sample(Pressure::Critical);
            boundary.notify_one();
            assert!(futures_util::poll!(turn.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(300)).await;
            assert!(futures_util::poll!(turn.as_mut()).is_pending());
            if cancel {
                stop.send_replace(true);
            } else {
                quota.send_modify(|status| status.paused = true);
                for _ in 0..15 { gate.sample(Pressure::Healthy); }
                assert!(!gate.held(operation));
                assert!(futures_util::poll!(turn.as_mut()).is_pending());
                tokio::time::advance(Duration::from_secs(300)).await;
                assert!(futures_util::poll!(turn.as_mut()).is_pending());
                quota.send_modify(|status| status.paused = false);
            }
            let std::task::Poll::Ready(result) = futures_util::poll!(turn.as_mut()) else {
                panic!("the pending recovery turn did not resume or cancel");
            };
            if cancel { assert!(result.unwrap_err().contains("cancelled")); } else { result.unwrap(); }
            assert_eq!(starts.get(), 1);
            assert_eq!(executor.usage_wait(operation).elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_turn_retains_spent_budget_across_holds_and_unrelated_events() {
        use crate::resources::Pressure;
        let dir = tempfile::tempdir().unwrap();
        let executor = VerifiedOmpExecutor::new(dir.path().join("unused.sqlite"), dir.path().into(),
            UsageGuard::disabled(), "http://127.0.0.1:1".into());
        let [operation, peer, project] = std::array::from_fn(|_| Uuid::new_v4());
        let gate = &executor.usage.resources;
        let _seats = [operation, peer].map(|task| gate.enter(task));
        let (_stop, receiver) = watch::channel(false);
        let cancellation = Cancellation::new(receiver);
        // Manual dispatch intent blocks the command, but does not stop its clock.
        executor.set_dispatch_paused(project, true);
        let turn = OwnerBudget { executor: &executor, operation }
            .run(executor.wait_for_usage(operation, project, None, &cancellation));
        tokio::pin!(turn);
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(120)).await;
        gate.sample(Pressure::Critical);
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(300)).await;
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        for _ in 0..20 { gate.sample(Pressure::Healthy); }
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(30)).await;
        gate.sample(Pressure::High);
        assert!(gate.held(peer) && !gate.held(operation));
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(futures_util::poll!(turn.as_mut()).is_pending());
        let result = tokio::time::timeout(Duration::from_secs(2), turn).await.unwrap();
        assert_eq!(result.unwrap_err(), "Recovery turn deadline reached");
        assert_eq!(executor.usage_wait(operation).elapsed(), Duration::ZERO);
    }

    // Run the actual owner tool, including the command-scoped Unix peer challenge.
    // The peer is this test process, never enrolled for signalling or termination.
    async fn answer_turn(executor: &VerifiedOmpExecutor, case: &Case) {
        let path = &executor.database;
        let project = crate::project_binding::require_ready(path, case.project).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("watch.sock")).unwrap();
        let session = Uuid::new_v4().to_string();
        let mut seat = SpaceAgent {
            workspace: project.workspace_binding.workspace_id.clone().unwrap(),
            cwd: project.workspace_binding.cwd.as_deref().unwrap().into(),
            model: "provider/model".into(), name: NAME.into(), directory: dir.path().into(),
            extension: dir.path().join("bridge.ts"), pane: Some("answer-pane".into()), tab: Some("answer-tab".into()),
            terminal: Some("answer-terminal".into()), root: ProcessIdentity::read(std::process::id()), shell: None,
            owned: OwnedProcesses::default(), session: Some(session.clone()), session_file: None, runtime: None,
            phase: RuntimePhase::Running,
        };
        executor.claim_runtime(&project, SLOT.into(), None, None, &mut seat).unwrap();
        let occupancy = Uuid::new_v4();
        seat.runtime.as_mut().unwrap().occupancy_id = Some(occupancy);
        executor.persist_runtime(&seat).unwrap();
        case.activate(path, &seat).unwrap();
        let run = Uuid::new_v4().simple().to_string();
        let request = dir.path().join(format!("recovery-{run}.json"));
        for (sequence, action) in [(1,"inspect"), (2,"reconcile"), (3,"reconcile"), (4,"verify")] {
            private_write(&request, json!({"runId":run,"caseId":case.operation,"pid":std::process::id(),
                "sessionId":session,"sequence":sequence,"action":action}).to_string().as_bytes()).unwrap();
            let peer = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let challenge: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(challenge, json!({"v":WATCH_PROTOCOL,"nonce":challenge["nonce"],"op":"owner_action",
                    "action":action,"sequence":sequence,"task":case.operation,"run":run,
                    "runtime":seat.runtime.as_ref().unwrap().id,"occupancy":occupancy,"session":session}));
                let ack = json!({"v":WATCH_PROTOCOL,"nonce":challenge["nonce"],"status":"authorized"});
                stream.get_mut().write_all(ack.to_string().as_bytes()).await.unwrap();
            };
            let (result, ()) = tokio::join!(case.service(path, &seat, &run, Some(occupancy)), peer);
            result.unwrap();
            let reply = read_receipt(&dir.path().join(format!("recovery-{run}-{sequence}.reply"))).unwrap().unwrap();
            let status = reply["status"].as_str().unwrap();
            match sequence {
                1 => assert_eq!(reply["reconcileAuthority"]["canRequest"], true),
                2 => assert!(status.starts_with("Applied the exact authorized"), "{status}"),
                3 => assert!(status.starts_with("previously requested"), "{status}"),
                _ => assert!(status.contains("no independent terminal receipt"), "{status}"),
            }
        }
        case.finish(path, &Err("Awaiting the independent retry receipt".into())).unwrap();
    }

    // Only the provider and its native bridge are fixture peers. The queue owns
    // startup, the answer turn, admission, execution and terminal settlement.
    struct RecoveryHarness {
        native: VerifiedOmpExecutor,
        operation: Uuid,
        target: PathBuf,
        started: mpsc::UnboundedSender<Uuid>,
    }

    impl TaskExecutor for RecoveryHarness {
        fn ready(&self, project: Uuid) -> CloseFuture {
            let db = self.native.database.clone();
            Box::pin(async move { crate::project_binding::require_ready(&db, project).map(|_| ()).map_err(|e| e.to_string()) })
        }
        fn recovery_turn(&self, task: &Task, attempt: Uuid, wake: Arc<tokio::sync::Notify>, _: Cancellation) -> Result<Option<CloseFuture>> {
            let native = self.native.clone();
            let Some(case) = Case::reserve(&native.database, task, attempt, wake)? else { return Ok(None) };
            assert_eq!(case.operation, self.operation);
            assert!(Case::reserve(&native.database, task, attempt, case.wake.clone())?.is_none());
            Ok(Some(Box::pin(async move {
                answer_turn(&native, &case).await;
                Ok(())
            })))
        }
        fn execute(&self, task: Task, _: Cancellation) -> ExecutionFuture {
            let attempt = task.execution_attempt.unwrap();
            assert!(store::goal_retry_summary(&self.native.database, &task).unwrap().unwrap().contains("Partial proof only"));
            self.started.send(attempt).unwrap();
            let target = self.target.clone();
            Box::pin(async move {
                // Resolve the uncertain effect by inspecting it, not repeating it.
                let read = Command::new("cat").arg(target).output().await.unwrap();
                assert!(read.status.success());
                assert_eq!(read.stdout, b"verified original effect");
                ExecutionResult {
                    goal_report: Some(GoalReport { outcome: crate::types::GoalOutcome::Succeeded,
                        reason: "The original target now matches".into(), evidence: String::from_utf8(read.stdout).unwrap(),
                        replay_safe: false }),
                    ..ExecutionResult::success("Verified by independent target readback")
                }
            })
        }
        fn cancel(&self, _: Task) -> CloseFuture { panic!("unexpected cancellation") }
        fn close(&self) -> CloseFuture { Box::pin(async { Ok(()) }) }
    }

    #[tokio::test]
    async fn recovery_seat_readback_wakes_only_after_exact_exit_and_preserves_bound_answer() {
        for (phase, decision, cached) in [(RuntimePhase::Stopping, "guard_refused", true),
                                         (RuntimePhase::ClosingPane, "acknowledgement_lost", false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("recovery.sqlite");
            store::test_initialize(&path).unwrap();
            let task = store::create(&path, serde_json::from_value(json!({
                "title":"Verify the target", "model":"provider/model"
            })).unwrap()).unwrap();
            let project = task.project_id;
            let socket = dir.path().join("native.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let db = runtime_database(&path).unwrap();
            db.execute("UPDATE project_workspace_bindings SET endpoint=?1,incarnation=?2,
                binding=json_set(binding,'$.endpoint',?1,'$.server_incarnation',?2,'$.cwd',?3) WHERE project_id=?4",
                params![socket.to_string_lossy(), ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap(),
                    dir.path().to_string_lossy(), project.to_string()]).unwrap();
            let bound = crate::project_binding::require_ready(&path, project).unwrap();
            let workspace = bound.workspace_binding.workspace_id.clone().unwrap();
            let durable = bound.workspace_binding.durable_id.unwrap();
            store::set_playback_intent(&path, project, true).unwrap();
            let generation = || db.query_row("SELECT generation FROM project_playback_intent WHERE project_id=?1",
                [project.to_string()], |row|row.get::<_, i64>(0)).unwrap();
            let original_generation = generation();
            let claim = store::claim_task(&path, false).unwrap().unwrap();
            let attempt = claim.execution_attempt.unwrap();
            let target = dir.path().join("target");
            fs::write(&target, b"verified original effect").unwrap();
            let runtime = Uuid::new_v4();
            let run = Uuid::new_v4();
            let dispatch = json!({"run":run,"runtime":{"identity":{"id":runtime,"project":project,"slot":claim.agent_slot()}}});
            db.execute("UPDATE connection_task_attempts SET worker_dispatch=?1 WHERE attempt_id=?2",
                params![dispatch.to_string(),attempt.to_string()]).unwrap();
            assert!(store::goal_recovery::record_checkpoint(&path, &claim, attempt, runtime, run, &unknown_checkpoint()).unwrap());
            let report = GoalReport { outcome: crate::types::GoalOutcome::Partial, reason:"Unconfirmed effects".into(),
                evidence:"Partial proof only".into(), replay_safe:false };
            store::finish_queue_execution_in(&path, project, task.id, attempt, true, "partial", None,
                &[], false, false, Some(&report)).unwrap();
            assert!(store::claim_task(&path, false).unwrap().is_none());
            let wake = Arc::new(tokio::sync::Notify::new());
            let reserve = || Case::reserve(&path, &task, attempt, wake.clone()).unwrap();
            let case = reserve().unwrap();
            let operation = case.operation.to_string();

            let executor = VerifiedOmpExecutor::new(path.clone(), dir.path().into(), UsageGuard::disabled(), "http://127.0.0.1:1".into());
            let mut seat = executor.prepare_slot(&bound, SLOT.into(), None, None, workspace.clone(), dir.path().into(), "provider/model").unwrap();
            let mut shell = Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
            let mut root = Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
            seat.shell = ProcessIdentity::read(shell.id().unwrap());
            seat.root = seat.owned.add_root(root.id().unwrap());
            seat.phase = RuntimePhase::Running;
            seat.session = Some(Uuid::new_v4().to_string());
            seat.pane = Some("old-pane".into());
            seat.tab = Some("old-tab".into());
            seat.terminal = Some("old-terminal".into());
            seat.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
            executor.persist_runtime(&seat).unwrap();
            case.activate(&path, &seat).unwrap();
            assert!(matches!(store::goal_recovery::act(&db, project, task.id, attempt, case.operation).unwrap(),
                store::goal_recovery::Action::Waiting));
            let question: String = db.query_row("SELECT question_id FROM goal_recovery_permissions WHERE operation=?1",
                [&operation], |r| r.get(0)).unwrap();
            questions::reserve(&path, question.parse().unwrap(), &questions::QuestionAnswer::Submit {
                results:vec![questions::AskResult { id:"decision".into(), selected_options:vec!["Authorize one retry".into()],
                    custom_input:None, note:None, timed_out:None }]
            }).unwrap();
            let private = seat.directory.clone();
            let key = (project, workspace.clone(), SLOT.into());
            let slot = Arc::new(Mutex::new(seat));
            executor.agents.lock().await.insert(key.clone(), slot.clone());
            let cwd = dir.path().to_owned();
            let shell_pid = shell.id().unwrap();
            let shell_start = ProcessIdentity::read(shell_pid).unwrap().start_ticks().unwrap();
            let server = tokio::spawn(async move {
                let mut reads = [("peer","peer-terminal"), ("old-pane","replacement"),
                                 ("moved","old-terminal"), ("peer","peer-terminal")].into_iter();
                let mut close_sent = false;
                let panes = json!([{"workspace_id":workspace,"pane_id":"old-pane","tab_id":"old-tab",
                    "terminal_id":"old-terminal","cwd":cwd},{"workspace_id":workspace,"pane_id":"peer",
                    "terminal_id":"peer-terminal","tab_id":"peer-tab","cwd":cwd}]);
                let workspaces = json!([{"workspace_id":workspace,"durable_id":durable,"identity_persisted":true}]);
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "session.snapshot" => {
                            let current = if !close_sent { panes.clone() } else {
                                let (pane, terminal) = reads.next().unwrap();
                                json!([{"workspace_id":workspace,"pane_id":pane,"tab_id":"peer-tab","terminal_id":terminal}])
                            };
                            json!({"snapshot":{"workspaces":workspaces,"panes":current,"agents":[]}})
                        }
                        "workspace.list" => json!({"workspaces":workspaces}),
                        "pane.list" => json!({"panes":panes}),
                        "pane.process_info" => json!({"process_info":{"shell_pid":shell_pid,"foreground_process_group_id":shell_pid}}),
                        "pane.close_if_idle" => {
                            assert!(!close_sent, "cleanup must not be replayed");
                            close_sent = true;
                            assert_eq!(request["params"], json!({"pane_id":"old-pane","expected_terminal_id":"old-terminal",
                                "expected_shell_pid":shell_pid,"expected_shell_start_ticks":shell_start}));
                            if decision=="guard_refused" {
                                let error = json!({"id":request["id"],"error":{"code":"occupancy_conflict","message":"Guard refused"}});
                                stream.get_mut().write_all(format!("{error}\n").as_bytes()).await.unwrap();
                            }
                            continue;
                        }
                        method => panic!("unexpected method {method}"),
                    };
                    stream.get_mut().write_all(format!("{}\n", json!({"id":request["id"],"result":result})).as_bytes()).await.unwrap();
                    if reads.len() == 0 { break; }
                }
            });
            let stop = private.join("stop");
            let retire = tokio::spawn(async move {
                while !stop.exists() { sleep(Duration::from_millis(10)).await; }
                root.kill().await.unwrap();
            });
            let mut agent = slot.lock().await;
            let result = executor.cleanup_slot(&key, &slot, &mut agent, RuntimeDisposition::Close).await;
            assert!(result.is_err());
            assert!(agent.phase == phase, "{result:?}");
            assert_eq!(db.query_row("SELECT decision FROM worker_runtime_cleanup", [], |row| row.get::<_, String>(0)).unwrap(), decision);
            let evidence = RuntimeEvidence::capture(&agent).unwrap();
            drop(agent);
            drop(slot);
            retire.await.unwrap();
            case.finish(&path, &result).unwrap();
            wake.notified().await;
            let executor = if cached { executor } else {
                drop(executor);
                VerifiedOmpExecutor::new(path.clone(), dir.path().into(), UsageGuard::disabled(), "http://127.0.0.1:1".into())
            };
            executor.reconcile_recovered(Some(project)).await.unwrap();
            let observe = || executor.observe_native_exits(project, wake.clone());
            observe().await.unwrap();
            assert!(shell.try_wait().unwrap().is_none(), "readback must not signal the shell");
            assert!(reserve().is_none());
            shell.kill().await.unwrap();
            let snapshot = json!({"snapshot":{"workspaces":[{"workspace_id":key.1,"durable_id":durable,
                "identity_persisted":true}],"panes":[],"agents":[]}});
            let presence = NativePresence::parse(&snapshot).unwrap();
            let observe_absence = || executor.observe_recovery_close(&bound, &evidence, &presence, &wake).unwrap();
            for gate in [&executor.owner_gate, &executor.acquisition, &executor.recovery] {
                let _busy = gate.lock().await;
                observe_absence();
                assert!(private.exists(), "concurrent recovery still owns the seat");
            }
            let root = evidence.root.as_ref().unwrap();
            let mut missing = serde_json::to_value(&evidence).unwrap();
            missing["shell"] = Value::Null;
            let missing = serde_json::from_value(missing).unwrap();
            assert!(executor.observe_recovery_close(&bound, &missing, &presence, &wake).is_err());
            for incomplete in [json!([]), json!([root,{"pid":1234,"start":""}]),
                json!([root,ProcessIdentity::read(std::process::id()).unwrap()])] {
                db.execute("UPDATE project_managed_runtimes SET processes=?1", [incomplete.to_string()]).unwrap();
                observe_absence();
                assert!(private.exists(), "all recorded processes must be accounted for");
            }
            db.execute("UPDATE project_managed_runtimes SET processes=?1", [json!([root]).to_string()]).unwrap();
            let mut changed = serde_json::to_value(&evidence).unwrap();
            changed["terminal"] = json!("another-terminal");
            db.execute("UPDATE project_managed_runtimes SET evidence=?1", [changed.to_string()]).unwrap();
            executor.observe_recovery_close(&bound, &serde_json::from_value(changed).unwrap(), &presence, &wake).unwrap();
            assert!(private.exists(), "the original journal must still match");
            db.execute("UPDATE project_managed_runtimes SET evidence=?1", [serde_json::to_string(&evidence).unwrap()]).unwrap();
            for _ in 0..2 {
                observe().await.unwrap();
                assert!(reserve().is_none(), "a reused pane or moved terminal retains custody");
                assert!(private.exists());
            }
            observe().await.unwrap();
            server.await.unwrap();
            assert!(!private.exists());
            assert!(!executor.agents.lock().await.contains_key(&key));
            tokio::time::timeout(Duration::from_secs(1), wake.notified()).await.unwrap();
            assert!(db.query_row("SELECT o.answer_turn=0 AND k.applied_ms IS NULL AND NOT g.replay_pending
                FROM recovery_owner_turns o JOIN goal_recovery_permissions k USING(operation)
                JOIN task_goal_attempts g ON g.task_id=o.task_id AND g.attempt_id=o.attempt_id WHERE o.operation=?1",
                [&operation], |r| r.get::<_, bool>(0)).unwrap());
            let (started, mut attempts) = mpsc::unbounded_channel();
            let runner = crate::queue::QueueRunner::new(path.clone(), Arc::new(RecoveryHarness {
                native: executor, operation: case.operation, target, started,
            }), UsageGuard::disabled());
            let retry = tokio::time::timeout(Duration::from_secs(10), attempts.recv()).await.unwrap().unwrap();
            assert_ne!(retry, attempt);
            tokio::time::timeout(Duration::from_secs(5), async {
                while store::goal_attempts_in(&path, project, task.id).unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            let history = store::goal_attempts_in(&path, project, task.id).unwrap();
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].disposition, "waiting");
            assert_eq!(history[0].report.as_ref().unwrap(), &report);
            assert_eq!(history[1].attempt_id, retry);
            assert_eq!(history[1].parent_attempt_id, Some(attempt));
            assert_eq!(history[1].disposition, "achieved");
            assert_eq!(generation(), original_generation);
            assert!(db.query_row("SELECT o.answer_turn AND o.requested AND k.applied_ms IS NOT NULL AND i.retry_spent
                AND i.disposition='retry_authorized' AND g.replay_attempt_id=?2 AND NOT g.replay_pending
                FROM recovery_owner_turns o JOIN goal_recovery_permissions k USING(operation)
                JOIN task_worker_incidents i ON i.task_id=o.task_id AND i.attempt_id=o.attempt_id
                JOIN task_goal_attempts g ON g.task_id=o.task_id AND g.attempt_id=o.attempt_id WHERE o.operation=?1",
                params![operation,retry.to_string()], |r| r.get::<_,bool>(0)).unwrap());
            assert!(reserve().is_none());
            assert!(store::goal_recovery::candidates(&path, project).unwrap().is_empty());
            runner.shutdown().await.unwrap();
            assert!(attempts.try_recv().is_err());
        }
    }

    #[test]
    fn answered_permission_never_crosses_pause_scope_or_spent_decision() {
        for conflict in ["pause", "spent", "foreign_question", "lost_report", "edited"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("held.sqlite");
            store::test_initialize(&path).unwrap();
            let task = store::create(&path, serde_json::from_value(json!({
                "title":"Check original goal", "model":"provider/model"
            })).unwrap()).unwrap();
            let project = task.project_id;
            store::set_playback_intent(&path, project, true).unwrap();
            let attempt = store::claim_task(&path, false).unwrap().unwrap().execution_attempt.unwrap();
            let report = GoalReport { outcome: crate::types::GoalOutcome::Partial, reason:"Operation unconfirmed".into(),
                evidence:"No independent proof".into(), replay_safe:false };
            store::finish_queue_execution_in(&path, project, task.id, attempt, true, "partial", None,
                &[], false, false, Some(&report)).unwrap();
            let reserve = || Case::reserve(&path, &task, attempt, Arc::default()).unwrap();
            let case = reserve().unwrap();
            let db = runtime_database(&path).unwrap();
            db.execute("UPDATE recovery_owner_turns SET state='active'", []).unwrap();
            let act = || store::goal_recovery::act(&db, project, task.id, attempt, case.operation);
            assert!(matches!(act().unwrap(), store::goal_recovery::Action::Waiting));
            case.finish(&path, &Err("Decision required".into())).unwrap();
            let question: String = db.query_row("SELECT question_id FROM goal_recovery_permissions", [], |r|r.get(0)).unwrap();
            questions::reserve(&path, question.parse().unwrap(), &questions::QuestionAnswer::Submit {
                results: vec![questions::AskResult { id:"decision".into(), selected_options:vec!["Authorize one retry".into()],
                    custom_input:None, note:None, timed_out:None }]
            }).unwrap();
            match conflict {
                "pause" => {
                    store::set_playback_intent(&path, project, false).unwrap();
                    assert!(reserve().is_none());
                    store::set_playback_intent(&path, project, true).unwrap();
                }
                "spent" => { db.execute("UPDATE goal_recovery_permissions SET applied_ms=1", []).unwrap(); }
                "edited" => { db.execute("UPDATE tasks SET title='Different goal'", []).unwrap(); }
                other => {
                    assert_eq!(reserve().unwrap().operation, case.operation);
                    db.execute("UPDATE recovery_owner_turns SET state='active'", []).unwrap();
                    if other=="foreign_question" {
                        db.execute("UPDATE shared_questions SET snapshot=json_set(snapshot,'$.source.operation_id',?1)",
                            [Uuid::new_v4().to_string()]).unwrap();
                    } else {
                        db.execute("UPDATE task_goal_attempts SET report_json='null', effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}'", []).unwrap();
                    }
                }
            }
            assert!(reserve().is_none(), "{conflict}");
            assert!(!matches!(act(), Ok(store::goal_recovery::Action::Applied)), "{conflict}");
            assert!(store::claim_task(&path,false).unwrap().is_none(), "{conflict}");
            assert_eq!(db.query_row("SELECT COUNT(*) FROM shared_questions", [], |r|r.get::<_,usize>(0)).unwrap(), 1);
        }
    }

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
                VALUES('{project}','recovery-owner','{runtime}','{{\"phase\":\"running\",\"root\":{{\"pid\":123}},\"session\":\"owner\"}}','[]');
            INSERT INTO project_managed_prompt_sources SELECT project_id,'{operation}',runtime_id,evidence FROM project_managed_runtimes;",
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
