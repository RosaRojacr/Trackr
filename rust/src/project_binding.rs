use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    herdr::{Herdr, HerdrError},
    store::StoreError,
    types::{
        CreateProject, Project, UpdateProject, WorkspaceBinding, WorkspaceBindingStatus as Status,
        WorkspaceOperation, validate_project_cwd,
    },
};

type Result<T, E = StoreError> = std::result::Result<T, E>;

// Authoritative snapshots and local workspace mutations share one ordering
// boundary, including executor-side authorization outside the HTTP handlers.
static WORKSPACE_SYNC: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn conflict(message: impl Into<String>) -> StoreError {
    StoreError::ProjectConflict(message.into())
}
fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text)
        .map_err(|e| conflict(format!("Invalid persisted project binding: {e}")))
}

fn unowned_task_blocks_cold_recovery(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE native_source_json IS NULL AND status!='done'
            AND (task_kind!='standard' OR (agent_id IS NULL
                AND NOT(status='todo' AND execution_state='idle'))))",
        [], |row| row.get(0),
    )?)
}
fn cold_installation_task_blocks_reattest(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE native_source_json IS NULL AND
            (execution_state='running' OR task_kind='ask_user' OR
                (status!='done' AND agent_id IS NULL AND execution_state!='failed'
                    AND task_kind!='prompt_user_to_complete_task'
                    AND NOT(task_kind='standard' AND status='todo' AND execution_state='idle'))))",
        [], |row| row.get(0),
    )?)
}

fn encode(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| conflict(e.to_string()))
}
fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

pub(crate) fn archive_db(db: &Connection, project: Uuid) -> Result<Value> {
    let id = project.to_string();
    let audit: String = db.query_row(
        "SELECT audit FROM project_workspace_bindings WHERE project_id=?1",
        [&id],
        |row| row.get(0),
    )?;
    let read_rows = |sql: &str| -> Result<Vec<Value>> {
        db.prepare(sql)?
            .query_map([&id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .iter()
            .map(|raw| decode(raw))
            .collect()
    };
    let operations = read_rows(
        "SELECT json_object('operation_id',operation_id,'kind',kind,'request',json(request),'state',state,'receipt',json(receipt),'error',error) FROM project_workspace_operations WHERE project_id=?1 ORDER BY rowid",
    )?;
    let sessions = read_rows(
        "SELECT json_object('binding_revision',binding_revision,'endpoint',endpoint,'server_incarnation',incarnation,'workspace_id',workspace_id,'task_id',task_id,'session_id',session_id,'instance_id',instance_id,'active',active,'slot_key',slot_key) FROM project_session_provenance WHERE project_id=?1 ORDER BY rowid",
    )?;
    let managed = read_rows(
        "SELECT json_object('slot_key',slot_key,'runtime_id',runtime_id,'evidence',json(evidence),'processes',json(processes)) FROM project_managed_runtimes WHERE project_id=?1 ORDER BY rowid",
    )?;
    Ok(
        json!({"audit":decode::<Value>(&audit)?,"operations":operations,"sessions":sessions,"managed_runtimes":managed}),
    )
}

pub async fn discover(path: &Path, herdr: &Herdr) -> Result<Vec<Project>> {
    Ok(discover_source(path, herdr).await?.1)
}

/// Return the authenticated socket whose complete snapshot was committed. A
/// successful refresh is authority to reconcile membership on that socket only.
pub(crate) async fn discover_source(path: &Path, herdr: &Herdr) -> Result<(String, Vec<Project>)> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let mut source = herdr
        .binding_connection()
        .await
        .map_err(|error| conflict(error.to_string()))?;
    let snapshot = source
        .request("workspace.list", json!({}))
        .await
        .map_err(|error| conflict(error.to_string()))?;
    let projects = discover_snapshot(path, &source.endpoint, &source.incarnation, &snapshot, herdr.requires_source_witness())?;
    Ok((source.endpoint, projects))
}

#[derive(serde::Deserialize)]
struct NativeWorkspace {
    workspace_id: String,
    durable_id: Uuid,
    identity_persisted: bool,
    label: String,
    cwd: String,
    creation_operation_id: Option<Uuid>,
}

fn native_workspace(value: &Value) -> Result<NativeWorkspace> {
    let workspace: NativeWorkspace = serde::Deserialize::deserialize(value).map_err(|_| {
        conflict(
            "Herdr lacks the durable workspace capability required by this experimental build.",
        )
    })?;
    if !workspace.identity_persisted
        || workspace.durable_id.is_nil()
        || workspace.workspace_id.is_empty()
        || workspace.workspace_id.contains('\0')
        || workspace.label.trim().is_empty()
        || workspace.label.contains('\0')
        || !Path::new(&workspace.cwd).is_absolute()
        || workspace.cwd.contains('\0')
    {
        return Err(conflict(
            "Herdr returned an invalid or non-persistent workspace identity.",
        ));
    }
    Ok(workspace)
}

fn require_workspace_cwd(cwd: &str) -> Result<()> {
    validate_project_cwd(cwd).map_err(|_| {
        conflict(format!(
            "Workspace directory {cwd:?} is unavailable. Restore it at the same path, then sync the project before running tasks."
        ))
    })
}

/// Re-attest *workspace* identity only, never a task, terminal, journal or owner. This
/// strict offline path is not normal discovery: missing/extra/ambiguous workspaces
/// must abort the entire operation rather than importing, renaming or retiring one.
pub(crate) fn reattest_cold(path: &Path, endpoint: &str, incarnation: &str, snapshot: &Value) -> Result<usize> {
    reattest_cold_source(path, endpoint, incarnation, snapshot, None, None, None)
}

pub(crate) fn reattest_cold_installation(
    path: &Path, session: &str, endpoint: &str, incarnation: &str, snapshot: &Value, retired: Option<&str>, saved: Option<&Value>,
) -> Result<usize> {
    reattest_cold_source(path, endpoint, incarnation, snapshot, Some(session), retired, saved)
}

// An interrupted idle installation can have Play armed but no live execution.
// Require exact, dead leases for every owner and no outstanding delivery. The
// rebind transaction pauses the owners, not the project or its scoped answers.
pub(crate) fn check_idle_crash(db: &Connection, session: &str, endpoint: &str, old: &str) -> Result<()> {
    crate::executor::require_retired_receiver(old).map_err(conflict)?;
    crate::native_sources::check_installation_history(db,session,endpoint,Some(old))?;
    crate::executor::verify_retired_leases(db,endpoint,old,true).map_err(conflict)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(|e| conflict(e.to_string()))?;
    let reboot = old.split_once(':').is_some_and(|(previous,_)| previous != boot.trim());
    // A failed roster creation can leave just a shell. verify_retired_leases
    // already excluded any process, root or journal. Never retry that launch
    // or treat it as a conversation; retain the paused reservation and archive.
    if reboot && db.query_row("SELECT EXISTS(
        SELECT 1 FROM managed_agents a JOIN project_workspace_bindings b USING(project_id)
        LEFT JOIN project_managed_runtimes r ON r.project_id=a.project_id AND r.slot_key='agent:'||a.id
        WHERE NOT a.deleted AND a.provision_pending AND (
            NOT a.paused OR EXISTS(SELECT 1 FROM tasks WHERE agent_id=a.id)
            OR EXISTS(SELECT 1 FROM project_managed_sessions s WHERE s.project_id=a.project_id AND s.slot_key='agent:'||a.id)
            OR EXISTS(SELECT 1 FROM project_session_provenance p WHERE p.project_id=a.project_id AND p.slot_key='agent:'||a.id)
            OR EXISTS(SELECT 1 FROM project_managed_prompt_sources WHERE runtime_id=r.runtime_id)
            OR (r.runtime_id IS NOT NULL AND (
                r.evidence->>'$.phase' IS NOT 'tab_created' OR r.evidence->>'$.identity.occupancy_id' IS NOT NULL
                OR r.runtime_id IS NOT r.evidence->>'$.identity.id' OR r.evidence->>'$.model' IS NOT a.model
                OR r.evidence->>'$.workspace' IS NOT b.workspace_id OR r.evidence->>'$.cwd' IS NOT b.binding->>'$.cwd'
                OR r.evidence->>'$.identity.workspace_durable_id' IS NOT b.binding->>'$.durable_id'))))",
        [], |r| r.get::<_,bool>(0))? {
        return Err(conflict("An incomplete agent launch may own work; no bindings changed."));
    }
    // An already paused owner may have survived an earlier cold recovery.
    // Require the exact archived session, not merely a familiar slot name.
    if reboot && db.query_row("SELECT EXISTS(SELECT 1 FROM managed_agents a
        WHERE NOT deleted AND paused AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes r
            WHERE r.project_id=a.project_id AND r.slot_key='agent:'||a.id))", [], |r| r.get::<_,bool>(0))? {
        let missing: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM managed_agents a
            WHERE NOT deleted AND paused AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes r
                WHERE r.project_id=a.project_id AND r.slot_key='agent:'||a.id)
            AND NOT EXISTS(SELECT 1 FROM native_installation_cold_runtimes h
                LEFT JOIN project_managed_sessions s USING(project_id,slot_key)
                JOIN native_installation_cold_sources c ON c.incarnation=h.evidence->>'$.identity.incarnation'
                WHERE h.project_id=a.project_id AND h.slot_key='agent:'||a.id
                AND c.endpoint=?1 AND c.incarnation!=?2 AND (s.evidence=h.evidence OR
                    (a.provision_pending AND h.evidence->>'$.phase'='tab_created'
                     AND h.evidence->>'$.identity.endpoint'=?1 AND h.evidence->>'$.model'=a.model))))",
            params![endpoint,old], |r| r.get(0))?;
        if missing { return Err(conflict("Paused owner lacks an archived session receipt.")); }
    }
    // Shutdown marks observed OMP prompts offline and idle without changing
    // their board column. They are not queue dispatches. Only accept these
    // observations across boots, on the retired installation's own workspace.
    let unsafe_state: bool = db.query_row("SELECT
        NOT EXISTS(SELECT 1 FROM project_workspace_bindings)
        OR EXISTS(SELECT 1 FROM project_workspace_bindings WHERE incarnation IS NOT ?1
            OR (binding->>'$.status' IS NOT 'disconnected' AND NOT (?3 AND binding->>'$.status' IS 'ready')))
        OR EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL)
        OR EXISTS(SELECT 1 FROM project_workspace_operations WHERE state!='completed')
        OR EXISTS(SELECT 1 FROM pending_native_exits)
        OR EXISTS(SELECT 1 FROM managed_model_changes)
        OR EXISTS(SELECT 1 FROM managed_agents a WHERE NOT deleted AND NOT (?3 AND provision_pending)
            AND (provision_pending OR
            NOT (?3 AND a.paused AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes r
                WHERE r.project_id=a.project_id AND r.slot_key='agent:'||a.id)) AND NOT EXISTS(
            SELECT 1 FROM project_managed_runtimes r JOIN project_managed_sessions s USING(project_id,slot_key)
            WHERE r.project_id=a.project_id AND r.slot_key='agent:'||a.id AND r.evidence->>'$.phase'='running'
              AND r.evidence->>'$.model'=a.model AND r.evidence->>'$.identity.occupancy_id' IS NOT NULL
              AND (r.evidence=s.evidence OR (json_set(s.evidence,'$.model',a.model)=r.evidence AND EXISTS(
                SELECT 1 FROM managed_model_observations m WHERE m.runtime_id=r.runtime_id
                AND m.sequence=(SELECT max(sequence) FROM managed_model_observations WHERE runtime_id=r.runtime_id)
                AND m.receipt->>'$.model'=a.model AND m.receipt->>'$.previousModel'=s.evidence->>'$.model'
                AND m.receipt->>'$.sessionId'=r.evidence->>'$.session' AND m.receipt->>'$.sessionFile'=r.evidence->>'$.session_file'
                AND m.receipt->>'$.pid'=r.evidence->>'$.root.pid' AND m.receipt->>'$.contextPreserved'=1))))))
        OR EXISTS(SELECT 1 FROM tasks t WHERE execution_state='running'
                  OR (status='doing' AND NOT (?3 AND execution_state='idle'
                      AND native_source_json->>'$.activity' IS 'offline'
                      AND native_source_json->>'$.endpoint' IS ?2
                      AND EXISTS(SELECT 1 FROM project_workspace_bindings b WHERE b.project_id=t.project_id
                          AND b.binding->>'$.durable_id'=t.native_source_json->>'$.workspace_durable_id'))))
        OR EXISTS(SELECT 1 FROM tasks t JOIN project_playback_intent i USING(project_id)
            WHERE i.playing AND t.native_source_json IS NULL AND t.status!='done' AND t.execution_state!='failed'
              AND NOT (?3 AND t.status='todo' AND t.execution_state='idle' AND EXISTS(
                SELECT 1 FROM managed_agents a WHERE a.id=t.agent_id AND a.project_id=t.project_id AND NOT a.deleted))
              AND NOT EXISTS(SELECT 1 FROM json_each(t.prerequisite_ids_json) d WHERE NOT EXISTS(
                SELECT 1 FROM satisfied_prerequisites s WHERE s.id=d.value AND s.project_id=t.project_id)))
        OR EXISTS(SELECT 1 FROM connection_task_attempts WHERE worker_result IS NULL)
        OR EXISTS(SELECT 1 FROM connection_task_admissions)
        OR EXISTS(SELECT 1 FROM connection_decisions WHERE status NOT IN ('resolved','failed','cancelled'))
        OR EXISTS(SELECT 1 FROM task_goal_attempts WHERE replay_pending)
        OR EXISTS(SELECT 1 FROM workspace_supervision_reviews WHERE outcome IN ('planning','custody'))
        OR EXISTS(SELECT 1 FROM recovery_owner_turns WHERE state IN ('reserved','active'))
        OR EXISTS(SELECT 1 FROM shared_questions WHERE status='pending')
        OR EXISTS(SELECT 1 FROM question_bindings)
        OR EXISTS(SELECT 1 FROM todo_transitions WHERE outcome IN ('pending','uncertain'))
        OR EXISTS(SELECT 1 FROM todo_bindings b WHERE active AND (b.snapshot->>'$.capability' IS NOT 'observe'
            OR b.snapshot->>'$.workspace.server_incarnation' IS NOT ?1 OR b.snapshot->>'$.workspace.endpoint' IS NOT ?2))
        OR EXISTS(SELECT 1 FROM project_session_provenance p WHERE active AND NOT EXISTS(
            SELECT 1 FROM project_managed_runtimes r
            WHERE (EXISTS(SELECT 1 FROM tasks t WHERE t.id=p.task_id AND t.project_id=r.project_id
                       AND r.slot_key='agent:'||t.agent_id)
                   OR (?3 AND r.evidence->>'$.phase'='stopping'
                       AND r.slot_key=json_array(r.evidence->>'$.model',p.task_id))
                   OR (?3 AND r.evidence->>'$.phase'='running'
                       AND EXISTS(SELECT 1 FROM tasks t JOIN project_workspace_bindings b USING(project_id)
                           WHERE t.id=p.task_id AND t.project_id=r.project_id AND t.native_source_json IS NULL
                             AND t.status='todo' AND t.execution_state='idle' AND t.task_kind='standard'
                             AND t.agent_id IS NULL
                             AND r.runtime_id=r.evidence->>'$.identity.id'
                             AND r.evidence->>'$.identity.incarnation'=?1
                             AND r.evidence->>'$.identity.workspace_durable_id'=b.binding->>'$.durable_id')))
                AND r.project_id=p.project_id AND r.slot_key=p.slot_key
                AND p.workspace_id=r.evidence->>'$.workspace' AND p.incarnation=?1 AND p.endpoint=?2
                AND (p.session_id IS NULL OR p.session_id=r.evidence->>'$.session')))",
        params![old,endpoint,reboot], |r|r.get(0))?;
    if unsafe_state || unowned_task_blocks_cold_recovery(db)? {
        return Err(conflict("Recovery requires idle workspaces, a retired receiver and exact named owners."));
    }
    Ok(())
}

