use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    db: Connection,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
}

const GOALS: &str = "Archivieren Sie das Handbuch. Then index it.";
const MODEL: &str = "openai-codex/gpt-6-astra";

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.db");
        store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let (project, peer, task, attempt) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for p in [project, peer] {
            db.execute("INSERT INTO projects(id,name,goals,goals_revision) VALUES (?1,'Supervisor fixture',?2,2)", params![p.to_string(), GOALS]).unwrap();
        }
        for (p, t, title, native) in [(project,task,"Archive the manual",None),
            (peer,Uuid::new_v4(),"Private peer title",None), (project,Uuid::new_v4(),"Private native title",Some("{}"))] {
            db.execute("INSERT INTO tasks(project_id,id,title,description,execution_output,status,execution_state,native_source_json)
                VALUES (?1,?2,?3,'@file:not-a-command','Private raw output','done','succeeded',?4)",
                params![p.to_string(),t.to_string(),title,native]).unwrap();
        }
        db.execute("INSERT INTO connection_task_attempts(task_id,attempt_id,goal_scope_current) VALUES (?1,?2,1)",
            params![task.to_string(),attempt.to_string()]).unwrap();
        let report = json!({"outcome":"succeeded","reason":"Manual was archived.","evidence":"Archive receipt #44.","replay_safe":false});
        db.execute("INSERT INTO task_goal_attempts(task_id,attempt_id,report_json,execution_output,disposition,execution_succeeded,effect_checkpoint_json)
            VALUES(?1,?2,?3,'Private receipt output','achieved',1,?4)",params![task.to_string(),attempt.to_string(),report.to_string(),
            json!({"class":"committed_action","target":"Private checkpoint target","sha256":"Private digest"}).to_string()]).unwrap();
        Self { _dir: dir, path, db, project, task, attempt }
    }

    fn review(&self, reason: Reason) -> Result<Review> {
        Review::load(&self.path, self.project, ProjectGoals { goals: GOALS.into(), revision: 2 }, reason)
    }
}

fn wire(review: &Review, result: Value) -> Value {
    json!({"project_id":review.project_id,"revision":review.revision,"operation_id":review.operation_id,"result":result})
}
fn decision(review: &Review, result: Value) -> Result<Verdict> {
    decode(review, &wire(review,result).to_string(), MODEL.into())
}
fn repair(ids: Vec<Uuid>) -> Value {
    json!({"kind":"repair","remaining_goals":"Index the manual.","exclusions":"Do not archive twice.","evidence_task_ids":ids})
}

#[test]
fn scoped_actual_outcomes_and_original_goal_survive_planner_handoff() {
    let f = Fixture::new();
    let review = f.review(Reason::Finished).unwrap();
    let packet = serde_json::to_string(&review).unwrap();
    for forbidden in ["Private peer title", "Private native title", "Private raw output", "Private receipt output", "Private checkpoint target", "Private digest"] {
        assert!(!packet.contains(forbidden));
    }
    assert!(packet.contains(GOALS) && packet.contains("Archive receipt #44.") && packet.contains("@file:not-a-command"));
    assert!(matches!(decision(&review,json!({"kind":"met","reason":"Scoped evidence.","evidence_task_ids":[f.task]})), Ok(Verdict::Met(_))));
    let Verdict::Repair { remaining, model } = decision(&review,repair(vec![f.task])).unwrap() else { panic!("expected a remainder") };
    assert_eq!(model,MODEL);
    for expected in [GOALS,"Index the manual.","Archive receipt #44.","Do not archive twice."] { assert!(remaining.contains(expected)); }
    assert_eq!(store::project_goals(&f.path,f.project).unwrap().goals,GOALS);
}

