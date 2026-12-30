//! An enrollment is installation authority, not project content. A receipt identifies
//! a read-only check of one immutable candidate, never permission to replay a task.
use super::*;
use crate::{
    completion_checks::{CheckRequest, Verdict},
    supervision::Reason,
    types::{CompletionCheckState, CompletionCheckStatus as Status, SubmitCompletionCandidate, is_sha256},
};
use super::supervision::{self as ledger, Ticket};

const RETRY_MS: u64 = 60_000;

pub(crate) struct Enrollment {
    pub project_id: Uuid,
    pub goals_revision: u64,
    pub checker_id: String,
    pub criteria: String,
    /// A commitment for restart comparison only. The database cannot route an RPC.
    pub authority_sha256: String,
}

pub(super) fn initialize(db: &Connection) -> Result<(), StoreError> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS completion_enrollments(
        project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(id), goals_revision INTEGER NOT NULL,
        checker_id TEXT NOT NULL, criteria TEXT NOT NULL, authority_sha256 TEXT NOT NULL,
        candidate TEXT, candidate_revision INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS completion_candidate_attempts(
        task_id TEXT NOT NULL, attempt_id TEXT NOT NULL, project_id TEXT NOT NULL REFERENCES completion_enrollments(project_id),
        first_candidate_revision INTEGER NOT NULL, PRIMARY KEY(task_id,attempt_id)) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS completion_check_receipts(
        sequence INTEGER PRIMARY KEY, check_id TEXT NOT NULL UNIQUE,
        project_id TEXT NOT NULL REFERENCES completion_enrollments(project_id),
        candidate_revision INTEGER NOT NULL, candidate TEXT NOT NULL, graph INTEGER NOT NULL,
        evidence INTEGER NOT NULL, binding INTEGER NOT NULL, generation INTEGER NOT NULL,
        status TEXT NOT NULL CHECK(status IN ('pending','passed','failed','inconclusive','stale')),
        started_ms INTEGER NOT NULL, finished_ms INTEGER, findings TEXT);
        CREATE INDEX IF NOT EXISTS completion_check_head ON completion_check_receipts(project_id,candidate_revision,sequence);
        CREATE TRIGGER IF NOT EXISTS completion_frozen_goals BEFORE UPDATE OF goals,goals_revision ON projects
        WHEN (OLD.goals IS NOT NEW.goals OR OLD.goals_revision IS NOT NEW.goals_revision)
          AND EXISTS(SELECT 1 FROM completion_enrollments WHERE project_id=OLD.id)
        BEGIN SELECT RAISE(ABORT,'Completion enrollment freezes the project goals revision'); END;
        CREATE TRIGGER IF NOT EXISTS completion_retained_project BEFORE DELETE ON projects
        WHEN EXISTS(SELECT 1 FROM completion_enrollments WHERE project_id=OLD.id)
        BEGIN SELECT RAISE(ABORT,'Cannot erase an operator-enrolled project'); END;")?;
    Ok(())
}

pub(super) fn configured(db: &Connection, project: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM completion_enrollments WHERE project_id=?1)", [project.to_string()], |r| r.get(0))?)
}

fn conflict(msg: &str) -> StoreError { StoreError::ProjectConflict(msg.into()) }

pub(crate) fn is_enrolled(path: &Path, project: Uuid) -> Result<bool, StoreError> {
    configured(&connect(path)?,project)
}

pub(crate) fn has_candidate(path: &Path, project: Uuid) -> Result<bool, StoreError> {
    has_candidate_db(&connect(path)?,project)
}

pub(super) fn has_candidate_db(db: &Connection, project: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM completion_enrollments WHERE project_id=?1 AND candidate IS NOT NULL)",
        [project.to_string()], |r|r.get(0))?)
}

pub(super) fn possible_contributor(db: &Connection, task: &str, attempt: &str, diagnostic_parent: Option<&str>) -> Result<bool, StoreError> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM completion_candidate_attempts WHERE task_id=?1 AND attempt_id IN (?2,?3))",
        params![task,attempt,diagnostic_parent], |r|r.get(0))?)
}