fn reattest_cold_source(
    path: &Path, endpoint: &str, incarnation: &str, snapshot: &Value, installation: Option<&str>, retired: Option<&str>, saved: Option<&Value>,
) -> Result<usize> {
    let crash = saved.is_some();
    let denied = || conflict("Cold re-attestation requires a complete matching workspace set from a retired receiver and quiescent authority; no bindings changed.");
    let parse_boot = |value: &str| -> Option<Uuid> {
        let mut parts = value.split(':');
        let boot = Uuid::parse_str(parts.next()?).ok()?;
        if boot.is_nil() || parts.next()?.parse::<u32>().ok()? == 0 || parts.next()?.parse::<u64>().ok()? == 0
            || parts.next().is_some() { return None; }
        Some(boot)
    };
    let boot = parse_boot(incarnation).ok_or_else(denied)?;
    if let Some(previous) = retired {
        let previous_boot = parse_boot(previous).ok_or_else(denied)?;
        if installation.is_none() || previous == incarnation || (!crash && previous_boot != boot) {
            return Err(denied());
        }
        crate::executor::require_retired_receiver(previous).map_err(conflict)?;
    }
    if snapshot["identity_version"] != 1 { return Err(denied()); }
    let mut native = BTreeMap::new();
    let mut handles = BTreeSet::new();
    let mut operations = BTreeSet::new();
    for entry in snapshot["workspaces"].as_array().ok_or_else(denied)? {
        let w = native_workspace(entry)?;
        require_workspace_cwd(&w.cwd)?;
        if !handles.insert(w.workspace_id.clone())
            || w.creation_operation_id.is_some_and(|id| id.is_nil() || !operations.insert(id))
            || native.insert(w.durable_id, w).is_some() { return Err(denied()); }
    }
    let count = native.len();
    if let Some(saved) = saved {
        let old = saved["workspaces"].as_array().ok_or_else(denied)?;
        let mut seen = BTreeSet::new();
        if old.len()!=count || old.iter().any(|row| {
            let Some(key) = row["durable_id"].as_str().and_then(|s|Uuid::parse_str(s).ok()) else {return true};
            let Some(w) = native.get(&key) else {return true};
            !seen.insert(key) || row["id"]!=w.workspace_id || row["identity_cwd"]!=w.cwd
                || row["custom_name"]!=w.label || row["creation_operation_id"]!=json!(w.creation_operation_id)
        }) { return Err(conflict("Restored installation differs from the pre-restart workspace witnesses.")); }
    }
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let enrolled = installation.is_some();
    if crate::store::supported_schema_version(&tx)? != if enrolled { 3 } else { 2 } { return Err(denied()); }
    if crash {
        check_idle_crash(&tx, installation.ok_or_else(denied)?, endpoint, retired.ok_or_else(denied)?)?;
        // The check above attested any model-only difference against the last
        // context-preserving OMP receipt. Keep the retained journal and archived
        // lease byte-identical so automatic restore can verify this seat too.
        tx.execute("UPDATE project_managed_sessions AS s SET evidence=r.evidence
            FROM project_managed_runtimes r JOIN managed_agents a
                ON a.project_id=r.project_id AND r.slot_key='agent:'||a.id
            WHERE NOT a.deleted AND s.project_id=r.project_id AND s.slot_key=r.slot_key
                AND s.evidence!=r.evidence AND json_set(s.evidence,'$.model',a.model)=r.evidence", [])?;
        tx.execute("INSERT INTO project_managed_prompt_sources(project_id,task_id,runtime_id,evidence)
            SELECT p.project_id,p.task_id,r.runtime_id,r.evidence FROM project_session_provenance p
            JOIN project_managed_runtimes r USING(project_id,slot_key) WHERE p.active AND p.session_id IS NOT NULL", [])?;
        tx.execute("UPDATE project_session_provenance SET active=0 WHERE active=1", [])?;
        let projects = tx.prepare("SELECT DISTINCT project_id FROM todo_bindings WHERE active=1")?
            .query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for id in projects {
            crate::todos::revoke_project_db(&tx, Uuid::parse_str(&id).map_err(|_|denied())?)
                .map_err(|e|conflict(e.to_string()))?;
        }
    }
    let reboot = crash && retired.and_then(|old| parse_boot(old)).is_some_and(|old| old != boot);
    let compatible: bool = tx.query_row("SELECT
        (?2 OR NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='native_source_policy'))
        AND (SELECT count(*) FROM projects)=?1 AND (SELECT count(*) FROM project_workspace_bindings)=?1
        AND NOT EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM project_workspace_operations WHERE state!='completed')
        AND (?2 OR NOT EXISTS(SELECT 1 FROM project_managed_runtimes))
        AND NOT EXISTS(SELECT 1 FROM project_session_provenance WHERE active=1)
        AND NOT EXISTS(SELECT 1 FROM pending_native_exits)
        AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE deleted=0 AND ((NOT ?2 AND paused=0) OR (NOT ?3 AND provision_pending!=0)))
        AND NOT EXISTS(SELECT 1 FROM user_presence WHERE mode!='active'
            AND NOT (?3 AND mode='afk' AND NOT EXISTS(SELECT 1 FROM presence_deferred_tasks)))
        AND NOT EXISTS(SELECT 1 FROM todo_bindings WHERE active=1)
        AND NOT EXISTS(SELECT 1 FROM todo_transitions WHERE outcome IN ('pending','uncertain'))
        AND NOT EXISTS(SELECT 1 FROM shared_questions WHERE status='pending')
        AND NOT EXISTS(SELECT 1 FROM question_bindings)
        AND NOT EXISTS(SELECT 1 FROM connection_decisions WHERE status NOT IN ('resolved','failed','cancelled'))
        AND NOT EXISTS(SELECT 1 FROM connection_task_admissions)", params![count as i64, enrolled, reboot], |r| r.get(0))?;
    if count == 0 || !compatible || cold_installation_task_blocks_reattest(&tx)? {
        return Err(denied());
    }
    let has = |table: &str| tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table], |r| r.get::<_, bool>(0));
    if !crash && has("project_playback_intent")? && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_playback_intent WHERE playing!=0)", [], |r| r.get::<_, bool>(0))? {
        return Err(denied());
    }
    // Existing paused rows must be retained, not inferred from a matching pane
    // or retired by an absence poll. Check exactly the provenance needed for
    // paused cold recovery without opening a single journal.
    let owners: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM managed_agents WHERE deleted=0)", [], |r| r.get(0))?;
    if owners && (!has("project_managed_sessions")? || tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_agents a JOIN project_workspace_bindings b USING(project_id)
            WHERE a.deleted=0 AND NOT (?3 AND a.provision_pending)
            AND NOT EXISTS(SELECT 1 FROM project_managed_sessions s
                WHERE s.project_id=a.project_id AND s.slot_key='agent:'||a.id
                AND json_extract(s.evidence,'$.identity.project')=a.project_id
                AND json_extract(s.evidence,'$.identity.slot')=s.slot_key
                AND json_extract(s.evidence,'$.identity.endpoint')=b.endpoint
                AND json_extract(s.evidence,'$.identity.workspace_durable_id')=json_extract(b.binding,'$.durable_id')
                AND json_extract(s.evidence,'$.cwd')=json_extract(b.binding,'$.cwd')
                AND json_extract(s.evidence,'$.phase') IN ('running','closing_pane')
                AND length(json_extract(s.evidence,'$.identity.boot'))=36
                AND substr(json_extract(s.evidence,'$.identity.incarnation'),1,37)=json_extract(s.evidence,'$.identity.boot')||':'
                AND (json_extract(s.evidence,'$.identity.boot')!=?1 OR s.evidence->>'$.identity.incarnation'=?2))
            AND NOT (?2 IS NOT NULL AND EXISTS(SELECT 1 FROM project_managed_runtimes r
                WHERE r.project_id=a.project_id AND r.slot_key='agent:'||a.id
                    AND r.evidence->>'$.identity.incarnation'=?2)))",
        params![boot.to_string(), retired, reboot], |r| r.get::<_, bool>(0))?) { return Err(denied()); }
    let mut prior = None;
    let mut query = tx.prepare("SELECT p.id,p.name,b.binding,b.endpoint,b.incarnation,b.workspace_id
        FROM projects p JOIN project_workspace_bindings b ON b.project_id=p.id")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let project: String = row.get(0)?;
        let name: String = row.get(1)?;
        let mut binding: WorkspaceBinding = decode(&row.get::<_, String>(2)?)?;
        let old: String = row.get(4)?;
        let old_boot = parse_boot(&old).ok_or_else(denied)?;
        if (old_boot == boot && retired.is_none())
            || retired.is_some_and(|r| r != old)
            || prior.as_ref().is_some_and(|v| v != &old) { return Err(denied()); }
        if let Some(session) = installation.filter(|_| prior.is_none()) {
            crate::native_sources::check_installation_history(&tx, session, endpoint, Some(&old))?;
        }
        let w = native.remove(&binding.durable_id.ok_or_else(denied)?).ok_or_else(denied)?;
        if (binding.status != Status::Ready && !(enrolled && binding.status == Status::Disconnected))
            || binding.endpoint.as_deref() != Some(endpoint)
            || row.get::<_, String>(3)? != endpoint || binding.server_incarnation.as_ref() != Some(&old)
            || binding.workspace_id.as_ref() != Some(&w.workspace_id) || row.get::<_, String>(5)? != w.workspace_id
            || binding.observed_name.as_ref() != Some(&w.label) || name != w.label || binding.cwd.as_ref() != Some(&w.cwd)
            || (binding.status == Status::Ready && binding.error.is_some()) || !binding.candidates.is_empty()
            || binding.operation.as_ref().is_some_and(|op| op.state != "completed") {
            return Err(denied());
        }
        let mut receipts = tx.prepare("SELECT operation_id,coalesce(json_extract(receipt,'$.workspace.durable_id'),
            json_extract(receipt,'$.durable_id')) FROM project_workspace_operations
            WHERE project_id=?1 AND kind IN ('create','provision')")?;
        let mut receipts = receipts.query([&project])?;
        match (receipts.next()?, w.creation_operation_id) {
            (Some(r), Some(op)) if r.get::<_, String>(0)? == op.to_string()
                && r.get::<_, String>(1)? == w.durable_id.to_string()
                && !tx.query_row("SELECT EXISTS(SELECT 1 FROM retired_workspace_operations WHERE operation_id=?1)",
                    [op.to_string()], |r| r.get::<_, bool>(0))? => (),
            // A discovered workspace can predate this board. For that case only,
            // require the matching native creation ID from the archived layout
            // above and verify that no Trackr operation ever claimed it.
            (None, Some(op)) if crash && binding.operation.is_none() && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_workspace_operations WHERE operation_id=?1 OR project_id=?2)
                    OR EXISTS(SELECT 1 FROM retired_workspace_operations WHERE operation_id=?1)",
                params![op.to_string(),project], |r| r.get::<_,bool>(0))? => (),
            (None, None) => (),
            _ => return Err(denied()),
        }
        if receipts.next()?.is_some() { return Err(denied()); }
        prior = Some(old);
        binding.status = Status::Ready;
        binding.error = None;
        binding.server_incarnation = Some(incarnation.into());
        binding.revision = binding.revision.checked_add(1).ok_or_else(denied)?;
        tx.execute("UPDATE project_workspace_bindings SET incarnation=?2,binding=?3 WHERE project_id=?1",
            params![project, incarnation, encode(&binding)?])?;
    }
    drop(rows);
    drop(query);
    if !native.is_empty() { return Err(denied()); }
    if let Some(session) = installation {
        let prior = prior.as_deref().ok_or_else(denied)?;
        archive_cold_runtimes(&tx, endpoint, prior, parse_boot(prior) == Some(boot), crash)?;
        crate::native_sources::check_installation_history(&tx, session, endpoint, Some(incarnation))?;
    }
    tx.commit()?;
    Ok(count)
}

fn archive_cold_runtimes(db: &Connection, endpoint: &str, prior: &str, same_boot: bool, crash: bool) -> Result<()> {
    // Keep the original evidence and process identities, not a live lease.
    if same_boot {
        crate::executor::verify_retired_leases(db, endpoint, prior, crash).map_err(conflict)?;
    }
    let prior_boot = prior.split_once(':').ok_or_else(|| conflict("Invalid prior receiver."))?.0;
    let unmatched: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_managed_runtimes r WHERE NOT
            (?4 AND r.evidence->>'$.phase' IS 'stopping' AND (r.slot_key='recovery-owner' OR
                (NOT ?3 AND EXISTS(SELECT 1 FROM project_managed_prompt_sources p
                    JOIN project_workspace_bindings b USING(project_id)
                    WHERE p.project_id=r.project_id AND p.runtime_id=r.runtime_id AND p.evidence=r.evidence
                    AND r.runtime_id=r.evidence->>'$.identity.id'
                    AND r.evidence->>'$.identity.workspace_durable_id'=b.binding->>'$.durable_id'
                    AND r.slot_key=json_array(r.evidence->>'$.model',p.task_id))))) AND NOT EXISTS(
            SELECT 1 FROM managed_agents a
            JOIN project_workspace_bindings b USING(project_id)
            LEFT JOIN project_managed_sessions s ON s.project_id=a.project_id AND s.slot_key='agent:'||a.id
            WHERE a.project_id=r.project_id AND a.deleted=0 AND r.slot_key='agent:'||a.id
                AND r.runtime_id=r.evidence->>'$.identity.id'
                AND r.evidence->>'$.identity.boot'=?1 AND r.evidence->>'$.identity.incarnation'=?2
                AND r.evidence->>'$.identity.workspace_durable_id'=b.binding->>'$.durable_id'
                AND (((r.evidence=s.evidence OR (?4 AND json_set(s.evidence,'$.model',a.model)=r.evidence)) AND r.evidence->>'$.phase'='running')
                    OR (?3 AND s.evidence IS NULL AND r.evidence->>'$.phase' IN ('creating_tab','tab_created','starting_agent'))
                    OR (?4 AND NOT ?3 AND a.paused AND a.provision_pending AND s.evidence IS NULL
                        AND r.evidence->>'$.phase'='tab_created')))
            AND NOT EXISTS(SELECT 1 FROM project_session_provenance p JOIN tasks t
                ON t.project_id=p.project_id AND t.id=p.task_id
                JOIN project_workspace_bindings pb ON pb.project_id=r.project_id
                WHERE p.active=0 AND p.project_id=r.project_id AND p.slot_key=r.slot_key
                  AND p.incarnation=?2 AND p.endpoint=?5 AND p.workspace_id=r.evidence->>'$.workspace'
                  AND (p.session_id IS NULL OR p.session_id=r.evidence->>'$.session')
                  AND t.native_source_json IS NULL AND t.status='todo' AND t.execution_state='idle'
                  AND t.task_kind='standard' AND t.agent_id IS NULL
                  AND r.evidence->>'$.phase'='running'
                  AND r.runtime_id=r.evidence->>'$.identity.id'
                  AND r.evidence->>'$.identity.incarnation'=?2
                  AND r.evidence->>'$.identity.workspace_durable_id'=pb.binding->>'$.durable_id'))",
        params![prior_boot, prior, same_boot, crash, endpoint], |row| row.get(0),
    )?;
    if unmatched {
        return Err(conflict("An old owner lease lacks exact session or abandoned-launch evidence; no bindings changed."));
    }
    db.execute_batch("CREATE TABLE IF NOT EXISTS native_installation_cold_sources (
        endpoint TEXT NOT NULL, incarnation TEXT NOT NULL, PRIMARY KEY(endpoint,incarnation));
        CREATE TABLE IF NOT EXISTS native_installation_cold_runtimes (
        project_id TEXT NOT NULL, slot_key TEXT NOT NULL, runtime_id TEXT PRIMARY KEY NOT NULL,
        evidence TEXT NOT NULL, processes TEXT NOT NULL);")?;
    db.execute("INSERT INTO native_installation_cold_sources VALUES(?1,?2)", params![endpoint, prior])?;
    db.execute("INSERT INTO native_installation_cold_runtimes
        SELECT project_id,slot_key,runtime_id,evidence,processes FROM project_managed_runtimes", [])?;
    db.execute("DELETE FROM project_managed_runtimes", [])?;
    db.execute("UPDATE managed_agents SET paused=1 WHERE deleted=0 AND paused=0", [])?;
    Ok(())
}

fn discover_snapshot(
    path: &Path,
    endpoint: &str,
    incarnation: &str,
    snapshot: &Value,
    strict: bool,
) -> Result<Vec<Project>> {
    discover_workspaces(path, endpoint, incarnation, snapshot, strict, None)
}

