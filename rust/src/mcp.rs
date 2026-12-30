use std::env;

use crate::questions::QuestionAnswer;
use crate::types::{
    CreateTask, MAX_TASK_IMAGE_BYTES, MAX_TASK_IMAGES, MAX_TASK_PREREQUISITES, MAX_TODO_ITEM_BYTES,
    MAX_TODO_ITEMS, MAX_TODO_PHASE_BYTES, MAX_TODO_PHASES, UpdateTask,
};
use anyhow::Context;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const PROTOCOL_VERSION: &str = "2025-03-26";
const CONTEXT_GRANT_FILE: &str = "TRACKR_CONTEXT_MCP_GRANT_FILE";
const CONTEXT_DRAFT_GRANT_FILE: &str = "TRACKR_CONTEXT_MCP_DRAFT_GRANT_FILE";

fn configured_project_id() -> anyhow::Result<Option<Uuid>> {
    match env::var("TASK_TRACKER_PROJECT_ID") {
        Ok(value) => Ok(Some(
            Uuid::parse_str(&value).with_context(|| "TASK_TRACKER_PROJECT_ID must be a UUID")?,
        )),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            anyhow::bail!("TASK_TRACKER_PROJECT_ID must be valid UTF-8")
        }
    }
}

fn project_scoped_tool(name: &str) -> bool {
    matches!(
        name,
        "list_tasks"
            | "get_queue_state"
            | "list_task_goal_attempts"
            | "create_task"
            | "create_task_list"
            | "update_task"
            | "list_managed_agents"
            | "get_managed_agent"
            | "create_managed_agent"
            | "update_managed_agent"
            | "control_managed_agent"
            | "delete_managed_agent"
            | "focus_native_agent"
            | "update_native_agent"
            | "delete_native_agent"
            | "duplicate_task"
            | "reorder_tasks"
            | "set_task_status"
            | "list_task_context_spaces"
            | "assign_task_context_space"
            | "cancel_task_context_space_assignment"
            | "list_connections"
            | "get_connection"
            | "create_connection"
            | "update_connection"
            | "delete_connection"
            | "generate_connection_code"
            | "list_connection_generations"
            | "get_connection_generation"
            | "cancel_connection_generation"
            | "list_connection_decisions"
            | "resolve_connection_decision"
            | "control_connection_decision"
            | "save_project"
            | "get_project_history"
    )
}

fn with_project_scope(
    request: reqwest::RequestBuilder,
    name: &str,
    project_id: Option<Uuid>,
) -> reqwest::RequestBuilder {
    if project_scoped_tool(name) {
        if let Some(project_id) = project_id {
            return request.query(&[("project_id", project_id.to_string())]);
        }
    }
    request
}

pub async fn serve() -> anyhow::Result<()> {
    let base_url = local_api_url(
        &env::var("TASK_TRACKER_API_URL").unwrap_or_else(|_| "http://127.0.0.1:8000".to_owned()),
    )?;
    let project_id = configured_project_id()?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    while let Some(line) = input.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                write_json(&mut output, json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}})).await?;
                continue;
            }
        };
        let Some(id) = request.get("id") else {
            continue;
        };
        let response = match request.get("method").and_then(Value::as_str) {
            Some("initialize") => success(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "herdr-trackr", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            Some("notifications/initialized") => continue,
            Some("ping") => success(id, json!({})),
            Some("tools/list") => success(id, json!({"tools": tools()})),
            Some("tools/call") => {
                match call_tool(&client, &base_url, project_id, request.get("params")).await {
                    Ok(result) => success(id, result),
                    Err(message) => success(id, tool_error(message)),
                }
            }
            Some(_) => failure(id, -32601, "Method not found"),
            None => failure(id, -32600, "Invalid Request"),
        };
        write_json(&mut output, response).await?;
    }
    Ok(())
}

fn todo_execution_schema() -> Value {
    json!({
        "type":"object","additionalProperties":false,
        "required":["instructions","agent","model"],
        "properties":{
            "instructions":{"type":"string","minLength":1,"maxLength":5000},
            "agent":{"type":"string","enum":["scout","sonic","task","reviewer","security_reviewer"]},
            "model":{"type":"string","pattern":"^[^/\\s]+/\\S+$"}
        }
    })
}