pub(super) fn require_removable_db(db: &Connection, project: Uuid) -> Result<(), StoreError> {
    if configured(db,project)? {
        return Err(conflict("An operator set up a completion check for this workspace. Its evidence can't be deleted."));
    }
    Ok(())
}

/// Fence native/queue teardown before it can destroy custody. The deletion
/// transaction repeats the same check before touching the durable ledger.
pub(crate) fn require_removable(path: &Path, project: Uuid) -> Result<(), StoreError> {
    require_removable_db(&connect(path)?,project)
}

/// Called under startup's exclusive database ownership, even for an empty manifest.
/// An absent/changed old binding rolls back *all* proposed enrollments.
pub(crate) fn enroll(path: &Path, bindings: &[Enrollment]) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let base = super::supported_schema_version(&tx)?;
    let mut added = false;
    let mut seen = HashSet::with_capacity(bindings.len());
    for b in bindings {
        if !seen.insert(b.project_id) || b.checker_id.trim().is_empty() || b.criteria.trim().is_empty() || !is_sha256(&b.authority_sha256) {
            return Err(conflict("Duplicate project or invalid trusted completion enrollment."));
        }
        let project = b.project_id.to_string();
        if configured(&tx, b.project_id)? {
            let identical: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM completion_enrollments b JOIN projects p ON p.id=b.project_id
                WHERE p.id=?1 AND b.goals_revision=?2 AND p.goals_revision=?2 AND b.checker_id=?3 AND b.criteria=?4 AND b.authority_sha256=?5)",
                params![project, b.goals_revision, b.checker_id, b.criteria, b.authority_sha256], |r| r.get(0))?;
            if !identical { return Err(conflict("Trusted completion enrollment differs from its durable binding.")); }
            continue;
        }
        let eligible: bool = tx.query_row("SELECT goals,goals_revision=?2 AND goals_invalid_reason IS NULL
            AND NOT EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=p.id AND (playing OR generation>1))
            AND NOT EXISTS(SELECT 1 FROM workspace_supervision_reviews WHERE project_id=p.id)
            AND NOT EXISTS(SELECT 1 FROM workspace_supervision_lost_history WHERE project_id=p.id)
            AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.project_id=p.id AND t.native_source_json IS NULL AND
                (t.execution_state!='idle' OR t.status='done' OR EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=t.id)
                OR EXISTS(SELECT 1 FROM connection_task_attempts a WHERE a.task_id=t.id)))
            FROM projects p WHERE id=?1", params![project,b.goals_revision], |r| Ok(!row_text(r,0)?.trim().is_empty() && r.get::<_,bool>(1)?))
            .optional()?.ok_or(StoreError::ProjectNotFound)?;
        if !eligible { return Err(conflict("First completion enrollment requires existing nonblank current goals before Play or execution.")); }
        tx.execute("INSERT INTO completion_enrollments(project_id,goals_revision,checker_id,criteria,authority_sha256) VALUES(?1,?2,?3,?4,?5)",
            params![project,b.goals_revision,b.checker_id,b.criteria,b.authority_sha256])?;
        // The operator, not a model, accepted this exact objective. An enrollment
        // cannot clear an invalid-goals decision, rearm Play, or grant a task claim.
        tx.execute("UPDATE projects SET goals_reviewed_revision=goals_revision,supervision_epoch=supervision_epoch+1 WHERE id=?1", [project])?;
        added = true;
    }
    let retained: usize = tx.query_row("SELECT count(*) FROM completion_enrollments", [], |r| r.get(0))?;
    if retained != seen.len() { return Err(conflict("Startup manifest omits a durable completion enrollment.")); }
    if added {
        let checked = match base {
            2 => 4, 3 => 5, _ => return Err(conflict("Completion enrollment requires an initialized database.")),
        };
        tx.pragma_update(None, "user_version", checked)?;
    }
    tx.commit()?;
    Ok(())
}

struct Head {
    state: CompletionCheckState,
    candidate_revision: u64,
    receipt: Option<Uuid>,
    attempted_at: u64,
}