#[test]
fn rejected_candidate_findings_reach_repair_without_overriding_receipts() {
    let f = Fixture::new();
    let digest = "a".repeat(64);
    let findings = "Missing index entry for \"chapter two\".\nRecord #44 was already archived.";
    let review = f.review(Reason::CheckFailed { candidate_sha256: digest.clone(), findings: findings.into() }).unwrap();
    assert!(decision(&review,json!({"kind":"met","reason":"Archived successfully.","evidence_task_ids":[f.task]})).is_err());
    let Verdict::Repair { remaining, .. } = decision(&review,repair(vec![f.task])).unwrap() else { panic!("expected repair") };
    let handoff: Value = serde_json::from_str(remaining.split_once('\n').unwrap().1).unwrap();
    assert_eq!(handoff["completion_check_findings"], findings);
    assert_eq!(handoff["rejected_candidate_sha256"], digest);
    assert_eq!(handoff["existing_work"][0]["receipt"]["evidence"], "Archive receipt #44.");
    assert_eq!(handoff["exclusions"], "Do not archive twice.");

    f.db.execute("UPDATE task_goal_attempts SET effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}' WHERE task_id=?1",[f.task.to_string()]).unwrap();
    let unresolved = f.review(review.reason).unwrap();
    assert!(matches!(decision(&unresolved,repair(vec![f.task])),Ok(Verdict::Hold(_))));
}

#[test]
fn missing_or_ambiguous_evidence_never_grants_completion_or_repair() {
    for assignment in ["imported=1", "effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}'", "report_json='null'"] {
        let f = Fixture::new();
        f.db.execute(&format!("UPDATE task_goal_attempts SET {assignment} WHERE task_id=?1"),[f.task.to_string()]).unwrap();
        let review = f.review(Reason::Finished).unwrap();
        for attempt in [repair(vec![f.task]),json!({"kind":"met","reason":"All work is done.","evidence_task_ids":[f.task]})] {
            assert!(matches!(decision(&review,attempt),Ok(Verdict::Hold(_))));
        }
    }
    let f = Fixture::new();
    let mut review = f.review(Reason::Finished).unwrap();
    review.graph.partial = true;
    assert!(matches!(decision(&review,repair(vec![f.task])),Ok(Verdict::Hold(_))));
    assert!(decision(&review,repair(vec![Uuid::new_v4()])).is_err());
    let mut stale = wire(&review,repair(vec![f.task]));
    stale["operation_id"] = json!(Uuid::new_v4());
    assert!(decode(&review,&stale.to_string(),MODEL.into()).is_err());
}

#[test]
fn hourly_work_and_plan_approval_have_distinct_exact_scopes() {
    let f = Fixture::new();
    f.db.execute("UPDATE tasks SET status='doing',execution_state='running',loop_progress_json='{\"iteration\":2,\"elapsed_ms\":3600000}' WHERE id=?1",[f.task.to_string()]).unwrap();
    let hourly = |attempt, iteration| Reason::LoopHourly { task:f.task, attempt, iteration, hour:1 };
    assert!(f.review(hourly(Uuid::new_v4(),2)).is_err());
    assert!(f.review(hourly(f.attempt,3)).is_err());
    let review = f.review(hourly(f.attempt,2)).unwrap();
    let keep = json!({"kind":"continue","reason":"Attempt is progressing.","evidence_task_ids":[f.task]});
    let approve = json!({"kind":"approve","reason":"No duplicated effect.","evidence_task_ids":[f.task]});
    assert!(matches!(decision(&review,keep.clone()),Ok(Verdict::Continue(_))));
    assert!(decision(&review,approve.clone()).is_err());
    assert!(decision(&review,json!({"kind":"met","reason":"Elapsed.","evidence_task_ids":[f.task]})).is_err());
    f.db.execute("UPDATE tasks SET status='done',execution_state='succeeded' WHERE id=?1",[f.task.to_string()]).unwrap();
    let task: CreateTask = serde_json::from_value(json!({"title":"Index manual","description":"Index only the archived manual.","space_id":"private binding"})).unwrap();
    let review = f.review(Reason::Plan { remaining:"Index it".into(), tasks:vec![task] }).unwrap();
    let packet = serde_json::to_string(&review).unwrap();
    assert!(packet.contains("Index only the archived manual.") && !packet.contains("private binding"));
    assert!(matches!(decision(&review,approve),Ok(Verdict::Approve(_))));
    assert!(decision(&review,keep).is_err());
    assert!(decision(&review,repair(vec![f.task])).is_err());
}