fn tools() -> Vec<Value> {
    let authored_id = json!({"type":"string","format":"uuid","not":{"const":"00000000-0000-0000-0000-000000000000"}});
    let execution = todo_execution_schema();
    let todo_item = json!({
        "type":"object","additionalProperties":false,"required":["id","content"],
        "properties":{
            "id":authored_id,
            "content":{"type":"string","minLength":1,"maxLength":MAX_TODO_ITEM_BYTES,"description":"At most 32768 UTF-8 bytes after normalization."},
            "execution":{"oneOf":[{"type":"null"},execution],"description":"Omitted or null means the owning root agent executes this item itself, without an implicit specialist/model. Explicit assignments dispatch exactly their configured child. All items execute sequentially in phase/item order with durable native start and completion."}
        }
    });
    let mut input = json!({
        "type": "object", "additionalProperties": false, "required": ["title"],
        "properties": {
            "title": {"type":"string","minLength":1,"maxLength":200},
            "description": {"type":["string","null"],"maxLength":5000},
            "agent_id": {"type":["string","null"],"format":"uuid","description":"Nondeleted durable named managed roster identity in this project, not a native hierarchy agent. Omission/null creates in Shared model agent mode. Named selection inherits its exact model if model is omitted/null; conflicting models reject. HTTP PATCH omission preserves assignment; explicit null returns to Shared model agent mode. New assignments to retired owners reject; retained deleted-owner assignments are nonadmissible history until explicitly reassigned. Human-only/Ask User/native observations cannot have this assignment. Distinct same-model owners stay independent; project capacity and owner permission govern execution."},
            "prerequisite_ids": {
                "type":"array","items":{"type":"string","format":"uuid"},
                "maxItems":MAX_TASK_PREREQUISITES,"uniqueItems":true,"default":[],
                "description":"Ordinary-task prerequisites in this project; omission creates [], null rejects. HTTP PATCH omission preserves, [] clears and a nonempty array replaces. Reject self, unknown/foreign/native IDs and cycles with 422. Prerequisites must be Done without failed execution, and their latest goal disposition, if any, must be achieved. Manual Done cannot override an unachieved goal. Deleting a satisfied Done prerequisite removes its link, not its dependent task. Admission blockers reject with 409 without retroactively blocking Running or Done work. Independent of Connections."
            },
            "images": {
                "type":"array","maxItems":MAX_TASK_IMAGES,"default":[],
                "description":"Ordered OMP image attachments. Omission creates no images; null is invalid. Strict standard base64 with nonempty decoded content, at most 10 MiB per image and 32 MiB decoded total. Persisted and retained on duplicate/save/load and managed execution. HTTP PATCH omission preserves images and [] clears.",
                "items":{
                    "type":"object","additionalProperties":false,"required":["type","data","mimeType"],
                    "properties":{
                        "type":{"type":"string","const":"image"},
                        "data":{"type":"string","minLength":4,"maxLength":MAX_TASK_IMAGE_BYTES.div_ceil(3) * 4,"contentEncoding":"base64","pattern":"^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$"},
                        "mimeType":{"type":"string","enum":["image/png","image/jpeg","image/gif","image/webp"]}
                    }
                }
            },
            "model": {"type":["string","null"],"pattern":"^[^/\\s]+/\\S+$","description":"Exact credential-available provider/model-id; explicit selections are never upgraded. Named agent_id inherits its current exact model when omitted/null; conflicts reject. In Shared model agent mode only, ordinary create_task omission/null inherits list_tasks.default_model: latest managed agent-backed task choice with openai-codex gpt-5.6-luna -> gpt-6-luna, gpt-5.6-sol/gpt-6-sol -> gpt-6.1-sol, gpt-5.6-terra/gpt-6-terra -> gpt-6.1-terra. Native observations never set this default. Other selectors stay exact. The first shared-model agent task requires explicit selection; unavailable preferences fail visibly. Task edits and duplicates do not upgrade models."},
            "task_kind": {"type":"string","enum":["standard","agentic_loop","prompt_user_to_complete_task","ask_user"],"default":"standard"},
            "task_config": {
                "description":"A standard task accepts null/omitted configuration for ordinary work, todo_list for a native checklist, or subagents for an explicitly authored OMP delegation plan. These are config tags, not task kinds.",
                "oneOf": [
                    {"type":"null"},
                    {
                        "type":"object",
                        "additionalProperties":false,
                        "required":["type","loop_pattern","end_condition","time_limit_minutes","max_iterations"],
                        "properties":{
                            "type":{"const":"agentic_loop"},
                            "loop_pattern":{"type":"string","enum":["autonomous","evaluator_optimizer","retry_recovery","monitor","plan_execute_replan","verify_repair","human_checkpoint","escalation_fallback"]},
                            "end_condition":{"type":"string","minLength":1,"maxLength":5000},
                            "time_limit_minutes":{"type":"integer","minimum":5,"maximum":1440},
                            "max_iterations":{"type":"integer","minimum":1,"maximum":100},
                            "poll_interval_seconds":{"type":["integer","null"],"minimum":5,"maximum":3600},
                            "verification_command":{"type":["string","null"],"minLength":1,"maxLength":2000},
                            "verification_timeout_seconds":{"type":["integer","null"],"minimum":5,"maximum":300},
                            "fallback_agent":{"type":["string","null"],"enum":["scout","sonic","task","reviewer","security_reviewer",null]},
                            "fallback_model":{"type":["string","null"],"pattern":"^[^/\\s]+/\\S+$"},
                            "escalate_after_iterations":{"type":["integer","null"],"minimum":1,"maximum":99}
                        }
                    },
                    {
                        "type":"object",
                        "additionalProperties":false,
                        "required":["type","tab_id","agent_id","agent_name"],
                        "properties":{
                            "type":{"const":"ask_user"},
                            "tab_id":{"type":"string","minLength":1},
                            "agent_id":{"type":"string","minLength":1},
                            "agent_name":{"type":"string","minLength":1}
                        }
                    },
                    {
                        "type":"object","additionalProperties":false,"required":["type","agents"],
                        "properties":{
                            "type":{"const":"subagents"},
                            "agents":{"type":"array","minItems":1,"maxItems":16,
                                "description":"Child names must be unique; each exact native role receives its specified assignment. Creation does not start work.",
                                "items":{"type":"object","additionalProperties":false,"required":["name","agent","task"],
                                    "properties":{"name":{"type":"string","pattern":"^[A-Za-z][A-Za-z0-9]{0,31}$"},
                                        "agent":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,64}$"},
                                        "task":{"type":"string","minLength":1,"maxLength":5000}}}}
                        }
                    },
                    {
                        "type":"object",
                        "additionalProperties":false,
                        "required":["type","phases"],
                        "description":"Optional native checklist for a Default (standard) task. At most 4096 items total and 1 MiB configuration JSON. Phase/item IDs must be nonnil and unique across this configuration. Normalized phase titles and item contents must each be unique. An explicit empty plan is phases:[]; omitted/null task_config means ordinary work instead. Authored phases cannot be empty. All items execute sequentially in phase/item order after durable native initialization: null/omitted execution means root-agent work, explicit assignments retain their exact specialist/model child. All actual native items must complete before success; only phases:[] is zero-work initialization.",
                        "properties":{
                            "type":{"const":"todo_list"},
                            "phases":{
                                "type":"array","maxItems":MAX_TODO_PHASES,
                                "items":{
                                    "type":"object","additionalProperties":false,"required":["id","title","items"],
                                    "properties":{
                                        "id":authored_id,
                                        "title":{"type":"string","minLength":1,"maxLength":MAX_TODO_PHASE_BYTES,"description":"At most 4096 UTF-8 bytes after normalization."},
                                        "items":{
                                            "type":"array","minItems":1,"maxItems":MAX_TODO_ITEMS,
                                            "items":todo_item
                                        }
                                    }
                                }
                            }
                        }
                    }
                ]
            }
        },
        "allOf": [
            {
                "if": {"properties":{"task_kind":{"const":"standard"}}},
                "then": {"properties":{"task_config":{"oneOf":[{"type":"null"},{"type":"object","properties":{"type":{"enum":["todo_list","subagents"]}}}]}}}
            },
            {
                "if": {"properties":{"task_kind":{"const":"agentic_loop"}},"required":["task_kind"]},
                "then": {"required":["task_config"],"properties":{"task_config":{"type":"object","properties":{"type":{"const":"agentic_loop"}}}}}
            },
            {
                "if": {"properties":{"task_kind":{"const":"ask_user"}},"required":["task_kind"]},
                "then": {"required":["task_config"],"properties":{"agent_id":{"type":"null"},"task_config":{"type":"object","required":["type"],"properties":{"type":{"const":"ask_user"}}}}}
            },
            {
                "if": {"properties":{"task_kind":{"const":"prompt_user_to_complete_task"}},"required":["task_kind"]},
                "then": {"properties":{"agent_id":{"type":"null"},"task_config":{"type":"null"}}}
            }
        ]
    });
    input["properties"]["trigger_mode"] = json!({
        "type":"string","enum":crate::types::TaskTriggerMode::ALL.map(crate::types::TaskTriggerMode::as_str),"default":"fifo",
        "description":"Ordinary managed task entry/exit: fifo (default) enables FIFO entry and exit; fifo_entry_connection_only_exit keeps FIFO entry but requires a selected Connection to exit; connection_only_entry_fifo_exit requires a selected Connection to enter but keeps FIFO exit; connection_only requires a selected Connection for both. Entry without FIFO rejects manual Doing or FIFO retry. Selected entry still waits for prerequisites, Play, owner permission and capacity."
    });
    let mut update = input.clone();
    update
        .as_object_mut()
        .expect("update schema")
        .remove("allOf");
    for field in ["images", "prerequisite_ids", "task_kind", "trigger_mode"] {
        update["properties"][field]
            .as_object_mut()
            .expect("field schema")
            .remove("default");
    }
    update["properties"]["model"]["description"] = json!(
        "Omission preserves the exact saved model; explicit values never receive new-task upgrades. Named agent assignment must match its current exact model; switch that owner's model through update_managed_agent, not task reassignment."
    );
    update["properties"]["agent_id"]["description"] = json!(
        "Omission preserves assignment; null selects Shared model agent mode; an explicit UUID selects a managed roster identity in this project. Conflicting models and in-flight retargeting reject."
    );
    update["properties"]["prerequisite_ids"]["description"] = json!(
        "Omission preserves saved prerequisites; [] clears; null rejects. At most 64 unique ordinary-task UUIDs from this project. Self, cycles, unknown/foreign/native references reject with 422. Only persisted Done satisfies prerequisites; blocked admission rejects with 409. Prerequisites remain independent of Connections."
    );
    update["properties"]["trigger_mode"]["description"] = json!(
        "Omission preserves the exact saved mode; null rejects. All four authoring values have the same entry/exit semantics as create. Changes while active reject. No edit grants admission."
    );
    update["properties"]["description"]["description"] = json!(
        "Replacement description: omitted or null clears it. This is not a preserve-on-omission field."
    );
    update["properties"]["expected_content_sha256"] = json!({
        "type":"string","pattern":"^[0-9a-f]{64}$",
        "description":"Optional content digest of the original description and ordered images. Mismatch rejects with 409 before any write. See DESIGN.md for the exact SHA-256 layout; omit only for an unconditional raw patch. Null rejects."
    });
    let mut task = input.clone();
    task["required"] = json!([
        "id",
        "project_id",
        "title",
        "description",
        "images",
        "prerequisite_ids",
        "trigger_mode",
        "blocked_by",
        "model",
        "agent_id",
        "assigned_agent",
        "space_id",
        "space_name",
        "task_kind",
        "task_config",
        "subtasks",
        "subagents",
        "loop_progress",
        "elapsed_ms",
        "status",
        "execution_state",
        "execution_activity",
        "execution_error",
        "execution_output",
        "context_spaces",
        "native_source"
    ]);
    let context_reference = json!({
        "type":"object","additionalProperties":false,
        "required":["id","ordinal","numeral","name"],
        "properties":{
            "id":{"type":"string","format":"uuid"},
            "ordinal":{"type":"integer","minimum":1},
            "numeral":{"type":"string","minLength":1},
            "name":{"type":"string","minLength":1,"maxLength":200}
        }
    });
    let fields = task["properties"]
        .as_object_mut()
        .expect("schema properties");
    fields.insert("id".into(), json!({"type":"string","format":"uuid"}));
    fields.insert("blocked_by".into(), json!({
        "type":"array","items":{"type":"string","format":"uuid"},
        "maxItems":MAX_TASK_PREREQUISITES,"uniqueItems":true,"readOnly":true,
        "description":"Current unresolved prerequisite UUIDs, not a failure or authoring field. Empty for already Running or Done tasks: readiness gates new admission only. Only persisted Done satisfies prerequisites. Never copied as authority by duplication or import."
    }));
    fields.insert("assigned_agent".into(), json!({
        "oneOf":[{"type":"null"},managed_agent_schema()],
        "readOnly":true,
        "description":"Authoritative owner metadata, including archived paused metadata for deleted owners; null in Shared model agent mode. Retained assignment never grants admission to a retired owner. Not authoring input."
    }));
    fields.insert("space_id".into(), json!({"type":["string","null"]}));
    fields.insert("space_name".into(), json!({"type":["string","null"]}));
    // Observed native prompts retain their persisted text, not create-task input limits.
    fields.insert("description".into(), json!({"type":["string","null"]}));
    fields.insert("execution_activity".into(), json!({
        "type":["string","null"],"enum":["running","paused","waiting",null],"readOnly":true,
        "description":"Fresh live activity of this exact owned managed attempt, independent of project/agent playback permission and retained Doing/Running state. running means an actual model request or tool is in flight, including after Pause; paused means held at a boundary with no in-flight work; waiting means no current model/tool and no hold. Null means live evidence unavailable (including older backends), never inferred idle/running. Not authoring input; never persisted or revived by save/import."
    }));
    fields.insert("elapsed_ms".into(), json!({
        "type":["integer","null"],"minimum":0,"readOnly":true,
        "description":"Wall time of the latest managed non-loop admission, including waits. For native prompts, the journal span from the prompt to its latest observed assistant entry. Null when not observed, interrupted without a known end, or a loop (see loop_progress). Not authoring input."
    }));
    fields.insert("loop_progress".into(), json!({
        "type":["object","null"],"additionalProperties":false,"readOnly":true,
        "description":"Observed Agentic Loop attempt progress, never authoring input. iteration is the current admitted 1-based iteration, independent of child/subtask count; elapsed_ms is time counted by the existing loop deadline after its existing usage-wait exclusion. Live list snapshots update while running; durable iteration-boundary/final snapshots freeze after terminal outcome or restart. Null means no captured progress (including legacy tasks and unstarted loops), not proof of zero work. Fresh attempts and duplicates reset it; save/import retain historical evidence without execution authority.",
        "required":["iteration","elapsed_ms","iteration_elapsed_ms"],
        "properties":{
            "iteration":{"type":"integer","minimum":1,"maximum":65535},
            "elapsed_ms":{"type":"integer","minimum":0},
            "iteration_elapsed_ms":{"type":["integer","null"],"minimum":0,"description":"Portion of elapsed_ms since admission of this iteration, using the same clock. Null for legacy observations without an iteration boundary."}
        }
    }));
    fields.insert("native_source".into(), json!({
        "type":["object","null"],"additionalProperties":false,"readOnly":true,
        "description":"Null for managed tasks, whose authored titles are unchanged. Otherwise a read-only Herdr user-message observation: OMP Prompt - Nov 4, 14:32, or OMP Steering - Nov 4, 14:32 when steering is true (ASCII hyphen). Both use persisted native message creation time in the backend local timezone at projection: English short month, unpadded day, 24-hour HH:MM. Missing/invalid timestamps use the corresponding OMP Prompt/OMP Steering - time unavailable, never current time. Save/import preserves formatted titles and classification; live observations refresh legacy labels. Description is exact persisted message text (text blocks concatenate without added labels or attachment annotations); images retains attachments separately. Steering is independently visible in the existing observation boxes, not a new TaskKind or executable work; it follows its prompt group's execution evidence without gaining queue or native control authority. Active observations enter Doing immediately, never the managed queue. Delete removes only this Trackr observation and suppresses rediscovery; it never stops the native agent or alters Herdr history. Duplicate creates an independent managed Standard To-do from the saved text/images/model, including offline or archived observations, without native session state. Other task mutations remain prohibited. Offline means outcome unknown; archived save imports never resume original execution. todo is nullable read-only journal checklist evidence associated with this exact prompt; it grants no native editing or publication authority.",
        "required":["endpoint","workspace_durable_id","session_id","prompt_id","steering","parent_prompt_id","session_file","agent_id","tab_id","agent_name","agent_deleted","activity","diagnostic","todo"],
        "properties":{
            "endpoint":{"type":"string"},
            "workspace_durable_id":{"type":"string","format":"uuid"},
            "session_id":{"type":"string"},
            "prompt_id":{"type":"string"},
            "steering":{"type":"boolean","readOnly":true,"description":"True only for a persisted user-attributed user message explicitly captured with steering:true. Legacy snapshots missing this field deserialize as false: absence of captured classification, not inferred ordinary-prompt evidence. Always serialized; not an authoring field or control."},
            "parent_prompt_id":{"type":["string","null"],"readOnly":true,"description":"For steering, the nearest preceding non-steering native prompt entry ID on the same journal ancestry, including a managed prompt; null when none exists or for an ordinary prompt. This is not a Trackr Task UUID. Legacy snapshots missing this field deserialize as null (no captured parent classification). Always serialized; never creates execution authority."},
            "session_file":{"type":"string"},
            "agent_id":{"type":"string"},
            "tab_id":{"type":"string"},
            "agent_name":{"type":"string","description":"Native runtime label, not a second managed owner. Clients may display its exact corroborated same-project roster owner; native_source and read-only authority are unchanged."},
            "agent_deleted":{"type":"boolean","readOnly":true,"description":"Required native-owner deletion marker: omit its Agents roster row while retaining inspectable tasks, results and session history. Legacy persisted omission defaults false. Current reads derive tombstones scoped to endpoint/workspace/pane/tab/session_file; reusing a pane with a different journal is distinct. Not authorable."},
            "activity":{"type":"string","enum":["working","blocked","idle","offline","archived"]},
            "diagnostic":{"type":["string","null"]},
            "todo":{
                "type":["object","null"],"additionalProperties":false,"readOnly":true,
                "required":["generation_id","source_entry_id","phases"],
                "properties":{
                    "generation_id":{"type":"string","description":"Initializing native journal entry ID."},
                    "source_entry_id":{"type":"string","description":"Latest committed native journal entry ID."},
                    "phases":native_todo_phases_schema()
                }
            }
        }
    }));
    fields.insert("agent_binding".into(), json!({
        "type":["object","null"],"additionalProperties":false,
        "required":["agent_id","tab_id","name","model"],
        "description":"Exact task-owned native Herdr agent. Named roster identities remain independent even with identical models; tasks in Shared model agent mode reuse same-workspace/model ownership. Context isolation remains task-local.",
        "properties":{
            "agent_id":{"type":"string"},
            "tab_id":{"type":"string"},
            "name":{"type":"string"},
            "model":{"type":"string"}
        }
    }));
    fields.insert(
        "project_id".into(),
        json!({"type":"string","format":"uuid"}),
    );
    fields.insert(
        "status".into(),
        json!({"type":"string","enum":["todo","doing","done"]}),
    );
    fields.insert(
        "execution_state".into(),
        json!({"type":"string","enum":["idle","running","failed","succeeded"]}),
    );
    fields.insert("execution_error".into(), json!({"type":["string","null"]}));
    fields.insert(
        "subtasks".into(),
        json!({"type":"array","items":{"type":"string","minLength":1,"maxLength":128}}),
    );
    fields.insert("subagents".into(), json!({
        "type":"array","readOnly":true,
        "description":"Native child evidence for this parent, not roster membership or permission to dispatch. An empty array means no captured children.",
        "items":{"type":"object","additionalProperties":false,"required":["id","agent","task","status","result"],
            "properties":{"id":{"type":"string"},"agent":{"type":"string"},"task":{"type":"string"},
                "status":{"enum":["running","completed","failed","aborted","unknown"]},"result":{"type":["string","null"]}}}
    }));
    fields.insert("execution_output".into(), json!({"type":["string","null"]}));
    fields.insert(
        "context_spaces".into(),
        json!({"type":"array","items":context_reference.clone()}),
    );
    let context_space = json!({
        "type":"object","additionalProperties":false,
        "required":["id","ordinal","numeral","name","file_path","text","file_sha256","revision"],
        "properties":{
            "id":{"type":"string","format":"uuid"},
            "ordinal":{"type":"integer","minimum":1},
            "numeral":{"type":"string","minLength":1},
            "name":{"type":"string","minLength":1,"maxLength":200},
            "file_path":{"type":"string","minLength":1,"maxLength":4096},
            "text":{"type":"string","maxLength":262144},
            "file_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
            "revision":{"type":"integer","minimum":1}
        }
    });
    let afk_deletion = json!({
        "type":"object","additionalProperties":false,
        "required":["task","position","deleted_at_ms"],
        "properties":{
            "task":task,
            "position":{"type":"integer","minimum":0},
            "deleted_at_ms":{"type":"integer"}
        }
    });
    let task_status = json!({
        "type":"object",
        "oneOf":[
            task,
            {
                "type":"object","additionalProperties":false,"required":["deleted"],
                "properties":{"deleted":afk_deletion}
            }
        ]
    });
    let task_list = json!({
        "type":"object","additionalProperties":false,"required":["tasks","ordering_version","afk_deletions","default_model","managed_agents"],
        "properties":{
            "tasks":{"type":"array","items":task,"description":"Persisted mixed chronological order of managed tasks and read-only native observations. New ordinary native prompts follow completed/history observations and precede unfinished managed work, preserving older observed prompt order. Steering follows its observed or corroborated managed parent and earlier steering for that parent; it never becomes managed queued work."},
            "ordering_version":{"type":"integer","minimum":0},
            "managed_agents":{"type":"array","items":managed_agent_schema(),"description":"Nondeleted durable named managed roster in this project; creation provisions each identity's owned idle Herdr/OMP runtime before task assignment. Retired owner metadata remains task/history evidence, excluded from this roster and capacity."},
            "default_model":{"type":["string","null"],"description":"Preferred new-task selector from the latest existing managed agent-backed workspace task, independent of queue order. Native observations never set this default. Maps only openai-codex gpt-5.6-luna -> gpt-6-luna, gpt-5.6-sol/gpt-6-sol -> gpt-6.1-sol, gpt-5.6-terra/gpt-6-terra -> gpt-6.1-terra; all others stay exact. Null before the first managed model selection. Unavailable preferences remain visible; existing tasks, explicit input, edits and duplicates are never retargeted."},
            "afk_deletions":{"type":"array","items":afk_deletion}
        }
    });
    let image_import_input = json!({
        "type":"object","additionalProperties":false,"required":["paths"],
        "properties":{"paths":{"type":"array","minItems":1,"maxItems":MAX_TASK_IMAGES,
            "items":{"type":"string","minLength":1,"pattern":"\\S"},
            "description":"Explicit absolute regular local files on the backend host, in order. ~/ intentionally expands backend HOME; local file:// URLs are accepted. Relative paths, remote URLs and project selectors reject."}}
    });
    let image_import_output = json!({
        "type":"object","additionalProperties":false,"required":["images"],
        "properties":{"images":{"type":"array","minItems":1,"maxItems":MAX_TASK_IMAGES,"items":input["properties"]["images"]["items"].clone()}}
    });
    let mut tools = vec![
        json!({
            "name":"import_task_images",
            "description":"Atomically read 1..20 explicit absolute local image files from the backend host and return ordered OMP image content blocks preserving exact bytes. PNG/JPEG/GIF/WebP magic required, at most 10 MiB per image and 32 MiB decoded total. ~/ intentionally uses backend HOME; local file:// URLs are accepted. Relative paths reject. No URL fetching, writes, tasks, execution, project context or receipts.",
            "inputSchema":image_import_input,
            "outputSchema":image_import_output
        }),
        json!({
            "name":"list_task_goal_attempts",
            "description":"Read execution and goal history oldest first for one task in this project. report:null means no structured outcome, not failure before send or permission to replay. Inspect parent_attempt_id, checkpoint (pre_send, confirmed_failure, committed_action, unknown_dispatch, or null) and diagnostic_readback. diagnostic_scheduled permits only fresh read-only reconciliation. retry_scheduled and repair_scheduled identify same-owner work, not proof it ran. For prerequisite_wait, read each exact wait_prerequisite_ids task in this project. For waiting/escalated, read attempt-scoped recoveries and next_readback. Play does not answer decisions or repeat uncertain effects. This read grants no authority.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["task_id"],"properties":{"task_id":{"type":"string","format":"uuid"}}},
            "outputSchema":schemars::generate::SchemaSettings::draft2020_12()
                .with(|settings| settings.contract = schemars::generate::Contract::Serialize)
                .into_generator().into_root_schema_for::<crate::api::GoalAttemptList>()
        }),
        json!({
            "name":"create_task_list",
            "description":"Generate a task list from this project's workspace goals. Read get_project_goals first and supply its revision as expected_goals_revision. Nonblank text is saved verbatim before planning; blank requests fresh inference. Stale revisions conflict. For a project enrolled in a completion check, supply the unchanged goals at the bound revision. Use TASK_TRACKER_PROJECT_ID to pin the workspace; otherwise the backend uses its selected project.",
            "inputSchema":schemars::generate::SchemaSettings::draft2020_12()
                .with(|settings| settings.contract = schemars::generate::Contract::Deserialize)
                .into_generator().into_root_schema_for::<crate::types::CreateTaskList>(),
            "outputSchema":task_list
        }),
        json!({"name":"create_task","description":"Create a task and provision its assigned managed agent without starting execution. Provisioning a new private runtime requires the connected normal two-source Herdr viewer. trigger_mode is fifo (default), fifo_entry_connection_only_exit, connection_only_entry_fifo_exit or connection_only; null rejects. Entry without FIFO requires a selected saved Connection, never manual Doing or FIFO retry. A goal retry or changed-approach repair requires the same still-valid decision, choice and revision. Named agent_id inherits the exact assigned owner's model unless explicitly supplied identically; omitted/null agent_id selects Shared model agent and omitted/null model uses the documented default if available. Human-only and Ask User cannot use named assignment. Explicit native child definitions never dispatch during authoring. Todo phases/items run sequentially and require stable authored UUIDs. Allow up to 120 seconds; inspect the board before retrying an uncertain create.","inputSchema":{"type":"object","additionalProperties":false,"required":["task"],"properties":{"task":input}},"outputSchema":task}),
        json!({"name":"update_task","description":"Update a managed task in the configured project. Title is required; description omitted/null clears. trigger_mode uses all four serialized FIFO/Connection entry/exit combinations; omission preserves, null and active changes reject. Entry without FIFO requires a selected Connection. Edits to the prompt, owner, model, config, prerequisites, entry policy or context assignments invalidate a pending goal retry. prerequisite_ids omission preserves, [] clears, null rejects. Accept at most 64 unique ordinary tasks from this project; self, cycles and native references reject. blocked_by is read-only; each prerequisite needs nonfailed Done and, if reported, an achieved goal. Native observations reject. Omitted images and agent_id retain the current values; images [] or agent_id null explicitly clear those fields.","inputSchema":{"type":"object","additionalProperties":false,"required":["task_id","update"],"properties":{"task_id":{"type":"string","format":"uuid"},"update":update}},"outputSchema":task}),
        json!({"name":"list_tasks","description":"For live Context, native_source.occupancy_id must be non-null and match the scoped hierarchy occupancy; an old or unverified observation cannot identify the selected occupant. UI task numbers start at 1 within each resolved agent's FIFO order across statuses, including native observations and connection-only tasks; ownerless tasks form a separate sequence. Numbers repeat across agents and are not identifiers. UUIDs and the complete persisted list remain authoritative for API identity and reorder requests. Confirmed terminal native error/abort/length ends the turn as done/failed, not succeeded; inspect execution_error. Read an atomic scoped snapshot in persisted mixed chronological order: managed tasks and read-only Herdr prompt/steering observations with native_source provenance. New ordinary native prompts follow completed/history observations and precede unfinished managed work, preserving older observed prompt order. Steering follows its observed or corroborated managed parent and earlier steering for that parent, never becoming managed queued work. Each source always emits steering:boolean and parent_prompt_id:string|null; legacy missing fields load as false/null without inferred classification. Steering is a persisted user-attributed message explicitly marked steering:true; its parent is the nearest preceding non-steering native prompt entry ID on the same branch, including a managed prompt, not a Task UUID. Each steering has its own observed Task with exact description/images and OMP Steering timestamp title, never a new TaskKind or executable task. Observations never execute or own agents. native_source.todo contains nullable exact-prompt journal checklist evidence, not native editing/publication authority. subagents carries exact-parent native child identity, assignment, observed status and result; it never grants roster or execution authority. Includes exact managed agent bindings, default_model (managed tasks only), ordering_version and sanitized afk_deletions.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}},"outputSchema":task_list}),
        json!({"name":"duplicate_task","description":"Duplicate as fresh To-do and provision or reuse its exact-model workspace agent immediately, without starting playback. Managed tasks retain configuration/images/contexts, authored prerequisite_ids and trigger_mode, but not execution evidence, connections or connection admission grants. A duplicate with Connection-only entry requires its own selected traversal. blocked_by is recomputed. A native observation, including offline/archived saved prompts, creates an independent managed Standard fifo task from the exact persisted user-prompt description, images and model; no native_source, checklist/session state, execution history or authority over the original session is copied.","inputSchema":{"type":"object","additionalProperties":false,"required":["task_id"],"properties":{"task_id":{"type":"string","format":"uuid"}}},"outputSchema":task}),
        json!({"name":"reorder_tasks","description":"Reorder managed IDs in the persisted mixed order. Include every task ID exactly once, keep native observations at their absolute indices, and take expected_version from the same list_tasks snapshot. Omit lane_move for pure ordering. A non-null lane_move atomically assigns and positions one inactive managed agent task; its expected_agent_id must match (explicit null for unassigned), agent_id must identify a different named project owner, and model must be that owner's exact credential-available selector. Other managed IDs retain their relative order. No content/status overwrite, runtime handoff or partial reorder.","inputSchema":{"type":"object","additionalProperties":false,"required":["order"],"properties":{"order":{"type":"object","additionalProperties":false,"required":["expected_version","task_ids"],"properties":{"expected_version":{"type":"integer","minimum":0},"task_ids":{"type":"array","uniqueItems":true,"items":{"type":"string","format":"uuid"}},"lane_move":{"type":"object","additionalProperties":false,"required":["task_id","expected_agent_id","agent_id","model"],"properties":{"task_id":{"type":"string","format":"uuid"},"expected_agent_id":{"type":["string","null"],"format":"uuid"},"agent_id":{"type":"string","format":"uuid"},"model":{"type":"string"}}}}}}},"outputSchema":task_list}),
        json!({"name":"set_task_status","description":"Change a managed task using flat {task_id,status}. A held goal cannot be marked Done; an explicit per-task Doing can start a fresh cycle after waiting or escalation if entry rules permit. Connection-only entry rejects manual Doing (409): only a selected saved Connection authorizes an attempt. Explicit Todo/Doing requeue may authorize replacement of a deleted shared worker; Play cannot. Deleted named owners still require reassignment. Native observations reject before cancellation. New Doing rejects under maintenance. Otherwise Doing enables playback after safe preflight and cleanup. Limit 1 preserves legacy preemption; parallel mode preempts only same-owner conflicts, never unrelated owners. Capacity, barriers, paused targets, unmet prerequisites and quota/ownership conflicts reject before cleanup. Interrupted work returns to Todo/Idle next in line. Active human waits pause; AFK-eligible tasks return a deleted receipt. Already-active Doing is a no-op.","inputSchema":{"type":"object","additionalProperties":false,"required":["task_id","status"],"properties":{"task_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["todo","doing","done"]}}},"outputSchema":task_status}),
        json!({"name":"clean_up_completed_tasks","description":"Delete Done tasks across owners in one explicitly named project, including local native observations, which are suppressed without touching their Herdr journals. Leaves unfinished tasks and playback alone. Satisfied prerequisite links are detached atomically from surviving tasks; their other prerequisites and status are preserved. Reject if detaching a failed or unachieved prerequisite from a survivor, or on unresolved routing or uncertain runtime cleanup. Returns deleted_ids in board order; an empty list means no Done tasks. Never automatically replay an uncertain outcome.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":{"type":"string","format":"uuid"}}},"outputSchema":{"type":"object","additionalProperties":false,"required":["deleted_ids"],"properties":{"deleted_ids":{"type":"array","items":{"type":"string","format":"uuid"}}}}}),
    ];
    tools.extend(managed_agent_tools());
    tools.extend(native_agent_tools());
    tools.extend(context_tools(
        context_space,
        context_reference,
        task.clone(),
    ));
    if env::var_os(CONTEXT_GRANT_FILE).is_some() {
        tools.push(inspection_tool());
    }
    if env::var_os(CONTEXT_DRAFT_GRANT_FILE).is_some() {
        tools.extend(draft_tools());
    }
    tools.extend(connection_tools());
    tools.extend(usage_tools());
    tools.extend(project_save_tools());
    tools.extend(project_binding_tools());
    tools.extend(question_tools());
    tools.extend(todo_tools());
    tools.extend(screenshot_tools());
    let presence = json!({"type":"object","additionalProperties":false,"required":["mode"],"properties":{"mode":{"type":"string","enum":["active","afk"]}}});
    tools.push(json!({"name":"get_user_presence","description":"Read durable backend-wide Active/AFK mode. No project selector.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}},"outputSchema":presence}));
    tools.push(json!({"name":"set_user_presence","description":"Set durable global human availability. AFK deletes eligible ordinary Ask User and Prompt User to Complete Task tasks at execution after safe cleanup, without fabricated answers; other human gates defer and new Ask requests are suppressed. Active neither presses Play nor restores deleted tasks. No project selector.","inputSchema":{"type":"object","additionalProperties":false,"required":["presence"],"properties":{"presence":presence}},"outputSchema":presence}));
    let maintenance = json!({"type":"object","additionalProperties":false,"required":["operation_id"],"properties":{"operation_id":{"type":["string","null"],"format":"uuid"}}});
    let maintenance_request = json!({"type":"object","additionalProperties":false,"required":["operation_id"],"properties":{"operation_id":{"type":"string","format":"uuid"}}});
    tools.push(json!({"name":"get_queue_state","description":"Read the project's desired Play, active task IDs, admission diagnostics and idle_wait. For an observed wait, inspect its task_id, owner_id, stage and next_readback; read list_task_goal_attempts for that task in this project. Play is not permission to change owners, answer a decision or replay uncertain effects. Neither read grants admission.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}},"outputSchema":{"type":"object","required":["playing","active_task_ids","maintenance","usage","user_presence","error"],"properties":{
        "playing":{"type":"boolean"},"active_task_ids":{"type":"array","items":{"type":"string","format":"uuid"}},"maintenance":maintenance,"user_presence":presence,"usage":{"type":"object"},"error":{"type":["string","null"]},
        "idle_wait":{"type":"object","additionalProperties":false,"required":["task_id","owner_id","stage","since_ms","next_readback"],"properties":{"task_id":{"type":"string","format":"uuid"},"owner_id":{"type":["string","null"],"format":"uuid"},"stage":{"type":"string"},"since_ms":{"type":"integer","minimum":0},"next_readback":{"type":"string"}}}
    }}}));
    tools.push(json!({"name":"get_maintenance","description":"Read durable backend-wide admission-only maintenance ownership. Current work can finish; queued work waits. Play is desired intent, not a bypass. No project selector.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}},"outputSchema":maintenance}));
    tools.push(json!({"name":"acquire_maintenance","description":"Persist and fence admission-only maintenance for the exact operation UUID before acknowledgement. Same-owner replay is safe; another owner conflicts. Does not pause active turns or change Play/Pause intent. No project selector.","inputSchema":maintenance_request,"outputSchema":maintenance}));
    tools.push(json!({"name":"release_maintenance","description":"Release only the exact operation UUID's maintenance hold; another owner conflicts, already-clear release is idempotent. Eligible dispatch wakes without fabricating Play or retrying failed tasks. No project selector.","inputSchema":maintenance_request,"outputSchema":maintenance}));
    tools
}

fn screenshot_tools() -> Vec<Value> {
    let empty = json!({"type":"object","additionalProperties":false,"properties":{}});
    let owner = json!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["kind","id"],"properties":{"kind":{"const":"managed"},"id":{"type":"string","format":"uuid"}}},
        {"type":"object","additionalProperties":false,"required":["kind","pane_id","workspace_id","tab_id","expected_name"],"properties":{"kind":{"const":"native"},"pane_id":{"type":"string"},"workspace_id":{"type":"string"},"tab_id":{"type":"string"},"expected_name":{"type":"string"}}}
    ]});
    let prompt = json!({"type":"object","additionalProperties":false,"required":["project_id","owner"],"properties":{"project_id":{"type":"string","format":"uuid"},"owner":owner}});
    let output = json!({"type":"object","additionalProperties":false,"required":["directory","armed","archived_count","pending_prompt"],"properties":{"directory":{"type":"string"},"armed":{"type":"array","items":{"type":"string"}},"archived_count":{"type":"integer","minimum":0},"pending_prompt":{"type":["string","null"],"format":"uuid"}}});
    vec![
        json!({"name":"get_screenshots","description":"Read backend-workdir/Screenshots Armed PNG filenames, Archived count and nullable unresolved prompt. Native paste receipts finish archiving their exact batch. Application-wide storage; no project scope override.","inputSchema":empty,"outputSchema":output}),
        json!({"name":"take_screenshot","description":"Explicitly capture the entire Wayland output layout with grim at native default resolution, without cropping or resizing, into Screenshots/Armed. Requires grim and Wayland screencopy; no automatic capture, desktop bindings, project or selected-agent fallback.","inputSchema":empty,"outputSchema":output}),
        json!({"name":"prompt_agent_with_screenshots","description":"Paste Armed PNGs as one image-only native user prompt to the explicitly chosen project owner, then archive that accepted batch. Managed UUID resolves only one exact owned live runtime; native owner requires exact pane/workspace/tab/name guards. Requires matching Screenshots connector, image-capable model and empty composer. At most 20 PNGs, 10 MiB each/32 MiB total; originals are not resized. No task/model/playback change. Rejection stays Armed; unknown outcomes fence another prompt without replay. project_id is required, never inferred from MCP configuration.","inputSchema":prompt,"outputSchema":output}),
        json!({"name":"clear_screenshots","description":"Move every Armed PNG to Archived without deleting images or prompting an agent. Never overwrite archived filenames. Application-wide; no project scope override.","inputSchema":empty,"outputSchema":output}),
    ]
}

async fn screenshot_request(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let request = if name == "prompt_agent_with_screenshots" {
        let input: crate::screenshots::ScreenshotPrompt =
            serde_json::from_value(Value::Object(arguments.clone()))
                .map_err(|error| format!("Invalid screenshot target: {error}"))?;
        client
            .post(format!("{base}/api/screenshots/prompt"))
            .json(&input)
    } else {
        if !arguments.is_empty() {
            return Err("This screenshot action takes no arguments or project scope.".into());
        }
        match name {
            "get_screenshots" => client.get(format!("{base}/api/screenshots")),
            "take_screenshot" => client
                .post(format!("{base}/api/screenshots/take"))
                .json(&json!({})),
            "clear_screenshots" => client
                .post(format!("{base}/api/screenshots/clear"))
                .json(&json!({})),
            _ => return Err(format!("Unknown tool: {name}")),
        }
    };
    request
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(transport_error)
}

fn managed_agent_schema() -> Value {
    json!({
        "type":"object","additionalProperties":false,
        "required":["id","project_id","name","model","color","paused"],
        "properties":{
            "id":{"type":"string","format":"uuid"},
            "project_id":{"type":"string","format":"uuid"},
            "name":{"type":"string","minLength":1,"maxLength":100},
            "model":{"type":"string","pattern":"^[^/\\s]+/\\S+$","description":"Current exact selected model, synchronized bidirectionally with the owned Herdr/OMP session. Native /model changes reach roster polling while idle or active; unfinished owned tasks follow, completed history and in-flight call provenance do not change."},
            "color":{"type":"string","pattern":"^#[0-9a-f]{6}$"},
            "paused":{"type":"boolean","description":"Durable named-agent pause intent; false permits execution only when project playback and quota also permit it."}
        }
    })
}

fn managed_agent_tools() -> Vec<Value> {
    let id = json!({"type":"string","format":"uuid"});
    let scope = json!({"type":"string","format":"uuid","description":"Optional explicit project scope; otherwise configured TASK_TRACKER_PROJECT_ID or selected project."});
    let edit = json!({
        "type":"object","additionalProperties":false,"required":["name","color","model"],
        "properties":{
            "name":{"type":"string","minLength":1,"maxLength":100,"description":"Trimmed name; internal control characters reject."},
            "color":{"type":"string","pattern":"^#[0-9a-f]{6}$"},
            "model":{"type":"string","pattern":"^[^/\\s]+/\\S+$","description":"Required exact credential-available provider/model selector; never silently trimmed or upgraded."}
        }
    });
    let create = edit.clone();
    let by_id = json!({"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":id,"project_id":scope}});
    let agent = managed_agent_schema();
    vec![
        json!({"name":"list_managed_agents","description":"List nondeleted durable named managed roster identities in the addressed project, including unassigned identities provisioned with an owned idle Herdr/OMP runtime at creation. Confirmed absent owners, including legacy orphans without a runtime, retire without relaunch. Failed inventory reads do not prove absence. Retired metadata remains historical, never roster capacity or assignment eligibility. Native hierarchy agents are a separate API.","inputSchema":{"type":"object","additionalProperties":false,"properties":{"project_id":scope}},"outputSchema":{"type":"object","additionalProperties":false,"required":["agents"],"properties":{"agents":{"type":"array","items":agent}}}}),
        json!({"name":"get_managed_agent","description":"Read one named roster identity in the addressed project. Stale and cross-project IDs reject with 404.","inputSchema":by_id,"outputSchema":agent}),
        json!({"name":"create_managed_agent","description":"Create an independent durable owner with exact available model, name and color (HTTP 201). Paired creation requires the connected normal two-source Herdr viewer. Paired installations require an Editable workspace (409 for legacy). A full project roster returns 409 managed_agent_conflict before model discovery. Herdr receives the configured name without prefix, suffix or word splitting. Installed Herdr rejects duplicate live names globally: surface the collision, never invent a suffix or adopt an existing agent. UUID ownership and retained metadata never merge by name. Native /exit or closing the exact owned Herdr agent retires that owner instead of restarting it. An unreachable server, changed source, or incomplete identity is not proof of deletion. Failures and unknown outcomes require readback.","inputSchema":{"type":"object","additionalProperties":false,"required":["agent"],"properties":{"agent":create,"project_id":scope}},"outputSchema":agent}),
        json!({"name":"update_managed_agent","description":"Replace required name, color and exact credential-available model (HTTP 200), including during active managed execution. A confirmed model switch applies to subsequent model boundaries while retaining current-call provenance, owner identity, pause state, existing native process/session/conversation/context and past execution evidence; no replacement agent or new session is created. Assigned ordinary work follows the owner's model; explicit specialist models remain separate. Task-reassignment safety remains unchanged. Backend/native confirmation precedes successful model-change acknowledgement; errors and unknown outcomes are not success.","inputSchema":{"type":"object","additionalProperties":false,"required":["id","agent"],"properties":{"id":id,"agent":edit,"project_id":scope}},"outputSchema":agent}),
        json!({"name":"control_managed_agent","description":"Set durable permission for one named agent (HTTP 200, paused = !playing). Agent Play still requires project Play and never clears project Pause or quota holds. Agent Pause prevents new admission and holds active managed turns at model/tool boundaries without cancellation. Default limit 1 waits behind an ordinary paused FIFO head, but a paused named owner's pending goal retry or repair may yield the free slot to independent eligible work. Prerequisites and ordered barriers remain in force; no owner is substituted. Limits 2..16 permit independent ready owners while same-owner work stays serial. Shared/native agents and operation-local Connection judges are unchanged. Stale/cross-project IDs reject with 404.","inputSchema":{"type":"object","additionalProperties":false,"required":["id","control"],"properties":{"id":id,"control":{"type":"object","additionalProperties":false,"required":["playing"],"properties":{"playing":{"type":"boolean"}}},"project_id":scope}},"outputSchema":agent}),
        json!({"name":"delete_managed_agent","description":"Force-delete an exact roster owner (HTTP 204, null result), regardless of activity, Pause or task/history references. Cancel/drain its execution and clean exact owned native runtimes. Preserve tasks, results and conversations under a paused nonadmissible tombstone excluded from lists, capacity, new assignments and automatic reconciliation. Retained tasks require explicit reassignment and cannot restore/replay the deleted owner. Unrelated owners and panes are untouched. Unreachable/unknown cleanup is not success. Stale/cross-project IDs reject with 404.","inputSchema":by_id,"outputSchema":{"type":"null"}}),
    ]
}

async fn managed_agent_request(
    client: &reqwest::Client,
    base_url: &str,
    project_id: Option<Uuid>,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "list_managed_agents" => &[],
        "get_managed_agent" | "delete_managed_agent" => &["id"],
        "create_managed_agent" => &["agent"],
        "update_managed_agent" => &["id", "agent"],
        "control_managed_agent" => &["id", "control"],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if arguments
        .keys()
        .any(|key| key != "project_id" && !fields.contains(&key.as_str()))
        || fields.iter().any(|key| !arguments.contains_key(*key))
    {
        return Err(format!(
            "Expected {} and optional project_id",
            fields.join(", ")
        ));
    }
    let uuid = |key: &str| -> Result<Uuid, String> {
        arguments[key]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| format!("{key} must be a UUID"))
    };
    let project_id = if arguments.contains_key("project_id") {
        Some(uuid("project_id")?)
    } else {
        project_id
    };
    let path = if fields.contains(&"id") {
        format!("{base_url}/api/managed-agents/{}", uuid("id")?)
    } else {
        format!("{base_url}/api/managed-agents")
    };
    let request = match name {
        "list_managed_agents" | "get_managed_agent" => client.get(path),
        "delete_managed_agent" => client.delete(path),
        "create_managed_agent" => client
            .post(path)
            .json(&nested_input(arguments.get("agent"), "agent")?),
        "update_managed_agent" => client
            .put(path)
            .json(&nested_input(arguments.get("agent"), "agent")?),
        "control_managed_agent" => {
            let control: crate::types::ControlManagedAgent =
                serde_json::from_value(arguments["control"].clone())
                    .map_err(|error| format!("Invalid control: {error}"))?;
            client.post(format!("{path}/playback")).json(&control)
        }
        _ => unreachable!(),
    };
    with_project_scope(request, name, project_id)
        .send()
        .await
        .map_err(transport_error)
}

fn native_scope_property() -> Value {
    json!({"type":"string","format":"uuid","description":"Explicit project UUID, overriding the MCP process pin. Without either, reads use the historical primary; raw creates reject in coexistence."})
}

async fn native_source_request(
    client: &reqwest::Client,
    base: &str,
    pinned: Option<Uuid>,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let (path, body) = match name {
        "get_hierarchy" => ("/api/hierarchy", None),
        "list_workspaces" => ("/api/spaces", None),
        "list_models" => ("/api/models", None),
        "create_native_tab" => ("/api/hierarchy/tabs", Some("tab")),
        "create_native_agent" => ("/api/hierarchy/agents", Some("agent")),
        _ => return Err("Unknown native source tool".into()),
    };
    if args.keys().any(|key| key != "project_id" && Some(key.as_str()) != body) {
        return Err("Unknown native source tool argument".into());
    }
    let project_id = match args.get("project_id") {
        Some(value) => Some(Uuid::parse_str(value.as_str().ok_or("project_id must be UUID")?)
            .map_err(|_| "project_id must be UUID")?),
        None => pinned,
    };
    let url = format!("{base}{path}");
    let mut request = match body {
        Some(key) => client.post(url).json(args.get(key).ok_or_else(|| format!("Missing {key}"))?),
        None => client.get(url),
    };
    if let Some(id) = project_id {
        request = request.query(&[("project_id", id)]);
    }
    request.send().await.map_err(transport_error)
}

fn native_agent_tools() -> Vec<Value> {
    let mut input = json!({
        "type":"object","additionalProperties":false,
        "required":["project_id","id","workspace_id","tab_id","expected_name"],
        "properties":{
            "project_id":{"type":"string","format":"uuid","description":"Required explicit project scope; never inferred from selection or environment."},
            "id":{"type":"string","minLength":1,"description":"Exact opaque native pane ID from live hierarchy or scoped historical native_source, not a managed roster UUID."},
            "workspace_id":{"type":"string","description":"Exact workspace ID from the same scoped ownership evidence."},
            "tab_id":{"type":"string","description":"Exact tab ID from the same scoped ownership evidence."},
            "expected_name":{"type":"string","description":"Exact witnessed native name; stale identity guards reject rather than retarget."}
        }
    });
    let occupancy = json!({"type":"string","format":"uuid",
        "description":"Retain occupancy_id from the originally selected hierarchy row; never replace it with submit-time lookup."});
    let mut delete = input.clone();
    delete["properties"]["expected_occupancy_id"] = occupancy.clone();
    input["properties"]["expected_occupancy_id"] = occupancy;
    input["required"].as_array_mut().unwrap().push(json!("expected_occupancy_id"));
    let focus = input.clone();
    input["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("name"));
    input["properties"]["name"] = json!({"type":"string","minLength":1,"maxLength":512,"description":"Exactly trimmed new name, no control characters; preserved without normalization."});
    let string = json!({"type":"string"});
    let hierarchy = json!({
        "type":"object","additionalProperties":false,
        "required":["workspaces","tabs","panes","agents","focused_agent_id"],
        "properties":{
            "focused_agent_id":{"type":["string","null"],"readOnly":true,"description":"Exact focused live agent pane, or null when native focus is not on a visible agent."},
            "workspaces":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","name","endpoint","server_incarnation"],"properties":{"id":string,"name":string,"endpoint":string,"server_incarnation":string}}},
            "tabs":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","workspace_id","name"],"properties":{"id":string,"workspace_id":string,"name":string}}},
            "panes":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","workspace_id","tab_id","name"],"properties":{"id":string,"workspace_id":string,"tab_id":string,"name":string}}},
            "agents":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","workspace_id","tab_id","pane_id","name","managed_agent_id","native_mutable","context_eligible","occupancy_id"],"properties":{"id":string,"workspace_id":string,"tab_id":string,"pane_id":string,"name":string,"managed_agent_id":{"type":["string","null"],"format":"uuid","readOnly":true},"native_mutable":{"type":"boolean","readOnly":true,"description":"Direct guarded rename eligibility; not deletion eligibility."},"context_eligible":{"type":"boolean","default":false,"readOnly":true,"description":"Native Context picker only: exact current occupation registered as a Trackr native Context owner in its bound project. Absent on older backends means false. Neither an inspection nor an edit grant; named managed owners use separate roster rules."},"occupancy_id":{"type":["string","null"],"format":"uuid","readOnly":true,"description":"Exact live native occupancy; null means no live rename/delete authority."}}}}
        }
    });
    vec![
        json!({"name":"get_hierarchy","description":"Read the addressed native workspace hierarchy and focused_agent_id without moving focus. Without project scope reads the historical primary. A bare Herdr agent remains in the hierarchy with context_eligible:false; a native Context picker requires the exact registered occupation.","inputSchema":{"type":"object","additionalProperties":false,"properties":{"project_id":native_scope_property()}},"outputSchema":hierarchy}),
        json!({"name":"create_native_tab","description":"Create a no-focus tab in an exact verified workspace, inheriting its cwd. In coexistence supply project_id or pin the process to the owning project.","inputSchema":{"type":"object","additionalProperties":false,"required":["tab"],"properties":{"project_id":native_scope_property(),"tab":{"type":"object","additionalProperties":false,"required":["name","workspace_id"],"properties":{"name":string,"workspace_id":string}}}},"outputSchema":hierarchy}),
        json!({"name":"create_native_agent","description":"Start a bare native agent in the verified workspace pane using an exact credential-available model. Paired creation requires the connected normal two-source Herdr viewer. In coexistence supply project_id or pin to the owning Editable project; a legacy project returns 409. Does not enroll an editor owner or migrate an existing agent.","inputSchema":{"type":"object","additionalProperties":false,"required":["agent"],"properties":{"project_id":native_scope_property(),"agent":{"type":"object","additionalProperties":false,"required":["name","pane_id","model"],"properties":{"name":string,"pane_id":string,"model":string}}}},"outputSchema":hierarchy}),
        json!({"name":"focus_native_agent","description":"Focus the exact live occupancy selected in the guarded project workspace, including named managed and shared runtimes. Retain expected_occupancy_id from the original selection; Herdr compares it and the name atomically. No input, playback change or unguarded fallback. Returns the confirmed annotated hierarchy. On an uncertain result read get_hierarchy; do not retry automatically.","inputSchema":focus,"outputSchema":hierarchy}),
        json!({"name":"update_native_agent","description":"Rename a live native agent in place. Keep expected_occupancy_id from the originally selected row; Herdr rechecks it atomically with the name. Stale, historical, managed/shared and unverified occupancies reject. Preserves the process/session/conversation without managed adoption or model/color/playback edits. Unknown outcomes require hierarchy readback, never automatic retry.","inputSchema":input,"outputSchema":hierarchy}),
        json!({"name":"delete_native_agent","description":"Force-delete the exact originally selected native occupancy INCLUDING ACTIVE WORK. Supply expected_occupancy_id for a live target; omission is only for authenticated historical absence and never closes a live pane. Queue-resolves exact managed/shared slots; preserves task and session history and prevents automatic replacement of deleted shared-worker tasks. An empty no-focus Terminal tab preserves the workspace before a final-pane close. Unreachable is not absent; unknown outcomes require readback, never automatic retry.","inputSchema":delete,"outputSchema":hierarchy}),
    ]
}

async fn native_agent_request(
    client: &reqwest::Client,
    base_url: &str,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "update_native_agent" => &[
            "project_id",
            "id",
            "workspace_id",
            "tab_id",
            "expected_name",
            "expected_occupancy_id",
            "name",
        ],
        "focus_native_agent" => &["project_id", "id", "workspace_id", "tab_id", "expected_name", "expected_occupancy_id"],
        "delete_native_agent" => &[
            "project_id",
            "id",
            "workspace_id",
            "tab_id",
            "expected_name",
        ],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if fields.iter().any(|key| !arguments.contains_key(*key))
        || arguments.keys().any(|key| {
            !fields.contains(&key.as_str()) && !(name == "delete_native_agent" && key == "expected_occupancy_id")
        })
    {
        return Err(format!("Expected exactly {}", fields.join(", ")));
    }
    let project_id = arguments["project_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| "project_id must be a UUID".to_owned())?;
    let id = arguments["id"]
        .as_str()
        .filter(|id| !id.is_empty() && !matches!(*id, "." | ".."))
        .ok_or_else(|| "id must be an exact native pane ID".to_owned())?;
    let mut url = reqwest::Url::parse(base_url).map_err(|_| "Invalid API URL".to_owned())?;
    url.path_segments_mut()
        .map_err(|()| "API URL cannot contain a hierarchy path".to_owned())?
        .extend(["api", "hierarchy", "agents", id]);
    let mut body = arguments.clone();
    body.remove("project_id");
    body.remove("id");
    let request = if name == "update_native_agent" {
        let update: crate::types::UpdateNativeAgent =
            serde_json::from_value(Value::Object(body))
                .map_err(|error| format!("Invalid native agent update: {error}"))?;
        client.put(url).json(&update)
    } else if name == "focus_native_agent" {
        let focus: crate::types::FocusNativeAgent = serde_json::from_value(Value::Object(body))
            .map_err(|error| format!("Invalid native agent focus: {error}"))?;
        url.path_segments_mut().map_err(|()| "Invalid API URL".to_owned())?.push("focus");
        client.post(url).json(&focus)
    } else {
        let occupancy = body.remove("expected_occupancy_id").map(|value| {
            value.as_str().and_then(|id| Uuid::parse_str(id).ok()).ok_or("expected_occupancy_id must be a UUID")
        }).transpose()?;
        let target: crate::types::NativeAgentTarget =
            serde_json::from_value(Value::Object(body))
                .map_err(|error| format!("Invalid native agent target: {error}"))?;
        let request = client.delete(url).query(&target);
        if let Some(occupancy) = occupancy {
            request.query(&[("expected_occupancy_id", occupancy)])
        } else {
            request
        }
    };
    with_project_scope(request, name, Some(project_id))
        .send()
        .await
        .map_err(transport_error)
}

fn project_schema() -> Value {
    let nullable = json!({"type":["string","null"]});
    json!({"type":"object","additionalProperties":false,"required":["id","name","max_parallel_tasks","max_agents","workspace_binding"],"properties":{
        "id":{"type":"string","format":"uuid"},"name":{"type":"string"},
        "max_parallel_tasks":{"type":"integer","minimum":1,"maximum":16,"description":"Intentional default 1 preserves serial admission; 2..16 permits independent ordinary owners."},
        "max_agents":{"type":"integer","minimum":1,"maximum":65535,"description":"Managed roster capacity; intentional project default 16, independent of task concurrency."},
        "workspace_binding":{"type":"object","additionalProperties":false,
            "required":["status","revision","endpoint","server_incarnation","workspace_id","durable_id","cwd","observed_name","error","candidates","operation"],
            "properties":{"status":{"enum":["unbound","ready","disconnected","missing","conflict","uncertain","reconnect_required"]},
                "revision":{"type":"integer","minimum":0},"endpoint":nullable,"server_incarnation":nullable,
                "workspace_id":nullable,"durable_id":{"type":["string","null"],"format":"uuid"},"cwd":nullable,"observed_name":nullable,"error":nullable,
                "candidates":{"type":"array","items":{"type":"string"}},
                "operation":{"oneOf":[{"type":"null"},{"type":"object","additionalProperties":false,
                    "required":["operation_id","kind","state","error"],"properties":{"operation_id":{"type":"string","format":"uuid"},
                    "kind":{"type":"string"},"state":{"enum":["pending","completed","failed","uncertain"]},"error":nullable}}]}}}
    }})
}

fn project_binding_tools() -> Vec<Value> {
    let uuid = json!({"type":"string","format":"uuid"});
    let revision = json!({"type":"integer","minimum":0});
    let create = json!({"type":"object","additionalProperties":false,"required":["operation_id"],
        "properties":{"name":{"type":["string","null"],"minLength":1,"maxLength":100,"description":"Omit or use null to allocate Workspace N."},"operation_id":uuid}});
    let rename = json!({"type":"object","additionalProperties":false,"required":["name","expected_binding_revision","operation_id"],
        "properties":{"name":{"type":"string","minLength":1,"maxLength":100},"expected_binding_revision":revision,"operation_id":uuid}});
    let goals_text = json!({"type":"string","maxLength":crate::types::MAX_PROJECT_GOALS_CHARS});
    let goals_result = json!({"type":"object","additionalProperties":false,"required":["goals","revision"],
        "properties":{"goals":goals_text,"revision":revision}});
    let check_result = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.contract = schemars::generate::Contract::Serialize)
        .into_generator().into_root_schema_for::<crate::types::CompletionCheckState>();
    let candidate = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator().subschema_for::<crate::types::SubmitCompletionCandidate>();
    let listing = json!({"type":"object","required":["projects","selected_project_id"],"properties":{"projects":{"type":"array","items":project_schema()},"selected_project_id":{"type":["string","null"],"format":"uuid"}}});
    vec![
        json!({"name":"list_workspaces","description":"Read native workspace identities and source metadata, excluding Trace Helper. With project scope returns only that workspace; without scope reads the historical primary.","inputSchema":{"type":"object","additionalProperties":false,"properties":{"project_id":native_scope_property()}},"outputSchema":{"type":"object","required":["spaces"],"properties":{"spaces":{"type":"array","items":{"type":"object","required":["id","name","endpoint","server_incarnation"],"properties":{"id":{"type":"string"},"name":{"type":"string"},"endpoint":{"type":"string"},"server_incarnation":{"type":"string"}}}}}}}),
        json!({"name":"list_projects","description":"Read durable projects and their workspace state without focusing Herdr; an empty session has no selected project.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}},"outputSchema":listing}),
        json!({"name":"create_project","description":"Create a project and one no-focus workspace on the installation-selected source: Editable in coexistence, otherwise the sole source. Creating an empty workspace does not require an open Herdr viewer. No source selector or fallback. Omitted/null name allocates Workspace N. Retain the exact operation_id and name for retries; never repeat an unknown outcome with a fresh UUID.","inputSchema":{"type":"object","additionalProperties":false,"required":["project"],"properties":{"project":create}},"outputSchema":project_schema()}),
        json!({"name":"get_project_native_source","description":"Read a project's enrolled native source and editor capability. An unbound project in coexistence has no source to report (409). Not an edit grant: Editable requires fresh live owner attestation. No selected-project fallback.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},"outputSchema":{"type":"object","additionalProperties":false,"required":["source","editor","private_creation_enabled"],"properties":{"source":{"type":"string","enum":["legacy","private_editor","single"]},"editor":{"type":"string","enum":["not_instrumented","requires_live_attestation"]},"private_creation_enabled":{"type":"boolean"}}}}),
        json!({"name":"rename_project","description":"Revision-checked no-focus project/workspace rename; never changes configured cwd or session ownership.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","update"],"properties":{"project_id":uuid,"update":rename}},"outputSchema":project_schema()}),
        json!({"name":"get_project_goals","description":"Read optional plain-text workspace goals and their independent revision. Explicit project only.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},"outputSchema":goals_result}),
        json!({
            "name":"get_project_goals_review",
            "description":"Read this explicit project's current goals revision and any required decision. A null reason and decision_required:false mean no pending decision. This read never resolves a decision or presses Play.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},
            "outputSchema":schemars::generate::SchemaSettings::draft2020_12()
                .with(|settings| settings.contract = schemars::generate::Contract::Serialize)
                .into_generator().into_root_schema_for::<crate::types::WorkspaceGoalReview>()
        }),
        json!({
            "name":"get_completion_check",
            "description":"Read the trusted completion criteria, current candidate SHA-256, check status and findings for an explicit project. Does not run a check.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},
            "outputSchema":check_result
        }),
        json!({
            "name":"submit_completion_candidate",
            "description":"Submit the immutable digest of an artifact in the checker's store. Read get_completion_check first and send its goals_revision and candidate_sha256 as the expected values (explicit null for no candidate). Stale or unconfigured writes conflict. Does not accept a verdict, enroll a checker or press Play.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","candidate"],"properties":{"project_id":uuid,"candidate":candidate}},
            "outputSchema":check_result
        }),
        json!({"name":"set_project_goals","description":"Replace plain-text workspace goals verbatim at the observed revision. Blank requests fresh inference from the task graph. For a pending decision, use its revision and submit substantively rewritten goals or empty text for Auto-fill. Stale writes and all writes to a project enrolled in a completion check conflict. Never presses Play.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","update"],"properties":{"project_id":uuid,"update":{"type":"object","additionalProperties":false,"required":["goals","expected_revision"],"properties":{"goals":goals_text,"expected_revision":revision}}}},"outputSchema":goals_result}),
        json!({"name":"control_project_parallelism","description":"Set ordinary concurrency even while ordinary, routing, list or cleanup ownership is active: intentional default 1 is serial; 2..16 admits independent ready owners by persisted priority. Raising admits eligible work when same-owner, physical-agent, prerequisite and exclusive human/routing barriers permit. Lowering below active count holds only new admissions, never cancels or restarts running work. Never presses Play or clears Pause; named-agent Pause holds only that owner in parallel mode. Project identity, pending-write and unknown-outcome fences still apply. Explicit path id only, not configured project scope.","inputSchema":{"type":"object","additionalProperties":false,"required":["id","control"],"properties":{"id":uuid,"control":{"type":"object","additionalProperties":false,"required":["max_parallel_tasks"],"properties":{"max_parallel_tasks":{"type":"integer","minimum":1,"maximum":16}}}}},"outputSchema":project_schema()}),
        json!({"name":"control_project_agent_limit","description":"Set managed roster capacity, independent of task concurrency and playback. Project default 16; explicit integer limit required. Reductions below current roster and creation at capacity reject atomically with 409. Existing agents/tasks are preserved. Explicit path id only.","inputSchema":{"type":"object","additionalProperties":false,"required":["id","control"],"properties":{"id":uuid,"control":{"type":"object","additionalProperties":false,"required":["max_agents"],"properties":{"max_agents":{"type":"integer","minimum":1,"maximum":65535}}}}},"outputSchema":project_schema()}),
        json!({"name":"delete_project","description":"Delete this project and its matching native workspace after owned-work cleanup, retaining history. A project enrolled in a completion check rejects deletion before cleanup or close. Otherwise the last project may be deleted; returns remaining projects and nullable selection. After an unknown outcome, inspect membership before another request.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},"outputSchema":listing}),
        json!({"name":"reconcile_project","description":"After restoring the exact configured directory, reconcile its durable workspace identity. A safely closed queue can reopen paused. Exact Ready readback wakes an existing actor for guarded attempt reconciliation; the wake is not watchdog evidence and does not change Play/Pause intent or release holds. No workspace recreation, name-based adoption or retry authorization. Unknown outcomes remain quarantined.","inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},"outputSchema":project_schema()}),
    ]
}

async fn project_binding_request(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let allowed: &[&str] = match name {
        "list_projects" => &[],
        "create_project" => &["project"],
        "rename_project" | "set_project_goals" => &["project_id", "update"],
        "submit_completion_candidate" => &["project_id", "candidate"],
        "control_project_parallelism" | "control_project_agent_limit" => &["id", "control"],
        "delete_project" | "reconcile_project" | "get_project_native_source"
        | "get_project_goals" | "get_project_goals_review" | "get_completion_check" => &["project_id"],
        _ => return Err("Unknown project tool".into()),
    };
    if allowed.iter().any(|key| !args.contains_key(*key)) || args.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("Expected arguments: {}", allowed.join(", ")));
    }
    let id = if allowed.contains(&"project_id") {
        Some(
            Uuid::parse_str(
                args["project_id"]
                    .as_str()
                    .ok_or("project_id must be UUID")?,
            )
            .map_err(|_| "project_id must be UUID")?,
        )
    } else {
        None
    };
    let request = match name {
        "list_projects" => client.get(format!("{base}/api/projects")),
        "get_project_native_source" => client.get(format!("{base}/api/project-native-source")).query(&[("project_id", id.unwrap())]),
        "create_project" => client.post(format!("{base}/api/projects")).json(&args["project"]),
        "rename_project" => client
            .patch(format!("{base}/api/projects/{}", id.unwrap()))
            .json(&args["update"]),
        "get_project_goals" => client.get(format!("{base}/api/projects/{}/goals", id.unwrap())),
        "get_project_goals_review" => client.get(format!("{base}/api/projects/{}/goals/review", id.unwrap())),
        "get_completion_check" => client.get(format!("{base}/api/projects/{}/completion-check", id.unwrap())),
        "submit_completion_candidate" => client
            .put(format!("{base}/api/projects/{}/completion-check/candidate", id.unwrap()))
            .json(&args["candidate"]),
        "set_project_goals" => {
            crate::types::validate_authoring_scope("UpdateProjectGoals", &args["update"])
                .map_err(|error| error.to_string())?;
            let input = crate::types::UpdateProjectGoals::deserialize(&args["update"])
                .map_err(|error| format!("Invalid goals update: {error}"))?;
            crate::types::validate_project_goals(&input.goals).map_err(|error| error.to_string())?;
            client.put(format!("{base}/api/projects/{}/goals", id.unwrap())).json(&input)
        }
        "delete_project" => client.delete(format!("{base}/api/projects/{}", id.unwrap())),
        "reconcile_project" => client
            .post(format!("{base}/api/projects/{}/reconcile", id.unwrap()))
            .json(&json!({})),
        "control_project_parallelism" => {
            let id = Uuid::parse_str(args["id"].as_str().ok_or("id must be UUID")?)
                .map_err(|_| "id must be UUID")?;
            let control: crate::types::ProjectParallelism =
                serde_json::from_value(args["control"].clone())
                    .map_err(|error| format!("Invalid control: {error}"))?;
            control.validate().map_err(|error| error.to_string())?;
            client
                .put(format!("{base}/api/projects/{id}/parallelism"))
                .json(&control)
        }
        "control_project_agent_limit" => {
            let id = Uuid::parse_str(args["id"].as_str().ok_or("id must be UUID")?)
                .map_err(|_| "id must be UUID")?;
            let control: crate::types::ProjectAgentLimit =
                serde_json::from_value(args["control"].clone())
                    .map_err(|error| format!("Invalid control: {error}"))?;
            control.validate().map_err(|error| error.to_string())?;
            client
                .put(format!("{base}/api/projects/{id}/agent-limit"))
                .json(&control)
        }
        _ => return Err("Unknown project tool".into()),
    };
    request.send().await.map_err(transport_error)
}

fn question_tools() -> Vec<Value> {
    let uuid = json!({"type":"string","format":"uuid","pattern":"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"});
    let result = json!({
        "type":"object","additionalProperties":false,"required":["id","selected_options"],
        "properties":{
            "id":{"type":"string","description":"Exact original AskQuestion.id, not the canonical question UUID."},
            "selected_options":{"type":"array","items":{"type":"string"},"description":"Exact original option labels; use [] for free text. Respect the original multi flag."},
            "custom_input":{"type":["string","null"]},
            "note":{"type":["string","null"]},
            "timed_out":{"type":["boolean","null"]}
        }
    });
    let answer = json!({
        "oneOf":[
            {"type":"object","additionalProperties":false,"required":["kind","results"],"properties":{
                "kind":{"const":"submit"},"results":{"type":"array","items":result}
            }},
            {"type":"object","additionalProperties":false,"required":["kind"],"properties":{
                "kind":{"const":"chat"}
            }},
            {"type":"object","additionalProperties":false,"required":["kind","outcome"],"properties":{
                "kind":{"const":"prompt_user_to_complete_task"},"outcome":{"type":"string","enum":["finished","cannot_complete"]},"response":{"type":["string","null"]}
            }},
            {"type":"object","additionalProperties":false,"required":["kind","choice"],"properties":{
                "kind":{"const":"routing"},"choice":{"type":"string","description":"Literal normal or an exact stable UUID from Question.choices[].id, never a display label.","pattern":"^(normal|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})$"}
            }}
        ]
    });
    let source = json!({
        "oneOf":[
            {"type":"object","additionalProperties":false,"required":["kind","session_id","tool_call_id"],"properties":{
                "kind":{"const":"omp"},"session_id":{"type":"string"},"tool_call_id":{"type":"string"}
            }},
            {"type":"object","additionalProperties":false,"required":["kind","task_id","attempt_id"],"properties":{
                "kind":{"const":"prompt_user_to_complete_task"},"task_id":uuid,"attempt_id":uuid
            }},
            {"type":"object","additionalProperties":false,"required":["kind","task_id","attempt_id","operation_id"],"properties":{
                "kind":{"const":"recovery"},"task_id":uuid,"attempt_id":uuid,"operation_id":uuid
            }},
            {"type":"object","additionalProperties":false,"required":["kind","decision_id"],"properties":{
                "kind":{"const":"routing"},"decision_id":uuid
            }}
        ]
    });
    let question = json!({
        "type":"object","additionalProperties":false,
        "required":["id","project_id","source","title","intent","questions","choices","status","answer","error"],
        "properties":{
            "id":uuid,
            "project_id":{"type":["string","null"],"format":"uuid"},
            "source":source,
            "title":{"type":"string","description":"Includes the originating OMP session title even without a project."},
            "intent":{"type":"string"},
            "questions":{"type":"array","items":{
                "type":"object","additionalProperties":false,"required":["id","question","options","multi","allow_custom_input"],
                "properties":{
                    "id":{"type":"string"},"question":{"type":"string"},
                    "options":{"type":"array","items":{
                        "type":"object","additionalProperties":false,"required":["label"],
                        "properties":{"label":{"type":"string"},"description":{"type":["string","null"]},"preview":{"type":["string","null"]}}
                    }},
                    "header":{"type":["string","null"]},"multi":{"type":"boolean"},
                    "allow_custom_input":{"type":"boolean"},
                    "recommended":{"type":["integer","null"],"minimum":0}
                }
            }},
            "choices":{"type":"array","items":{
                "type":"object","additionalProperties":false,"required":["id","label"],
                "properties":{"id":{"type":"string"},"label":{"type":"string"}}
            }},
            "status":{"type":"string","enum":["pending","answered","cancelled"]},
            "answer":{"anyOf":[answer,{"type":"null"}]},
            "error":{"type":["string","null"]}
        }
    });
    vec![
        json!({
            "name":"list_questions",
            "description":"List pending canonical questions from OMP, recovery, prompt-user-to-complete-task and routing sources. Global, including unassociated OMP sessions. Use get_question for terminal state.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["questions"],"properties":{"questions":{"type":"array","items":question}}}
        }),
        json!({
            "name":"get_question",
            "description":"Read one exact canonical question UUID, including its original source, full prompts/options, stable routing choices, terminal status and winning answer. Not a task, attempt, decision, session or tool-call ID. Global and never project-selected.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":uuid}},
            "outputSchema":question
        }),
        json!({
            "name":"answer_question",
            "description":"Submit a typed answer to an exact question UUID. Use submit/chat for OMP, submit for an offered recovery decision, prompt_user_to_complete_task for task completion or routing for a connection choice. Preserve original IDs, labels and text. Recovery consent is bound to the original task, attempt and operation; not a Play command. First committed answer wins; read the exact question after uncertain transport, without automatic retry.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["id","answer"],"properties":{"id":uuid,"answer":answer}},
            "outputSchema":question
        }),
    ]
}

async fn question_request(
    client: &reqwest::Client,
    base_url: &str,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "list_questions" => &[],
        "get_question" => &["id"],
        "answer_question" => &["id", "answer"],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if arguments.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(format!("Unknown field in {name}"));
    }
    let request = if name == "list_questions" {
        client.get(format!("{base_url}/api/questions"))
    } else {
        let raw_id = arguments
            .get("id")
            .and_then(Value::as_str)
            .ok_or("id must be the canonical question UUID in 8-4-4-4-12 form")?;
        let id = Uuid::parse_str(raw_id)
            .map_err(|_| "id must be the canonical question UUID in 8-4-4-4-12 form")?;
        if !id.hyphenated().to_string().eq_ignore_ascii_case(raw_id) {
            return Err("id must be the canonical question UUID in 8-4-4-4-12 form".into());
        }
        if name == "get_question" {
            client.get(format!("{base_url}/api/questions/{id}"))
        } else {
            let answer = arguments
                .get("answer")
                .filter(|value| value.is_object())
                .ok_or("answer must be a typed QuestionAnswer object, not a JSON string")?;
            let answer: QuestionAnswer = serde_json::from_value(answer.clone())
                .map_err(|error| format!("Invalid QuestionAnswer: {error}"))?;
            client
                .post(format!("{base_url}/api/questions/{id}/answer"))
                .json(&answer)
        }
    };
    request.send().await.map_err(transport_error)
}

fn native_todo_phases_schema() -> Value {
    json!({"type":"array","items":{
        "type":"object","additionalProperties":false,"required":["name","tasks"],
        "properties":{"name":{"type":"string"},"tasks":{"type":"array","items":{
            "type":"object","additionalProperties":false,"required":["content","status"],
            "properties":{"content":{"type":"string"},
                "status":{"type":"string","enum":["pending","in_progress","completed","abandoned","blocked"]},
                "blocker":{"type":"string"}}
        }}}
    }})
}

fn todo_tools() -> Vec<Value> {
    let uuid = json!({"type":"string","format":"uuid"});
    let nullable_uuid = json!({"type":["string","null"],"format":"uuid"});
    let nullable_text = json!({"type":["string","null"]});
    let counter = json!({"type":"integer","minimum":0});
    let status =
        json!({"type":"string","enum":["pending","in_progress","completed","abandoned","blocked"]});
    let outcome =
        json!({"type":"string","enum":["pending","applied","replayed","rejected","uncertain"]});
    let snapshot = json!({
        "type":"object","additionalProperties":false,
        "required":["protocolVersion","sourceInstanceId","sessionId","sessionFile","branchId","revision","generationId","sourceEntryId","present","phases","durability","error"],
        "properties":{
            "protocolVersion":{"type":"integer","const":1},"sourceInstanceId":uuid,
            "sessionId":{"type":"string"},"sessionFile":nullable_text,"branchId":{"type":"string"},
            "revision":{"type":"string"},"generationId":nullable_text,"sourceEntryId":nullable_text,
            "present":{"type":"boolean"},"phases":native_todo_phases_schema(),
            "durability":{"type":"string","enum":["committed","pending","memory"]},"error":nullable_text
        }
    });
    let source = json!({
        "type":"object","additionalProperties":false,
        "required":["id","sequence","cwd","title","question_instance_id","snapshot","connection_state","project_id"],
        "properties":{
            "id":uuid,"sequence":counter,"cwd":{"type":"string"},"title":{"type":"string"},
            "question_instance_id":nullable_uuid,"snapshot":snapshot,
            "connection_state":{"type":"string","enum":["live","stale","offline"]},"project_id":nullable_uuid
        }
    });
    let binding = json!({
        "type":"object","additionalProperties":false,
        "required":["id","project_id","source_id","revision","capability","active","workspace"],
        "properties":{
            "id":uuid,"project_id":uuid,"source_id":uuid,"revision":counter,
            "capability":{"type":"string","enum":["observe","edit"]},"active":{"type":"boolean"},
            "workspace":{"type":"object","additionalProperties":false,
                "required":["endpoint","server_incarnation","workspace_id","cwd"],
                "properties":{"endpoint":{"type":"string"},"server_incarnation":{"type":"string"},
                    "workspace_id":{"type":"string"},"cwd":{"type":"string"}}}
        }
    });
    let bind = json!({
        "type":"object","additionalProperties":false,
        "required":["source_id","expected_source_sequence","expected_workspace_revision","expected_revision","capability","operation_id"],
        "properties":{
            "source_id":uuid,"expected_source_sequence":counter,"expected_workspace_revision":counter,
            "expected_revision":{"type":["integer","null"],"minimum":0,
                "description":"Explicit null creates only; exact binding revision is required to update an existing binding."},
            "capability":{"type":"string","enum":["observe","edit"]},"operation_id":uuid
        }
    });
    let unbind = json!({
        "type":"object","additionalProperties":false,"required":["expected_revision","operation_id"],
        "properties":{"expected_revision":counter,"operation_id":uuid}
    });
    let projected_item = json!({
        "type":"object","additionalProperties":false,"required":["id","content","status","blocker","execution"],
        "properties":{
            "id":uuid,"content":{"type":"string","maxLength":MAX_TODO_ITEM_BYTES,"description":"At most 32768 UTF-8 bytes."},"status":status,"blocker":nullable_text,
            "execution":{"oneOf":[{"type":"null"},{"type":"object","additionalProperties":false,
                "required":["definition_item_id","assignment"],
                "properties":{"definition_item_id":uuid,"assignment":todo_execution_schema()}}]}
        }
    });
    let projected_phase = json!({
        "type":"object","additionalProperties":false,"required":["id","title","closed","completed","abandoned","total","items"],
        "properties":{"id":uuid,"title":{"type":"string"},"closed":counter,"completed":counter,
            "abandoned":counter,"total":counter,"items":{"type":"array","items":projected_item}}
    });
    let list = json!({
        "type":"object","additionalProperties":false,
        "required":["id","project_id","source_id","binding_id","task_id","session_id","source_instance_id","branch_id","generation_id","native_revision","source_sequence","current","present","synchronization","identity_ambiguous","phases"],
        "properties":{
            "id":uuid,"project_id":uuid,"source_id":uuid,"binding_id":uuid,"task_id":nullable_uuid,
            "session_id":{"type":"string"},"source_instance_id":uuid,"branch_id":{"type":"string"},
            "generation_id":nullable_text,"native_revision":{"type":"string"},"source_sequence":counter,
            "current":{"type":"boolean"},"present":{"type":"boolean","description":"False denotes an absent-native-list init target, not an actual TODO/root. True with empty phases is distinct."},"synchronization":{"type":"string","enum":["live","stale","offline","pending"]},
            "identity_ambiguous":{"type":"boolean"},"phases":{"type":"array","items":projected_phase}
        }
    });
    let operation = json!({
        "type":"object","additionalProperties":false,"required":["op"],
        "description":"Exact native operation, not local item UUID edits. init uses list:[{phase,items}], append uses phase and items; task operations use the exact native task selector. block uses reason. Preserve full text and let native semantics validate each operation.",
        "properties":{
            "op":{"type":"string","enum":["init","start","done","rm","drop","block","unblock","append"]},
            "list":{"type":"array","items":{
                "type":"object","additionalProperties":false,"required":["phase","items"],
                "properties":{"phase":{"type":"string"},"items":{"type":"array","items":{"type":"string"}}}
            }},
            "task":{"type":"string"},"phase":{"type":"string"},"items":{"type":"array","items":{"type":"string"}},
            "reason":{"type":"string"}
        }
    });
    let request = json!({
        "type":"object","additionalProperties":false,
        "required":["requestId","sourceInstanceId","sessionId","branchId","generationId","expectedRevision","operation"],
        "properties":{"requestId":uuid,"sourceInstanceId":uuid,"sessionId":{"type":"string"},
            "branchId":{"type":"string"},"generationId":nullable_text,"expectedRevision":{"type":"string"},"operation":operation}
    });
    let receipt = json!({
        "type":"object","additionalProperties":false,
        "required":["requestId","outcome","reason","acceptedSourceEntryId","snapshot"],
        "properties":{"requestId":uuid,"outcome":outcome,"reason":nullable_text,
            "acceptedSourceEntryId":nullable_text,"snapshot":snapshot}
    });
    let transition = json!({
        "type":"object","additionalProperties":false,
        "required":["operation_id","project_id","list_id","source_id","binding_id","request","outcome","reason","delivered","receipt","created_at_ms","updated_at_ms"],
        "properties":{"operation_id":uuid,"project_id":uuid,"list_id":uuid,"source_id":uuid,"binding_id":uuid,
            "request":request,"outcome":outcome,"reason":nullable_text,"delivered":{"type":"boolean"},
            "receipt":{"anyOf":[receipt,{"type":"null"}]},"created_at_ms":counter,"updated_at_ms":counter}
    });
    let create = json!({
        "type":"object","additionalProperties":false,
        "required":["operation_id","expected_revision","expected_source_instance_id","expected_branch_id","expected_generation_id","operation"],
        "properties":{"operation_id":uuid,"expected_revision":{"type":"string"},"expected_source_instance_id":uuid,
            "expected_branch_id":{"type":"string"},"expected_generation_id":nullable_text,"operation":operation}
    });
    let event = json!({
        "type":"object","additionalProperties":false,
        "required":["id","list_id","source_sequence","at_ms","kind","snapshot","projection","transition"],
        "properties":{"id":counter,"list_id":uuid,"source_sequence":counter,"at_ms":counter,"kind":{"type":"string"},
            "snapshot":snapshot,"projection":list,"transition":{"anyOf":[transition,{"type":"null"}]}}
    });
    vec![
        json!({
            "name":"list_todo_sources",
            "description":"List all enrolled native OMP todo sources, including unbound sources. Global: no configured or selected project scope. Public snapshots contain no publication tokens or token digests; observation alone grants no project, edit or execution authority.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["sources"],"properties":{"sources":{"type":"array","items":source}}}
        }),
        json!({
            "name":"list_todo_bindings",
            "description":"List active and historical todo source bindings for the explicit project_id. Never defaults to configured or selected project. Inspect capability, revision and exact workspace witnesses before changing a binding.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["bindings"],"properties":{"bindings":{"type":"array","items":binding}}}
        }),
        json!({
            "name":"bind_todo_source",
            "description":"Explicitly accept an exact source for this project with observe or edit capability. Requires ready workspace, exact configured cwd and expected source sequence/workspace revision. Explicit null expected_revision creates only; updates require exact binding revision. Preserve operation_id for identical retries; never bind by name or cwd alone. Does not start work.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","binding"],"properties":{"project_id":uuid,"binding":bind}},
            "outputSchema":binding
        }),
        json!({
            "name":"unbind_todo_source",
            "description":"Deactivate this exact project binding with its expected revision and replay-safe operation_id. Preserves history, revokes undelivered changes, and retains uncertain delivered effects as visible evidence. Never retargets a source or fabricates completion.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","binding_id","unbind"],"properties":{"project_id":uuid,"binding_id":uuid,"unbind":unbind}},
            "outputSchema":binding
        }),
        json!({
            "name":"list_todo_lists",
            "description":"Read current and historical native todo projections for explicit project_id in persisted creation order (oldest first). Ordinary graph projection selects the last exact task_id match, including absent or historical lists; never infer ownership from title or shared agent. Live native evidence overrides authored preview without rewriting task_kind or adding queued tasks; grouped children mean containment/order, not parallel execution. Preserve present, current, synchronization, identity_ambiguous, full text and empty phases. Closed equals completed plus abandoned, never execution success. Historical or identity-ambiguous projections are not writable.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":uuid}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["lists"],"properties":{"lists":{"type":"array","items":list}}}
        }),
        json!({
            "name":"get_todo_history",
            "description":"Read immutable accepted native snapshots and transition evidence for this exact project/list in ascending event ID order. limit defaults to 50, maximum 100; cursor is the last event ID, with next_cursor returned for pagination. History never resurrects removed current items.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","list_id"],"properties":{
                "project_id":uuid,"list_id":uuid,"limit":{"type":"integer","minimum":1,"maximum":100,"default":50},"cursor":counter}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["events","next_cursor"],
                "properties":{"events":{"type":"array","items":event},"next_cursor":{"type":["integer","null"],"minimum":0}}}
        }),
        json!({
            "name":"list_todo_transitions",
            "description":"Inspect durable pending, applied, replayed, rejected and uncertain outcomes for an explicit project/list. After an uncertain mutation response, inspect the same operation_id here before retrying; delivered does not mean applied.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","list_id"],"properties":{"project_id":uuid,"list_id":uuid}},
            "outputSchema":{"type":"object","additionalProperties":false,"required":["transitions"],"properties":{"transitions":{"type":"array","items":transition}}}
        }),
        json!({
            "name":"create_todo_transition",
            "description":"Submit native todo intent, never optimistic local checklist edits. Requires explicit edit binding, ready matching workspace, current live committed source, unambiguous identity and exact revision/source-instance/branch/generation guards. One unresolved transition per source. Preserve operation_id: identical payload replays, altered payload conflicts. Pending or uncertain is not success; inspect transitions instead of blindly retrying. No execution, scheduling, publication token or native authority is granted.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","list_id","transition"],"properties":{"project_id":uuid,"list_id":uuid,"transition":create}},
            "outputSchema":transition
        }),
    ]
}