/// Admit only the workspace the authenticated native process requested. A launch
/// is neither a whole-source refresh nor evidence that another project vanished.
pub(crate) async fn native_launch_project(path: &Path, source: &Herdr, durable: Uuid) -> Result<Project> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let mut connection = source.binding_connection().await.map_err(|e| conflict(e.to_string()))?;
    let snapshot = connection.request("workspace.list", json!({})).await.map_err(|e| conflict(e.to_string()))?;
    let projects = discover_workspaces(path, &connection.endpoint, &connection.incarnation, &snapshot, true, Some(durable))?;
    projects.into_iter().next().ok_or_else(|| conflict("Requested durable workspace is absent or has no ready owner."))
}

fn discover_workspaces(
    path: &Path, endpoint: &str, incarnation: &str, snapshot: &Value, strict: bool, requested: Option<Uuid>,
) -> Result<Vec<Project>> {
    if snapshot.get("identity_version").and_then(Value::as_u64) != Some(1) {
        return Err(conflict(
            "This experimental build requires Herdr's durable workspace capability; the running session was not changed.",
        ));
    }
    let entries = snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .ok_or_else(|| conflict("Invalid authoritative workspace snapshot"))?;
    // Validate the entire snapshot before treating any absence as deletion.
    let mut ids = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut operations = BTreeSet::new();
    let native = entries
        .iter()
        .map(native_workspace)
        .collect::<Result<Vec<_>>>()?;
    for workspace in &native {
        if !ids.insert(&workspace.workspace_id) || !identities.insert(workspace.durable_id) {
            return Err(conflict("Workspace snapshot repeats an identity"));
        }
        if workspace
            .creation_operation_id
            .is_some_and(|id| id.is_nil() || !operations.insert(id))
        {
            return Err(conflict(
                "Workspace snapshot repeats or invalidates a creation operation",
            ));
        }
    }
    drop(ids);
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if strict && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE endpoint=?1 AND
         (incarnation IS NOT ?2 OR (workspace_id IS NOT NULL AND json_extract(binding,'$.durable_id') IS NULL)))",
        params![endpoint, incarnation], |row| row.get::<_, bool>(0),
    )? {
        return Err(conflict("Trackr couldn't verify this source against its registration. No existing workspaces were reassigned or removed."));
    }
    let mut discovered = Vec::new();
    let mut live_projects = BTreeSet::new();
    for (workspace, receipt) in native.into_iter().zip(entries) {
        if let Some(requested) = requested {
            if requested != workspace.durable_id { continue; }
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE json_extract(binding,'$.durable_id')=?1
                 AND (endpoint IS NOT ?2 OR incarnation IS NOT ?3 OR workspace_id IS NOT ?4))",
                params![requested.to_string(), endpoint, incarnation, workspace.workspace_id], |r| r.get::<_, bool>(0),
            )? {
                return Err(conflict("Requested workspace has foreign or stale ownership."));
            }
            if let Some(op) = workspace.creation_operation_id
                && !tx.query_row("SELECT EXISTS(SELECT 1 FROM project_workspace_operations o
                    JOIN project_workspace_bindings b USING(project_id) WHERE operation_id=?1 AND b.endpoint=?2
                    AND b.incarnation=?3 AND o.kind IN ('create','provision'))",
                    params![op.to_string(), endpoint, incarnation], |r| r.get::<_, bool>(0))? {
                return Err(conflict("Native workspace has an unknown creation owner."));
            }
        }
        if strict {
            let durable = workspace.durable_id.to_string();
            let changed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE endpoint=?1 AND workspace_id IS NOT NULL AND
                 ((workspace_id=?2 AND json_extract(binding,'$.durable_id') IS NOT ?3) OR
                  (json_extract(binding,'$.durable_id')=?3 AND workspace_id<>?2)))",
                params![endpoint, workspace.workspace_id, durable], |row| row.get(0),
            )?;
            if changed {
                return Err(conflict("An enrolled workspace identity changed on this source; no workspace was rebound or retired."));
            }
            if let Some(operation) = workspace.creation_operation_id {
                let foreign: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM project_workspace_operations o
                     JOIN project_workspace_bindings b ON b.project_id=o.project_id WHERE o.operation_id=?1 AND
                     (o.kind NOT IN ('create','provision') OR b.endpoint IS NOT ?2 OR b.incarnation IS NOT ?3 OR
                      (json_extract(b.binding,'$.durable_id') IS NOT NULL AND json_extract(b.binding,'$.durable_id')<>?4)))
                     OR EXISTS(SELECT 1 FROM retired_workspace_operations WHERE operation_id=?1)",
                    params![operation.to_string(), endpoint, incarnation, durable], |row| row.get(0),
                )?;
                if foreign {
                    return Err(conflict("Native creation receipt belongs to a different or retired workspace operation."));
                }
            }
        }
        if crate::workspace_receipt::owns_workspace(receipt, endpoint, incarnation) {
            continue;
        }
        let owner: Option<String> = tx.query_row(
            "SELECT project_id FROM project_workspace_bindings WHERE endpoint=?1 AND
             (json_extract(binding,'$.durable_id')=?2 OR
              (json_extract(binding,'$.durable_id') IS NULL AND incarnation=?3 AND workspace_id=?4))",
            params![endpoint, workspace.durable_id.to_string(), incarnation, workspace.workspace_id],
            |row| row.get(0),
        ).optional()?;
        let owner = match (owner, workspace.creation_operation_id) {
            (Some(owner), _) => Some(owner),
            (None, Some(operation)) => tx.query_row(
                "SELECT o.project_id FROM project_workspace_operations o
                 JOIN project_workspace_bindings b ON b.project_id=o.project_id
                 WHERE o.operation_id=?1 AND o.kind IN ('create','provision')
                 AND (b.endpoint=?2 OR (b.endpoint IS NULL AND NOT ?4))
                 AND (json_extract(b.binding,'$.durable_id') IS NULL OR json_extract(b.binding,'$.durable_id')=?3)",
                params![operation.to_string(), endpoint, workspace.durable_id.to_string(), strict], |row| row.get(0),
            ).optional()?,
            (None, None) => None,
        };
        let new = owner.is_none();
        let mut project = if let Some(owner) = owner {
            project_db(
                &tx,
                Uuid::parse_str(&owner).map_err(|e| conflict(e.to_string()))?,
            )?
        } else {
            let project = Project {
                id: Uuid::new_v4(),
                name: workspace.label.clone(),
                workspace_binding: WorkspaceBinding::default(),
                max_parallel_tasks: crate::types::default_max_parallel_tasks(),
                max_agents: crate::types::default_max_agents(),
            };
            tx.execute(
                "INSERT INTO projects(id,name,selected) VALUES(?1,?2,0)",
                params![project.id.to_string(), project.name],
            )?;
            tx.execute(
                "INSERT INTO project_workspace_bindings(project_id,binding,audit) VALUES(?1,?2,?3)",
                params![project.id.to_string(), encode(&project.workspace_binding)?,
                    encode(&json!({"source":"native_workspace_discovery","durable_id":workspace.durable_id}))?],
            )?;
            project
        };
        live_projects.insert(project.id);
        let before = project.clone();
        let binding = &mut project.workspace_binding;
        if binding.operation.as_ref().is_some_and(|operation| {
            operation.state == "pending"
                && !matches!(operation.kind.as_str(), "create" | "provision")
        }) {
            continue;
        }
        binding.endpoint = Some(endpoint.into());
        binding.server_incarnation = Some(incarnation.into());
        binding.workspace_id = Some(workspace.workspace_id);
        binding.durable_id = Some(workspace.durable_id);
        binding.cwd = Some(workspace.cwd);
        binding.observed_name = Some(workspace.label.clone());
        binding.status = Status::Ready;
        binding.error = None;
        project.name = workspace.label;
        if let Some(operation) = &mut binding.operation {
            let acknowledged_create = matches!(operation.kind.as_str(), "create" | "provision")
                && operation.state != "completed"
                && Some(operation.operation_id) == workspace.creation_operation_id;
            let acknowledged_rename =
                if operation.kind == "rename" && operation.state == "uncertain" {
                    let request: String = tx.query_row(
                        "SELECT request FROM project_workspace_operations WHERE operation_id=?1",
                        [operation.operation_id.to_string()],
                        |row| row.get(0),
                    )?;
                    decode::<UpdateProject>(&request)?.name == project.name
                } else {
                    false
                };
            if acknowledged_create || acknowledged_rename {
                operation.state = "completed".into();
                operation.error = None;
                tx.execute(
                    "UPDATE project_workspace_operations SET state='completed',receipt=COALESCE(receipt,?2),error=NULL WHERE operation_id=?1",
                    params![operation.operation_id.to_string(), encode(receipt)?],
                )?;
            } else if operation.state == "uncertain" {
                binding.status = Status::Uncertain;
                binding.error = operation.error.clone();
            }
        }
        if binding.status == Status::Ready {
            if let Err(error) = require_workspace_cwd(binding.cwd.as_deref().unwrap()) {
                binding.status = Status::Disconnected;
                binding.error = Some(error.to_string());
            }
        }
        if project.name != before.name || *binding != before.workspace_binding {
            if before.workspace_binding.workspace_id.is_some()
                && (before.workspace_binding.server_incarnation != binding.server_incarnation
                    || before.workspace_binding.cwd != binding.cwd
                    || before.workspace_binding.workspace_id != binding.workspace_id)
            {
                tx.execute("INSERT OR IGNORE INTO imported_dialog_bindings(project_id,task_id) SELECT project_id,id FROM tasks WHERE project_id=?1 AND task_kind='ask_user'", [project.id.to_string()])?;
                crate::todos::revoke_project_db(&tx, project.id)
                    .map_err(|error| conflict(error.to_string()))?;
            }
            binding.revision += 1;
            save_db(&tx, &project)?;
            tx.execute(
                "UPDATE projects SET name=?2 WHERE id=?1",
                params![project.id.to_string(), project.name],
            )?;
        }
        if requested.is_some() {
            discovered.push(require_ready_db(&tx, project.id)?);
        } else if new {
            discovered.push(project);
        }
    }
    if requested.is_some() {
        tx.commit()?;
        return Ok(discovered);
    }
    let previous = tx.prepare(
        "SELECT project_id FROM project_workspace_bindings WHERE endpoint=?1 AND workspace_id IS NOT NULL",
    )?.query_map([endpoint], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in previous {
        let id = Uuid::parse_str(&id).map_err(|e| conflict(e.to_string()))?;
        if live_projects.contains(&id) {
            continue;
        }
        let mut project = project_db(&tx, id)?;
        let mut changed = false;
        if let Some(operation) = &mut project.workspace_binding.operation {
            if operation.kind == "delete" && operation.state != "completed" {
                operation.state = "completed".into();
                operation.error = None;
                changed = true;
                tx.execute(
                    "UPDATE project_workspace_operations SET state='completed',error=NULL WHERE operation_id=?1",
                    [operation.operation_id.to_string()],
                )?;
            }
        }
        if project.workspace_binding.status != Status::Missing {
            project.workspace_binding.status = Status::Missing;
            project.workspace_binding.error =
                Some("Workspace closed in Herdr; preserving its history.".into());
            changed = true;
        }
        if changed {
            project.workspace_binding.revision += 1;
            save_db(&tx, &project)?;
        }
    }
    tx.commit()?;
    Ok(discovered)
}

/// A failed source supplies no evidence of absence. Withdraw only its cached
/// Ready assertions; retain every binding, operation, owner and playback intent.
pub(crate) fn source_unavailable(path: &Path, endpoint: &str, message: &str) -> Result<()> {
    connect(path)?.execute(
        "UPDATE project_workspace_bindings SET binding=json_set(binding,
         '$.status','disconnected','$.error',?2,'$.revision',json_extract(binding,'$.revision')+1)
         WHERE endpoint=?1 AND json_extract(binding,'$.status')='ready'",
        params![endpoint, message],
    )?;
    Ok(())
}

/// Only the creation-source watcher may provision an unbound project.
/// Pending operations never become permission to create again.
pub(crate) fn synchronization_candidates(path: &Path, endpoint: &str, accepts_unbound: bool) -> Result<Vec<(Uuid, Status)>> {
    let db = connect(path)?;
    let mut statement = db.prepare(
        "SELECT project_id,json_quote(json_extract(binding,'$.status')) FROM project_workspace_bindings
         WHERE (endpoint=?1 AND json_extract(binding,'$.status') IN ('ready','missing')) OR
         (?2 AND (endpoint=?1 OR endpoint IS NULL) AND workspace_id IS NULL AND
          json_extract(binding,'$.operation') IS NULL AND json_extract(binding,'$.status') NOT IN ('ready','missing'))",
    )?;
    statement.query_map(params![endpoint, accepts_unbound], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .map(|row| {
            let (id, status) = row?;
            Ok((Uuid::parse_str(&id).map_err(|e| conflict(e.to_string()))?, decode(&status)?))
        })
        .collect()
}

pub(crate) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_workspace_bindings (
        project_id TEXT PRIMARY KEY NOT NULL, endpoint TEXT, incarnation TEXT, workspace_id TEXT,
        binding TEXT NOT NULL, audit TEXT NOT NULL,
        FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE CASCADE);
        DROP INDEX IF EXISTS project_workspace_identity;
        CREATE UNIQUE INDEX IF NOT EXISTS project_workspace_durable_identity
        ON project_workspace_bindings(endpoint,json_extract(binding,'$.durable_id'))
        WHERE endpoint IS NOT NULL AND json_extract(binding,'$.durable_id') IS NOT NULL;
        CREATE TABLE IF NOT EXISTS project_workspace_operations (
        operation_id TEXT PRIMARY KEY NOT NULL, project_id TEXT NOT NULL, kind TEXT NOT NULL,
        request TEXT NOT NULL, state TEXT NOT NULL, receipt TEXT, error TEXT,
        FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE CASCADE);
        CREATE TABLE IF NOT EXISTS retired_workspace_operations (
        operation_id TEXT PRIMARY KEY NOT NULL, project_id TEXT NOT NULL);
        DROP TABLE IF EXISTS project_workspace_discovery_exclusions;
        CREATE TABLE IF NOT EXISTS project_managed_runtimes (
        project_id TEXT NOT NULL, slot_key TEXT NOT NULL, runtime_id TEXT UNIQUE NOT NULL,
        evidence TEXT NOT NULL, processes TEXT NOT NULL, PRIMARY KEY(project_id,slot_key));
        CREATE UNIQUE INDEX IF NOT EXISTS installation_recovery_seat ON project_managed_runtimes(slot_key)
            WHERE slot_key='recovery-owner';
        CREATE TABLE IF NOT EXISTS project_managed_sessions (
        project_id TEXT NOT NULL, slot_key TEXT NOT NULL, evidence TEXT NOT NULL,
        PRIMARY KEY(project_id,slot_key));
        CREATE TABLE IF NOT EXISTS project_managed_prompt_sources (
        project_id TEXT NOT NULL, task_id TEXT NOT NULL, runtime_id TEXT NOT NULL,
        evidence TEXT NOT NULL, PRIMARY KEY(project_id,task_id,runtime_id));
        CREATE TABLE IF NOT EXISTS project_session_provenance (
        project_id TEXT NOT NULL, binding_revision INTEGER NOT NULL, endpoint TEXT NOT NULL,
        incarnation TEXT NOT NULL, workspace_id TEXT NOT NULL, task_id TEXT NOT NULL,
        session_id TEXT, instance_id TEXT, active INTEGER NOT NULL, slot_key TEXT NOT NULL,
        PRIMARY KEY(project_id,task_id));",
    )?;
    let archives = db
        .prepare("SELECT rowid,snapshot FROM project_import_archives")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (rowid, text) in archives {
        let mut archive: Value = decode(&text)?;
        if upgrade_project_data(&mut archive["data"]) {
            db.execute(
                "UPDATE project_import_archives SET snapshot=?2 WHERE rowid=?1",
                params![rowid, encode(&archive)?],
            )?;
        }
    }
    // Audit before questions::recover removes runtime bindings. Never infer identity from names,
    // active panes, cwd, or an unverified wN. Preserve original evidence independently of authority.
    let ids = db
        .prepare("SELECT id FROM projects")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut evidence = BTreeMap::<String, (BTreeSet<String>, Vec<Value>)>::new();
    for id in &ids {
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE project_id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            continue;
        }
        let imported: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_import_archives WHERE project_id=?1)",
            [id],
            |r| r.get(0),
        )?;
        let mut candidates = BTreeSet::new();
        let mut records = Vec::new();
        for (source, sql) in [
            (
                "tasks",
                "SELECT json_object('id',id,'space_id',space_id,'space_name',space_name,'task_config',task_config_json,'execution_state',execution_state) FROM tasks WHERE project_id=?1",
            ),
            (
                "connections",
                "SELECT r.snapshot FROM connection_revisions r JOIN connections c ON c.id=r.id AND c.revision=r.revision WHERE c.project_id=?1",
            ),
            (
                "generations",
                "SELECT snapshot FROM connection_generations WHERE project_id=?1",
            ),
            (
                "sessions",
                "SELECT json_object('session_id',b.session_id,'instance_id',b.instance_id,'task_id',b.task_id,'snapshot',s.snapshot) FROM question_bindings b LEFT JOIN question_sessions s ON s.instance_id=b.instance_id WHERE b.project_id=?1",
            ),
        ] {
            let rows = db
                .prepare(sql)?
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for text in rows {
                let value: Value = decode(&text)?;
                if !imported {
                    collect_workspace_ids(source, &value, &mut candidates);
                }
                records.push(json!({"source":source,"record":value}));
            }
        }
        records.push(json!({"imported":imported,"decision":"Explicit exact workspace and configured cwd required; legacy IDs have no witnessed server incarnation."}));
        evidence.insert(id.clone(), (candidates, records));
    }
    let mut owners = BTreeMap::<String, BTreeSet<String>>::new();
    for (id, (candidates, _)) in &evidence {
        for candidate in candidates {
            owners
                .entry(candidate.clone())
                .or_default()
                .insert(id.clone());
        }
    }
    for (id, (candidates, records)) in evidence {
        let ambiguous = candidates.len() > 1 || candidates.iter().any(|c| owners[c].len() > 1);
        let binding = WorkspaceBinding { status: if ambiguous { Status::Conflict } else { Status::Unbound },
            candidates: candidates.into_iter().collect(),
            error: Some(if ambiguous { "Legacy workspace references conflict. Trackr kept the history. Link the project to the correct workspace." }
                else { "Trackr couldn't verify the workspace. Link the project to a workspace and specify an absolute working directory." }.into()),
            ..Default::default() };
        db.execute("INSERT OR IGNORE INTO imported_dialog_bindings(project_id,task_id) SELECT project_id,id FROM tasks WHERE project_id=?1 AND task_kind='ask_user'",[&id])?;
        db.execute(
            "INSERT INTO project_workspace_bindings(project_id,binding,audit) VALUES(?1,?2,?3)",
            params![id, encode(&binding)?, encode(&records)?],
        )?;
    }
    // A process exit between intent and acknowledgement is never permission to replay creation.
    db.execute("UPDATE project_workspace_operations SET state='uncertain',error='Backend stopped before external acknowledgement' WHERE state='pending'", [])?;
    for id in ids {
        let id = Uuid::parse_str(&id).map_err(|e| conflict(e.to_string()))?;
        let mut project = project_db(db, id)?;
        if project
            .workspace_binding
            .operation
            .as_ref()
            .is_some_and(|op| op.state == "pending")
        {
            project.workspace_binding.status = Status::Uncertain;
            project.workspace_binding.error = Some(
                "The operation was interrupted. Trackr is checking the workspace status and won't retry automatically."
                    .into(),
            );
            if let Some(op) = &mut project.workspace_binding.operation {
                op.state = "uncertain".into();
                op.error = project.workspace_binding.error.clone();
            }
            save_db(db, &project)?;
        } else if project.workspace_binding.status == Status::Ready {
            project.workspace_binding.status = Status::Disconnected;
            project.workspace_binding.error =
                Some("The backend restarted. Trackr is checking that it's connected to the same Herdr server.".into());
            save_db(db, &project)?;
        }
    }
    Ok(())
}