/// Project, enrollment, Play and latest receipt come from a single SQLite snapshot.
fn head(db: &Connection, project: Uuid) -> Result<Head, StoreError> {
    db.query_row("SELECT p.goals_revision,b.checker_id,b.criteria,b.candidate,coalesce(b.candidate_revision,0),r.check_id,
        CASE WHEN b.project_id IS NULL THEN 'unconfigured'
             WHEN b.goals_revision!=p.goals_revision THEN 'stale'
             WHEN b.candidate IS NULL THEN 'awaiting_candidate' WHEN r.sequence IS NULL THEN 'pending'
             WHEN r.graph!=p.goals_graph_epoch OR r.evidence!=p.supervision_epoch OR r.binding IS NOT json_extract(w.binding,'$.revision')
                OR r.generation IS NOT i.generation OR i.playing IS NOT 1 THEN 'stale' ELSE r.status END,
        r.findings,coalesce(r.finished_ms,r.started_ms,0)
        FROM projects p LEFT JOIN completion_enrollments b ON b.project_id=p.id
        LEFT JOIN project_workspace_bindings w ON w.project_id=p.id LEFT JOIN project_playback_intent i ON i.project_id=p.id
        LEFT JOIN completion_check_receipts r ON r.sequence=(SELECT max(sequence) FROM completion_check_receipts
            WHERE project_id=p.id AND candidate_revision=b.candidate_revision) WHERE p.id=?1", [project.to_string()], |r| {
        let status = match row_text(r,6)? {
            "unconfigured" => Status::Unconfigured, "awaiting_candidate" => Status::AwaitingCandidate,
            "pending" => Status::Pending, "passed" => Status::Passed, "failed" => Status::Failed,
            "inconclusive" => Status::Inconclusive, "stale" => Status::Stale,
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        Ok(Head { state: CompletionCheckState { project_id:project, goals_revision:r.get(0)?, checker_id:r.get(1)?,
            criteria:r.get(2)?, candidate_sha256:r.get(3)?, status,
            findings: if status == Status::Stale { None } else { r.get(7)? } }, candidate_revision:r.get(4)?,
            receipt:r.get::<_, Option<String>>(5)?.as_deref().map(stored_uuid).transpose()?, attempted_at:r.get(8)? })
    }).optional()?.ok_or(StoreError::ProjectNotFound)
}

pub fn state(path: &Path, project: Uuid) -> Result<CompletionCheckState, StoreError> {
    Ok(head(&connect(path)?, project)?.state)
}