async fn todo_request(
    client: &reqwest::Client,
    base_url: &str,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "list_todo_sources" => &[],
        "list_todo_bindings" | "list_todo_lists" => &["project_id"],
        "bind_todo_source" => &["project_id", "binding"],
        "unbind_todo_source" => &["project_id", "binding_id", "unbind"],
        "get_todo_history" => &["project_id", "list_id", "limit", "cursor"],
        "list_todo_transitions" => &["project_id", "list_id"],
        "create_todo_transition" => &["project_id", "list_id", "transition"],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if arguments.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(format!("Unknown field in {name}"));
    }
    if name == "list_todo_sources" {
        return client
            .get(format!("{base_url}/api/todo-sources"))
            .send()
            .await
            .map_err(transport_error);
    }
    let id = |field: &str| -> Result<Uuid, String> {
        let value = arguments
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{field} must be an explicit UUID"))?;
        Uuid::parse_str(value).map_err(|_| format!("{field} must be an explicit UUID"))
    };
    let body = |field: &str| -> Result<&Value, String> {
        arguments
            .get(field)
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("{field} must be a typed object, not a JSON string"))
    };
    let project = id("project_id")?;
    let base = format!("{base_url}/api/projects/{project}");
    let request = match name {
        "list_todo_bindings" => client.get(format!("{base}/todo-bindings")),
        "bind_todo_source" => client
            .post(format!("{base}/todo-bindings"))
            .json(body("binding")?),
        "unbind_todo_source" => client
            .delete(format!("{base}/todo-bindings/{}", id("binding_id")?))
            .json(body("unbind")?),
        "list_todo_lists" => client.get(format!("{base}/todo-lists")),
        "get_todo_history" => {
            let mut request = client.get(format!("{base}/todo-lists/{}/history", id("list_id")?));
            for field in ["limit", "cursor"] {
                if let Some(value) = arguments.get(field) {
                    let value = value
                        .as_u64()
                        .ok_or_else(|| format!("{field} must be an unsigned integer"))?;
                    request = request.query(&[(field, value)]);
                }
            }
            request
        }
        "list_todo_transitions" => {
            client.get(format!("{base}/todo-lists/{}/transitions", id("list_id")?))
        }
        "create_todo_transition" => client
            .post(format!("{base}/todo-lists/{}/transitions", id("list_id")?))
            .json(body("transition")?),
        _ => return Err(format!("Unknown tool: {name}")),
    };
    request.send().await.map_err(transport_error)
}