fn upgrade_project_data(data: &mut Value) -> bool {
    let Some(project) = data.get_mut("project").and_then(Value::as_object_mut) else {
        return false;
    };
    if project.contains_key("workspace_binding") {
        return false;
    }
    project.insert(
        "workspace_binding".into(),
        json!(WorkspaceBinding::default()),
    );
    true
}
pub(crate) fn upgrade_saved(value: &mut Value) {
    if value["format"] != "herdr-trackr-project" || value["version"] != 2 {
        return;
    }
    upgrade_project_data(&mut value["data"]);
    if let Some(archives) = value["archives"].as_array_mut() {
        for archive in archives {
            upgrade_project_data(&mut archive["data"]);
        }
    }
    value["version"] = json!(3);
}

fn collect_workspace_ids(source: &str, value: &Value, ids: &mut BTreeSet<String>) {
    let target = match source {
        "tasks" => value,
        "connections" | "generations" => &value["configuration"],
        _ => return,
    };
    if let Some(id) = target["space_id"].as_str().filter(|id| !id.is_empty()) {
        ids.insert(id.into());
    }
}

pub(crate) fn project_db(db: &Connection, id: Uuid) -> Result<Project> {
    let record = db.query_row("SELECT p.name,b.binding,p.max_parallel_tasks,p.max_agents FROM projects p JOIN project_workspace_bindings b ON b.project_id=p.id WHERE p.id=?1",
        [id.to_string()], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u16>(2)?,r.get::<_,u16>(3)?))).optional()?.ok_or(StoreError::ProjectNotFound)?;
    Ok(Project {
        id,
        name: record.0,
        workspace_binding: decode(&record.1)?,
        max_parallel_tasks: record.2,
        max_agents: record.3,
    })
}
pub fn project(path: &Path, id: Uuid) -> Result<Project> {
    project_db(&connect(path)?, id)
}
fn save_db(db: &Connection, project: &Project) -> Result<()> {
    let binding = &project.workspace_binding;
    db.execute("UPDATE project_workspace_bindings SET endpoint=?2,incarnation=?3,workspace_id=?4,binding=?5 WHERE project_id=?1",
        params![project.id.to_string(),binding.endpoint,binding.server_incarnation,binding.workspace_id,encode(binding)?])?;
    Ok(())
}
pub(crate) fn quarantine_import_db(
    db: &Connection,
    id: Uuid,
    source: &WorkspaceBinding,
) -> Result<WorkspaceBinding> {
    let binding = WorkspaceBinding { error: Some("Imported history doesn't grant permission to run tasks. Link a workspace first, then reconnect each imported conversation separately.".into()), ..Default::default() };
    db.execute(
        "INSERT INTO project_workspace_bindings(project_id,binding,audit) VALUES(?1,?2,?3)",
        params![
            id.to_string(),
            encode(&binding)?,
            json!({"imported":true,"source_binding":source}).to_string()
        ],
    )?;
    Ok(binding)
}
pub(crate) fn require_ready_db(db: &Connection, id: Uuid) -> Result<Project> {
    let project = project_db(db, id)?;
    let b = &project.workspace_binding;
    if b.status != Status::Ready
        || b.workspace_id.is_none()
        || b.durable_id.is_none()
        || b.endpoint.is_none()
        || b.server_incarnation.is_none()
        || b.cwd.is_none()
    {
        return Err(conflict(format!(
            "Project workspace is {:?}: {}",
            b.status,
            b.error
                .as_deref()
                .unwrap_or("workspace synchronization pending")
        )));
    }
    require_workspace_cwd(b.cwd.as_deref().unwrap())?;
    let witness = b.server_incarnation.as_deref().unwrap();
    crate::native_sources::verify_ready_endpoint(b.endpoint.as_deref().unwrap(), witness)
        .map_err(|error| conflict(format!("Enrolled native source unavailable: {error}")))?;
    let pid = witness
        .split(':')
        .nth(1)
        .and_then(|value| value.parse::<u32>().ok());
    if pid
        .and_then(crate::process::ProcessIdentity::read)
        .and_then(|identity| identity.incarnation())
        .as_deref()
        != Some(witness)
    {
        return Err(conflict(
            "Herdr restarted or disconnected. Wait for the workspace to sync before running tasks.",
        ));
    }
    Ok(project)
}
pub(crate) fn require_ready(path: &Path, id: Uuid) -> Result<Project> {
    require_ready_db(&connect(path)?, id)
}

fn check_revision(project: &Project, expected: u64) -> Result<()> {
    if project.workspace_binding.revision != expected {
        return Err(conflict(
            "Project workspace revision changed; refresh before retrying.",
        ));
    }
    Ok(())
}
fn replay(
    db: &Connection,
    operation_id: Uuid,
    request: &str,
    target: Option<Uuid>,
    selected_endpoint: Option<&str>,
) -> Result<Option<Project>> {
    let old = db
        .query_row(
            "SELECT project_id,request,kind,state,error FROM project_workspace_operations WHERE operation_id=?1",
            [operation_id.to_string()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?)),
        )
        .optional()?;
    let Some((id, saved, kind, state, error)) = old else {
        let retired: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM retired_workspace_operations WHERE operation_id=?1)",
            [operation_id.to_string()],
            |row| row.get(0),
        )?;
        if retired {
            return Err(conflict(
                "This operation belongs to a retired workspace. Its history is retained; nothing was recreated.",
            ));
        }
        return Ok(None);
    };
    let id = Uuid::parse_str(&id).map_err(|e| conflict(e.to_string()))?;
    if saved != request || target.is_some_and(|target| target != id) {
        return Err(conflict(
            "Operation UUID was already used for a different project request.",
        ));
    }
    let mut project = project_db(db, id)?;
    if selected_endpoint.is_some_and(|endpoint| project.workspace_binding.endpoint.as_deref() != Some(endpoint)) {
        return Err(conflict("Operation UUID was already used on another native source."));
    }
    project.workspace_binding.operation = Some(WorkspaceOperation {
        operation_id,
        kind,
        state,
        error,
    });
    Ok(Some(project))
}
fn intent(
    db: &Connection,
    project: &mut Project,
    operation_id: Uuid,
    kind: &str,
    request: &str,
) -> Result<()> {
    if project
        .workspace_binding
        .operation
        .as_ref()
        .is_some_and(|op| op.state == "pending" || op.state == "uncertain")
    {
        return Err(conflict(
            "Resolve the pending workspace operation before making another change.",
        ));
    }
    db.execute("INSERT INTO project_workspace_operations(operation_id,project_id,kind,request,state) VALUES(?1,?2,?3,?4,'pending')",
        params![operation_id.to_string(),project.id.to_string(),kind,request])?;
    let b = &mut project.workspace_binding;
    b.revision += 1;
    b.status = Status::Uncertain;
    b.error = Some("Waiting for the external operation to finish. Trackr won't retry automatically.".into());
    b.operation = Some(WorkspaceOperation {
        operation_id,
        kind: kind.into(),
        state: "pending".into(),
        error: None,
    });
    save_db(db, project)
}

pub async fn create(path: &Path, herdr: &Herdr, input: CreateProject) -> Result<Project> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let input = input.normalize()?;
    let request = encode(&input)?;
    let herdr = herdr.for_new_workspace().map_err(|error| conflict(error.to_string()))?;
    if let Some(project) = replay(&connect(path)?, input.operation_id, &request, None, herdr.configured_endpoint())? {
        return Ok(project);
    }
    // Confirm native identity support before recording a creation intent.
    let mut source = herdr
        .binding_connection()
        .await
        .map_err(|error| conflict(error.to_string()))?;
    let snapshot = source
        .request("workspace.list", json!({}))
        .await
        .map_err(|error| conflict(error.to_string()))?;
    discover_snapshot(path, &source.endpoint, &source.incarnation, &snapshot, herdr.requires_source_witness())?;
    let pinned = herdr.pinned(source.endpoint.clone(), source.incarnation.clone());
    let cwd = herdr
        .workdir()
        .to_str()
        .ok_or_else(|| conflict("Configured workspace directory is not valid UTF-8."))?
        .to_owned();
    validate_project_cwd(&cwd)?;
    let project = {
        let mut db = connect(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(project) = replay(&tx, input.operation_id, &request, None, Some(&source.endpoint))? {
            return Ok(project);
        }
        let name = input
            .name
            .clone()
            .unwrap_or_else(|| "Workspace (creation pending)".to_owned());
        let mut project = Project {
            id: Uuid::new_v4(),
            name,
            max_parallel_tasks: crate::types::default_max_parallel_tasks(),
            max_agents: crate::types::default_max_agents(),
            workspace_binding: WorkspaceBinding {
                cwd: Some(cwd.clone()),
                endpoint: Some(source.endpoint.clone()),
                server_incarnation: Some(source.incarnation.clone()),
                ..WorkspaceBinding::default()
            },
        };
        tx.execute(
            "INSERT INTO projects(id,name,selected) VALUES(?1,?2,0)",
            params![project.id.to_string(), project.name],
        )?;
        tx.execute(
            "INSERT INTO project_workspace_bindings(project_id,binding,audit) VALUES(?1,?2,'[]')",
            params![project.id.to_string(), encode(&project.workspace_binding)?],
        )?;
        intent(&tx, &mut project, input.operation_id, "create", &request)?;
        tx.commit()?;
        project
    };
    let result = async {
        let mut connection = pinned.binding_connection().await?;
        let response = connection
            .request(
                "workspace.create",
                json!({
                    "cwd":cwd,"label":input.name,"focus":false,
                    "operation_id":input.operation_id,
                    "env":{"DISABLE_AUTO_UPDATE":"true"}
                }),
            )
            .await?;
        Ok::<_, HerdrError>((connection.endpoint, connection.incarnation, response))
    }
    .await;
    complete(path, project, input.operation_id, result, Some(cwd))
}

pub(crate) fn is_empty_seed(path: &Path, id: Uuid) -> Result<bool> {
    if id != crate::types::DEFAULT_PROJECT_ID {
        return Ok(false);
    }
    is_empty_seed_db(&connect(path)?, id)
}

pub(crate) fn is_empty_seed_db(db: &Connection, id: Uuid) -> Result<bool> {
    if id != crate::types::DEFAULT_PROJECT_ID {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects p JOIN project_workspace_bindings b ON b.project_id=p.id
         WHERE p.id=?1 AND p.name='Project 1' AND b.endpoint IS NULL AND b.workspace_id IS NULL
         AND p.goals=''
         AND json_extract(b.binding,'$.operation') IS NULL
         AND NOT EXISTS(SELECT 1 FROM tasks WHERE project_id=p.id)
         AND NOT EXISTS(SELECT 1 FROM connections WHERE project_id=p.id)
         AND NOT EXISTS(SELECT 1 FROM project_import_archives WHERE project_id=p.id)
         AND NOT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=p.id)
         AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=p.id))",
        [id.to_string()], |row| row.get(0),
    )?)
}

/// Give imported/legacy work a fresh counterpart, never an archived participant.
pub(crate) async fn provision(path: &Path, herdr: &Herdr, id: Uuid) -> Result<Project> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let before = project(path, id)?;
    if before.workspace_binding.workspace_id.is_some()
        || before.workspace_binding.operation.is_some()
    {
        return Ok(before);
    }
    if !herdr.accepts_new_workspaces() {
        return Err(conflict("This source isn't configured to create workspaces."));
    }
    herdr.require_visible_creation().await.map_err(|error| conflict(error.to_string()))?;
    let mut source = herdr
        .binding_connection()
        .await
        .map_err(|error| conflict(error.to_string()))?;
    if before.workspace_binding.endpoint.as_deref().is_some_and(|endpoint| endpoint != source.endpoint) {
        return Err(conflict("Workspace provisioning source does not match the existing binding."));
    }
    let snapshot = source
        .request("workspace.list", json!({}))
        .await
        .map_err(|error| conflict(error.to_string()))?;
    discover_snapshot(path, &source.endpoint, &source.incarnation, &snapshot, herdr.requires_source_witness())?;
    let cwd = herdr
        .workdir()
        .to_str()
        .ok_or_else(|| conflict("Configured workspace directory is not valid UTF-8."))?
        .to_owned();
    validate_project_cwd(&cwd)?;
    let operation = Uuid::new_v4();
    let project = {
        let mut db = connect(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut project = project_db(&tx, id)?;
        project.workspace_binding.endpoint = Some(source.endpoint.clone());
        project.workspace_binding.server_incarnation = Some(source.incarnation.clone());
        project.workspace_binding.cwd = Some(cwd.clone());
        let request =
            encode(&json!({"kind":"provision","project_id":id,"name":project.name,"cwd":cwd}))?;
        intent(&tx, &mut project, operation, "provision", &request)?;
        tx.commit()?;
        project
    };
    let result = async {
        let mut connection = herdr
            .pinned(source.endpoint, source.incarnation)
            .binding_connection()
            .await?;
        let response = connection
            .request(
                "workspace.create",
                json!({
                    "cwd":cwd,"label":project.name,"focus":false,"operation_id":operation,
                    "env":{"DISABLE_AUTO_UPDATE":"true"}
                }),
            )
            .await?;
        Ok::<_, HerdrError>((connection.endpoint, connection.incarnation, response))
    }
    .await;
    complete(path, project, operation, result, Some(cwd))
}

