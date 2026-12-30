//! A single cancellable progress review per workspace. A live assessment may
//! request a drain, but cannot cancel, close, retry or preempt any worker.
use super::*;
use crate::{store::supervision as ledger, supervision::{Outcome,Reason}, types::TaskTypePreferences};
use crate::completion_checks::{CheckRequest, Verdict};
use crate::store::completion_checks::{self as checks, CheckAction};

const HOUR_MS:u64 = 3_600_000;

pub(super) struct Review {
    ticket: ledger::Ticket,
    cancellation: watch::Sender<bool>,
    pub(super) handle: JoinHandle<Result<Answer,String>>,
    operation: Operation,
    observed_run: bool,
}

enum Operation {
    Assessment,
    Check(Arc<CheckRequest>),
    Planner(i64),
}

impl Review {
    pub(super) fn owns_planner(&self)->bool { matches!(self.operation, Operation::Planner(_)) }
}

pub(super) enum Answer {
    Observation(Outcome),
    Checked(Verdict, String),
    Plan(Vec<CreateTask>,String),
    Custody(String),
}

// Total loop time is display evidence, never a second review clock.
fn loop_clock(task:Uuid,attempt:Uuid,p:LoopProgress)->Option<Reason> {
    let hour=p.iteration_elapsed_ms?/HOUR_MS;
    (hour>0).then_some(Reason::LoopHourly{task,attempt,iteration:u32::from(p.iteration),hour})
}

impl Worker {
    pub(super) fn cancel_supervisor(&self) {
        if let Some(review)=&self.supervisor { review.cancellation.send_replace(true); }
    }

    pub(super) fn cancel_completion_check(&self) {
        if self.supervisor.as_ref().is_some_and(|r| matches!(r.operation, Operation::Check(_))) {
            self.cancel_supervisor();
        }
    }

    // A waiting authored decision can return from Play/launch before ordinary
    // claim declines a task. Observe its idle clock without resolving the choice.
    pub(super) fn observe_checked_decision_wait(&mut self) -> Result<(), QueueError> {
        if self.supervisor_allowed(false) && self.active.is_empty()
            && checks::has_candidate(&self.database,self.project_id)? {
            self.state.idle_wait = store::idle::observe(&self.database,self.project_id)?;
        }
        Ok(())
    }

    pub(super) fn reconsider_candidate(&mut self) -> Result<(), QueueError> {
        if !self.supervisor_allowed(false) || !self.active.is_empty() {return Ok(())}
        if self.state.idle_wait.is_none()
            && routing::pending_plain_in(&self.database,self.project_id)?
                .is_some_and(|d| d.status=="waiting" && d.error.is_none()) {
            self.observe_checked_decision_wait()?;
        }
        self.poll_supervisor()
    }

    fn supervisor_allowed(&self, observed_run:bool)->bool {
        self.state.playing && !self.stopping.load(Ordering::Acquire) && (observed_run || !self.reconciling)
            && !self.usage.snapshot().paused && self.state.maintenance.operation_id.is_none()
            && self.pending_completions.is_empty() && self.goal_review.is_none() && self.recovery_turn.is_none()
            && self.list_active.is_none() && self.routing_active.is_none() && self.pending_list.is_none()
            && (observed_run || self.ownership_error.is_none()) && self.roster_error.is_none()
            && self.active.values().all(|a|a.kind==ActiveKind::Automated && a.handle.is_some())
    }

    pub(super) fn poll_supervisor(&mut self)->Result<(),QueueError> {
        if !self.supervisor_allowed(self.supervisor.as_ref().is_some_and(|r|r.observed_run)) { self.cancel_supervisor(); return Ok(()) }
        if self.supervisor.is_some() || self.usage.resources.throttled() { return Ok(()) }
        let now=now_ms();
        let mut due=None;
        if self.active.is_empty() {
            due=ledger::candidate(&self.database,self.project_id,None,now)?;
        } else {
            for a in self.active.values().filter(|a|a.task.task_kind==TaskKind::AgenticLoop) {
                let (Some(attempt),Some(progress))=(a.task.execution_attempt,self.executor.loop_progress_snapshot(a.id)) else {continue};
                let Some(clock)=loop_clock(a.id,attempt,progress) else {continue};
                due=ledger::candidate(&self.database,self.project_id,Some(clock),now)?;
                if due.is_some() {break}
            }
            if due.is_none() && self.active.values().any(|a|a.task.task_kind==TaskKind::Standard) {
                for (task,attempt,hour) in ledger::standard_clocks(&self.database,self.project_id,now,HOUR_MS)? {
                    if self.active.get(&task).is_some_and(|a|a.task.execution_attempt==Some(attempt)) {
                        due=ledger::candidate(&self.database,self.project_id,Some(Reason::Hourly{task,attempt,hour}),now)?;
                        if due.is_some() {break}
                    }
                }
            }
        }
        if let Some((ticket,goals))=due {self.start_supervision(ticket,goals,false,now)?;}
        Ok(())
    }