fn project_save_tools() -> Vec<Value> {
    let scope = json!({
        "type":"object","additionalProperties":false,
        "properties":{"project_id":{"type":"string","format":"uuid"}}
    });
    let saved = json!({
        "type":"object","additionalProperties":false,
        "required":["filename","project_name","saved_at_ms","task_count"],
        "properties":{
            "filename":{"type":"string"},
            "project_name":{"type":"string"},
            "saved_at_ms":{"type":"integer"},
            "task_count":{"type":"integer","minimum":0}
        }
    });
    vec![
        json!({
            "name":"save_project",
            "description":"Save a consistent project snapshot in the backend's configured saves directory without stopping or altering its execution. Optional project_id overrides TASK_TRACKER_PROJECT_ID; otherwise use that configured scope or the selected project. Never retry an uncertain save without listing saves first.",
            "inputSchema":scope,
            "outputSchema":saved
        }),
        json!({
            "name":"list_project_saves",
            "description":"List valid project save files and their backend directory globally, regardless of configured project scope. Use a returned filename with load_project.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{}},
            "outputSchema":{
                "type":"object","additionalProperties":false,"required":["directory","saves"],
                "properties":{"directory":{"type":"string"},"saves":{"type":"array","items":saved}}
            }
        }),
        json!({
            "name":"load_project",
            "description":"Validate the save and verify the installation-selected source (Editable in coexistence, otherwise the sole source) before committing. Paired creation requires the connected normal two-source Herdr viewer. No source selector or fallback. A committed Load returns its exact new paused project UUID, workspace_binding.status and warnings even if native provisioning failed or is uncertain. Only ready confirms a workspace. Check this UUID with list_projects; do not repeat Load. Imported Ask User sessions require explicit rebinding; archives do not grant execution authority or restore a completion-check enrollment, candidate or verdict.",
            "inputSchema":{
                "type":"object","additionalProperties":false,"required":["filename"],
                "properties":{"filename":{"type":"string","minLength":1,"description":"Single .json filename returned by list_project_saves, never an absolute or relative path."}}
            },
            "outputSchema":{
                "type":"object","additionalProperties":false,"required":["project","warnings"],
                "properties":{
                    "project":project_schema(),
                    "warnings":{"type":"array","items":{"type":"string"}}
                }
            }
        }),
        json!({
            "name":"get_project_history",
            "description":"Read imported historical evidence for one project. Optional project_id overrides TASK_TRACKER_PROJECT_ID; omitted scope follows configuration or selected project. Archives are read-only evidence, never execution owners, prompts or receipts.",
            "inputSchema":scope,
            "outputSchema":{
                "type":"object","additionalProperties":false,"required":["archives"],
                "properties":{"archives":{"type":"array","items":{}}}
            }
        }),
    ]
}