pub fn submit(path: &Path, project: Uuid, input: SubmitCompletionCandidate) -> Result<CompletionCheckState, StoreError> {
    if !is_sha256(&input.candidate_sha256) || input.expected_candidate_sha256.as_deref().is_some_and(|s| !is_sha256(s)) {
        return Err(ValidationError::new("Candidate digests must be 64 lowercase hexadecimal digits.").into());
    }
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let h = head(&tx, project)?;
    if h.state.checker_id.is_none() { return Err(conflict("No trusted completion check is set up for this project.")); }
    if input.expected_goals_revision != h.state.goals_revision || input.expected_candidate_sha256 != h.state.candidate_sha256 {
        return Err(conflict("The completion candidate or goals revision changed; read the current state before submitting."));
    }
    if h.state.candidate_sha256.as_ref() == Some(&input.candidate_sha256) { return Ok(h.state); }
    crate::maintenance::require_available_db(&tx)?;
    let id = project.to_string();
    tx.execute("UPDATE completion_enrollments SET candidate=?2,candidate_revision=candidate_revision+1 WHERE project_id=?1", params![id,input.candidate_sha256])?;
    // The project API cannot identify a submitting worker. Fence only the
    // exact attempts active at submission, not future admissions or all tasks.
    tx.execute("INSERT INTO completion_candidate_attempts(task_id,attempt_id,project_id,first_candidate_revision)
        SELECT t.id,a.attempt_id,t.project_id,b.candidate_revision FROM tasks t
        JOIN connection_task_attempts a ON a.task_id=t.id JOIN completion_enrollments b ON b.project_id=t.project_id
        WHERE t.project_id=?1 AND t.native_source_json IS NULL AND t.status='doing' AND t.execution_state='running'
        ON CONFLICT(task_id,attempt_id) DO NOTHING", [&id])?;
    // Advance the same fence that guards supervisor reservations and old met rows,
    // even if the worker switches A -> B -> A while an A request is outstanding.
    tx.execute("UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=?1", [&id])?;
    if let Some(receipt) = h.receipt { retire_pending(&tx,receipt)?; }
    let state = head(&tx,project)?.state;
    tx.commit()?;
    Ok(state)
}

fn retire_pending(db: &Connection, id: Uuid) -> Result<(), StoreError> {
    db.execute("UPDATE completion_check_receipts SET status='stale' WHERE check_id=?1 AND status='pending'", [id.to_string()])?;
    Ok(())
}

pub(crate) enum CheckAction {
    Unconfigured,
    Assess,
    Wait,
    Dispatch(CheckRequest),
    Failed { candidate_sha256: String, findings: String },
}

fn graph_scope(t: &Ticket, candidate_revision: u64) -> String {
    let s = t.scope;
    format!("v1:{}:{}:{}:{}", s.graph,s.evidence,s.binding,candidate_revision)
}

pub(super) fn failed_current(db: &Connection, t: &Ticket) -> Result<Option<String>, StoreError> {
    if ledger::scope(db,t.scope.project)? != Some(t.scope) { return Ok(None); }
    let state = head(db,t.scope.project)?.state;
    Ok(if state.status == Status::Failed { state.candidate_sha256 } else { None })
}

/// Commit the exact request ID *before* the peer sees it. A lost reply permits a
/// new read-only check after the retry interval, never the original work.
pub(crate) fn prepare(path: &Path, t: &Ticket, now: u64) -> Result<CheckAction, StoreError> {
    let mut db = connect(path)?;
    // Unchecked supervision retains its read-only candidate probe. Enrollments
    // are installed only at startup, before the actor exists.
    if !configured(&db,t.scope.project)? { return Ok(CheckAction::Unconfigured); }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let s = t.scope;
    let h = head(&tx,s.project)?;
    let Some(checker_id) = h.state.checker_id else { return Ok(CheckAction::Unconfigured) };
    if !ledger::current(&tx,t,now)? || ledger::reviewed(&tx,t)? || ledger::planner_owned_db(&tx,s.project)? { return Ok(CheckAction::Wait); }
    if !matches!(t.reason,Reason::Finished | Reason::Empty | Reason::Idle) { return Ok(CheckAction::Assess); }
    let Some(candidate_sha256) = h.state.candidate_sha256 else {
        return Ok(if matches!(t.reason,Reason::Finished) { CheckAction::Wait } else { CheckAction::Assess });
    };
    match h.state.status {
        Status::Passed => return Ok(CheckAction::Wait),
        Status::Failed => {
            if ledger::checked_repair_spent(&tx,s.project,s.goals,&candidate_sha256)? { return Ok(CheckAction::Wait); }
            return Ok(CheckAction::Failed { candidate_sha256, findings:h.state.findings.ok_or(rusqlite::Error::InvalidQuery)? });
        }
        Status::Pending | Status::Inconclusive if h.receipt.is_some() && now.saturating_sub(h.attempted_at)<RETRY_MS => return Ok(CheckAction::Wait),
        _ => {}
    }
    if let Some(id) = h.receipt { retire_pending(&tx,id)?; }
    let request = CheckRequest { check_id:Uuid::new_v4(), project_id:s.project, goals_revision:s.goals, checker_id,
        criteria:h.state.criteria.ok_or(rusqlite::Error::InvalidQuery)?, candidate_sha256,
        graph_scope:graph_scope(t,h.candidate_revision), play_generation:s.generation };
    tx.execute("INSERT INTO completion_check_receipts(check_id,project_id,candidate_revision,candidate,graph,evidence,binding,generation,status,started_ms)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'pending',?9)",params![request.check_id.to_string(),s.project.to_string(),h.candidate_revision,
            request.candidate_sha256,s.graph,s.evidence,s.binding,s.generation,now])?;
    tx.commit()?;
    Ok(CheckAction::Dispatch(request))
}

/// Accept only the latest, still-live matching request. Publication and (for a
/// pass) the protected supervisor settlement commit atomically, or not at all.
pub(crate) fn complete(path: &Path, t: &Ticket, req: &CheckRequest, verdict: Verdict, findings: &str, now: u64) -> Result<bool, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let s = t.scope;
    let h = head(&tx,s.project)?;
    if h.receipt != Some(req.check_id) || h.state.status != Status::Pending || req.project_id != s.project || req.goals_revision != s.goals
        || req.play_generation != s.generation || req.graph_scope != graph_scope(t,h.candidate_revision)
        || h.state.checker_id.as_deref() != Some(req.checker_id.as_str()) || h.state.criteria.as_deref() != Some(req.criteria.as_str())
        || h.state.candidate_sha256.as_deref() != Some(req.candidate_sha256.as_str()) { return Ok(false); }
    if !matches!(t.reason, Reason::Empty | Reason::Finished | Reason::Idle) || !ledger::current(&tx,t,now)? || ledger::reviewed(&tx,t)? || ledger::planner_owned_db(&tx,s.project)? {
        return Ok(false);
    }
    let status = match verdict { Verdict::Passed => "passed", Verdict::Failed => "failed", Verdict::Inconclusive => "inconclusive" };
    tx.execute("UPDATE completion_check_receipts SET status=?2,findings=?3,finished_ms=?4 WHERE check_id=?1 AND status='pending'",
        params![req.check_id.to_string(),status,findings,now])?;
    if status == "passed" {
        if ledger::protected(&tx,s.project)? {
            ledger::append(&tx,t,"held","The external check passed, but Trackr still needs to verify ownership, pending decisions or earlier changes before marking the goal complete.",None)?;
        } else {
            ledger::append(&tx,t,"met","The current candidate passed the external completion check against the fixed criteria.",None)?;
        }
    }
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::validate_authoring_scope;

    const P: Uuid = DEFAULT_PROJECT_ID;

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disposable.sqlite");
        test_initialize(&path).unwrap();
        set_project_goals(&path,P,UpdateProjectGoals {goals:"Validate the finished artifact".into(),expected_revision:0}).unwrap();
        (dir,path)
    }

    fn binding(project_id: Uuid) -> Enrollment {
        Enrollment { project_id, goals_revision:1, checker_id:"artifact-review".into(), criteria:"Artifact fits the specified format".into(),
            authority_sha256:"0f".repeat(32) }
    }

    fn put(path: &Path, expected: Option<&str>, digest: &str) -> Result<CompletionCheckState, StoreError> {
        submit(path,P,SubmitCompletionCandidate { expected_goals_revision:1, expected_candidate_sha256:expected.map(str::to_owned), candidate_sha256:digest.into() })
    }

    fn ticket(path: &Path) -> Ticket {
        ledger::candidate(path,P,None,1000).unwrap().unwrap().0
    }

    fn dispatch(path: &Path, t: &Ticket, now: u64) -> CheckRequest {
        let CheckAction::Dispatch(request) = prepare(path,t,now).unwrap() else { panic!("expected a scoped check") };
        request
    }

    #[test]
    fn enrollment_is_immutable_even_while_paused_and_missing_bindings_rollback() {
        let (_dir,path) = setup();
        let second = test_create_project(&path,"Second".into()).unwrap().id;
        set_project_goals(&path,second,UpdateProjectGoals {goals:"Another artifact".into(),expected_revision:0}).unwrap();
        set_playback_intent(&path,P,false).unwrap(); // explicit Pause, never played
        enroll(&path,&[binding(P)]).unwrap();
        assert!(!playback_intent(&path,P).unwrap());
        assert_eq!(state(&path,P).unwrap().status, Status::AwaitingCandidate);
        assert!(enroll(&path,&[]).is_err());
        assert!(enroll(&path,&[binding(second)]).is_err());
        assert_eq!(state(&path,second).unwrap().status, Status::Unconfigured);
        let mut changed = binding(P);
        changed.authority_sha256 = "27".repeat(32);
        assert!(enroll(&path,&[changed]).is_err());
        let mut changed = binding(P);
        changed.criteria.push('?');
        assert!(enroll(&path,&[changed]).is_err());
        assert!(matches!(set_project_goals(&path,P,UpdateProjectGoals{goals:"substitute goal".into(),expected_revision:1}), Err(StoreError::ProjectConflict(_))));
        assert!(matches!(delete_project(&path,P), Err(StoreError::ProjectConflict(_))));
        crate::store::initialize(&path).unwrap();
        enroll(&path,&[binding(P)]).unwrap();
        assert_eq!(state(&path,P).unwrap().criteria.as_deref(),Some(binding(P).criteria.as_str()));
        // Wiping a graph or reopening a paused project cannot reset Play history.
        set_playback_intent(&path,second,true).unwrap();
        set_playback_intent(&path,second,false).unwrap();
        assert!(enroll(&path,&[binding(P),binding(second)]).is_err());
    }

    #[test]
    fn candidate_requires_strict_object_and_nullable_digest_cas() {
        let digest = "ef".repeat(32);
        for value in [
            serde_json::json!({"expected_goals_revision":1,"candidate_sha256":digest}),
            serde_json::json!({"expected_goals_revision":1,"expected_candidate_sha256":null,"candidate_sha256":"../candidate"}),
            serde_json::json!({"expected_goals_revision":1,"expected_candidate_sha256":digest.to_uppercase(),"candidate_sha256":digest}),
            serde_json::json!({"expected_goals_revision":1,"expected_candidate_sha256":null,"candidate_sha256":digest,"passed":true}),
        ] { assert!(serde_json::from_value::<SubmitCompletionCandidate>(value).is_err()); }
        assert!(validate_authoring_scope("SubmitCompletionCandidate",&serde_json::json!([1,null,digest])).is_err());
        let (_dir,path) = setup();
        assert!(put(&path,None,&digest).is_err());
        enroll(&path,&[binding(P)]).unwrap();
        let state = put(&path,None,&digest).unwrap();
        assert_eq!(state.status,Status::Pending);
        assert!(put(&path,None,&"42".repeat(32)).is_err());
        assert_eq!(put(&path,Some(&digest),&digest).unwrap(),state);
        let wrong_revision = SubmitCompletionCandidate { expected_goals_revision:0,expected_candidate_sha256:Some(digest.clone()),candidate_sha256:"da".repeat(32) };
        assert!(submit(&path,P,wrong_revision).is_err());
        assert_eq!(super::state(&path,P).unwrap(),state);
    }

    #[test]
    fn changing_digest_fences_aba_requests_and_invalidates_previous_met_without_replay() {
        let (_dir,path) = setup();
        enroll(&path,&[binding(P)]).unwrap();
        let a = "aa".repeat(32);
        let b = "bb".repeat(32);
        put(&path,None,&a).unwrap();
        set_playback_intent(&path,P,true).unwrap();
        let old = ticket(&path);
        let first = dispatch(&path,&old,1000);
        put(&path,Some(&a),&b).unwrap();
        put(&path,Some(&b),&a).unwrap();
        assert!(!complete(&path,&old,&first,Verdict::Passed,"old success",1001).unwrap());
        let current = ticket(&path);
        let mut request = dispatch(&path,&current,1001);
        assert_ne!(first.check_id,request.check_id);
        assert_ne!(first.graph_scope,request.graph_scope);
        let criteria = std::mem::take(&mut request.criteria);
        assert!(!complete(&path,&current,&request,Verdict::Passed,"swapped criteria",1002).unwrap());
        request.criteria = criteria;
        assert!(complete(&path,&current,&request,Verdict::Passed,"independent pass",1002).unwrap());
        assert!(!complete(&path,&current,&request,Verdict::Failed,"duplicate",1003).unwrap());
        assert_eq!(state(&path,P).unwrap().status,Status::Passed);
        assert!(ledger::blocks_claim(&connect(&path).unwrap(),P).unwrap());
        put(&path,Some(&a),&b).unwrap();
        assert_eq!(state(&path,P).unwrap().findings,None);
        assert!(!ledger::blocks_claim(&connect(&path).unwrap(),P).unwrap());
        assert!(list_in(&path,P).unwrap().is_empty());
        let receipts: u64 = connect(&path).unwrap().query_row("SELECT count(*) FROM completion_check_receipts",[],|r|r.get(0)).unwrap();
        assert_eq!(receipts,2);
    }

    #[test]
    fn lost_returns_and_inconclusive_have_durable_retry_delay_and_unique_receipts() {
        let (_dir,path) = setup();
        enroll(&path,&[binding(P)]).unwrap();
        let a = "ad".repeat(32);
        put(&path,None,&a).unwrap();
        set_playback_intent(&path,P,true).unwrap();
        let t = ticket(&path);
        let lost = dispatch(&path,&t,1000);
        enroll(&path,&[binding(P)]).unwrap();
        assert!(matches!(prepare(&path,&t,60_999).unwrap(),CheckAction::Wait));
        let retry = dispatch(&path,&t,61_000);
        assert_ne!(lost.check_id,retry.check_id);
        assert!(!complete(&path,&t,&lost,Verdict::Passed,"late reply",61_001).unwrap());
        assert!(complete(&path,&t,&retry,Verdict::Inconclusive,"temporarily unavailable",61_010).unwrap());
        assert_eq!(put(&path,Some(&a),&a).unwrap().status,Status::Inconclusive);
        assert!(matches!(prepare(&path,&t,121_009).unwrap(),CheckAction::Wait));
        let third = dispatch(&path,&t,121_010);
        assert!(complete(&path,&t,&third,Verdict::Failed,"missing required section",121_011).unwrap());
        assert!(matches!(prepare(&path,&t,181_011).unwrap(),CheckAction::Failed{candidate_sha256,findings} if candidate_sha256==a && findings=="missing required section"));
        assert!(!ledger::blocks_claim(&connect(&path).unwrap(),P).unwrap());
    }

    #[test]
    fn pause_maintenance_and_graph_edits_fence_late_passes() {
        let (_dir,path) = setup();
        enroll(&path,&[binding(P)]).unwrap();
        put(&path,None,&"cd".repeat(32)).unwrap();
        set_playback_intent(&path,P,true).unwrap();
        let t = ticket(&path);
        let req = dispatch(&path,&t,1000);
        let owner = Uuid::new_v4();
        crate::maintenance::set(&path,owner,true).unwrap();
        assert!(!complete(&path,&t,&req,Verdict::Passed,"during maintenance",1001).unwrap());
        crate::maintenance::set(&path,owner,false).unwrap();
        set_playback_intent(&path,P,false).unwrap();
        assert_eq!(state(&path,P).unwrap().status,Status::Stale);
        set_playback_intent(&path,P,true).unwrap();
        assert!(!complete(&path,&t,&req,Verdict::Passed,"previous Play",1002).unwrap());
        let current = ticket(&path);
        let req = dispatch(&path,&current,1003);
        let input = serde_json::from_value(serde_json::json!({"title":"New authored work","model":"provider/model"})).unwrap();
        let task = create_in(&path,P,input).unwrap();
        assert!(!complete(&path,&current,&req,Verdict::Passed,"previous graph",1004).unwrap());
        assert_eq!(state(&path,P).unwrap().status,Status::Stale);
        assert!(get_in(&path,P,task.id).unwrap().execution_attempt.is_none());
    }

    #[test]
    fn enrollment_preserves_required_goal_decision_and_refuses_stale_revision() {
        let (_dir,path) = setup();
        let mut old = binding(P);
        old.goals_revision = 0;
        assert!(enroll(&path,&[old]).is_err());
        let stamp = workspace_goals::snapshot(&path,P).unwrap().stamp;
        workspace_goals::finish(&path,P,stamp,&crate::queue::WorkspaceGoalOutcome::Invalid("Human decision required".into())).unwrap();
        assert!(enroll(&path,&[binding(P)]).is_err());
        let review = workspace_goals::review(&path,P).unwrap();
        assert!(review.decision_required);
        assert_eq!(review.reason.as_deref(),Some("Human decision required"));
        assert!(!playback_intent(&path,P).unwrap());
        assert_eq!(state(&path,P).unwrap().status,Status::Unconfigured);
    }

    #[test]
    fn downgrade_marker_and_enrollment_must_agree_before_initialization() {
        let (_dir,path) = setup();
        let db = connect(&path).unwrap();
        let raw = || db.pragma_query_value(None,"user_version",|r|r.get::<_,i32>(0)).unwrap();
        assert_eq!(raw(),2);
        db.pragma_update(None,"user_version",4).unwrap();
        assert!(crate::store::initialize(&path).is_err()); // no binding under a checked marker
        db.pragma_update(None,"user_version",2).unwrap();
        enroll(&path,&[binding(P)]).unwrap();
        assert_eq!(raw(),4); // a pre-checker backend supports only 0..=3
        db.pragma_update(None,"user_version",2).unwrap();
        assert!(crate::store::initialize(&path).is_err());
        assert!(enroll(&path,&[binding(P)]).is_err());
    }

    #[test]
    fn quiescent_protected_board_can_verify_artifact_but_not_release_or_rewrite_work() {
        let (_dir,path) = setup();
        enroll(&path,&[binding(P)]).unwrap();
        let mut input: CreateTask = serde_json::from_value(serde_json::json!({"title":"Wait for original traversal","model":"provider/model"})).unwrap();
        input.trigger_mode = TaskTriggerMode::ConnectionOnly;
        let original = create_in(&path,P,input).unwrap();
        put(&path,None,&"ef".repeat(32)).unwrap();
        set_playback_intent(&path,P,true).unwrap();
        assert!(claim_task_in(&path,P,false).unwrap().is_none());
        let since = idle::observe(&path,P).unwrap().unwrap().since_ms;
        let now = since + 60_000;
        let t = ledger::candidate(&path,P,None,now).unwrap().unwrap().0;
        assert!(matches!(t.reason,Reason::Idle));
        let req = dispatch(&path,&t,now);
        assert!(complete(&path,&t,&req,Verdict::Passed,"artifact independently verified",now+1).unwrap());
        assert_eq!(state(&path,P).unwrap().status,Status::Passed);
        let outcome: String = connect(&path).unwrap().query_row("SELECT outcome FROM workspace_supervision_reviews ORDER BY id DESC LIMIT 1",[],|r|r.get(0)).unwrap();
        assert_eq!(outcome,"held");
        let task = get_in(&path,P,original.id).unwrap();
        assert_eq!(task.trigger_mode,TaskTriggerMode::ConnectionOnly);
        assert_eq!(task.status,original.status);
        assert_eq!(task.execution_state,original.execution_state);
        assert!(goal_attempts_in(&path,P,original.id).unwrap().is_empty());
    }

    #[test]
    fn submitted_candidate_holds_only_the_captured_attempts_new_mutating_grants() {
        let (_dir,path) = setup();
        enroll(&path,&[binding(P)]).unwrap();
        let input = |title: &str| serde_json::from_value(serde_json::json!({"title":title,"model":"provider/model"})).unwrap();
        let producing = create_in(&path,P,input("Produce candidate")).unwrap();
        let independent = create_in(&path,P,input("Independent job")).unwrap();
        set_playback_intent(&path,P,true).unwrap();
        let first = claim_task_in(&path,P,false).unwrap().unwrap();
        assert_eq!(first.id,producing.id);
        let digest = "eb".repeat(32);
        put(&path,None,&digest).unwrap();
        let report = GoalReport {outcome:GoalOutcome::Partial,reason:"Partial result".into(),evidence:"Real output".into(),replay_safe:true};
        let finish = |task: &Task| {
            finish_queue_execution_in(&path,P,task.id,task.execution_attempt.unwrap(),true,"retained result",None,&[],false,false,Some(&report)).unwrap().unwrap()
        };
        let held = finish(&first);
        assert_eq!(held.execution_output.as_deref(),Some("retained result"));
        assert_eq!(held.execution_state,ExecutionState::Failed);
        let receipts = goal_attempts_in(&path,P,producing.id).unwrap();
        assert_eq!(receipts[0].report.as_ref(),Some(&report));
        assert_eq!(receipts[0].disposition,"waiting");
        assert!(playback_intent(&path,P).unwrap());
        let next = claim_task_in(&path,P,false).unwrap().unwrap();
        assert_eq!(next.id,independent.id);
        // Repeating the same CAS is not a submission of a new candidate and
        // must not sweep up unrelated work that started in the meantime.
        put(&path,Some(&digest),&digest).unwrap();
        assert_eq!(finish(&next).execution_state,ExecutionState::Idle);
        assert_eq!(goal_attempts_in(&path,P,independent.id).unwrap()[0].disposition,"retry_scheduled");
    }
}