    fn start_supervision(&mut self, ticket: ledger::Ticket, goals: ProjectGoals, observed_run: bool, now: u64) -> Result<(), QueueError> {
        let action = checks::prepare(&self.database, &ticket, now)?;
        let reason = match action {
            CheckAction::Wait => return Ok(()),
            CheckAction::Dispatch(request) => {
                let (cancellation, receiver) = watch::channel(false);
                let mut cancel = Cancellation(receiver);
                let request = Arc::new(request);
                let registry = self.checks.clone();
                let check = request.clone();
                let handle = tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err("Completion check cancelled.".into()),
                        result = registry.check(&check) => {
                            let (verdict, findings) = result.unwrap_or_else(|error| (Verdict::Inconclusive, error.to_string()));
                            Ok(Answer::Checked(verdict, findings))
                        }
                    }
                });
                self.supervisor = Some(Review { ticket, cancellation, operation: Operation::Check(request), observed_run, handle });
                return Ok(());
            }
            CheckAction::Failed { candidate_sha256, findings } => Reason::CheckFailed { candidate_sha256, findings },
            CheckAction::Unconfigured | CheckAction::Assess if ticket.after_hold => Reason::AfterHold,
            CheckAction::Unconfigured | CheckAction::Assess => ticket.reason.clone(),
        };
        if ticket.after_hold && !ledger::begin_reassessment(&self.database,&ticket,now)? { return Ok(()); }
        let (cancellation, receiver) = watch::channel(false);
        let assessment=self.executor.supervise_workspace(self.project_id,goals,reason,Cancellation(receiver));
        self.supervisor=Some(Review {ticket,cancellation,operation:Operation::Assessment,observed_run,handle:tokio::spawn(async move {assessment.await.map(Answer::Observation)})});
        Ok(())
    }

    /// Restart does not transfer execution custody. An authenticated observation
    /// of the original live worker can still justify a read-only hourly check.
    pub(super) fn check_observed_run(&mut self,task:&Task,attempt:Uuid)->Result<(),QueueError> {
        if self.supervisor.is_some() || self.usage.resources.throttled() || !self.supervisor_allowed(true) {return Ok(())}
        let now=now_ms();
        let due=match task.task_kind {
            TaskKind::Standard=>{
                let clock=ledger::standard_clocks(&self.database,self.project_id,now,HOUR_MS)?.into_iter()
                    .find(|(id,a,_)|*id==task.id && *a==attempt).map(|(task,attempt,hour)|Reason::Hourly{task,attempt,hour});
                match clock {Some(reason)=>ledger::candidate(&self.database,self.project_id,Some(reason),now)?,None=>None}
            }
            TaskKind::AgenticLoop=>match task.loop_progress.and_then(|p|loop_clock(task.id,attempt,p)) {
                Some(reason)=>ledger::candidate(&self.database,self.project_id,Some(reason),now)?,
                None=>None,
            },
            _=>None,
        };
        if let Some((ticket,goals))=due {self.start_supervision(ticket,goals,true,now)?;}
        Ok(())
    }

    pub(super) async fn finish_supervisor(&mut self, result:Result<Result<Answer,String>,tokio::task::JoinError>) {
        let review=self.supervisor.take().expect("polled progress review");
        let result=result.unwrap_or_else(|_|if review.owns_planner() {
            Ok(Answer::Custody("Planner interrupted before confirmed cleanup.".into()))
        } else {Err("Progress assessor interrupted; original work retained.".into())});
        let is_check=matches!(review.operation,Operation::Check(_));
        let permitted=!*review.cancellation.borrow() && self.supervisor_allowed(review.observed_run)
            && (!is_check || self.active.is_empty());
        // A candidate change may have delivered its wake while an old assessment
        // or reserved planner was still draining. Do not defer it to a timer.
        if !permitted && review.owns_planner() && self.state.playing { self.wake.notify_one(); }
        let completion=self.apply_supervisor(review,result,permitted).and_then(|()| {
            if is_check || !permitted { self.reconsider_candidate()?; }
            Ok(())
        });
        if let Err(e)=completion { self.state.error=Some(format!("Workspace supervision held: {e}")); }
        self.publish();
    }

    fn apply_supervisor(&mut self,review:Review,result:Result<Answer,String>,permitted:bool)->Result<(),QueueError> {
        let Review{ticket,operation,..}=review;
        if let Operation::Check(request) = operation {
            if permitted {
                let (verdict, findings) = match result {
                    Ok(Answer::Checked(verdict, findings)) => (verdict, findings),
                    _ => (Verdict::Inconclusive, "Completion checker interrupted; no work was replayed.".into()),
                };
                if checks::complete(&self.database, &ticket, &request, verdict, &findings, now_ms())? {
                    self.supervisor_hold(&ticket)?;
                }
            }
            return Ok(());
        }
        if let Operation::Planner(id)=operation {
            let (tasks,note) = match result {
                Ok(Answer::Custody(why))=>{
                    ledger::uncertain_planner(&self.database,id,&why)?;
                    self.state.error=Some(format!("Trackr couldn't confirm planner cleanup. New work is on hold until shutdown is verified: {why}"));
                    return Ok(())
                }
                Ok(Answer::Plan(tasks,note)) if permitted => match tasks.into_iter().map(|t|store::prepare_task_in(&self.database,self.project_id,t)).collect::<Result<Vec<_>,_>>() {
                    Ok(tasks)=>(tasks,note), Err(e)=>(Vec::new(),e.to_string()),
                },
                Err(e)=>(Vec::new(),e), _=>(Vec::new(),"Planning was cancelled or the planner changed owners. No new work was queued.".into()),
            };
            if ledger::resolve_plan(&self.database,&ticket,id,&tasks,&note)? {
                // Use only ordinary Play admission; the verified executor provisions
                // each new task inside its authorized execute_task boundary.
                self.state.error=None;
                self.wake.notify_one();
            } else if permitted {
                self.supervisor_hold(&ticket)?;
                self.wake.notify_one();
            }
            return Ok(())
        }
        if !permitted {return Ok(())}
        let outcome=match result {
            Ok(Answer::Observation(o))=>o,
            Err(e)=>Outcome::Hold(e),
            Ok(Answer::Plan(..)|Answer::Custody(_)|Answer::Checked(..))=>Outcome::Hold("Unexpected supervisor response without a matching operation.".into()),
        };
        let live=matches!(ticket.reason,Reason::Hourly{..}|Reason::LoopHourly{..});
        let (kind,detail)=match outcome {
            Outcome::Met(note) if live => ("draining",note),
            Outcome::Met(note) => ("met",note),
            Outcome::Repair{remaining,..} if live => ("draining",remaining),
            Outcome::Continue(note)=>("continue",note),
            Outcome::Hold(note)=>("held",note),
            Outcome::Approve(_)=>("held","Unexpected plan approval outside planning.".into()),
            Outcome::Repair{remaining,model}=>{
                let project=crate::project_binding::require_ready(&self.database,self.project_id)?;
                let goals=store::project_goals(&self.database,self.project_id)?;
                let input=CreateTaskList{goals:remaining.clone(),expected_goals_revision:goals.revision,model,
                    space_id:project.workspace_binding.workspace_id.expect("ready workspace"),space_name:project.workspace_binding.observed_name,
                    usage_policy:Default::default(), task_type_preferences:TaskTypePreferences{agentic_loop:1,prompt_user_to_complete_task:1,ask_user:1},ask_user_target:None};
                if remaining.trim().is_empty() || remaining.len()>192*1024 || input.model.trim().is_empty() {
                    ledger::finish(&self.database,&ticket,"held","Invalid private planner handoff.")?; return Ok(())
                }
                let Some(id)=ledger::reserve(&self.database,&ticket,&remaining)? else {
                    self.supervisor_hold(&ticket)?;
                    self.wake.notify_one();
                    return Ok(())
                };
                let (cancellation,receiver)=watch::channel(false);
                let cancel=Cancellation(receiver); let executor=self.executor.clone(); let project=self.project_id;
                let handle=tokio::spawn(async move {
                    let result=executor.generate_list(input,project,cancel.clone()).await;
                    if !result.cleanup_complete {
                        return Ok(Answer::Custody(result.error.unwrap_or_else(||"Planner cleanup not confirmed.".into())))
                    }
                    if !result.success || result.generated_tasks.is_empty() || cancel.is_cancelled() {
                        return Err(result.error.unwrap_or_else(||"Trackr couldn't verify the planner's proposal and handoff.".into()))
                    }
                    let tasks=result.generated_tasks;
                    // The judge must review the actual compiled proposal, not just
                    // the previous request. It has no execution or insertion tools.
                    let assessment=executor.supervise_workspace(project,goals,Reason::Plan{remaining,tasks:tasks.clone()},cancel.clone()).await?;
                    match assessment {
                        Outcome::Approve(note) if !cancel.is_cancelled()=>Ok(Answer::Plan(tasks,note)),
                        Outcome::Hold(why)=>Err(why), _=>Err("The reviewer didn't confirm that this proposal avoids repeating earlier work.".into()),
                    }
                });
                self.supervisor=Some(Review{ticket,cancellation,operation:Operation::Planner(id),observed_run:false,handle});
                return Ok(())
            }
        };
        if ledger::finish(&self.database,&ticket,kind,&detail)? {
            self.supervisor_hold(&ticket)?;
            self.wake.notify_one();
        }
        Ok(())
    }

    fn supervisor_hold(&mut self,ticket:&ledger::Ticket)->Result<(),QueueError> {
        if let Some(why)=ledger::hold_detail(&self.database,ticket)? {
            self.state.error=Some(format!("Workspace supervision held: {why}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_current_iteration_triggers_one_review_per_hour() {
        let clock=|iteration,elapsed_ms,iteration_elapsed_ms| loop_clock(Uuid::nil(),Uuid::nil(),LoopProgress{iteration,elapsed_ms,iteration_elapsed_ms});
        assert!(clock(1,HOUR_MS-1,Some(HOUR_MS-1)).is_none());
        assert!(matches!(clock(1,HOUR_MS,Some(HOUR_MS)),Some(Reason::LoopHourly{iteration:1,hour:1,..})));
        assert!(matches!(clock(1,2*HOUR_MS,Some(2*HOUR_MS)),Some(Reason::LoopHourly{iteration:1,hour:2,..})));
        assert!(clock(2,2*HOUR_MS,Some(0)).is_none());
        assert!(clock(2,3*HOUR_MS,None).is_none());
        assert!(matches!(clock(2,3*HOUR_MS,Some(HOUR_MS)),Some(Reason::LoopHourly{iteration:2,hour:1,..})));
    }

    type Assessment=(Reason,Cancellation,oneshot::Sender<Outcome>);

    struct ProgressProbe(mpsc::UnboundedSender<Assessment>);
    impl TaskExecutor for ProgressProbe {
        fn ready(&self,_:Uuid)->CloseFuture {Box::pin(async{Ok(())})}
        fn close(&self)->CloseFuture {Box::pin(async{Ok(())})}
        fn cancel(&self,_:Task)->CloseFuture {Box::pin(async{Ok(())})}
        fn execute(&self,_:Task,_:Cancellation)->ExecutionFuture {panic!("unapproved task entered execution")}
        fn supervise_workspace(&self,_:Uuid,_:ProjectGoals,reason:Reason,cancel:Cancellation)->crate::supervision::ReviewFuture {
            let (tx,rx)=oneshot::channel();
            assert!(self.0.send((reason,cancel,tx)).is_ok());
            Box::pin(async move {rx.await.map_err(|_|"assessment disconnected".into())})
        }
        fn generate_list(&self,input:CreateTaskList,_:Uuid,_:Cancellation)->ExecutionFuture {
            assert_eq!(input.goals,"Only verify the new digest");
            Box::pin(async {
                let task=serde_json::from_value(serde_json::json!({"title":"Verify the digest","model":"provider/model"})).unwrap();
                ExecutionResult::success("scoped proposal").with_generated_tasks(vec![task])
            })
        }
    }

    #[tokio::test]
    async fn held_review_automatically_dispatches_one_remainder_and_requires_exact_approval() {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("held.sqlite");
        let project=crate::types::DEFAULT_PROJECT_ID;
        store::test_initialize(&path).unwrap();
        store::set_project_goals(&path,project,UpdateProjectGoals{goals:"Verify the artifact".into(),expected_revision:0}).unwrap();
        let stamp=workspace_goals::snapshot(&path,project).unwrap().stamp;
        workspace_goals::finish(&path,project,stamp,&WorkspaceGoalOutcome::Valid).unwrap();
        let (tx,mut rx)=mpsc::unbounded_channel();
        let queue=QueueRunner::new(path.clone(),Arc::new(ProgressProbe(tx)),UsageGuard::disabled());
        queue.set_playing(true).await.unwrap();
        let (reason,_,answer)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::Empty));
        answer.send(Outcome::Hold("The digest is unverified".into())).unwrap();
        let (reason,_,answer)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::AfterHold));
        answer.send(Outcome::Repair{remaining:"Only verify the new digest".into(),model:"provider/model".into()}).unwrap();
        let (reason,_,answer)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::Plan{tasks,..} if tasks.len()==1 && tasks[0].title=="Verify the digest"));
        assert!(store::list_in(&path,project).unwrap().is_empty());
        answer.send(Outcome::Hold("Proposal lacks a readback target".into())).unwrap();
        tokio::time::timeout(Duration::from_secs(3),async {
            while ledger::planner_owned(&path,project).unwrap() {tokio::task::yield_now().await;}
        }).await.unwrap();
        assert!(ledger::candidate(&path,project,None,now_ms()).unwrap().is_none());
        assert!(store::list_in(&path,project).unwrap().is_empty());
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn manual_pause_during_exact_plan_review_rejects_late_approval() {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("queue.sqlite");
        let project=crate::types::DEFAULT_PROJECT_ID;
        store::test_initialize(&path).unwrap();
        store::set_project_goals(&path,project,UpdateProjectGoals{goals:"Verify the artifact".into(),expected_revision:0}).unwrap();
        let stamp=workspace_goals::snapshot(&path,project).unwrap().stamp;
        workspace_goals::finish(&path,project,stamp,&WorkspaceGoalOutcome::Valid).unwrap();
        let (tx,mut rx)=mpsc::unbounded_channel();
        let queue=QueueRunner::new(path.clone(),Arc::new(ProgressProbe(tx)),UsageGuard::disabled());
        queue.set_playing(true).await.unwrap();
        let (reason,_,answer)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::Empty));
        answer.send(Outcome::Repair{remaining:"Only verify the new digest".into(),model:"provider/model".into()}).unwrap();
        let (reason,cancel,approval)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::Plan{tasks,..} if tasks.len()==1 && tasks[0].title=="Verify the digest"));
        queue.set_playing(false).await.unwrap();
        assert!(cancel.is_cancelled());
        approval.send(Outcome::Approve("Late".into())).unwrap();
        tokio::time::timeout(Duration::from_secs(3),async{
            while ledger::planner_owned(&path,project).unwrap(){tokio::task::yield_now().await;}
        }).await.unwrap();
        assert!(!store::playback_intent(&path,project).unwrap());
        assert!(store::list_in(&path,project).unwrap().is_empty());
        queue.shutdown().await.unwrap();
    }

    fn enrolled_actor_fixture() -> (tempfile::TempDir, PathBuf, Uuid) {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("actor.sqlite");
        let project=crate::types::DEFAULT_PROJECT_ID;
        store::test_initialize(&path).unwrap();
        store::set_project_goals(&path,project,UpdateProjectGoals{goals:"Deliver the artifact".into(),expected_revision:0}).unwrap();
        checks::enroll(&path,&[checks::Enrollment {project_id:project,goals_revision:1,checker_id:"artifact".into(),
            criteria:"Exact contents".into(),authority_sha256:"cd".repeat(32)}]).unwrap();
        (dir,path,project)
    }

    #[tokio::test]
    async fn replaced_failed_candidate_cancels_planning_and_checker_outage_never_runs_a_task() {
        use crate::types::CompletionCheckStatus;
        let (_dir,path,project)=enrolled_actor_fixture();
        let a="a".repeat(64);
        let b="b".repeat(64);
        checks::submit(&path,project,SubmitCompletionCandidate{expected_goals_revision:1,expected_candidate_sha256:None,candidate_sha256:a.clone()}).unwrap();
        store::set_playback_intent(&path,project,true).unwrap();
        let (ticket,_)=ledger::candidate(&path,project,None,now_ms()).unwrap().unwrap();
        let CheckAction::Dispatch(req)=checks::prepare(&path,&ticket,now_ms()).unwrap() else {panic!("expected check")};
        assert!(checks::complete(&path,&ticket,&req,Verdict::Failed,"Wrong record length",now_ms()).unwrap());

        // Restore the armed actor with the saved failed receipt. This deliberately
        // has no connected checker; the replacement candidate must be inconclusive.
        let (tx,mut rx)=mpsc::unbounded_channel();
        let queue=QueueRunner::new(path.clone(),Arc::new(ProgressProbe(tx)),UsageGuard::disabled());
        let (reason,cancel,answer)=tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap();
        assert!(matches!(reason,Reason::CheckFailed{candidate_sha256,findings} if candidate_sha256==a && findings=="Wrong record length"));
        queue.submit_completion_candidate(SubmitCompletionCandidate{expected_goals_revision:1,
            expected_candidate_sha256:Some(a),candidate_sha256:b.clone()}).await.unwrap();
        assert!(cancel.is_cancelled());
        answer.send(Outcome::Repair{remaining:"Obsolete repair".into(),model:"provider/model".into()}).unwrap();
        tokio::time::timeout(Duration::from_secs(3),async {
            loop {
                let state=checks::state(&path,project).unwrap();
                if state.status==CompletionCheckStatus::Inconclusive {assert_eq!(state.candidate_sha256,Some(b.clone()));break;}
                tokio::task::yield_now().await;
            }
        }).await.expect("candidate wake did not dispatch its read-only check");
        let (current,_)=ledger::candidate(&path,project,None,now_ms()).unwrap().unwrap();
        assert!(matches!(checks::prepare(&path,&current,now_ms()).unwrap(),CheckAction::Wait));
        assert!(rx.try_recv().is_err());
        assert!(!ledger::planner_owned(&path,project).unwrap());
        assert!(store::list_in(&path,project).unwrap().is_empty());
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn play_checks_idle_candidate_without_retrying_a_failed_operation_or_demanding_its_success() {
        let (_dir,path,project)=enrolled_actor_fixture();
        let action = store::create_in(&path,project,serde_json::from_value(serde_json::json!({
            "title":"Original operation", "model":"provider/model"
        })).unwrap()).unwrap();
        let db=rusqlite::Connection::open(&path).unwrap();
        db.execute("UPDATE tasks SET status='doing',execution_state='failed',execution_error='Outcome unknown' WHERE id=?1",
            [action.id.to_string()]).unwrap();
        let a="a".repeat(64);
        let b="b".repeat(64);
        checks::submit(&path,project,SubmitCompletionCandidate{expected_goals_revision:1,expected_candidate_sha256:None,candidate_sha256:a.clone()}).unwrap();
        let (tx,mut rx)=mpsc::unbounded_channel();
        let queue=QueueRunner::new(path.clone(),Arc::new(ProgressProbe(tx)),UsageGuard::disabled());
        queue.set_playing(true).await.unwrap();
        assert_eq!(db.execute("UPDATE queue_idle_observations SET since_ms=?2 WHERE project_id=?1",
            rusqlite::params![project.to_string(),now_ms()-60_001]).unwrap(),1);
        queue.submit_completion_candidate(SubmitCompletionCandidate {expected_goals_revision:1,
            expected_candidate_sha256:Some(a),candidate_sha256:b}).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3),async {
            while checks::state(&path,project).unwrap().status != crate::types::CompletionCheckStatus::Inconclusive {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let original=store::get_in(&path,project,action.id).unwrap();
        assert_eq!(original.execution_state,ExecutionState::Failed);
        assert_eq!(original.execution_error.as_deref(),Some("Outcome unknown"));
        assert!(original.execution_attempt.is_none());
        assert!(rx.try_recv().is_err());
        queue.shutdown().await.unwrap();
    }
}