async fn project_save_request(
    client: &reqwest::Client,
    base_url: &str,
    project_id: Option<Uuid>,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let scoped = matches!(name, "save_project" | "get_project_history");
    let allowed: &[&str] = match name {
        "save_project" | "get_project_history" => &["project_id"],
        "load_project" => &["filename"],
        "list_project_saves" => &[],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if arguments.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("Unknown field in {name}"));
    }
    let project_id = if scoped {
        match arguments.get("project_id") {
            Some(value) => Some(
                value
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .ok_or("project_id must be a UUID")?,
            ),
            None => project_id,
        }
    } else {
        None
    };
    let request = match name {
        "save_project" => client
            .post(format!("{base_url}/api/project-saves"))
            .json(&json!({})),
        "list_project_saves" => client.get(format!("{base_url}/api/project-saves")),
        "get_project_history" => client.get(format!("{base_url}/api/project-history")),
        "load_project" => {
            let input: crate::project_saves::LoadProject =
                serde_json::from_value(Value::Object(arguments.clone()))
                    .map_err(|error| format!("Invalid project load: {error}"))?;
            input.validate().map_err(|error| error.to_string())?;
            client
                .post(format!("{base_url}/api/project-load"))
                .json(&input)
        }
        _ => unreachable!(),
    };
    with_project_scope(request, name, project_id)
        .send()
        .await
        .map_err(transport_error)
}

fn usage_tools() -> Vec<Value> {
    let policy = json!({
        "type":"object", "additionalProperties":false,
        "required":["enabled","five_hour_percent","weekly_percent"],
        "properties":{
            "enabled":{"type":"boolean"},
            "five_hour_percent":{"type":"integer","minimum":1,"maximum":100},
            "weekly_percent":{"type":"integer","minimum":1,"maximum":100}
        }
    });
    let window = json!({
        "type":"object", "additionalProperties":false,
        "required":["provider","account","scope","window","used_percent","reset_at_ms","observed_at_ms","blocking"],
        "properties":{
            "provider":{"type":"string"},
            "account":{"type":"string","description":"Opaque account fingerprint; never a credential or account email"},
            "scope":{"type":"string","description":"Opaque quota-bucket fingerprint; preserves independent model/tier reset windows"},
            "window":{"type":"string","enum":["five_hour","weekly"]},
            "used_percent":{"type":"number","minimum":0},
            "reset_at_ms":{"type":["integer","null"],"minimum":0},
            "observed_at_ms":{"type":"integer","minimum":0},
            "blocking":{"type":"boolean"}
        }
    });
    let status = json!({
        "type":"object", "additionalProperties":false,
        "required":["policy","paused","checked_at_ms","next_check_at_ms","resume_at_ms","windows","error"],
        "properties":{
            "policy":policy,
            "paused":{"type":"boolean","description":"Quota availability only; independent of manual queue playback intent"},
            "checked_at_ms":{"type":["integer","null"],"minimum":0},
            "next_check_at_ms":{"type":["integer","null"],"minimum":0},
            "resume_at_ms":{"type":["integer","null"],"minimum":0},
            "windows":{"type":"array","items":window},
            "error":{"type":["string","null"]}
        }
    });
    vec![
        json!({
            "name":"get_usage",
            "description":"Read global 5-hour/weekly quota usage, independent automatic usage hold, and reset/check deadlines. Armed queues resume automatically when all blockers clear; manually paused queues never do.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{}},
            "outputSchema":status
        }),
        json!({
            "name":"set_usage_policy",
            "description":"Persist backend-wide usage guard enablement and inclusive 5-hour/weekly percentage thresholds (1-100). Defaults are enabled with both thresholds at 95. Change only on explicit user instruction, never to bypass a hold. Does not change manual playback intent or spend reset credits. No automatic retry after an uncertain mutation.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["policy"],"properties":{"policy":policy}},
            "outputSchema":status
        }),
    ]
}