#[test]
fn empty_goals_graph_can_start_new_work_but_is_never_completion_proof() {
    let f = Fixture::new();
    let p = Uuid::new_v4();
    f.db.execute("INSERT INTO projects(id,name,goals,goals_revision) VALUES (?1,'Fresh workspace',?2,2)",params![p.to_string(),GOALS]).unwrap();
    let review = Review::load(&f.path,p,ProjectGoals { goals: GOALS.into(), revision:2 },Reason::Empty).unwrap();
    assert!(matches!(decision(&review,repair(vec![])),Ok(Verdict::Repair { .. })));
    assert!(decision(&review,json!({"kind":"met","reason":"Empty board.","evidence_task_ids":[]})).is_err());
}

#[test]
fn idle_diagnosis_preserves_owner_hold_and_actual_blocked_task() {
    let f = Fixture::new();
    let head = Uuid::new_v4();
    f.db.execute("INSERT INTO tasks(project_id,id,title,status,execution_state) VALUES (?1,?2,'Index the manual','todo','idle')",
        params![f.project.to_string(),head.to_string()]).unwrap();
    f.db.execute("INSERT INTO project_playback_intent(project_id,playing,generation) VALUES (?1,1,7)
        ON CONFLICT(project_id) DO UPDATE SET playing=1,generation=7",[f.project.to_string()]).unwrap();
    f.db.execute("INSERT INTO queue_idle_observations(project_id,task_id,stage,generation,since_ms)
        VALUES (?1,?2,'owner_paused',7,12000)", params![f.project.to_string(),head.to_string()]).unwrap();
    let review = f.review(Reason::Idle).unwrap();
    assert_eq!(review.evidence.idle_task,Some(head));
    assert_eq!(review.evidence.idle_stage.as_deref(),Some("owner_paused"));
    assert_eq!(review.evidence.idle_since_ms,Some(12000));
    assert!(matches!(decision(&review,repair(vec![head])),Ok(Verdict::Hold(_))));
    f.db.execute("UPDATE queue_idle_observations SET stage='unknown' WHERE project_id=?1",[f.project.to_string()]).unwrap();
    let review = f.review(Reason::Idle).unwrap();
    assert!(matches!(decision(&review,repair(vec![head])),Ok(Verdict::Repair{..})));
}

#[test]
fn committed_action_requires_its_own_diagnostic_not_an_unrelated_success() {
    let f = Fixture::new();
    let mut review = f.review(Reason::Finished).unwrap();
    let prior = Uuid::new_v4();
    review.evidence.attempts.push(Receipt { task_id:f.task, attempt_id:prior, parent_attempt:None,
        execution_succeeded:false, report:None, disposition:"diagnostic_scheduled".into(),
        replay_pending:false, wait_prerequisites:Vec::new(), omitted_report_outcome:None,
        checkpoint:Some(EffectClass::CommittedAction), readback:None, imported:false });
    review.evidence.attempts[0].readback = Some(true);
    assert!(review.protected().is_some());
    review.evidence.attempts[0].parent_attempt = Some(prior);
    assert!(review.protected().is_none());
    review.evidence.attempts[1].checkpoint = Some(EffectClass::UnknownDispatch);
    assert!(review.protected().is_some());
}

#[test]
fn reopened_graph_never_reactivates_superseded_rows_even_above_graph_limit() {
    let f = Fixture::new();
    let tx = f.db.unchecked_transaction().unwrap();
    tx.execute("INSERT INTO workspace_supervision_reviews(project_id,goals_revision,graph_epoch,evidence_epoch,binding_revision,play_generation,reason,outcome,detail)
        VALUES(?1,2,1,1,1,1,'{\"kind\":\"idle\"}','replaced','Unstarted plan retired')", [f.project.to_string()]).unwrap();
    let review_id = tx.last_insert_rowid();
    for _ in 0..65 {
        let id = Uuid::new_v4().to_string();
        tx.execute("INSERT INTO tasks(project_id,id,title,status,execution_state,trigger_mode) VALUES (?1,?2,'Obsolete work','todo','idle','connection_only')",
            params![f.project.to_string(),id]).unwrap();
        tx.execute("INSERT INTO workspace_supervision_retired(task_id,review_id,original_trigger) VALUES(?1,?2,'fifo')",
            params![id,review_id]).unwrap();
    }
    tx.commit().unwrap();
    let review = f.review(Reason::Finished).unwrap();
    assert_eq!(review.evidence.retired_unstarted_count,65);
    assert_eq!(review.graph.tasks.len(),1);
    assert_eq!(review.evidence.tasks.len(),1);
    assert!(review.protected().is_none());
    assert!(!serde_json::to_string(&review).unwrap().contains("Obsolete work"));
    let Verdict::Repair { remaining, .. } = decision(&review,repair(vec![f.task])).unwrap() else { panic!("expected review of remaining work") };
    assert!(!remaining.contains("Obsolete work"));
}

#[test]
fn forty_four_large_cards_and_receipts_survive_review_and_keep_their_own_titles() {
    let f=Fixture::new();
    let tx=f.db.unchecked_transaction().unwrap();
    for i in 1..44 {
        let task=Uuid::new_v4().to_string();
        let attempt=Uuid::new_v4().to_string();
        let title=format!("Chapter {i}");
        tx.execute("INSERT INTO tasks(project_id,id,title,description,status,execution_state)
            VALUES(?1,?2,?3,?4,'done','succeeded')",
            params![f.project.to_string(),task,title,"章".repeat(1000)]).unwrap();
        tx.execute("INSERT INTO connection_task_attempts(task_id,attempt_id,goal_scope_current) VALUES(?1,?2,1)",
            params![task,attempt]).unwrap();
        let report=json!({"outcome":"succeeded","reason":title,"evidence":"page ".repeat(500),"replay_safe":false});
        tx.execute("INSERT INTO task_goal_attempts(task_id,attempt_id,report_json,execution_output,disposition,execution_succeeded)
            VALUES(?1,?2,?3,'','achieved',1)",params![task,attempt,report.to_string()]).unwrap();
    }
    tx.commit().unwrap();
    let review=f.review(Reason::AfterHold).unwrap();
    assert_eq!(review.graph.tasks.len(),44);
    assert_eq!(review.evidence.tasks.len(),44);
    assert_eq!(review.evidence.attempts.len(),44);
    assert!(review.protected().is_none());
    assert!(decision(&review,json!({"kind":"met","reason":"Unsupported reversal.","evidence_task_ids":[f.task]})).is_err());
    let Verdict::Repair{remaining,..}=decision(&review,repair(vec![f.task])).unwrap() else {panic!("expected a safe remainder")};
    let handoff:Value=serde_json::from_str(remaining.split_once('\n').unwrap().1).unwrap();
    let work=handoff["existing_work"].as_array().unwrap();
    assert_eq!(work.len(),44);
    for item in work {
        if item["id"]==json!(f.task) {
            assert_eq!(item["receipt"]["evidence"],"Archive receipt #44.");
        } else {
            assert_eq!(item["title"],item["receipt"]["reason"]);
        }
    }
}

#[test]
fn oldest_failure_and_idle_head_survive_even_an_overflowing_unstarted_tail() {
    let f=Fixture::new();
    let tx=f.db.unchecked_transaction().unwrap();
    tx.execute("UPDATE tasks SET status='doing',execution_state='failed' WHERE id=?1",[f.task.to_string()]).unwrap();
    tx.execute("UPDATE task_goal_attempts SET report_json='null',disposition='waiting',execution_succeeded=0,
        effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}' WHERE task_id=?1",[f.task.to_string()]).unwrap();
    tx.execute("INSERT INTO project_playback_intent(project_id,playing,generation) VALUES(?1,1,8)
        ON CONFLICT(project_id) DO UPDATE SET playing=1,generation=8",[f.project.to_string()]).unwrap();
    tx.execute("INSERT INTO queue_idle_observations(project_id,task_id,stage,generation,since_ms) VALUES(?1,?2,'needs_attention',8,50)",
        params![f.project.to_string(),f.task.to_string()]).unwrap();
    let description="pending work ".repeat(900);
    for _ in 1..44 {
        tx.execute("INSERT INTO tasks(project_id,id,title,description,status,execution_state) VALUES(?1,?2,'Pending',?3,'todo','idle')",
            params![f.project.to_string(),Uuid::new_v4().to_string(),description]).unwrap();
    }
    tx.commit().unwrap();
    let review=f.review(Reason::Idle).unwrap();
    assert!(review.graph.partial);
    assert_eq!(review.graph.tasks.len(),44);
    assert_eq!(review.graph.tasks[0].id,f.task);
    assert_eq!(review.evidence.tasks.len(),44);
    assert_eq!(review.evidence.tasks[0].execution_state,"failed");
    assert_eq!(review.evidence.idle_task,Some(f.task));
    assert_eq!(review.evidence.attempts[0].attempt_id,f.attempt);
    assert_eq!(review.evidence.attempts[0].checkpoint,Some(EffectClass::UnknownDispatch));
    assert!(matches!(decision(&review,repair(vec![f.task])),Ok(Verdict::Hold(_))));
    assert!(matches!(decision(&review,json!({"kind":"met","reason":"No work left.","evidence_task_ids":[f.task]})),Ok(Verdict::Hold(_))));
}

#[test]
fn reconciliation_is_append_only_cites_the_failed_head_and_cannot_settle_it() {
    let f=Fixture::new();
    f.db.execute("UPDATE tasks SET status='doing',execution_state='failed' WHERE id=?1",[f.task.to_string()]).unwrap();
    f.db.execute("UPDATE task_goal_attempts SET report_json='null',disposition='waiting',execution_succeeded=0,
        effect_checkpoint_json='{\"class\":\"unknown_dispatch\"}' WHERE task_id=?1",[f.task.to_string()]).unwrap();
    let pending=Uuid::new_v4();
    f.db.execute("INSERT INTO tasks(project_id,id,title,status,execution_state) VALUES(?1,?2,'Other work','todo','idle')",
        params![f.project.to_string(),pending.to_string()]).unwrap();
    let mut review=f.review(Reason::AfterHold).unwrap();
    review.evidence.idle_task=Some(f.task);
    review.evidence.idle_stage=Some("needs_attention".into());
    let readback=json!({"kind":"repair","remaining_goals":"Read the existing archive receipt.",
        "exclusions":"No writes or new archive.","evidence_task_ids":[f.task]});
    assert!(matches!(decision(&review,readback.clone()),Ok(Verdict::Hold(_))));
    review.reconciliation_only=true;
    assert!(matches!(decision(&review,repair(vec![pending])),Ok(Verdict::Hold(_))));
    assert!(matches!(decision(&review,json!({"kind":"met","reason":"It exists.","evidence_task_ids":[f.task]})),Ok(Verdict::Hold(_))));
    let Verdict::Repair{remaining,..}=decision(&review,readback.clone()).unwrap() else {panic!("expected a scoped readback")};
    assert!(remaining.starts_with(RECONCILE));
    assert!(!remaining.contains("replaces unstarted FIFO work"));
    let handoff:Value=serde_json::from_str(remaining.split_once('\n').unwrap().1).unwrap();
    assert_eq!(handoff["reconciliation_attempts"][0]["attempt_id"],json!(f.attempt));
    assert_eq!(handoff["reconciliation_attempts"][0]["checkpoint"],"unknown_dispatch");
    assert!(handoff["reconciliation_attempts"][0]["report"].is_null());
    review.evidence.partial=true;
    assert!(matches!(decision(&review,readback),Ok(Verdict::Hold(_))));
}