/// In a profiled installation the DB names an enrollment, not a socket to connect to.
/// Unprofiled single-source installs retain their historical discovery rules.
pub(crate) fn source_for_binding(herdr: &Herdr, binding: &WorkspaceBinding) -> Result<Herdr> {
    if herdr.requires_source_witness() {
        let endpoint = binding.endpoint.as_deref().ok_or_else(|| conflict("No native source is enrolled for this workspace."))?;
        return herdr.for_endpoint(endpoint).map_err(|error| conflict(error.to_string()));
    }
    Ok(herdr.clone())
}

/// Creating a new owner must not move it outside the requested project or
/// add an uninstrumented conversation to a grandfathered workspace.
pub(crate) async fn require_agent_creation_source(herdr: &Herdr, binding: &WorkspaceBinding) -> Result<()> {
    let source = source_for_binding(herdr, binding)?;
    if !source.accepts_new_workspaces() {
        return Err(conflict("New agents require an Editable workspace. Open New Workspace, then create the agent there. This legacy workspace and its conversations were not changed."));
    }
    source.require_visible_creation().await.map_err(|error| conflict(error.to_string()))
}

pub(crate) async fn close(path: &Path, herdr: &Herdr, id: Uuid) -> Result<()> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let before = project(path, id)?;
    let herdr = source_for_binding(herdr, &before.workspace_binding)?;
    if before.workspace_binding.status == Status::Missing && !herdr.requires_source_witness() {
        return Ok(());
    }
    let mut source = herdr
        .binding_connection()
        .await
        .map_err(|error| conflict(error.to_string()))?;
    if before.workspace_binding.endpoint.as_deref() != Some(source.endpoint.as_str()) {
        return Err(conflict(
            "Workspace belongs to a different Herdr session; nothing was closed.",
        ));
    }
    let snapshot = source
        .request("workspace.list", json!({}))
        .await
        .map_err(|error| conflict(error.to_string()))?;
    discover_snapshot(path, &source.endpoint, &source.incarnation, &snapshot, herdr.requires_source_witness())?;
    let mut project = project(path, id)?;
    if project.workspace_binding.status == Status::Missing {
        return Ok(());
    }
    let workspace = project
        .workspace_binding
        .workspace_id
        .clone()
        .ok_or_else(|| conflict("Workspace creation has not completed."))?;
    let operation = Uuid::new_v4();
    {
        let mut db = connect(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::todos::require_no_pending_db(&tx, id)
            .map_err(|error| conflict(error.to_string()))?;
        let retained: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1 AND active=1)
             OR EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1)",
            [id.to_string()], |row| row.get(0),
        )?;
        if retained {
            return Err(conflict(
                "Wait for Trackr to finish cleaning up active runs before closing this workspace.",
            ));
        }
        let request = encode(
            &json!({"workspace_id":workspace,"durable_id":project.workspace_binding.durable_id}),
        )?;
        intent(&tx, &mut project, operation, "delete", &request)?;
        tx.commit()?;
    }
    let result = async {
        let mut connection = herdr
            .pinned(source.endpoint, source.incarnation)
            .binding_connection()
            .await?;
        let response = connection
            .request("workspace.close", json!({"workspace_id":workspace}))
            .await?;
        if response["type"] != "ok" {
            return Err(HerdrError::InvalidResponse);
        }
        Ok::<_, HerdrError>(response)
    }
    .await;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let binding = &mut project.workspace_binding;
    let (state, receipt, error) = match result {
        Ok(receipt) => {
            binding.status = Status::Missing;
            ("completed", Some(encode(&receipt)?), None)
        }
        Err(error) => {
            binding.status = Status::Uncertain;
            ("uncertain", None, Some(error.to_string()))
        }
    };
    binding.revision += 1;
    binding.error = error.clone();
    binding.operation = Some(WorkspaceOperation {
        operation_id: operation,
        kind: "delete".into(),
        state: state.into(),
        error: error.clone(),
    });
    tx.execute(
        "UPDATE project_workspace_operations SET state=?2,receipt=?3,error=?4 WHERE operation_id=?1",
        params![operation.to_string(), state, receipt, error],
    )?;
    save_db(&tx, &project)?;
    tx.commit()?;
    if let Some(error) = error {
        return Err(conflict(error));
    }
    Ok(())
}

pub async fn rename(path: &Path, herdr: &Herdr, id: Uuid, input: UpdateProject) -> Result<Project> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let input = input.normalize()?;
    let request = encode(&input)?;
    let (project, pinned, workspace) = {
        let mut db = connect(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut project = project_db(&tx, id)?;
        let herdr = source_for_binding(herdr, &project.workspace_binding)?;
        if let Some(project) = replay(&tx, input.operation_id, &request, Some(id), herdr.configured_endpoint())? {
            return Ok(project);
        }
        let binding = &project.workspace_binding;
        if !matches!(binding.status, Status::Ready | Status::Conflict)
            || binding.endpoint.is_none()
            || binding.server_incarnation.is_none()
            || binding.workspace_id.is_none()
            || binding.durable_id.is_none()
        {
            return Err(conflict(
                "Workspace is not connected; refresh after Herdr reconnects.",
            ));
        }
        check_revision(&project, input.expected_binding_revision)?;
        let b = &project.workspace_binding;
        let pinned = herdr.pinned(
            b.endpoint.clone().unwrap(),
            b.server_incarnation.clone().unwrap(),
        );
        let workspace = b.workspace_id.clone().unwrap();
        intent(&tx, &mut project, input.operation_id, "rename", &request)?;
        tx.commit()?;
        (project, pinned, workspace)
    };
    let result = async {
        let mut connection = pinned.binding_connection().await?;
        let snapshot = connection.request("workspace.list", json!({})).await?;
        if pinned.requires_source_witness() {
            discover_snapshot(path, &connection.endpoint, &connection.incarnation, &snapshot, true)
                .map_err(|error| HerdrError::BindingConflict(error.to_string()))?;
        }
        let workspaces = snapshot
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or(HerdrError::InvalidResponse)?;
        let current = workspaces
            .iter()
            .find(|entry| entry["workspace_id"].as_str() == Some(workspace.as_str()))
            .ok_or_else(|| {
                HerdrError::BindingConflict(
                    "Bound workspace is missing; rename was not sent.".into(),
                )
            })?;
        let native = native_workspace(current)
            .map_err(|error| HerdrError::BindingConflict(error.to_string()))?;
        require_workspace_cwd(&native.cwd)
            .map_err(|error| HerdrError::BindingConflict(error.to_string()))?;
        if Some(native.durable_id) != project.workspace_binding.durable_id {
            return Err(HerdrError::BindingConflict(
                "Workspace identity changed; rename was not sent.".into(),
            ));
        }
        if current["label"].as_str() != project.workspace_binding.observed_name.as_deref() {
            return Err(HerdrError::BindingConflict(
                "The workspace name changed outside Trackr. Sync and refresh before renaming it.".into(),
            ));
        }
        let mut connection = pinned.binding_connection().await?;
        let response = connection
            .request(
                "workspace.rename",
                json!({"workspace_id":workspace,"label":input.name}),
            )
            .await?;
        Ok::<_, HerdrError>((connection.endpoint, connection.incarnation, response))
    }
    .await;
    complete(path, project, input.operation_id, result, None)
}

fn complete(
    path: &Path,
    mut project: Project,
    operation_id: Uuid,
    result: std::result::Result<(String, String, Value), HerdrError>,
    cwd: Option<String>,
) -> Result<Project> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = project_db(&tx, project.id)?;
    if current
        .workspace_binding
        .operation
        .as_ref()
        .map(|op| op.operation_id)
        != Some(operation_id)
    {
        return Err(conflict(
            "A newer operation replaced this workspace request. Trackr kept the previous result but couldn't verify it.",
        ));
    }
    let expected = project.workspace_binding.workspace_id.clone();
    let mut receipt = None;
    let mut acknowledged = false;
    match result {
        Ok((endpoint, incarnation, response)) => {
            receipt = Some(encode(&response)?);
            let native = native_workspace(response.get("workspace").unwrap_or(&response));
            if let Some(native) = native.ok().filter(|native| {
                expected
                    .as_deref()
                    .is_none_or(|expected| expected == native.workspace_id)
                    && project
                        .workspace_binding
                        .durable_id
                        .is_none_or(|id| id == native.durable_id)
                    && project
                        .workspace_binding
                        .operation
                        .as_ref()
                        .is_none_or(|operation| {
                            !matches!(operation.kind.as_str(), "create" | "provision")
                                || native.creation_operation_id == Some(operation_id)
                        })
            }) {
                let mut binding = project.workspace_binding.clone();
                binding.endpoint = Some(endpoint);
                binding.server_incarnation = Some(incarnation);
                binding.workspace_id = Some(native.workspace_id);
                binding.durable_id = Some(native.durable_id);
                binding.observed_name = Some(native.label.clone());
                binding.cwd = Some(cwd.unwrap_or(native.cwd));
                binding.error = require_workspace_cwd(binding.cwd.as_deref().unwrap())
                    .err()
                    .map(|error| error.to_string());
                binding.status = if binding.error.is_some() {
                    Status::Disconnected
                } else {
                    Status::Ready
                };
                acknowledged = true;
                project.workspace_binding = binding;
                project.name = native.label;
                if let Err(error) = save_db(&tx, &project) {
                    acknowledged = false;
                    project = current.clone();
                    project.workspace_binding.status = Status::Conflict;
                    project.workspace_binding.error = Some(error.to_string());
                }
            } else {
                project.workspace_binding.status = Status::Uncertain;
                project.workspace_binding.error = Some("Herdr didn't confirm the workspace identity. Trackr kept the receipt and won't try to create the workspace again.".into());
            }
        }
        Err(error) => {
            project.workspace_binding.status = match error {
                HerdrError::Rejected => Status::Disconnected,
                HerdrError::IncarnationChanged => Status::ReconnectRequired,
                HerdrError::BindingConflict(_) => Status::Conflict,
                _ => Status::Uncertain,
            };
            project.workspace_binding.error = Some(error.to_string());
        }
    }
    let old = &current.workspace_binding;
    let new = &project.workspace_binding;
    if (
        &old.endpoint,
        &old.server_incarnation,
        &old.workspace_id,
        &old.cwd,
    ) != (
        &new.endpoint,
        &new.server_incarnation,
        &new.workspace_id,
        &new.cwd,
    ) {
        tx.execute("INSERT OR IGNORE INTO imported_dialog_bindings(project_id,task_id) SELECT project_id,id FROM tasks WHERE project_id=?1 AND task_kind='ask_user'",[project.id.to_string()])?;
        crate::todos::revoke_project_db(&tx, project.id)
            .map_err(|error| conflict(error.to_string()))?;
    }
    let b = &mut project.workspace_binding;
    b.revision += 1;
    let state = if acknowledged {
        "completed"
    } else if b.status == Status::Uncertain {
        "uncertain"
    } else {
        "failed"
    };
    let operation_error = if acknowledged { None } else { b.error.clone() };
    if let Some(op) = &mut b.operation {
        op.state = state.into();
        op.error = operation_error.clone();
    }
    tx.execute("UPDATE project_workspace_operations SET state=?2,receipt=?3,error=?4 WHERE operation_id=?1",params![operation_id.to_string(),state,receipt,operation_error])?;
    save_db(&tx, &project)?;
    tx.execute(
        "UPDATE projects SET name=?2 WHERE id=?1",
        params![project.id.to_string(), project.name],
    )?;
    tx.commit()?;
    Ok(project)
}

pub async fn reconcile(path: &Path, herdr: &Herdr, id: Uuid) -> Result<Project> {
    let _sync = WORKSPACE_SYNC.lock().await;
    let before = project(path, id)?;
    let result = async {
        let herdr = source_for_binding(herdr, &before.workspace_binding)
            .map_err(|error| HerdrError::BindingConflict(error.to_string()))?;
        let mut source = herdr.binding_connection().await?;
        if before
            .workspace_binding
            .endpoint
            .as_deref()
            .is_some_and(|endpoint| endpoint != source.endpoint)
        {
            return Err(HerdrError::BindingConflict(
                "This workspace belongs to a different Herdr session.".into(),
            ));
        }
        let snapshot = source.request("workspace.list", json!({})).await?;
        Ok::<_, HerdrError>((source.endpoint, source.incarnation, snapshot))
    }
    .await;
    match result {
        Ok((endpoint, incarnation, snapshot)) => {
            match discover_snapshot(path, &endpoint, &incarnation, &snapshot, herdr.requires_source_witness()) {
                Ok(_) => project(path, id),
                Err(error) => set_disconnected(path, before, &error.to_string()),
            }
        }
        Err(error) => set_disconnected(path, before, &error.to_string()),
    }
}
fn set_disconnected(path: &Path, before: Project, error: &str) -> Result<Project> {
    if before.workspace_binding.status == Status::Missing {
        // A failed refresh cannot resurrect an authoritatively absent project.
        return Ok(before);
    }
    let mut updated = before.clone();
    updated.workspace_binding.status = Status::Disconnected;
    updated.workspace_binding.error = Some(error.into());
    persist_reconciliation(path, before, updated)
}
fn persist_reconciliation(path: &Path, before: Project, mut updated: Project) -> Result<Project> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = project_db(&tx, before.id)?;
    if current.workspace_binding.revision != before.workspace_binding.revision {
        return Ok(current);
    }
    if updated == before {
        return Ok(current);
    }
    let old = &before.workspace_binding;
    let new = &updated.workspace_binding;
    if (
        &old.endpoint,
        &old.server_incarnation,
        &old.workspace_id,
        &old.cwd,
    ) != (
        &new.endpoint,
        &new.server_incarnation,
        &new.workspace_id,
        &new.cwd,
    ) {
        crate::todos::revoke_project_db(&tx, updated.id)
            .map_err(|error| conflict(error.to_string()))?;
    }
    updated.workspace_binding.revision += 1;
    save_db(&tx, &updated)?;
    tx.execute(
        "UPDATE projects SET name=?2 WHERE id=?1",
        params![updated.id.to_string(), updated.name],
    )?;
    if let Some(op) = &updated.workspace_binding.operation {
        tx.execute(
            "UPDATE project_workspace_operations SET state=?2,error=?3 WHERE operation_id=?1",
            params![op.operation_id.to_string(), op.state, op.error],
        )?;
    }
    tx.commit()?;
    Ok(updated)
}

pub(crate) async fn authorize(path: &Path, herdr: &Herdr, id: Uuid) -> Result<Project> {
    reconcile(path, herdr, id).await?;
    require_ready(path, id)
}
pub(crate) fn record_session(
    path: &Path,
    project: &Project,
    task: &crate::types::Task,
) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    record_session_db(&tx, project, task)?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn record_session_db(
    db: &Connection,
    project: &Project,
    task: &crate::types::Task,
) -> Result<()> {
    let b = &project.workspace_binding;
    let slot = if task.task_kind == crate::types::TaskKind::AskUser {
        format!("dialog:{}", task.id)
    } else {
        task.agent_slot()
    };
    let current = require_ready_db(db, project.id)?;
    check_revision(&current, b.revision)?;
    db.execute("INSERT INTO project_session_provenance(project_id,binding_revision,endpoint,incarnation,workspace_id,task_id,active,slot_key) VALUES(?1,?2,?3,?4,?5,?6,1,?7) ON CONFLICT(project_id,task_id) DO UPDATE SET active=1,binding_revision=excluded.binding_revision,endpoint=excluded.endpoint,incarnation=excluded.incarnation,workspace_id=excluded.workspace_id,slot_key=excluded.slot_key",
        params![project.id.to_string(),b.revision,b.endpoint,b.server_incarnation,b.workspace_id,task.id.to_string(),slot])?;
    Ok(())
}
pub(crate) fn release_task(path: &Path, task: Uuid) -> Result<()> {
    connect(path)?.execute(
        "UPDATE project_session_provenance SET active=0 WHERE task_id=?1",
        [task.to_string()],
    )?;
    Ok(())
}
pub(crate) fn release_dialog(path: &Path, task: Uuid) -> Result<()> {
    connect(path)?.execute("UPDATE project_session_provenance SET active=0 WHERE task_id=?1 AND slot_key LIKE 'dialog:%'",[task.to_string()])?;
    Ok(())
}