fn inspection_tool() -> Value {
    let uuid = json!({"type":"string","format":"uuid"});
    let owner = json!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["kind","agent_id"],
            "properties":{"kind":{"const":"managed"},"agent_id":uuid}},
        {"type":"object","additionalProperties":false,"required":["kind","agent_id","occupancy_id","prompt_id"],
            "properties":{"kind":{"const":"native"},"agent_id":{"type":"string"},"occupancy_id":uuid,"prompt_id":{"type":"string"}}}
    ]});
    let count = json!({"type":["integer","null"],"minimum":0});
    let text = json!({"type":["string","null"]});
    json!({
        "name":"read_task_context",
        "description":"Read the operator-delegated context projection for this exact project, task and owner. No credential or file path arguments, mint, execution, retries or transcript fallback. Only active_runtime is a live estimate; null measurements are unknown.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["project_id","task_id","owner"],
            "properties":{"project_id":uuid,"task_id":uuid,"owner":owner}},
        "outputSchema":{"type":"object","required":["basis","project_id","task_id","owner","categories","entries"],
            "properties":{
                "basis":{"enum":["active_runtime","task_snapshot","unavailable"]},"reason":text,
                "project_id":uuid,"task_id":uuid,"owner":owner,"session_id":text,
                "attempt":{"type":["string","null"],"format":"uuid"},"sampled_at_ms":count,
                "window":{"type":["object","null"],"properties":{"capacity":count,"used":count,"threshold":count,"headroom":count,"reserve":count,"free":count}},
                "categories":{"type":"array","items":{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"estimate":count}}},
                "entries":{"type":"array","items":{"type":"object","required":["category","label","truncated"],"properties":{
                    "category":{"type":"string"},"label":{"type":"string"},"raw":text,"timestamp_ms":count,
                    "estimate":count,"tool":text,"truncated":{"type":"boolean"}
                }}}
            }
        }
    })
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DraftOpenTarget {
    project_id: Uuid,
    task_id: Uuid,
    owner: crate::inspection::ContextOwner,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DraftSaveTarget {
    target: DraftOpenTarget,
    change: crate::inspection::draft::DraftChange,
}

fn draft_tools() -> [Value; 2] {
    use crate::inspection::draft::{ContextDraft, DraftSlot};
    [
        json!({
            "name":"open_task_context_draft",
            "description":"Reopen a private operator-delegated working copy for one exact selection; no creation, immutable source text, or grant arguments.",
            "inputSchema":schemars::schema_for!(DraftOpenTarget),
            "outputSchema":schemars::schema_for!(DraftSlot)
        }),
        json!({
            "name":"save_task_context_draft",
            "description":"Explicitly start or save a private operator-delegated working copy. Use the exact draft ID and revision for ordered edits. add_subcategory takes an existing parent_id; deleting a category promotes its children one level and moves its direct entries to uncategorized. No retry, original text, or prompt delivery.",
            "inputSchema":schemars::schema_for!(DraftSaveTarget),
            "outputSchema":schemars::schema_for!(ContextDraft)
        }),
    ]
}

fn context_tools(context_space: Value, context_reference: Value, task: Value) -> Vec<Value> {
    let id = json!({"type":"string","format":"uuid"});
    let empty = json!({"type":"object","additionalProperties":false,"properties":{}});
    let context_input = json!({
        "type":"object","additionalProperties":false,
        "required":["name","file_path"],
        "properties":{
            "name":{"type":"string","minLength":1,"maxLength":200},
            "file_path":{"type":"string","minLength":1,"maxLength":4096},
            "text":{"type":["string","null"],"maxLength":262144}
        }
    });
    let update_context = json!({
        "type":"object","additionalProperties":false,
        "required":["name","file_path","expected_revision"],
        "properties":{
            "name":{"type":"string","minLength":1,"maxLength":200},
            "file_path":{"type":"string","minLength":1,"maxLength":4096},
            "text":{"type":["string","null"],"maxLength":262144,"description":"Omit or use null to reload the selected file without writing it; a string edits saved text."},
            "expected_revision":{"type":"integer","minimum":1}
        }
    });
    let by_id = json!({
        "type":"object","additionalProperties":false,"required":["id"],
        "properties":{"id":id}
    });
    let create = json!({
        "type":"object","additionalProperties":false,"required":["context"],
        "properties":{"context":context_input}
    });
    let update = json!({
        "type":"object","additionalProperties":false,"required":["id","context"],
        "properties":{"id":id,"context":update_context}
    });
    let task_id = json!({
        "type":"object","additionalProperties":false,"required":["task_id"],
        "properties":{"task_id":id}
    });
    let assignment = json!({
        "type":"object","additionalProperties":false,"required":["task_id","assignment"],
        "properties":{
            "task_id":id,
            "assignment":{
                "type":"object","additionalProperties":false,"required":["context_space_id"],
                "properties":{"context_space_id":id}
            }
        }
    });
    let cancellation = json!({
        "type":"object","additionalProperties":false,
        "required":["task_id","context_space_id"],
        "properties":{"task_id":id,"context_space_id":id}
    });
    vec![
        json!({"name":"list_context_spaces","description":"List globally shared editable file-backed context spaces in stable creation order.","inputSchema":empty,"outputSchema":{"type":"object","required":["context_spaces"],"properties":{"context_spaces":{"type":"array","items":context_space.clone()}}}}),
        json!({"name":"get_context_space","description":"Read one globally shared context space, including its currently persisted text and file digest.","inputSchema":by_id.clone(),"outputSchema":context_space}),
        json!({"name":"create_context_space","description":"Create a globally shared context space. A missing file is created only when text is supplied; an existing file is imported without overwrite.","inputSchema":create,"outputSchema":context_space}),
        json!({"name":"update_context_space","description":"Save context with optimistic revision and file-digest protection. Omit text or use null to explicitly reload the selected file without writing it.","inputSchema":update,"outputSchema":context_space}),
        json!({"name":"delete_context_space","description":"Delete an unassigned context-space record without deleting its file.","inputSchema":by_id,"outputSchema":{"type":"null"}}),
        json!({"name":"list_task_context_spaces","description":"List shared context-space badges assigned to one task in the selected project.","inputSchema":task_id,"outputSchema":{"type":"object","required":["context_spaces"],"properties":{"context_spaces":{"type":"array","items":context_reference}}}}),
        json!({"name":"assign_task_context_space","description":"Assign an existing shared context to a managed task in the addressed project. Missing or foreign task: 404. Active tasks and native observations: 409. Inactive Ask User external target: 422.","inputSchema":assignment,"outputSchema":task.clone()}),
        json!({"name":"cancel_task_context_space_assignment","description":"Cancel an exact shared context assignment in the addressed project. Missing or foreign task, context or assignment: 404. Active tasks and native observations: 409.","inputSchema":cancellation,"outputSchema":task}),
    ]
}


fn connection_returns_schema() -> Value {
    json!({
        "type":"array","minItems":1,"maxItems":65,"uniqueItems":true,
        "items":{"type":["boolean","number","string"]},
        "description":"Declared distinct JSON scalar results; true differs from numeric 1. Pre-coded generation uses 1..N in destination order and 0 for normal. Linked rules need values for named destinations only; unmatched or malformed runtime output continues normally with a diagnostic receipt."
    })
}

fn connection_code_schema() -> Value {
    json!({
        "type":"object","additionalProperties":false,
        "required":["language","entrypoint","file","returns","mappings"],
        "properties":{
            "language":{"enum":["python","javascript","typescript","rust","c","cpp","go","ruby","php","perl","shell","lua","r"]},
            "directory":{"type":["string","null"],"description":"Generated-code output directory. Obtain the absolute managed root from get_connection_defaults and append a fresh draft UUID. Successful Save writes revision-N/connection.<extension>; immutable database source remains authoritative. Preserve an existing directory on revision."},
            "entrypoint":{"enum":["choose","program"],"description":"Internal execution contract. New authoring uses program (JSON stdin, one JSON scalar stdout); linked-file preparation may infer a supported choose function."},
            "file":{"oneOf":[
                {"type":"null"},
                {"type":"object","additionalProperties":false,"required":["path","sha256"],"properties":{
                    "path":{"type":"string","minLength":1},
                    "sha256":{"type":"string","pattern":"^([0-9a-f]{64})?$","description":"May be empty in a draft; Save reads and binds the actual source digest. A supplied digest must match."}
                }}
            ],"description":"Local source path; required for linked_code. Save rejects missing files and binds actual source without executing it. Optional source context for pre-coded regeneration."},
            "repair_from":{"oneOf":[
                {"type":"null"},
                {"type":"object","additionalProperties":false,"required":["kind","id","revision","sha256"],"properties":{
                    "kind":{"const":"connection"},
                    "id":{"type":"string","format":"uuid"},
                    "revision":{"type":"integer","minimum":1},
                    "sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"}
                }},
                {"type":"object","additionalProperties":false,"required":["kind","id","sha256"],"properties":{
                    "kind":{"const":"generation"},
                    "id":{"type":"string","format":"uuid"},
                    "sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"}
                }}
            ],"description":"Optional machine-readable immutable regeneration provenance, accepted only for pre_coded. Omitted/null means no retained source. Saved generated configurations also carry file with the revision path/digest; preserve both fields when present. Routing instructions belong to each option's condition."},
            "returns":connection_returns_schema(),
            "mappings":{"type":"array","minItems":1,"maxItems":65,"items":{
                "type":"object","additionalProperties":false,"required":["value","choice"],
                "properties":{
                    "value":{"type":["boolean","number","string"]},
                    "choice":{"type":"string","description":"Exact destination option UUID or normal."}
                }
            },"description":"Internal scalar-to-option mapping. Each declared value maps once and every named destination is covered. An explicit normal mapping is optional for linked code; runtime no-match and code/judge errors use normal with diagnostic history."}
        }
    })
}

fn connection_configuration_schema() -> Value {
    let id = json!({"type":"string","format":"uuid"});
    let reference = json!({"type":"object","additionalProperties":false,"required":["kind","task_id"],"description":"Managed task, or a read-only native prompt to snapshot on Save with replay_native_tasks:true. Saved connection responses contain the resulting managed copy IDs; originals remain immutable. Generation may read native prompts without making copies.","properties":{"kind":{"const":"task"},"task_id":id}});
    let distinct_kinds = ["human", "linked_code", "pre_coded", "llm_judge"].map(|kind| json!({
        "contains":{"type":"object","required":["kind"],"properties":{"kind":{"const":kind}}},
        "minContains":0,"maxContains":1
    }));
    let condition = json!({
        "type":"object","additionalProperties":false,
        "required":["kind","description","human_message_mode","criteria"],
        "properties":{
            "kind":{"enum":["human","linked_code","pre_coded","llm_judge"]},
            "description":{"type":"string","maxLength":16000},
            "model":{"type":["string","null"]},
            "human_message_mode":{"enum":["written","generated"]},
            "code":{"oneOf":[{"type":"null"},connection_code_schema()]},
            "criteria":{"type":"object","maxProperties":crate::routing::MAX_CONNECTIONS_PER_SIDE,
                "propertyNames":id,"additionalProperties":{"type":"string","maxLength":16000,"pattern":"\\S"},
                "description":"Judge/Pre-coded require one entry for each current option UUID. Human/Linked Code use {}. Rust checks equality with the actual current option IDs."}
        },
        "if":{"properties":{"kind":{"enum":["pre_coded","llm_judge"]}}},
        "then":{"properties":{"criteria":{"minProperties":1}}},
        "else":{"properties":{"criteria":{"maxProperties":0}}}
    });
    let composition = json!({
        "description":"Required for composite; otherwise omit or use null. Human is answered before automation.",
        "oneOf":[{"type":"null"},{"type":"object","additionalProperties":false,"required":["operator","conditions"],
            "properties":{
                "operator":{"enum":["and","or"],"description":"Explicit intersection or union of selected destinations."},
                "conditions":{"type":"array","minItems":2,"maxItems":4,"items":condition,"allOf":distinct_kinds}
            }}]
    });
    let options = json!(
            {"type":"array","minItems":1,"maxItems":crate::routing::MAX_CONNECTIONS_PER_SIDE,"description":"One to five distinct destination references. Each destination branch counts against the existing per-side limit, excluding FIFO links. Revisions replace their old counts; disabled groups do not count. Save and generation reject over-cap requests without mutation.","items":{
                "type":"object","additionalProperties":false,"required":["id","target","label"],
                "properties":{"id":id,"target":reference,"label":{"type":"string","minLength":1,"maxLength":1000,"pattern":"\\S","description":"Required authored display label, preserved rather than replaced with endpoint names. Must be nonblank, NUL-free and at most 1000 UTF-8 bytes; the backend rejects blank labels. Select the route by its stable option UUID, not this label."},"condition":{"type":["string","null"],"description":"Nonblank natural-language routing condition required for pre_coded and llm_judge. Evaluated in destination order, first match wins, otherwise normal. Omit for human and linked_code."}}
            }}
    );
    json!({
        "type":"object","additionalProperties":false,
        "required":["source","kind","description","human_message_mode","options"],
        "properties":{
            "source":reference,
            "kind":{"enum":["human","linked_code","pre_coded","llm_judge","unconditional","composite"]},
            "description":{"type":"string","maxLength":16000,"description":"Required nonblank human message or generated-report instructions. Automatic routing uses per-destination conditions."},
            "model":{"type":["string","null"]},
            "human_message_mode":{"enum":["written","generated"],"description":"Human only: written displays description; generated asks the selected model for a report. Use written for every nonhuman kind."},
            "normal_label":{"type":["string","null"],"pattern":"\\S","description":"Optional nonblank label for the literal normal choice; omitted or null uses Continue normally and is persisted as null. At most 1000 UTF-8 bytes after trimming."},
            "code":{"oneOf":[{"type":"null"},connection_code_schema()]},
            "composition":composition,
            "options":options,
            "max_traversals":{"type":"integer","minimum":1,"maximum":1000,"default":300,"description":"Cumulative selected-route bound; normal does not traverse. Preserve stored values when editing."},
            "timeout_seconds":{"type":"integer","minimum":1,"maximum":1000,"default":1000,"description":"Seconds, not milliseconds. Preserve stored values when editing."}
        },
        "allOf":[
            {"if":{"properties":{"kind":{"enum":["pre_coded","llm_judge"]}}},"then":{"properties":{"options":{"items":{"required":["condition"],"properties":{"condition":{"type":"string","pattern":"\\S"}}}}}}},
            {"if":{"properties":{"kind":{"const":"human"}}},"then":{"properties":{"description":{"minLength":1,"pattern":"\\S"}}}},
            {"if":{"properties":{"kind":{"const":"unconditional"}}},"then":{"properties":{
                "human_message_mode":{"const":"written"},"model":{"type":"null"},"code":{"type":"null"}
            }}},
            {"if":{"properties":{"kind":{"const":"composite"}}},"then":{"required":["composition"],"properties":{
                "composition":{"type":"object"},"description":{"const":""},"model":{"type":"null"},"code":{"type":"null"},
                "human_message_mode":{"const":"written"},"options":{"items":{"properties":{"condition":{"type":"null"}}}}
            }},"else":{"properties":{"composition":{"type":"null"}}}}
        ]
    })
}

fn connection_tools() -> Vec<Value> {
    let id = json!({"type":"string","format":"uuid"});
    let empty = json!({"type":"object","additionalProperties":false,"properties":{}});
    let by_id = json!({"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":id}});
    let configuration = connection_configuration_schema();
    let save = json!({
        "type":"object","additionalProperties":false,
        "required":["expected_revision","configuration","generation_id","approve_code"],
        "properties":{
            "expected_revision":{"type":["integer","null"],"minimum":1},
            "configuration":configuration,
            "generation_id":{"type":["string","null"],"format":"uuid"},
            "approve_code":{"type":"boolean","description":"Explicit approval of actual generated or linked executable source on Save. Generation alone never activates code; authoring/generation/cancellation failures never authorize dispatch."},
            "replay_native_tasks":{"type":"boolean","default":false,"description":"Explicit consent to create one fresh managed Standard To-do per distinct native endpoint, from its exact saved prompt/model, and connect those copies. Omitted/false rejects native endpoints without mutation. Offline/archived prompts are supported. Originals remain immutable; no native session ownership, execution state or checklist is copied. Provisioning and connection persistence roll back/compensate together. Read resulting refs in the Connection response and refresh list_tasks; never automatically retry an uncertain Save."}
        }
    });
    let create = json!({"type":"object","additionalProperties":false,"required":["connection"],"properties":{"connection":save}});
    let update = json!({"type":"object","additionalProperties":false,"required":["id","connection"],"properties":{"id":id,"connection":save}});
    let mut precode = configuration;
    precode["properties"]["kind"] = json!({"const":"pre_coded"});
    let generation = json!({"type":"object","additionalProperties":false,"required":["configuration"],"properties":{"configuration":precode}});
    let resolve = json!({"type":"object","additionalProperties":false,"required":["id","choice"],"properties":{"id":id,"choice":{"type":"string","description":"Literal normal or an exact available option UUID; selects exactly one destination."}}});
    let control = json!({"type":"object","additionalProperties":false,"required":["id","control"],"properties":{"id":id,"control":{"type":"object","additionalProperties":false,"required":["action","evidence"],"properties":{"action":{"enum":["retry","cancel"]},"evidence":{"type":["string","null"]}}}}});
    let browse = json!({
        "type":"object","additionalProperties":false,"required":["directory","query","recursive"],
        "properties":{
            "directory":{"type":["string","null"],"description":"Local directory, or null for the backend working directory."},
            "query":{"type":"string","description":"Filename search; an empty string lists the directory."},
            "recursive":{"type":"boolean","description":"Bounded recursive name search; does not follow directory symlinks."}
        }
    });
    let inspect = json!({
        "type":"object","additionalProperties":false,"required":["path"],
        "properties":{
            "path":{"type":"string","minLength":1},
            "entrypoint":{"enum":["choose","program",null]},
            "returns":{"oneOf":[{"type":"null"},connection_returns_schema()]}
        }
    });
    [
        ("list_models", "List credential-available model selectors for the addressed project source; without scope uses the historical primary.", json!({"type":"object","additionalProperties":false,"properties":{"project_id":native_scope_property()}})),
        ("get_connection_defaults", "Read the managed absolute code_directory, max_traversals=300 and timeout_seconds=1000. Does not create files. Append a fresh draft UUID to the directory for new code; preserve existing paths and bounds on edits.", empty.clone()),
        ("list_connections", "List shared source routing decisions and their destinations.", empty.clone()),
        ("get_connection", "Read one connection group, revision and approved code provenance.", by_id.clone()),
        ("create_connection", "Save Human, Linked Code, Pre-coded, Judge, Unconditional or Composite routing across owners. Unconditional selects every destination; Composite uses 2–4 distinct enabled kinds and explicit and/or. Judge/Pre-coded criteria use exact option UUIDs in a composition; singular options use per-option conditions. Only selected Connection-only entry targets receive one attempt grant when traversed, respecting prerequisites and permission/capacity; Save does not execute or grant. Approve executable code explicitly and retain any successful generation_id. Native endpoints require replay_native_tasks:true; read returned copy IDs.", create),
        ("update_connection", "Revise the entire routing group (including Unconditional or Composite) with expected_revision. Preserve source, stable option UUIDs, directories and bounds. Cross-owner traversal selects only exact destinations; revision never grants an attempt. Native destinations require replay_native_tasks:true; inspect returned managed copies. Past revisions, original observations and decision evidence remain unchanged.", update),
        ("delete_connection", "Remove future routing while retaining historical decision evidence.", by_id.clone()),
        ("browse_connection_files", "Browse local code files or search filenames with bounded recursion. Read-only: never executes or compiles files.", browse),
        ("inspect_connection_file", "Read selected code, SHA256, language/runtime and finite return contract without execution. Unknown domains require explicit returns. Review source before approving its local execution authority.", inspect),
        ("generate_connection_code", "Start generation for kind pre_coded only, from per-option conditions in first-match order. Maintenance rejects new generation. Uses program entrypoint, 1..N destination values and 0 normal. Can read saved native endpoints without copying or controlling them. Poll the owned job, then Save with its successful generation_id and approve_code:true, plus replay_native_tasks:true for native endpoints. Generation, failure and cancellation never activate code.", generation),
        ("list_connection_generations", "Discover persisted generation jobs to reconcile an uncertain create response before any retry.", empty.clone()),
        ("get_connection_generation", "Read generation status, actual source and digest. Poll until success before explicit Save approval. Approved code has local process authority when later executed, not a sandbox.", by_id.clone()),
        ("cancel_connection_generation", "Cancel the owned generation job without activating code.", by_id),
        ("list_connection_decisions", "Inspect exact human waits, outcomes, retained context and diagnostic receipts. Runtime code/judge errors and no-match continue along normal successors; authoring, generation, cancellation and ownership errors do not authorize dispatch.", empty),
        ("resolve_connection_decision", "Submit one exact human choice to its immutable decision UUID through the canonical first-winner question broker, including literal normal. Identical replay succeeds; stale/conflicting receipts fail; responses cannot answer a later source visit. id is a decision UUID, not a canonical question UUID. Alternatively use answer_question with the canonical UUID.", resolve),
        ("control_connection_decision", "Reconcile/retry or cancel a routing decision. Cancellation and ownership errors never authorize normal dispatch.", control),
    ]
    .into_iter()
    .map(|(name, description, schema)| {
        json!({"name":name,"description":description,"inputSchema":schema})
    })
    .collect()
}

async fn connection_request(
    client: &reqwest::Client,
    base_url: &str,
    project_id: Option<Uuid>,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "get_connection_defaults"
        | "list_connections"
        | "list_connection_decisions"
        | "list_connection_generations" => &[],
        "get_connection"
        | "delete_connection"
        | "get_connection_generation"
        | "cancel_connection_generation" => &["id"],
        "create_connection" => &["connection"],
        "update_connection" => &["id", "connection"],
        "generate_connection_code" => &["configuration"],
        "resolve_connection_decision" => &["id", "choice"],
        "control_connection_decision" => &["id", "control"],
        "browse_connection_files" => &["directory", "query", "recursive"],
        "inspect_connection_file" => &["path", "entrypoint", "returns"],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    let required = if name == "inspect_connection_file" {
        &["path"][..]
    } else {
        fields
    };
    if arguments.keys().any(|key| !fields.contains(&key.as_str()))
        || required.iter().any(|key| !arguments.contains_key(*key))
    {
        return Err(format!(
            "Allowed arguments: {}; required: {}",
            fields.join(", "),
            required.join(", ")
        ));
    }
    let id = if fields.contains(&"id") {
        Some(
            Uuid::parse_str(arguments["id"].as_str().ok_or("id must be a UUID")?)
                .map_err(|_| "id must be a UUID")?,
        )
    } else {
        None
    };
    let request = match name {
        "get_connection_defaults" => client.get(format!("{base_url}/api/connection-defaults")),
        "list_connections" => client.get(format!("{base_url}/api/connections")),
        "list_connection_decisions" => client.get(format!("{base_url}/api/connection-decisions")),
        "list_connection_generations" => {
            client.get(format!("{base_url}/api/connection-generations"))
        }
        "browse_connection_files" => client
            .post(format!("{base_url}/api/connection-files/browse"))
            .json(arguments),
        "inspect_connection_file" => client
            .post(format!("{base_url}/api/connection-files/inspect"))
            .json(arguments),
        "get_connection" => client.get(format!("{base_url}/api/connections/{}", id.unwrap())),
        "delete_connection" => client.delete(format!("{base_url}/api/connections/{}", id.unwrap())),
        "create_connection" => client
            .post(format!("{base_url}/api/connections"))
            .json(&arguments["connection"]),
        "update_connection" => client
            .put(format!("{base_url}/api/connections/{}", id.unwrap()))
            .json(&arguments["connection"]),
        "generate_connection_code" => client
            .post(format!("{base_url}/api/connection-generations"))
            .json(&json!({"configuration":arguments["configuration"]})),
        "get_connection_generation" => client.get(format!(
            "{base_url}/api/connection-generations/{}",
            id.unwrap()
        )),
        "cancel_connection_generation" => client
            .post(format!(
                "{base_url}/api/connection-generations/{}/cancel",
                id.unwrap()
            ))
            .json(&json!({})),
        "resolve_connection_decision" => client
            .post(format!(
                "{base_url}/api/connection-decisions/{}/resolve",
                id.unwrap()
            ))
            .json(&json!({"choice":arguments["choice"]})),
        "control_connection_decision" => client
            .post(format!(
                "{base_url}/api/connection-decisions/{}/control",
                id.unwrap()
            ))
            .json(&arguments["control"]),
        _ => unreachable!(),
    };
    with_project_scope(request, name, project_id)
        .send()
        .await
        .map_err(transport_error)
}


async fn context_request(
    client: &reqwest::Client,
    base_url: &str,
    project_id: Option<Uuid>,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<reqwest::Response, String> {
    let fields: &[&str] = match name {
        "list_context_spaces" => &[],
        "get_context_space" | "delete_context_space" => &["id"],
        "create_context_space" => &["context"],
        "update_context_space" => &["id", "context"],
        "list_task_context_spaces" => &["task_id"],
        "assign_task_context_space" => &["task_id", "assignment"],
        "cancel_task_context_space_assignment" => &["task_id", "context_space_id"],
        _ => return Err(format!("Unknown tool: {name}")),
    };
    if arguments.keys().any(|key| !fields.contains(&key.as_str()))
        || fields.iter().any(|key| !arguments.contains_key(*key))
    {
        return Err(format!(
            "Expected exactly these arguments: {}",
            fields.join(", ")
        ));
    }
    let uuid = |key: &str| -> Result<Uuid, String> {
        let value = arguments[key]
            .as_str()
            .ok_or_else(|| format!("{key} must be a UUID"))?;
        Uuid::parse_str(value).map_err(|_| format!("{key} must be a UUID"))
    };
    let id = if fields.contains(&"id") {
        Some(uuid("id")?)
    } else {
        None
    };
    let task_id = if fields.contains(&"task_id") {
        Some(uuid("task_id")?)
    } else {
        None
    };
    let context_space_id = if fields.contains(&"context_space_id") {
        Some(uuid("context_space_id")?)
    } else {
        None
    };
    let request = match name {
        "list_context_spaces" => client.get(format!("{base_url}/api/context-spaces")),
        "get_context_space" => {
            client.get(format!("{base_url}/api/context-spaces/{}", id.expect("id")))
        }
        "delete_context_space" => {
            client.delete(format!("{base_url}/api/context-spaces/{}", id.expect("id")))
        }
        "create_context_space" => client
            .post(format!("{base_url}/api/context-spaces"))
            .json(&nested_input(arguments.get("context"), "context")?),
        "update_context_space" => client
            .put(format!("{base_url}/api/context-spaces/{}", id.expect("id")))
            .json(&nested_input(arguments.get("context"), "context")?),
        "list_task_context_spaces" => client.get(format!(
            "{base_url}/api/tasks/{}/context-spaces",
            task_id.expect("task_id")
        )),
        "assign_task_context_space" => client
            .post(format!(
                "{base_url}/api/tasks/{}/context-spaces",
                task_id.expect("task_id")
            ))
            .json(&nested_input(arguments.get("assignment"), "assignment")?),
        "cancel_task_context_space_assignment" => client.delete(format!(
            "{base_url}/api/tasks/{}/context-spaces/{}",
            task_id.expect("task_id"),
            context_space_id.expect("context_space_id")
        )),
        _ => unreachable!(),
    };
    with_project_scope(request, name, project_id)
        .send()
        .await
        .map_err(transport_error)
}

async fn call_tool(
    client: &reqwest::Client,
    base_url: &str,
    project_id: Option<Uuid>,
    params: Option<&Value>,
) -> Result<Value, String> {
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| "Invalid tool parameters".to_owned())?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing tool name".to_owned())?;
    let arguments = match params.get("arguments") {
        None => serde_json::Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return Err("Tool arguments must be an object".into()),
    };
    let result = match name {
        "read_task_context" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Target { project_id: Uuid, task_id: Uuid, owner: crate::inspection::ContextOwner }
            let target: Target = serde_json::from_value(Value::Object(arguments))
                .map_err(|_| "Expected only project_id, task_id and exact owner".to_owned())?;
            if project_id.is_some_and(|pin| pin != target.project_id) {
                return Err("Context target differs from configured project".into());
            }
            let path = env::var_os(CONTEXT_GRANT_FILE).ok_or("No private context delegation configured")?;
            let grant = crate::context_client::PrivateGrant::load(std::path::Path::new(&path))
                .map_err(|_| "No usable private context delegation".to_owned())?;
            let report = grant.read_mcp(client, base_url, target.project_id, target.task_id, &target.owner)
                .await.map_err(|error| error.to_string())?;
            return Ok(tool_result(serde_json::to_value(report).map_err(|_| "Invalid context report")?));
        }
        "open_task_context_draft" | "save_task_context_draft" => {
            let args = Value::Object(arguments);
            let (target, change) = if name == "save_task_context_draft" {
                let args: DraftSaveTarget = serde_json::from_value(args)
                    .map_err(|_| "Invalid context draft save arguments")?;
                (args.target, Some(args.change))
            } else {
                (serde_json::from_value(args).map_err(|_| "Invalid context draft open arguments")?, None)
            };
            if project_id.is_some_and(|pin| pin != target.project_id) {
                return Err("Draft target differs from configured project".into());
            }
            let path = env::var_os(CONTEXT_DRAFT_GRANT_FILE).ok_or("No private context draft delegation configured")?;
            let grant = crate::context_client::PrivateGrant::load(std::path::Path::new(&path))
                .map_err(|_| "No usable private context draft delegation".to_owned())?;
            let draft = grant.draft_mcp(client, base_url, target.project_id, target.task_id, &target.owner, change.as_ref())
                .await.map_err(|error| error.to_string())?;
            return Ok(tool_result(draft));
        }
        "import_task_images" => {
            let request: crate::types::TaskImageImportRequest =
                serde_json::from_value(Value::Object(arguments))
                    .map_err(|error| format!("Invalid image import request: {error}"))?;
            client
                .post(format!("{base_url}/api/task-images/import"))
                .json(&request)
                .send()
                .await
        }
        "get_screenshots"
        | "take_screenshot"
        | "prompt_agent_with_screenshots"
        | "clear_screenshots" => Ok(screenshot_request(client, base_url, name, &arguments).await?),
        "list_managed_agents"
        | "get_managed_agent"
        | "create_managed_agent"
        | "update_managed_agent"
        | "control_managed_agent"
        | "delete_managed_agent" => {
            Ok(managed_agent_request(client, base_url, project_id, name, &arguments).await?)
        }
        "get_hierarchy" | "list_workspaces" | "list_models" | "create_native_tab" | "create_native_agent" => {
            Ok(native_source_request(client, base_url, project_id, name, &arguments).await?)
        }
        "focus_native_agent" | "update_native_agent" | "delete_native_agent" => {
            Ok(native_agent_request(client, base_url, name, &arguments).await?)
        }
        "list_projects"
        | "get_project_native_source"
        | "create_project"
        | "rename_project"
        | "get_project_goals"
        | "get_project_goals_review"
        | "get_completion_check"
        | "submit_completion_candidate"
        | "set_project_goals"
        | "delete_project"
        | "reconcile_project"
        | "control_project_parallelism"
        | "control_project_agent_limit" => {
            Ok(project_binding_request(client, base_url, name, &arguments).await?)
        }
        "get_maintenance" => {
            if !arguments.is_empty() {
                return Err("get_maintenance does not accept arguments".into());
            }
            client
                .get(format!("{base_url}/api/maintenance"))
                .send()
                .await
        }
        "acquire_maintenance" | "release_maintenance" => {
            let request: crate::maintenance::MaintenanceRequest =
                serde_json::from_value(Value::Object(arguments))
                    .map_err(|error| format!("Invalid maintenance request: {error}"))?;
            let action = if name == "acquire_maintenance" {
                "acquire"
            } else {
                "release"
            };
            client
                .post(format!("{base_url}/api/maintenance/{action}"))
                .json(&request)
                .send()
                .await
        }
        "get_user_presence" => {
            if !arguments.is_empty() {
                return Err("get_user_presence does not accept arguments".into());
            }
            client.get(format!("{base_url}/api/presence")).send().await
        }
        "set_user_presence" => {
            if arguments.keys().any(|key| key != "presence") {
                return Err("Unknown field in set_user_presence".into());
            }
            let presence: crate::types::UserPresence =
                serde_json::from_value(nested_input(arguments.get("presence"), "presence")?)
                    .map_err(|error| format!("Invalid user presence: {error}"))?;
            client
                .put(format!("{base_url}/api/presence"))
                .json(&presence)
                .send()
                .await
        }
        "list_questions" | "get_question" | "answer_question" => {
            Ok(question_request(client, base_url, name, &arguments).await?)
        }
        "list_todo_sources"
        | "list_todo_bindings"
        | "bind_todo_source"
        | "unbind_todo_source"
        | "list_todo_lists"
        | "get_todo_history"
        | "list_todo_transitions"
        | "create_todo_transition" => Ok(todo_request(client, base_url, name, &arguments).await?),
        "save_project" | "list_project_saves" | "load_project" | "get_project_history" => {
            Ok(project_save_request(client, base_url, project_id, name, &arguments).await?)
        }
        "get_usage" => {
            if !arguments.is_empty() {
                return Err("get_usage does not accept arguments".into());
            }
            client.get(format!("{base_url}/api/usage")).send().await
        }
        "set_usage_policy" => {
            if arguments.keys().any(|key| key != "policy") {
                return Err("Unknown field in set_usage_policy".into());
            }
            let policy = nested_input(arguments.get("policy"), "policy")?;
            let policy: crate::usage::UsageGuardPolicy = serde_json::from_value(policy)
                .map_err(|error| format!("Invalid usage policy: {error}"))?;
            client
                .put(format!("{base_url}/api/usage/policy"))
                .json(&policy)
                .send()
                .await
        }
        "clean_up_completed_tasks" => {
            if arguments.len() != 1 { return Err("Expected exactly project_id".into()); }
            let id = arguments.get("project_id").and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok()).ok_or("project_id must be a UUID")?;
            client.delete(format!("{base_url}/api/tasks/completed")).query(&[("project_id", id)])
                .send().await
        }
        "list_task_goal_attempts" => {
            if arguments.len() != 1 {
                return Err("Expected exactly task_id".into());
            }
            let id = arguments.get("task_id").and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok()).ok_or("task_id must be a UUID")?;
            with_project_scope(client.get(format!("{base_url}/api/tasks/{id}/goal-attempts")), name, project_id)
                .send().await
        }
        "get_queue_state" => {
            if !arguments.is_empty() { return Err("get_queue_state does not accept arguments".into()); }
            with_project_scope(client.get(format!("{base_url}/api/queue")), name, project_id).send().await
        }
        "list_tasks" => {
            with_project_scope(
                client.get(format!("{base_url}/api/tasks")),
                name,
                project_id,
            )
            .send()
            .await
        }
        "create_task_list" => {
            let body = Value::Object(arguments);
            crate::types::validate_authoring_scope("CreateTaskList", &body)
                .map_err(|error| error.to_string())?;
            let request = serde_json::from_value::<crate::types::CreateTaskList>(body)
                .map_err(|error| format!("Invalid task list: {error}"))?
                .normalize()
                .map_err(|error| error.to_string())?;
            with_project_scope(client.post(format!("{base_url}/api/task-lists")).json(&request), name, project_id)
                .send()
                .await
        }
        "create_task" => {
            if arguments.keys().any(|key| key != "task") {
                return Err("Unknown field in create_task".into());
            }
            let task = nested_input(arguments.get("task"), "task")?;
            crate::types::validate_authoring_scope("CreateTask", &task)
                .map_err(|error| error.to_string())?;
            let task = serde_json::from_value::<CreateTask>(task)
                .map_err(|error| format!("Invalid task: {error}"))?
                .normalize()
                .map_err(|error| error.to_string())?;
            with_project_scope(
                client.post(format!("{base_url}/api/tasks")).json(&task),
                name,
                project_id,
            )
            .send()
            .await
        }
        "update_task" => {
            if arguments
                .keys()
                .any(|key| key != "task_id" && key != "update")
            {
                return Err("Unknown field in update_task".into());
            }
            let id = arguments
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or("Missing task_id")?;
            let id = Uuid::parse_str(id).map_err(|_| "task_id must be a UUID v4")?;
            if id.get_version_num() != 4 {
                return Err("task_id must be a UUID v4".into());
            }
            let update = nested_input(arguments.get("update"), "update")?;
            crate::types::validate_authoring_scope("UpdateTask", &update)
                .map_err(|error| error.to_string())?;
            let update = serde_json::from_value::<UpdateTask>(update)
                .map_err(|error| format!("Invalid task update: {error}"))?
                .normalize()
                .map_err(|error| error.to_string())?;
            with_project_scope(
                client
                    .patch(format!("{base_url}/api/tasks/{id}"))
                    .json(&update),
                name,
                project_id,
            )
            .send()
            .await
        }
        "duplicate_task" => {
            if arguments.keys().any(|key| key != "task_id") {
                return Err("Unknown field in duplicate_task".into());
            }
            let id = arguments
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or("Missing task_id")?;
            let id = Uuid::parse_str(id).map_err(|_| "task_id must be a UUID v4")?;
            if id.get_version_num() != 4 {
                return Err("task_id must be a UUID v4".into());
            }
            with_project_scope(
                client
                    .post(format!("{base_url}/api/tasks/{id}/duplicate"))
                    .json(&json!({})),
                name,
                project_id,
            )
            .send()
            .await
        }
        "reorder_tasks" => {
            if arguments.keys().any(|key| key != "order") {
                return Err("Unknown field in reorder_tasks".into());
            }
            let order = nested_input(arguments.get("order"), "order")?;
            crate::types::validate_authoring_scope("ReorderTasks", &order)
                .map_err(|error| format!("Invalid task order: {error}"))?;
            let input = serde_json::from_value::<crate::types::ReorderTasks>(order)
                .map_err(|error| format!("Invalid task order: {error}"))?;
            with_project_scope(
                client
                    .put(format!("{base_url}/api/tasks/order"))
                    .json(&input),
                name,
                project_id,
            )
            .send()
            .await
        }
        "set_task_status" => {
            if arguments.keys().any(|key| key != "task_id" && key != "status") {
                return Err("Unknown field in set_task_status".into());
            }
            let id = arguments
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or("Missing task_id")?;
            let id = Uuid::parse_str(id).map_err(|_| "task_id must be a UUID v4")?;
            if id.get_version_num() != 4 {
                return Err("task_id must be a UUID v4".into());
            }
            let status: crate::types::SetStatus = serde_json::from_value(json!({
                "status": arguments.get("status").ok_or("Missing status")?
            })).map_err(|error| format!("Invalid status: {error}"))?;
            with_project_scope(
                client
                    .patch(format!("{base_url}/api/tasks/{id}/status"))
                    .json(&status),
                name,
                project_id,
            )
            .send()
            .await
        }
        "list_context_spaces"
        | "get_context_space"
        | "create_context_space"
        | "update_context_space"
        | "delete_context_space"
        | "list_task_context_spaces"
        | "assign_task_context_space"
        | "cancel_task_context_space_assignment" => {
            Ok(context_request(client, base_url, project_id, name, &arguments).await?)
        }

        "get_connection_defaults"
        | "list_connections"
        | "get_connection"
        | "create_connection"
        | "update_connection"
        | "delete_connection"
        | "browse_connection_files"
        | "inspect_connection_file"
        | "generate_connection_code"
        | "list_connection_generations"
        | "get_connection_generation"
        | "cancel_connection_generation"
        | "list_connection_decisions"
        | "resolve_connection_decision"
        | "control_connection_decision" => {
            Ok(connection_request(client, base_url, project_id, name, &arguments).await?)
        }
        _ => return Err(format!("Unknown tool: {name}")),
    }
    .map_err(transport_error)?;
    let status = result.status();
    if status == reqwest::StatusCode::NO_CONTENT {
        return Ok(tool_result(Value::Null));
    }
    let body = result.text().await.map_err(transport_error)?;
    let value = serde_json::from_str::<Value>(&body);
    if !status.is_success() {
        let detail = match &value {
            Ok(value) => value.get("detail").unwrap_or(value).to_string(),
            Err(_) => body,
        };
        return Err(format!("Backend rejected the request ({status}): {detail}"));
    }
    let value = value.map_err(|_| "Backend returned invalid JSON. If this was a mutation, its outcome is UNKNOWN; inspect the exact persisted resource and receipts before retrying.".to_owned())?;
    Ok(tool_result(value))
}