pub(crate) fn session_source(
    path: &Path,
    project_id: Uuid,
    task_id: Option<Uuid>,
    workspace: Option<&str>,
) -> Result<Option<(String, String, String)>> {
    let db = connect(path)?;
    let records=db.prepare("SELECT DISTINCT endpoint,incarnation,workspace_id FROM project_session_provenance WHERE project_id=?1 AND active=1 AND (?2 IS NULL OR task_id=?2) AND (?3 IS NULL OR workspace_id=?3)")?
        .query_map(params![project_id.to_string(),task_id.map(|id|id.to_string()),workspace],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?
        .collect::<std::result::Result<Vec<_>,_>>()?;
    if records.len() > 1 {
        return Err(conflict(
            "Retained session provenance is ambiguous; refusing cleanup retargeting.",
        ));
    }
    Ok(records.into_iter().next())
}

#[cfg(test)]
pub(crate) fn test_authorize(path: &Path, id: Uuid) -> Result<Project> {
    let db = connect(path)?;
    let mut project = project_db(&db, id)?;
    project.workspace_binding = WorkspaceBinding {
        status: Status::Ready,
        revision: 1,
        endpoint: Some(format!("test-fixture://{}", path.display())),
        server_incarnation: crate::process::ProcessIdentity::read(std::process::id())
            .and_then(|identity| identity.incarnation()),
        workspace_id: Some(format!("test-{id}")),
        durable_id: Some(id),
        cwd: Some(path.parent().unwrap().to_string_lossy().into_owned()),
        observed_name: Some(project.name.clone()),
        ..Default::default()
    };
    save_db(&db, &project)?;
    Ok(project)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
        sync::Mutex,
        task::JoinSet,
    };

    struct WorkspaceState {
        workspaces: BTreeMap<String, Value>,
        snapshot_override: Option<Value>,
        refuse_list_after: Option<usize>,
        creation_error: Option<Value>,
        close_error: Option<Value>,
        close_attempts: usize,
        agents: BTreeMap<String, Value>,
        focused_pane: Option<String>,
        native_mutations: usize,
        lose_native_reply: bool,
        rename_on_get: Option<String>,
        replace_on_compare: bool,
        legacy_focus_only: bool,
        blank_panes: BTreeMap<String, Value>,
        native_tab_creations: usize,
        lose_tab_reply: bool,
        reject_tab_create: bool,
    }

    impl WorkspaceState {
        fn snapshot(&self) -> Value {
            self.snapshot_override.clone().unwrap_or_else(|| {
                json!({
                    "identity_version":1,
                    "workspaces":self.workspaces.values().collect::<Vec<_>>()
                })
            })
        }

        fn native_snapshot(&self) -> Value {
            let agents = self.agents.values().collect::<Vec<_>>();
            let panes = self
                .agents
                .values()
                .chain(self.blank_panes.values())
                .collect::<Vec<_>>();
            let tabs = panes
                .iter()
                .map(|pane| {
                    (
                        pane["tab_id"].as_str().unwrap(),
                        json!({
                            "tab_id":pane["tab_id"], "workspace_id":pane["workspace_id"],
                            "label":pane.get("label").unwrap_or(&pane["tab_id"]),
                        }),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let focus = self.focused_pane.as_ref().and_then(|id| self.agents.get(id));
            json!({"snapshot":{
                "focused_workspace_id":focus.map(|a| &a["workspace_id"]),
                "focused_tab_id":focus.map(|a| &a["tab_id"]),
                "focused_pane_id":focus.map(|a| &a["pane_id"]),
                "workspaces":self.workspaces.values().collect::<Vec<_>>(),
                "tabs":tabs.values().collect::<Vec<_>>(),"panes":panes,"agents":agents,
            }})
        }
        fn response(
            &mut self,
            request: &Value,
            creations: &AtomicUsize,
            renames: &AtomicUsize,
            lose_create: bool,
        ) -> Option<Value> {
            let params = &request["params"];
            let method = request["method"].as_str().unwrap_or_default();
            let missing = || json!({"code":"not_found","message":"Workspace not found"});
            let invalid = || json!({"code":"invalid_params","message":"Invalid workspace request"});
            let result = (|| -> std::result::Result<Value, Value> {
                match method {
                    "workspace.list" => {
                        if let Some(remaining) = self.refuse_list_after.take() {
                            if remaining == 0 {
                                return Err(json!({"code":"unavailable","message":"Disposable inventory fault"}));
                            }
                            self.refuse_list_after = Some(remaining - 1);
                        }
                        Ok(self.snapshot())
                    }
                    "session.snapshot" => Ok(self.native_snapshot()),
                    "agent.get" => {
                        let pane = params["target"].as_str().ok_or_else(invalid)?;
                        let agent = self.agents.get_mut(pane).ok_or_else(missing)?;
                        if let Some(name) = self.rename_on_get.take() {
                            agent["name"] = json!(name);
                        }
                        Ok(json!({"agent":agent}))
                    }
                    "agent.focus" if self.legacy_focus_only => {
                        let pane = params["target"].as_str().ok_or_else(invalid)?;
                        self.agents.get(pane).ok_or_else(missing)?;
                        self.focused_pane = Some(pane.to_owned());
                        self.native_mutations += 1;
                        Ok(json!({"type":"ok"}))
                    }
                    "agent.compare_and_mutate" if !self.legacy_focus_only => {
                        let pane = params["pane_id"].as_str().ok_or_else(invalid)?;
                        let agent = self.agents.get_mut(pane).ok_or_else(missing)?;
                        if std::mem::take(&mut self.replace_on_compare) {
                            agent["occupancy_id"] = json!(Uuid::new_v4());
                        }
                        if params["expected_occupancy_id"].as_str().is_none()
                            || params["expected_occupancy_id"] != agent["occupancy_id"]
                            || params["expected_name"] != agent["name"]
                        {
                            return Err(json!({"code":"occupancy_conflict","message":"occupant changed"}));
                        }
                        match params["action"].as_str() {
                            Some("focus") => self.focused_pane = Some(pane.to_owned()),
                            Some("rename") => agent["name"] = params["name"].clone(),
                            Some("close") => { self.agents.remove(pane); }
                            _ => return Err(invalid()),
                        }
                        self.native_mutations += 1;
                        Ok(json!({"type":"ok"}))
                    }
                    "tab.create" => {
                        if self.reject_tab_create {
                            return Err(invalid());
                        }
                        let workspace = params["workspace_id"].as_str().ok_or_else(invalid)?;
                        if !self.workspaces.contains_key(workspace)
                            || params["focus"] != false
                            || params["label"] != "Terminal"
                            || params["env"]["DISABLE_AUTO_UPDATE"] != "true"
                        {
                            return Err(invalid());
                        }
                        self.native_tab_creations += 1;
                        let pane = format!("{workspace}:empty{}", self.native_tab_creations);
                        let record = json!({
                            "pane_id":pane,"workspace_id":workspace,
                            "tab_id":format!("{workspace}:terminal{}", self.native_tab_creations),
                            "terminal_id":format!("empty-terminal-{}",self.native_tab_creations),
                            "label":params["label"],"cwd":params["cwd"],
                        });
                        self.blank_panes.insert(pane, record.clone());
                        Ok(json!({"root_pane":record,"type":"tab_created"}))
                    }
                    "workspace.create" => {
                        let cwd = params["cwd"].as_str().ok_or_else(invalid)?;
                        validate_project_cwd(cwd).map_err(|_| invalid())?;
                        let label = params["label"].as_str();
                        if label.is_some_and(|label| label.trim().is_empty())
                            || params["focus"] != false
                        {
                            return Err(invalid());
                        }
                        let operation = params
                            .get("operation_id")
                            .map(|value| serde_json::from_value::<Uuid>(value.clone()))
                            .transpose()
                            .map_err(|_| invalid())?;
                        let number = creations.fetch_add(1, Ordering::SeqCst) + 2;
                        let label = label
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Workspace {number}"));
                        let id = format!("w{number}");
                        let workspace = json!({
                            "workspace_id":id,
                            "durable_id":Uuid::new_v4(),
                            "identity_persisted":true,
                            "label":label,
                            "cwd":cwd,
                            "creation_operation_id":operation
                        });
                        self.workspaces.insert(id, workspace.clone());
                        Ok(json!({
                            "type":"workspace_created","workspace":workspace,
                            "root_pane":{"pane_id":format!("p{number}")},
                            "tab":{"tab_id":format!("t{number}")}
                        }))
                    }
                    "workspace.get" => {
                        let id = params["workspace_id"].as_str().ok_or_else(invalid)?;
                        let workspace = self.workspaces.get(id).ok_or_else(missing)?;
                        Ok(json!({"type":"workspace_info","workspace":workspace}))
                    }
                    "workspace.rename" => {
                        let id = params["workspace_id"].as_str().ok_or_else(invalid)?;
                        let label = params["label"].as_str().ok_or_else(invalid)?;
                        let workspace = self.workspaces.get_mut(id).ok_or_else(missing)?;
                        renames.fetch_add(1, Ordering::SeqCst);
                        workspace["label"] = json!(label);
                        Ok(json!({"type":"workspace_info","workspace":workspace}))
                    }
                    "workspace.close" => {
                        self.close_attempts += 1;
                        if let Some(error) = self.close_error.take() {
                            return Err(error);
                        }
                        let id = params["workspace_id"].as_str().ok_or_else(invalid)?;
                        self.workspaces.remove(id).ok_or_else(missing)?;
                        Ok(json!({"type":"ok"}))
                    }
                    _ => Err(json!({
                        "code":"method_not_found",
                        "message":format!("Unsupported fixture method: {method}")
                    })),
                }
            })();
            if method == "tab.create" && result.is_ok() && self.lose_tab_reply {
                self.lose_tab_reply = false;
                return None;
            }
            if self.lose_native_reply
                && method == "agent.compare_and_mutate"
                && result.is_ok()
            {
                self.lose_native_reply = false;
                return None;
            }
            if lose_create && method == "workspace.create" && result.is_ok() {
                return None;
            }
            let result = if method == "workspace.create" && result.is_ok() {
                self.creation_error.take().map_or(result, Err)
            } else {
                result
            };
            Some(match result {
                Ok(result) => json!({"id":request["id"],"result":result}),
                Err(error) => json!({"id":request["id"],"error":error}),
            })
        }
    }

    #[tokio::test]
    async fn native_launch_workspace_enrolls_only_exact_new_workspace_without_selecting_it() {
        let server = Server::start(false);
        let database = server.database();
        let selected = || connect(&database).unwrap().query_row(
            "SELECT id FROM projects WHERE selected=1", [], |r| r.get::<_, String>(0)).optional().unwrap();
        let original_selection = selected();
        let mut snapshot = server.snapshot().await;
        let initial: Uuid = serde_json::from_value(snapshot["workspaces"][0]["durable_id"].clone()).unwrap();
        let later = Uuid::new_v4();
        let mut second = snapshot["workspaces"][0].clone();
        second["workspace_id"] = "w2".into(); second["durable_id"] = json!(later);
        snapshot["workspaces"].as_array_mut().unwrap().push(second);
        server.override_snapshot(Some(snapshot.clone())).await;
        let first = native_launch_project(&database, &server.herdr, initial).await.unwrap();
        assert_eq!(native_launch_project(&database, &server.herdr, initial).await.unwrap().id, first.id);
        assert_eq!(connect(&database).unwrap().query_row("SELECT count(*) FROM project_workspace_bindings WHERE endpoint=?1",
            [&server.endpoint], |r| r.get::<_, usize>(0)).unwrap(), 1);
        let new = native_launch_project(&database, &server.herdr, later).await.unwrap();
        assert_ne!(new.id, first.id);
        assert_eq!(new.workspace_binding.workspace_id.as_deref(), Some("w2"));
        assert_eq!(selected(), original_selection);
        assert_eq!(server.creations.load(Ordering::SeqCst), 0);
        assert!(native_launch_project(&database, &server.herdr, Uuid::new_v4()).await.is_err());

        snapshot["workspaces"][1]["workspace_id"] = "reused".into();
        server.override_snapshot(Some(snapshot)).await;
        assert!(native_launch_project(&database, &server.herdr, later).await.is_err());
        assert_eq!(project(&database, new.id).unwrap().workspace_binding, new.workspace_binding);
    }

    #[tokio::test]
    async fn native_launch_rejects_unknown_creation_receipt_and_foreign_workspace() {
        let one = Server::start(false);
        let foreign = Server::start(false);
        let database = one.database();
        let mut snapshot = one.snapshot().await;
        let durable = serde_json::from_value(snapshot["workspaces"][0]["durable_id"].clone()).unwrap();
        let first = native_launch_project(&database, &one.herdr, durable).await.unwrap();
        foreign.override_snapshot(Some(snapshot.clone())).await;
        assert!(native_launch_project(&database, &foreign.herdr, durable).await.is_err());
        snapshot["workspaces"][0]["creation_operation_id"] = json!(Uuid::new_v4());
        one.override_snapshot(Some(snapshot)).await;
        assert!(native_launch_project(&database, &one.herdr, durable).await.is_err());
        assert_eq!(project(&database, first.id).unwrap().workspace_binding, first.workspace_binding);
    }

    pub(crate) struct Server {
        directory: tempfile::TempDir,
        pub(crate) herdr: Herdr,
        endpoint: String,
        incarnation: String,
        creations: Arc<AtomicUsize>,
        renames: Arc<AtomicUsize>,
        state: Arc<Mutex<WorkspaceState>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            // Dropping the listener task's JoinSet also aborts every open connection.
            self.task.abort();
        }
    }

    impl Server {
        pub(crate) fn start(lose_create: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("herdr.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let incarnation = crate::process::ProcessIdentity::read(std::process::id())
                .unwrap()
                .incarnation()
                .unwrap();
            let endpoint = std::fs::canonicalize(&socket)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let herdr = Herdr::new(directory.path().to_path_buf())
                .pinned(endpoint.clone(), incarnation.clone());
            let state = Arc::new(Mutex::new(WorkspaceState {
                workspaces: BTreeMap::from([(
                    "w1".into(),
                    json!({
                        "workspace_id":"w1",
                        "durable_id":Uuid::new_v4(),
                        "identity_persisted":true,
                        "label":"Existing",
                        "cwd":directory.path(),
                        "creation_operation_id":null
                    }),
                )]),
                snapshot_override: None,
                refuse_list_after: None,
                creation_error: None,
                close_error: None,
                close_attempts: 0,
                agents: BTreeMap::new(),
                native_mutations: 0,
                focused_pane: None,
                lose_native_reply: false,
                rename_on_get: None,
                replace_on_compare: false,
                legacy_focus_only: false,
                blank_panes: BTreeMap::new(),
                native_tab_creations: 0,
                lose_tab_reply: false,
                reject_tab_create: false,
            }));
            let creations = Arc::new(AtomicUsize::new(0));
            let renames = Arc::new(AtomicUsize::new(0));
            let shared = state.clone();
            let created = creations.clone();
            let renamed = renames.clone();
            let task = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else { break };
                            let state = shared.clone();
                            let created = created.clone();
                            let renamed = renamed.clone();
                            connections.spawn(async move {
                                let mut stream = BufReader::new(stream);
                                let mut line = String::new();
                                loop {
                                    line.clear();
                                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                                        break;
                                    }
                                    let Ok(request) = serde_json::from_str::<Value>(&line) else {
                                        break;
                                    };
                                    let response = state.lock().await.response(
                                        &request, &created, &renamed, lose_create,
                                    );
                                    let Some(response) = response else { break };
                                    let response = response.to_string() + "\n";
                                    if stream.get_mut().write_all(response.as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            });
            Self {
                directory,
                herdr,
                endpoint,
                incarnation,
                creations,
                renames,
                state,
                task,
            }
        }

        pub(crate) fn paired_with(&self, private: &Self) -> Herdr {
            self.herdr.with_test_sources(&self.endpoint, &private.endpoint)
        }

        pub(crate) fn directory(&self) -> &Path {
            self.directory.path()
        }

        pub(crate) fn database(&self) -> PathBuf {
            let path = self.directory().join("trackr.sqlite3");
            crate::store::initialize(&path).unwrap();
            path
        }

        fn create_input(&self, name: &str) -> CreateProject {
            CreateProject {
                name: Some(name.into()),
                operation_id: Uuid::new_v4(),
            }
        }

        pub(crate) async fn snapshot(&self) -> Value {
            self.state.lock().await.snapshot()
        }

        pub(crate) async fn override_snapshot(&self, snapshot: Option<Value>) {
            self.state.lock().await.snapshot_override = snapshot;
        }

        pub(crate) async fn refuse_second_list(&self) {
            self.state.lock().await.refuse_list_after = Some(1);
        }

        pub(crate) async fn set_native_agents(&self, agents: Vec<Value>) {
            self.state.lock().await.agents = agents
                .into_iter()
                .map(|agent| (agent["pane_id"].as_str().unwrap().to_owned(), agent))
                .collect();
        }

        pub(crate) async fn native_snapshot(&self) -> Value {
            self.state.lock().await.native_snapshot()
        }

        pub(crate) async fn native_mutations(&self) -> usize {
            self.state.lock().await.native_mutations
        }

        pub(crate) async fn lose_next_native_reply(&self) {
            self.state.lock().await.lose_native_reply = true;
        }

        pub(crate) async fn legacy_focus_only(&self, enabled: bool) {
            self.state.lock().await.legacy_focus_only = enabled;
        }

        pub(crate) async fn replace_on_compare(&self) {
            self.state.lock().await.replace_on_compare = true;
        }

        pub(crate) async fn rename_on_agent_get(&self, name: &str) {
            self.state.lock().await.rename_on_get = Some(name.into());
        }

        pub(crate) async fn lose_next_tab_reply(&self) {
            self.state.lock().await.lose_tab_reply = true;
        }

        pub(crate) async fn reject_tab_creation(&self) {
            self.state.lock().await.reject_tab_create = true;
        }

        pub(crate) async fn native_tab_creations(&self) -> usize {
            self.state.lock().await.native_tab_creations
        }

        pub(crate) async fn reject_next_close(&self) {
            self.state.lock().await.close_error = Some(
                json!({"code":"workspace_persistence_failed","message":"Close outcome uncertain"}),
            );
        }

        pub(crate) async fn close_attempts(&self) -> usize {
            self.state.lock().await.close_attempts
        }

        async fn move_handle(&self, from: &str, to: &str) {
            let mut state = self.state.lock().await;
            let mut workspace = state.workspaces.remove(from).unwrap();
            workspace["workspace_id"] = json!(to);
            assert!(state.workspaces.insert(to.into(), workspace).is_none());
        }
    }

    #[test]
    fn cold_recovery_keeps_unassigned_idle_todos_but_rejects_other_unowned_work() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE tasks(
            native_source_json TEXT, status TEXT, task_kind TEXT, agent_id TEXT, execution_state TEXT
        );").unwrap();
        db.execute(
            "INSERT INTO tasks VALUES(NULL,'todo','standard',NULL,'idle')", [],
        ).unwrap();
        assert!(!unowned_task_blocks_cold_recovery(&db).unwrap());
        assert!(!cold_installation_task_blocks_reattest(&db).unwrap());

        db.execute("UPDATE tasks SET status='doing'", []).unwrap();
        assert!(unowned_task_blocks_cold_recovery(&db).unwrap());
        assert!(cold_installation_task_blocks_reattest(&db).unwrap());
        db.execute("UPDATE tasks SET status='todo',execution_state='running'", []).unwrap();
        assert!(unowned_task_blocks_cold_recovery(&db).unwrap());
        assert!(cold_installation_task_blocks_reattest(&db).unwrap());
        db.execute("UPDATE tasks SET execution_state='idle',task_kind='prompt_user_to_complete_task'", []).unwrap();
        assert!(unowned_task_blocks_cold_recovery(&db).unwrap());
        assert!(!cold_installation_task_blocks_reattest(&db).unwrap());
    }

    #[tokio::test]
    async fn cold_reattest_requires_prior_boot_and_exact_complete_membership() {
        let server = Server::start(false);
        let database = server.database();
        let snapshot = server.snapshot().await;
        let source = server.herdr.binding_connection().await.unwrap();
        let old = format!("{}:11:22", Uuid::new_v4());
        let [p] = discover_snapshot(&database, &source.endpoint, &old, &snapshot, false).unwrap()
            .try_into().unwrap_or_else(|_:Vec<Project>| panic!("expected one discovered workspace"));
        let db = connect(&database).unwrap();
        // Remove only the unbound default seed in this isolated DB; recovery
        // must refuse even that extra project rather than silently dropping it.
        let recover = |value: &Value, inc: &str| reattest_cold(&database, &source.endpoint, inc, value);
        assert!(recover(&snapshot, &source.incarnation).is_err());
        db.execute("DELETE FROM project_workspace_bindings WHERE project_id=?1",
            [crate::types::DEFAULT_PROJECT_ID.to_string()]).unwrap();
        db.execute("DELETE FROM projects WHERE id=?1",[crate::types::DEFAULT_PROJECT_ID.to_string()]).unwrap();
        assert!(recover(&snapshot, &old).is_err());
        let mut changed = snapshot.clone();
        changed["workspaces"][0]["durable_id"] = json!(Uuid::new_v4());
        assert!(recover(&changed, &source.incarnation).is_err());
        assert_eq!(project(&database,p.id).unwrap(),p);
        assert_eq!(recover(&snapshot, &source.incarnation).unwrap(),1);
        let mut expected = p;
        expected.workspace_binding.server_incarnation = Some(source.incarnation.clone());
        expected.workspace_binding.revision += 1;
        assert_eq!(project(&database,expected.id).unwrap(),expected);
        assert!(recover(&snapshot, &source.incarnation).is_err());
        assert_eq!(db.query_row("PRAGMA user_version",[],|r|r.get::<_,i32>(0)).unwrap(),2);
    }

    #[tokio::test]
    async fn trace_helper_is_not_a_project_but_its_namesake_is() {
        use std::os::unix::fs::PermissionsExt;

        let server = Server::start(false);
        let database = server.database();
        let cwd = server.directory();
        let agent = cwd.join("Agent");
        std::fs::create_dir(&agent).unwrap();
        let operation = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let receipt = agent.join("identity.json");
        let source = server.herdr.binding_connection().await.unwrap();
        std::fs::write(&receipt, serde_json::to_vec(&json!({
            "version":1, "owner":owner, "database":cwd.join("helper.db"),
            "evidence":cwd.join("evidence.txt"), "endpoint":source.endpoint,
            "incarnation":source.incarnation, "operation":operation, "phase":"creating",
            "directory":agent.join(owner.to_string()), "model":"provider/model"
        })).unwrap()).unwrap();
        drop(source);
        std::fs::set_permissions(receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
        {
            let mut state = server.state.lock().await;
            state.workspaces.get_mut("w1").unwrap()["label"] = json!("Trace Helper");
            state.workspaces.insert("w2".into(), json!({
                "workspace_id":"w2", "durable_id":Uuid::new_v4(), "identity_persisted":true,
                "label":"Renamed helper", "cwd":cwd, "creation_operation_id":operation
            }));
        }
        let projects = discover(&database, &server.herdr).await.unwrap();
        assert_eq!(projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Trace Helper"]);
        let hierarchy = server.herdr.hierarchy().await.unwrap();
        assert_eq!(hierarchy.workspaces.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["w1"]);
    }

    #[tokio::test]
    async fn missing_directory_isolated_from_healthy_snapshot_and_restores_same_history() {
        let server = Server::start(false);
        let database = server.database();
        let cwd = server.directory().join("Restore Exact Directory");
        let durable = Uuid::new_v4();
        server.state.lock().await.workspaces.insert(
            "w99".into(),
            json!({
                "workspace_id":"w99", "durable_id":durable, "identity_persisted":true,
                "label":"Unavailable", "cwd":cwd, "creation_operation_id":null
            }),
        );
        let discovered = discover(&database, &server.herdr).await.unwrap();
        let unavailable = discovered.iter().find(|p| p.name == "Unavailable").unwrap();
        let healthy = discovered.iter().find(|p| p.name == "Existing").unwrap();
        assert_eq!(unavailable.workspace_binding.status, Status::Disconnected);
        assert_eq!(unavailable.workspace_binding.durable_id, Some(durable));
        assert_eq!(unavailable.workspace_binding.cwd.as_deref(), cwd.to_str());
        assert_eq!(require_ready(&database, healthy.id).unwrap(), *healthy);
        assert!(require_ready(&database, unavailable.id).is_err());
        assert!(!cwd.exists());
        let task = crate::store::create_in(
            &database,
            unavailable.id,
            serde_json::from_value(json!({"title":"Keep missing-directory history"})).unwrap(),
        )
        .unwrap();
        let created = create(
            &database,
            &server.herdr,
            server.create_input("Healthy creation"),
        )
        .await
        .unwrap();
        assert_eq!(created.workspace_binding.status, Status::Ready);
        std::fs::create_dir(&cwd).unwrap();
        let restored = reconcile(&database, &server.herdr, unavailable.id)
            .await
            .unwrap();
        assert_eq!(restored.id, unavailable.id);
        assert_eq!(restored.workspace_binding.status, Status::Ready);
        assert_eq!(restored.workspace_binding.durable_id, Some(durable));
        assert_eq!(
            restored.workspace_binding.cwd,
            unavailable.workspace_binding.cwd
        );
        assert_eq!(
            crate::store::get_in(&database, restored.id, task.id).unwrap(),
            task
        );
        assert_eq!(require_ready(&database, restored.id).unwrap(), restored);
    }

    #[tokio::test]
    async fn directory_disappearance_revokes_authorization_without_native_mutation() {
        let server = Server::start(false);
        let database = server.database();
        let cwd = server.directory().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        server.state.lock().await.workspaces.get_mut("w1").unwrap()["cwd"] = json!(cwd);
        let before = discover(&database, &server.herdr).await.unwrap().remove(0);
        std::fs::remove_dir(&cwd).unwrap();
        assert!(require_ready(&database, before.id).is_err());
        let renamed = rename(
            &database,
            &server.herdr,
            before.id,
            UpdateProject {
                name: "Must not rename".into(),
                expected_binding_revision: before.workspace_binding.revision,
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        assert_eq!(renamed.workspace_binding.status, Status::Conflict);
        assert_eq!(server.renames.load(Ordering::SeqCst), 0);
        assert!(
            authorize(&database, &server.herdr, before.id)
                .await
                .is_err()
        );
        let disconnected = project(&database, before.id).unwrap();
        assert_eq!(disconnected.workspace_binding.status, Status::Disconnected);
        assert_eq!(
            disconnected.workspace_binding.cwd,
            before.workspace_binding.cwd
        );
        std::fs::create_dir(&cwd).unwrap();
        let restored = reconcile(&database, &server.herdr, before.id)
            .await
            .unwrap();
        assert_eq!(restored.id, before.id);
        assert_eq!(restored.workspace_binding.status, Status::Ready);
        assert_eq!(
            restored.workspace_binding.durable_id,
            before.workspace_binding.durable_id
        );
        assert_eq!(restored.name, before.name);
    }

    #[tokio::test]
    async fn native_persistence_failure_retains_uncertain_creation_until_observed() {
        let server = Server::start(false);
        let database = server.database();
        server.state.lock().await.creation_error = Some(json!({
            "code":"workspace_persistence_failed","message":"Session write failed"
        }));
        let input = server.create_input("Pending persistence");
        let pending = create(&database, &server.herdr, input.clone())
            .await
            .unwrap();
        assert_eq!(pending.workspace_binding.status, Status::Uncertain);
        assert_eq!(
            pending.workspace_binding.operation.as_ref().unwrap().state,
            "uncertain"
        );
        assert!(require_ready(&database, pending.id).is_err());
        let replayed = create(&database, &server.herdr, input).await.unwrap();
        assert_eq!(replayed.id, pending.id);
        assert_eq!(replayed.workspace_binding.status, Status::Uncertain);
        discover(&database, &server.herdr).await.unwrap();
        let recovered = require_ready(&database, pending.id).unwrap();
        assert_eq!(recovered.name, "Pending persistence");
        assert_eq!(
            server.snapshot().await["workspaces"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn unnamed_creation_uses_native_numbering_not_available_project_labels() {
        let server = Server::start(false);
        let database = server.database();
        // The existing native handle is w1, but its label is not "Workspace 1".
        for expected in ["Workspace 2", "Workspace 3"] {
            let project = create(
                &database,
                &server.herdr,
                CreateProject {
                    name: None,
                    operation_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap();
            assert_eq!(require_ready(&database, project.id).unwrap().name, expected);
        }
    }

    #[tokio::test]
    async fn coexistence_recovers_only_the_exact_source_operation_and_never_rebinds_an_epoch() {
        let legacy = Server::start(false);
        let private = Server::start(true);
        let root = legacy.paired_with(&private);
        let editor = root.private_editor().unwrap();
        let _viewer = editor.serve_test_viewer();
        let db = legacy.database();
        let old = discover(&db, &root).await.unwrap().remove(0);
        let peer = discover(&db, &editor).await.unwrap().remove(0);
        assert_eq!(old.workspace_binding.workspace_id, peer.workspace_binding.workspace_id);
        assert_eq!(old.name, peer.name);
        assert_ne!(old.id, peer.id);

        let input = private.create_input("Unacknowledged private workspace");
        let pending = create(&db, &root, input.clone()).await.unwrap();
        assert_eq!(pending.workspace_binding.status, Status::Uncertain);
        assert_eq!(create(&db, &editor, input.clone()).await.unwrap(), pending);
        assert_eq!(legacy.creations.load(Ordering::SeqCst), 0);
        assert_eq!(private.creations.load(Ordering::SeqCst), 1);

        // A real receipt UUID on the *wrong* socket cannot acknowledge the
        // private intent or change the graph, even with the same public handle.
        let mut forged = legacy.snapshot().await;
        forged["workspaces"][0]["creation_operation_id"] = json!(input.operation_id);
        legacy.override_snapshot(Some(forged)).await;
        assert!(discover(&db, &root).await.is_err());
        assert_eq!(project(&db, pending.id).unwrap(), pending);
        assert_eq!(project(&db, old.id).unwrap(), old);
        legacy.override_snapshot(None).await;

        crate::store::initialize(&db).unwrap();
        discover(&db, &root).await.unwrap();
        assert_eq!(project(&db, pending.id).unwrap().workspace_binding.status, Status::Uncertain);
        assert!(require_ready(&db, peer.id).is_err());
        discover(&db, &editor).await.unwrap();
        let restored = authorize(&db, &root, pending.id).await.unwrap();
        assert_eq!(restored.workspace_binding.operation.as_ref().unwrap().state, "completed");
        assert_eq!(create(&db, &editor, input).await.unwrap(), restored);
        assert_eq!(private.creations.load(Ordering::SeqCst), 1);

        let before = crate::store::projects(&db).unwrap();
        let snapshot = private.snapshot().await;
        for snapshot in [snapshot.clone(), json!({"identity_version":1,"workspaces":[]})] {
            assert!(discover_snapshot(&db, &private.endpoint, "changed-incarnation", &snapshot, true).is_err());
        }
        let mut wrong_identity = snapshot;
        wrong_identity["workspaces"][0]["durable_id"] = json!(Uuid::new_v4());
        private.override_snapshot(Some(wrong_identity)).await;
        assert!(discover(&db, &editor).await.is_err());
        assert_eq!(crate::store::projects(&db).unwrap(), before);
        private.override_snapshot(None).await;

        let renamed = rename(&db, &root, peer.id, UpdateProject {
            name: "Private only".into(), expected_binding_revision: require_ready(&db, peer.id).unwrap().workspace_binding.revision,
            operation_id: Uuid::new_v4(),
        }).await.unwrap();
        assert_eq!(renamed.name, "Private only");
        assert_eq!(legacy.renames.load(Ordering::SeqCst), 0);
        close(&db, &root, peer.id).await.unwrap();
        assert_eq!(private.close_attempts().await, 1);
        assert_eq!(legacy.close_attempts().await, 0);
        assert_eq!(require_ready(&db, old.id).unwrap().name, old.name);
    }

    #[tokio::test]
    async fn uncertain_creation_recovers_by_operation_after_restart_without_recreating() {
        let server = Server::start(true);
        let database = server.database();
        let input = server.create_input("Uncertain");
        let first = create(&database, &server.herdr, input.clone())
            .await
            .unwrap();
        assert_eq!(first.workspace_binding.status, Status::Uncertain);
        assert!(first.workspace_binding.workspace_id.is_none());
        assert!(require_ready(&database, first.id).is_err());

        crate::store::initialize(&database).unwrap();
        let replayed = create(&database, &server.herdr, input.clone())
            .await
            .unwrap();
        assert_eq!(first.id, replayed.id);
        assert_eq!(replayed.workspace_binding.status, Status::Uncertain);
        assert_eq!(server.creations.load(Ordering::SeqCst), 1);

        let mut changed = input.clone();
        changed.name = Some("Different intent".into());
        assert!(
            create(&database, &server.herdr, changed.clone())
                .await
                .is_err()
        );
        // The missing acknowledgement never supplied a handle: recovery must use the receipt UUID.
        server.move_handle("w2", "w20").await;
        assert!(discover(&database, &server.herdr).await.unwrap().is_empty());
        let resolved = require_ready(&database, first.id).unwrap();
        assert_eq!(
            resolved.workspace_binding.workspace_id.as_deref(),
            Some("w20")
        );
        assert_eq!(
            resolved.workspace_binding.operation.as_ref().unwrap().state,
            "completed"
        );
        let replayed = create(&database, &server.herdr, input).await.unwrap();
        assert_eq!(replayed.id, first.id);
        assert_eq!(replayed.workspace_binding.status, Status::Ready);
        assert!(create(&database, &server.herdr, changed).await.is_err());
        assert_eq!(server.creations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rename_replays_requested_receipt_without_rolling_back_newer_name() {
        let server = Server::start(false);
        let database = server.database();
        let first = discover(&database, &server.herdr).await.unwrap().remove(0);
        let stale = UpdateProject {
            name: "Stale edit".into(),
            expected_binding_revision: first.workspace_binding.revision - 1,
            operation_id: Uuid::new_v4(),
        };
        assert!(
            rename(&database, &server.herdr, first.id, stale)
                .await
                .is_err()
        );
        assert_eq!(server.renames.load(Ordering::SeqCst), 0);

        let input = UpdateProject {
            name: "Renamed".into(),
            expected_binding_revision: first.workspace_binding.revision,
            operation_id: Uuid::new_v4(),
        };
        let renamed = rename(&database, &server.herdr, first.id, input.clone())
            .await
            .unwrap();
        assert_eq!(renamed.name, "Renamed");
        assert_eq!(renamed.workspace_binding.status, Status::Ready);
        assert_eq!(
            rename(&database, &server.herdr, first.id, input.clone())
                .await
                .unwrap(),
            renamed
        );
        assert_eq!(server.renames.load(Ordering::SeqCst), 1);
        let mut changed = input.clone();
        changed.name = "Different request".into();
        assert!(
            rename(&database, &server.herdr, first.id, changed)
                .await
                .is_err()
        );

        let newer_input = UpdateProject {
            name: "Newest".into(),
            expected_binding_revision: renamed.workspace_binding.revision,
            operation_id: Uuid::new_v4(),
        };
        let newest = rename(&database, &server.herdr, first.id, newer_input.clone())
            .await
            .unwrap();
        let replayed = rename(&database, &server.herdr, first.id, input.clone())
            .await
            .unwrap();
        assert_eq!(replayed.name, "Newest");
        let receipt = replayed.workspace_binding.operation.unwrap();
        assert_eq!(receipt.operation_id, input.operation_id);
        assert_eq!(receipt.state, "completed");
        assert_eq!(project(&database, first.id).unwrap(), newest);
        assert_eq!(server.renames.load(Ordering::SeqCst), 2);

        let cwd = newest.workspace_binding.cwd.clone();
        crate::store::initialize(&database).unwrap();
        assert_eq!(
            project(&database, first.id)
                .unwrap()
                .workspace_binding
                .status,
            Status::Disconnected
        );
        let restored = reconcile(&database, &server.herdr, first.id).await.unwrap();
        assert_eq!(restored.workspace_binding.status, Status::Ready);
        assert_eq!(restored.workspace_binding.cwd, cwd);
        assert_eq!(restored.name, "Newest");
        let mut old = restored.clone();
        old.workspace_binding.revision -= 1;
        old.name = "Stale snapshot".into();
        assert_eq!(
            persist_reconciliation(&database, old.clone(), old).unwrap(),
            restored
        );
    }

    #[tokio::test]
    async fn durable_identity_survives_incarnation_change_but_reused_handle_cannot_steal_history() {
        let server = Server::start(false);
        let database = server.database();
        // Seed a previous authoritative source observation, not a manually authorized binding.
        let previous = discover_snapshot(
            &database,
            &server.endpoint,
            "prior-server-incarnation",
            &server.snapshot().await,
            false,
        )
        .unwrap()
        .remove(0);
        let task = crate::store::create_in(
            &database,
            previous.id,
            serde_json::from_value(json!({"title":"Retain with durable workspace"})).unwrap(),
        )
        .unwrap();

        server.move_handle("w1", "w7").await;
        assert!(discover(&database, &server.herdr).await.unwrap().is_empty());
        let resumed = require_ready(&database, previous.id).unwrap();
        assert_eq!(
            resumed.workspace_binding.durable_id,
            previous.workspace_binding.durable_id
        );
        assert_eq!(
            resumed.workspace_binding.workspace_id.as_deref(),
            Some("w7")
        );
        assert_eq!(
            resumed.workspace_binding.server_incarnation.as_deref(),
            Some(server.incarnation.as_str())
        );
        assert!(resumed.workspace_binding.revision > previous.workspace_binding.revision);
        assert_eq!(
            crate::store::get_in(&database, resumed.id, task.id).unwrap(),
            task
        );

        // A different durable workspace can reuse both the public handle and display label.
        server.state.lock().await.workspaces.get_mut("w7").unwrap()["durable_id"] =
            json!(Uuid::new_v4());
        let replacement = discover(&database, &server.herdr).await.unwrap().remove(0);
        assert_ne!(replacement.id, previous.id);
        assert_eq!(replacement.name, resumed.name);
        assert_eq!(replacement.workspace_binding.status, Status::Ready);
        assert_eq!(
            project(&database, previous.id)
                .unwrap()
                .workspace_binding
                .status,
            Status::Missing
        );
        assert!(require_ready(&database, previous.id).is_err());
        assert_eq!(
            crate::store::get_in(&database, previous.id, task.id).unwrap(),
            task
        );
        assert!(
            crate::store::list_in(&database, replacement.id)
                .unwrap()
                .is_empty()
        );
        assert_eq!(server.creations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn only_complete_supported_snapshots_can_remove_immediately_ready_membership() {
        let server = Server::start(false);
        let database = server.database();
        let discovered = discover(&database, &server.herdr).await.unwrap().remove(0);
        assert_eq!(require_ready(&database, discovered.id).unwrap(), discovered);
        assert_eq!(
            discovered.workspace_binding.cwd.as_deref(),
            Some(server.directory().to_str().unwrap())
        );
        let task = crate::store::create_in(
            &database,
            discovered.id,
            serde_json::from_value(json!({"title":"Survive external close"})).unwrap(),
        )
        .unwrap();
        let membership = crate::store::projects(&database).unwrap();

        server.state.lock().await.snapshot_override =
            Some(json!({"identity_version":2,"workspaces":[]}));
        assert!(discover(&database, &server.herdr).await.is_err());
        assert_eq!(crate::store::projects(&database).unwrap(), membership);

        let mut valid_new = server.state.lock().await.workspaces["w1"].clone();
        valid_new["workspace_id"] = json!("w9");
        valid_new["durable_id"] = json!(Uuid::new_v4());
        server.state.lock().await.snapshot_override = Some(json!({
            "identity_version":1,
            "workspaces":[valid_new,{"workspace_id":"broken","label":"Missing durable identity"}]
        }));
        assert!(discover(&database, &server.herdr).await.is_err());
        // Validation must precede both insertion of w9 and absence inference for w1.
        assert_eq!(crate::store::projects(&database).unwrap(), membership);

        server.state.lock().await.snapshot_override = None;
        server
            .herdr
            .binding_connection()
            .await
            .unwrap()
            .request("workspace.close", json!({"workspace_id":"w1"}))
            .await
            .unwrap();
        assert!(discover(&database, &server.herdr).await.unwrap().is_empty());
        assert_eq!(
            project(&database, discovered.id)
                .unwrap()
                .workspace_binding
                .status,
            Status::Missing
        );
        assert!(require_ready(&database, discovered.id).is_err());
        assert_eq!(
            crate::store::get_in(&database, discovered.id, task.id).unwrap(),
            task
        );
        assert_eq!(server.creations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rename_does_not_overwrite_an_unobserved_external_change() {
        let server = Server::start(false);
        let database = server.database();
        let project = discover(&database, &server.herdr).await.unwrap().remove(0);
        server
            .herdr
            .binding_connection()
            .await
            .unwrap()
            .request(
                "workspace.rename",
                json!({"workspace_id":"w1","label":"External change"}),
            )
            .await
            .unwrap();
        let input = UpdateProject {
            name: "Stale edit".into(),
            expected_binding_revision: project.workspace_binding.revision,
            operation_id: Uuid::new_v4(),
        };
        let rejected = rename(&database, &server.herdr, project.id, input.clone())
            .await
            .unwrap();
        assert_eq!(rejected.workspace_binding.status, Status::Conflict);
        assert_eq!(server.renames.load(Ordering::SeqCst), 1);
        let observed = reconcile(&database, &server.herdr, project.id)
            .await
            .unwrap();
        assert_eq!(observed.name, "External change");
        let replayed = rename(&database, &server.herdr, project.id, input)
            .await
            .unwrap();
        assert_eq!(replayed.name, "External change");
        assert_eq!(replayed.workspace_binding.status, Status::Ready);
        assert_eq!(
            replayed.workspace_binding.operation.unwrap().state,
            "failed"
        );
        assert_eq!(server.renames.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retired_create_operation_cannot_recreate_deleted_project_after_restart() {
        let server = Server::start(false);
        let database = server.database();
        let input = server.create_input("Retire with history");
        let created = create(&database, &server.herdr, input.clone())
            .await
            .unwrap();
        let task = crate::store::create_in(
            &database,
            created.id,
            serde_json::from_value(
                json!({"title":"Preserved retired task","description":"Do not discard"}),
            )
            .unwrap(),
        )
        .unwrap();
        close(&database, &server.herdr, created.id).await.unwrap();
        crate::store::delete_project(&database, created.id).unwrap();
        assert!(
            create(&database, &server.herdr, input.clone())
                .await
                .is_err()
        );
        crate::store::initialize(&database).unwrap();
        assert!(
            create(&database, &server.herdr, input.clone())
                .await
                .is_err()
        );
        let mut changed = input.clone();
        changed.name = Some("Same retired UUID, different request".into());
        assert!(create(&database, &server.herdr, changed).await.is_err());
        assert!(discover(&database, &server.herdr).await.unwrap().is_empty());
        assert!(project(&database, created.id).is_err());
        assert_eq!(server.creations.load(Ordering::SeqCst), 1);
        let history = crate::project_saves::history(&database, created.id).unwrap();
        let archived = &history.archives[0]["data"];
        assert_eq!(archived["project"]["id"], json!(created.id));
        assert!(
            archived["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["task"]["id"] == json!(task.id)
                    && entry["task"]["description"] == "Do not discard")
        );
        assert!(
            archived["binding_history"]["operations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["operation_id"] == json!(input.operation_id)
                    && entry["state"] == "completed")
        );
    }
    #[tokio::test]
    async fn source_incarnation_change_quarantines_dialogue_targets_until_explicit_configuration() {
        let server = Server::start(false);
        let database = server.database();
        let previous = discover_snapshot(
            &database,
            &server.endpoint,
            "prior-server-incarnation",
            &server.snapshot().await,
            false,
        )
        .unwrap()
        .remove(0);
        let task = crate::store::create_in(&database, previous.id,
            serde_json::from_value(json!({
                "title":"Dialogue","task_kind":"ask_user",
                "task_config":{"type":"ask_user","tab_id":"t1","agent_id":"p1","agent_name":"Reviewer"}
            })).unwrap(),
        ).unwrap();

        // Same durable workspace and handle; only the witnessed server process has changed.
        assert!(discover(&database, &server.herdr).await.unwrap().is_empty());
        let current = require_ready(&database, previous.id).unwrap();
        assert_eq!(
            current.workspace_binding.durable_id,
            previous.workspace_binding.durable_id
        );
        assert_eq!(
            current.workspace_binding.workspace_id,
            previous.workspace_binding.workspace_id
        );
        assert_ne!(
            current.workspace_binding.server_incarnation,
            previous.workspace_binding.server_incarnation
        );
        assert!(
            crate::store::start_task_in(&database, previous.id, task.id, None, None, None).is_err()
        );
        assert_eq!(
            crate::store::get_in(&database, previous.id, task.id)
                .unwrap()
                .task_config,
            task.task_config
        );
        crate::store::update_in(
            &database,
            previous.id,
            task.id,
            serde_json::from_value(json!({"title":"Metadata edit is not target authorization"}))
                .unwrap(),
        )
        .unwrap();
        assert!(
            crate::store::start_task_in(&database, previous.id, task.id, None, None, None).is_err()
        );

        crate::store::update_in(&database, previous.id, task.id,
            serde_json::from_value(json!({
                "title":"Dialogue",
                "task_config":{"type":"ask_user","tab_id":"t2","agent_id":"p2","agent_name":"Reviewer"}
            })).unwrap(),
        ).unwrap();
        let started =
            crate::store::start_task_in(&database, previous.id, task.id, None, None, None).unwrap();
        assert!(matches!(started, crate::types::TaskStatusResult::Task(task)
                if task.execution_state == crate::types::ExecutionState::Running
                    && task.space_id.as_deref() == Some("w1")));
    }

    #[test]
    fn legacy_audit_reads_owned_task_targets_not_authored_json_keys() {
        let mut ids = BTreeSet::new();
        collect_workspace_ids(
            "tasks",
            &json!({"space_id":"w1","task_config":{"space_id":"example-w2"}}),
            &mut ids,
        );
        collect_workspace_ids(
            "generations",
            &json!({"configuration":{"space_id":"w3"},"repair":{"workspace_id":"example-w4"}}),
            &mut ids,
        );
        assert_eq!(ids, BTreeSet::from(["w1".into(), "w3".into()]));
    }

    #[test]
    fn migration_quarantines_overlapping_workspace_evidence_without_erasing_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        crate::store::initialize(&path).unwrap();
        let other = Uuid::new_v4();
        let db = connect(&path).unwrap();
        db.execute(
            "INSERT INTO projects(id,name,selected) VALUES(?1,'Other',0)",
            [other.to_string()],
        )
        .unwrap();
        for (project, workspace) in [
            (crate::types::DEFAULT_PROJECT_ID, "w1"),
            (crate::types::DEFAULT_PROJECT_ID, "w2"),
            (other, "w2"),
        ] {
            db.execute("INSERT INTO tasks(id,title,status,project_id,space_id,ordering_position) VALUES(?1,'Preserve me','todo',?2,?3,?4)",
                params![Uuid::new_v4().to_string(),project.to_string(),workspace,if workspace=="w1"{0}else{1}]).unwrap();
        }
        db.execute("DELETE FROM project_workspace_bindings", [])
            .unwrap();
        drop(db);
        crate::store::initialize(&path).unwrap();
        for id in [crate::types::DEFAULT_PROJECT_ID, other] {
            assert_eq!(
                project(&path, id).unwrap().workspace_binding.status,
                Status::Conflict
            );
            assert!(crate::store::claim_task_in(&path, id, false).is_err());
        }
        let db = connect(&path).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM tasks WHERE title='Preserve me'",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            3
        );
    }
}