fn local_api_url(value: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(value).context("Invalid TASK_TRACKER_API_URL")?;
    anyhow::ensure!(
        url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/"),
        "TASK_TRACKER_API_URL must be a local HTTP origin"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn nested_input(value: Option<&Value>, name: &str) -> Result<Value, String> {
    match value {
        Some(Value::String(value)) => {
            serde_json::from_str(value).map_err(|_| format!("Invalid {name} JSON"))
        }
        Some(value) => Ok(value.clone()),
        None => Err(format!("Missing {name}")),
    }
}

fn transport_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "Backend request timed out. If this was a mutation, its outcome is UNKNOWN; inspect the exact persisted resource and receipts before retrying.".to_owned()
    } else {
        "Backend response was not confirmed. If this was a mutation, its outcome is UNKNOWN; inspect the exact persisted resource and receipts before retrying.".to_owned()
    }
}

fn tool_result(value: Value) -> Value {
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false})
}

fn tool_error(message: String) -> Value {
    json!({"content":[{"type":"text","text":message}],"isError":true})
}

fn success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

async fn write_json(output: &mut tokio::io::Stdout, value: Value) -> anyhow::Result<()> {
    output
        .write_all(value.to_string().as_bytes())
        .await
        .context("writing MCP response")?;
    output
        .write_all(b"\n")
        .await
        .context("writing MCP newline")?;
    output.flush().await.context("flushing MCP response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn context_tool_rejects_credentials_and_paths_before_grant_lookup() {
        let client = reqwest::Client::new();
        let project = Uuid::new_v4();
        let task = Uuid::new_v4();
        let owner = json!({"kind":"managed","agent_id":Uuid::new_v4()});
        let granted_fields = inspection_tool()["inputSchema"]["properties"].as_object().unwrap().clone();
        assert_eq!(granted_fields.len(), 3);
        for forbidden in ["grant", "grant_file", "api_url", "socket"] {
            assert!(!granted_fields.contains_key(forbidden));
            let mut args = json!({"project_id":project,"task_id":task,"owner":owner});
            args[forbidden] = json!("must-not-be-echoed");
            let error = call_tool(&client, "http://127.0.0.1:0", Some(project),
                Some(&json!({"name":"read_task_context","arguments":args}))).await.unwrap_err();
            assert_eq!(error, "Expected only project_id, task_id and exact owner");
        }
    }

    #[tokio::test]
    async fn project_parallelism_rejects_invalid_envelopes_before_transport() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let id = Uuid::new_v4();
        for arguments in [
            json!({}),
            json!({"id":id}),
            json!({"id":"../queue","control":{"max_parallel_tasks":2}}),
            json!({"project_id":id,"control":{"max_parallel_tasks":2}}),
            json!({"id":id,"project_id":id,"control":{"max_parallel_tasks":2}}),
            json!({"id":id,"control":"{\"max_parallel_tasks\":2}"}),
            json!({"id":id,"control":{}}),
            json!({"id":id,"control":{"max_parallel_tasks":null}}),
            json!({"id":id,"control":{"max_parallel_tasks":"2"}}),
            json!({"id":id,"control":{"max_parallel_tasks":2.0}}),
            json!({"id":id,"control":{"max_parallel_tasks":true}}),
            json!({"id":id,"control":{"max_parallel_tasks":0}}),
            json!({"id":id,"control":{"max_parallel_tasks":17}}),
            json!({"id":id,"control":{"max_parallel_tasks":2,"playing":true}}),
        ] {
            assert!(
                call_tool(
                    &client,
                    &base,
                    Some(Uuid::new_v4()),
                    Some(&json!({"name":"control_project_parallelism","arguments":arguments}))
                )
                .await
                .is_err(),
                "accepted {arguments}"
            );
            assert!(
                matches!(listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "contacted backend for {arguments}"
            );
        }
    }

    #[tokio::test]
    async fn project_agent_limit_rejects_invalid_envelopes_before_transport() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let id = Uuid::new_v4();
        for arguments in [
            json!({}),
            json!({"id":id}),
            json!({"id":"../queue","control":{"max_agents":2}}),
            json!({"id":id,"project_id":id,"control":{"max_agents":2}}),
            json!({"id":id,"control":"{\"max_agents\":2}"}),
            json!({"id":id,"control":{}}),
            json!({"id":id,"control":{"max_agents":null}}),
            json!({"id":id,"control":{"max_agents":"2"}}),
            json!({"id":id,"control":{"max_agents":2.0}}),
            json!({"id":id,"control":{"max_agents":true}}),
            json!({"id":id,"control":{"max_agents":0}}),
            json!({"id":id,"control":{"max_agents":65536}}),
            json!({"id":id,"control":{"max_agents":2,"playing":true}}),
        ] {
            assert!(
                call_tool(
                    &client,
                    &base,
                    Some(Uuid::new_v4()),
                    Some(&json!({"name":"control_project_agent_limit","arguments":arguments}))
                )
                .await
                .is_err(),
                "accepted {arguments}"
            );
            assert!(
                matches!(listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "contacted backend for {arguments}"
            );
        }
    }

    #[tokio::test]
    async fn task_authoring_rejects_invalid_prerequisites_and_scope_before_transport() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let id = Uuid::new_v4();
        let oversized: Vec<_> = (0..65).map(|_| Uuid::new_v4()).collect();
        for field in [
            json!({"prerequisite_ids":null}),
            json!({"prerequisite_ids":[id,id]}),
            json!({"prerequisite_ids":oversized}),
            json!({"prerequisite_ids":["../queue"]}),
            json!({"blocked_by":[]}),
            json!({"project_id":id}),
            json!({"space_id":null}),
        ] {
            let mut body = json!({"title":"Ordinary","model":"provider/model"});
            body.as_object_mut()
                .unwrap()
                .extend(field.as_object().unwrap().clone());
            for (name, arguments) in [
                ("create_task", json!({"task":body})),
                ("update_task", json!({"task_id":id,"update":body})),
            ] {
                assert!(
                    call_tool(
                        &client,
                        &base,
                        Some(Uuid::new_v4()),
                        Some(&json!({"name":name,"arguments":arguments})),
                    )
                    .await
                    .is_err(),
                    "{name} accepted {field}"
                );
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                    "{name} contacted backend for invalid {field}"
                );
            }
        }
        for arguments in [
            json!({"task_id":"../queue","update":{"title":"Ordinary"}}),
            json!({"task_id":id,"update":{"title":"Ordinary"},"project_id":id}),
        ] {
            assert!(
                call_tool(
                    &client,
                    &base,
                    Some(Uuid::new_v4()),
                    Some(&json!({"name":"update_task","arguments":arguments})),
                )
                .await
                .is_err()
            );
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        }
    }

    #[tokio::test]
    async fn managed_agent_control_honors_explicit_scope_without_starting_project() {
        let native = crate::project_binding::tests::Server::start(false);
        let database = native.database();
        let configured = crate::project_binding::create(
            &database,
            &native.herdr,
            crate::types::CreateProject {
                name: Some("Configured roster".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let owner = crate::project_binding::create(
            &database,
            &native.herdr,
            crate::types::CreateProject {
                name: Some("Explicit roster".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let agent = crate::store::create_managed_agent_in(
            &database,
            owner.id,
            crate::types::CreateManagedAgent {
                name: "Reviewer".into(),
                model: "provider/model".into(),
                color: "#123abc".into(),
            },
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = crate::api::AppState::new_with_herdr(
            database,
            native.directory().to_owned(),
            native.directory().join("saves"),
            base.clone(),
            native.herdr.clone(),
            None,
        ).unwrap();
        let app = crate::api::router(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        for playing in [false, true] {
            let result = call_tool(
                &client,
                &base,
                Some(configured.id),
                Some(&json!({
                    "name":"control_managed_agent",
                    "arguments":{"id":agent.id,"control":{"playing":playing},"project_id":owner.id}
                })),
            )
            .await
            .unwrap();
            assert_eq!(result["structuredContent"]["id"], agent.id.to_string());
            assert_eq!(
                result["structuredContent"]["project_id"],
                owner.id.to_string()
            );
            assert_eq!(result["structuredContent"]["paused"], !playing);
            assert!(
                !state
                    .queue
                    .for_project(owner.id)
                    .unwrap()
                    .state()
                    .await
                    .playing
            );
        }
        let rejection = call_tool(
            &client,
            &base,
            Some(configured.id),
            Some(&json!({
                "name":"control_managed_agent",
                "arguments":{"id":agent.id,"control":{"playing":false}}
            })),
        )
        .await
        .unwrap_err();
        assert!(rejection.contains("managed_agent_not_found"), "{rejection}");
        assert!(
            !state
                .queue
                .for_project(owner.id)
                .unwrap()
                .managed_agent(agent.id)
                .await
                .unwrap()
                .paused
        );
        server.abort();
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn project_tools_override_source_scope_and_load_without_a_destination() {
        let native = crate::project_binding::tests::Server::start(false);
        let database = native.database();
        crate::usage::save_policy(
            &database,
            &crate::usage::UsageGuardPolicy {
                enabled: false,
                ..crate::usage::UsageGuardPolicy::default()
            },
        )
        .unwrap();
        let configured = crate::project_binding::create(
            &database,
            &native.herdr,
            crate::types::CreateProject {
                name: Some("Configured destination".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let source = crate::project_binding::create(
            &database,
            &native.herdr,
            crate::types::CreateProject {
                name: Some("Explicit source".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        crate::store::select_project(&database, configured.id).unwrap();
        let source_task = crate::store::create_in(
            &database,
            source.id,
            serde_json::from_value(json!({"title":"Source evidence"})).unwrap(),
        )
        .unwrap();
        let source_task = crate::store::set_status_in(
            &database,
            source.id,
            source_task.id,
            crate::types::Status::Done,
        )
        .unwrap();
        let configured_task = crate::store::create_in(
            &database,
            configured.id,
            serde_json::from_value(json!({"title":"Destination must stay untouched"})).unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = crate::api::AppState::new_with_herdr(
            database.clone(),
            native.directory().to_owned(),
            native.directory().join("saves"),
            base.clone(),
            native.herdr.clone(),
            None,
        ).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::api::router(state))
                .await
                .unwrap();
        });
        let client = reqwest::Client::new();
        let saved = call_tool(
            &client,
            &base,
            Some(configured.id),
            Some(&json!({
                "name":"save_project","arguments":{"project_id":source.id}
            })),
        )
        .await
        .unwrap();
        assert_eq!(saved["structuredContent"]["project_name"], source.name);
        assert_eq!(
            crate::store::selected_project(&database).unwrap(),
            configured.id
        );
        let listed = call_tool(
            &client,
            &base,
            Some(Uuid::new_v4()),
            Some(&json!({
                "name":"list_project_saves","arguments":{}
            })),
        )
        .await
        .unwrap();
        assert_eq!(
            listed["structuredContent"]["saves"][0]["filename"],
            saved["structuredContent"]["filename"]
        );
        let mut imported = Vec::new();
        for _ in 0..2 {
            let loaded = call_tool(&client, &base, Some(configured.id), Some(&json!({
                "name":"load_project","arguments":{"filename":saved["structuredContent"]["filename"]}
            }))).await.unwrap();
            let id = Uuid::parse_str(
                loaded["structuredContent"]["project"]["id"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_ne!(id, configured.id);
            assert_ne!(id, source.id);
            assert!(!imported.contains(&id));
            imported.push(id);
            assert_eq!(crate::store::selected_project(&database).unwrap(), id);
            let project = crate::project_binding::project(&database, id).unwrap();
            assert_eq!(
                project.workspace_binding.status,
                crate::types::WorkspaceBindingStatus::Ready,
            );
            assert!(project.workspace_binding.workspace_id.is_some());
            assert!(project.workspace_binding.durable_id.is_some());
            assert_ne!(
                project.workspace_binding.workspace_id,
                configured.workspace_binding.workspace_id,
            );
            assert_ne!(
                project.workspace_binding.workspace_id,
                source.workspace_binding.workspace_id,
            );
            let tasks = crate::store::list_in(&database, id).unwrap();
            assert_eq!(tasks.len(), 1);
            assert_ne!(tasks[0].id, source_task.id);
            assert_eq!(tasks[0].title, source_task.title);
            assert_eq!(tasks[0].status, source_task.status);
            let history = call_tool(
                &client,
                &base,
                Some(id),
                Some(&json!({"name":"get_project_history","arguments":{}})),
            )
            .await
            .unwrap();
            let archives = history["structuredContent"]["archives"].as_array().unwrap();
            assert_eq!(archives.len(), 1);
            assert_eq!(archives[0]["source_project_id"], json!(source.id));
        }
        let history = call_tool(
            &client,
            &base,
            Some(imported[0]),
            Some(&json!({
                "name":"get_project_history","arguments":{"project_id":source.id}
            })),
        )
        .await
        .unwrap();
        assert_eq!(history["structuredContent"]["archives"], json!([]));
        let projects = crate::store::projects(&database).unwrap().0;
        for id in [source.id, configured.id, imported[0], imported[1]] {
            assert!(projects.iter().any(|project| project.id == id));
        }
        assert_eq!(
            crate::store::list_in(&database, source.id).unwrap(),
            vec![source_task],
        );
        assert_eq!(
            crate::store::list_in(&database, configured.id).unwrap(),
            vec![configured_task],
        );
        server.abort();
    }

    #[tokio::test]
    async fn todo_project_tools_never_fall_back_to_configured_scope() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        for name in [
            "list_todo_bindings",
            "bind_todo_source",
            "unbind_todo_source",
            "list_todo_lists",
            "get_todo_history",
            "list_todo_transitions",
            "create_todo_transition",
        ] {
            let result = call_tool(
                &client,
                &base_url,
                Some(Uuid::new_v4()),
                Some(&json!({"name":name,"arguments":{}})),
            )
            .await;
            assert!(result.is_err(), "{name} accepted implicit project scope");
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "{name} contacted the backend without explicit project scope"
            );
        }
    }

    #[test]
    fn rejects_nonlocal_adapter_destinations() {
        for url in [
            "https://localhost",
            "http://evil.example",
            "http://localhost@evil.example",
            "http://localhost/path",
            "http://localhost/?token=a",
            "http://localhost/#secret",
        ] {
            assert!(local_api_url(url).is_err(), "{url}");
        }
        assert_eq!(
            local_api_url("http://127.0.0.1:18761/").unwrap(),
            "http://127.0.0.1:18761"
        );
    }

    #[test]
    fn scopes_task_context_tools_but_not_global_context_tools() {
        assert!(project_scoped_tool("list_task_context_spaces"));
        assert!(project_scoped_tool("assign_task_context_space"));
        assert!(project_scoped_tool("cancel_task_context_space_assignment"));
        assert!(!project_scoped_tool("list_context_spaces"));
        assert!(!project_scoped_tool("update_context_space"));
    }

    #[tokio::test]
    async fn resource_tools_reject_path_injection_and_extra_mutation_fields() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let cases = [
            ("get_project_native_source", json!({})),
            ("get_project_native_source", json!({"project_id":"../queue"})),
            ("get_project_native_source", json!({"project_id":Uuid::new_v4(),"owner":"any"})),
            ("create_project", json!({"project":{"operation_id":Uuid::new_v4()},"native_source":"private_editor"})),
            ("create_project", json!({"project":{"operation_id":Uuid::new_v4()},"native_source":"legacy"})),
            ("create_project", json!({"project":{"operation_id":Uuid::new_v4()},"native_source":null})),
            ("create_project", json!({"project":{"operation_id":Uuid::new_v4()},"native_source":{"legacy":null}})),
            ("create_project", json!({"project":{"operation_id":Uuid::new_v4()},"native_source":"/tmp/untrusted"})),
            ("get_hierarchy", json!({"project_id":null})),
            ("list_models", json!({"project_id":"../models"})),
            ("create_native_agent", json!({"agent":{},"endpoint":"/tmp/untrusted"})),
            ("focus_native_agent", json!({"id":"p","project_id":Uuid::new_v4(),"workspace_id":"w","tab_id":"t","expected_name":"Agent"})),
            ("focus_native_agent", json!({"id":"p","project_id":Uuid::new_v4(),"workspace_id":"w","tab_id":"t","expected_name":"Agent","expected_occupancy_id":null})),
            ("list_task_goal_attempts", json!({"task_id":"../tasks"})),
            ("list_task_goal_attempts", json!({"task_id":"123e4567-e89b-42d3-a456-426614174000","project_id":"bad"})),
            ("save_project", json!({"project_id":"../queue"})),
            ("save_project", json!({"project_id":null})),
            ("get_project_history", json!({"project_id":7})),
            ("load_project", json!({"filename":"../project.json"})),
            ("load_project", json!({"filename":"/tmp/project.json"})),
            (
                "load_project",
                json!({"filename":"project.json","project_id":"123e4567-e89b-42d3-a456-426614174000"}),
            ),
            (
                "list_project_saves",
                json!({"project_id":"123e4567-e89b-42d3-a456-426614174000"}),
            ),
            ("duplicate_task", json!({"task_id":"../../queue"})),
            (
                "duplicate_task",
                json!({"task_id":"123e4567-e89b-42d3-a456-426614174000","status":"doing"}),
            ),
            (
                "reorder_tasks",
                json!({"order":{"expected_version":1,"task_ids":[]},"override":true}),
            ),
            (
                "reorder_tasks",
                json!({"order":{"expected_version":1,"task_ids":[],"status":"doing"}}),
            ),
            ("reorder_tasks", json!({"order":{"task_ids":[]}})),
            ("reorder_tasks", json!({"order":{"expected_version":1,"task_ids":[],"lane_move":null}})),
            ("reorder_tasks", json!({"order":{"expected_version":1,"task_ids":[],"lane_move":{
                "task_id":Uuid::new_v4(),"agent_id":Uuid::new_v4(),"model":"provider/model"
            }}})),
            (
                "set_task_status",
                json!({"change":{"task_id":"../../queue","status":"doing"}}),
            ),
            (
                "control_connection_decision",
                json!({"id":"../../queue","control":{"action":"cancel"}}),
            ),
            (
                "control_managed_agent",
                json!({"id":"../../queue","control":{"playing":false}}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":false},"project_id":null}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":false},"override":true}),
            ),
            ("control_managed_agent", json!({"id":Uuid::new_v4()})),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":"{\"playing\":false}"}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":null}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{}}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":null}}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":"false"}}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":0}}),
            ),
            (
                "control_managed_agent",
                json!({"id":Uuid::new_v4(),"control":{"playing":false,"paused":true}}),
            ),
            (
                "control_connection_decision",
                json!({"id":"123e4567-e89b-42d3-a456-426614174000","control":{"action":"cancel"},"override":true}),
            ),
            (
                "browse_connection_files",
                json!({"directory":null,"query":"","recursive":false,"execute":true}),
            ),
            (
                "inspect_connection_file",
                json!({"path":"/tmp/rule.py","command":"execute"}),
            ),
            (
                "list_todo_sources",
                json!({"project_id":"123e4567-e89b-42d3-a456-426614174000"}),
            ),
            ("get_maintenance", json!({"project_id":Uuid::new_v4()})),
            ("acquire_maintenance", json!({"operation_id":"../queue"})),
            (
                "acquire_maintenance",
                json!({"operation_id":Uuid::new_v4(),"project_id":Uuid::new_v4()}),
            ),
            ("release_maintenance", json!({"operation_id":null})),
            ("list_todo_lists", json!({"project_id":"../queue"})),
            (
                "get_todo_history",
                json!({"project_id":"123e4567-e89b-42d3-a456-426614174000","list_id":"123e4567-e89b-42d3-a456-426614174001","limit":"50"}),
            ),
            (
                "bind_todo_source",
                json!({"project_id":"123e4567-e89b-42d3-a456-426614174000","binding":"{}"}),
            ),
            (
                "create_todo_transition",
                json!({"project_id":"123e4567-e89b-42d3-a456-426614174000","list_id":"../../queue","transition":{}}),
            ),
        ];
        for (name, arguments) in cases {
            let result = call_tool(
                &client,
                &base_url,
                None,
                Some(&json!({"name":name,"arguments":arguments})),
            )
            .await;
            assert!(result.is_err(), "{name} accepted invalid arguments");
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "{name} contacted the backend before rejecting invalid arguments"
            );
        }
    }
}
