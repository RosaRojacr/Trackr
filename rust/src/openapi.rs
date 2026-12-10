//! Build-time HTTP contract export; never used to validate or coerce requests.
//!
//! The route manifest is shared with Axum. Schemas are derived twice because
//! Serde's input defaults/omissions differ from its serialized output. Extend
//! authoritative wire types for new domains, then register their routes in
//! api_routes.rs. Only anonymous JSON envelopes need schema-only views here.

use axum::http::StatusCode;
use schemars::{
    JsonSchema, Schema, SchemaGenerator,
    generate::{Contract, SchemaSettings},
    transform::{RecursiveTransform, Transform},
};
use serde_json::{Map, Value, json};

use crate::{routing, todos::TodoHistoryQuery};

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ConnectionList {
    pub connections: Vec<routing::Connection>,
}

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct GenerationList {
    pub generations: Vec<routing::Generation>,
}

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DecisionList {
    pub decisions: Vec<routing::Decision>,
}

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ErrorBody {
    pub detail: ErrorDetail,
}

#[derive(JsonSchema)]
#[schemars(untagged)]
pub enum ErrorDetail {
    Message(String),
    Coded(CodedError),
}

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct CodedError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(JsonSchema)]
#[schemars(rename_all = "snake_case")]
pub enum ErrorCode {
    TaskNotFound,
    TaskConflict,
    TaskOrderConflict,
    ProjectNotFound,
    ProjectConflict,
    ManagedAgentNotFound,
    ManagedAgentConflict,
    ProjectSaveNotFound,
    ProjectSaveInvalid,
    ProjectSaveConflict,
    ExecutionValidation,
    ExecutionConflict,
    ExecutionNotFound,
    ContextDenied,
    ContextNotFound,
    ContextInternal,
    ContextDraftConflict,
    ContextDraftInvalid,
}

const COMPONENTS: &str = "#/components/schemas/";

struct Schemas {
    generator: SchemaGenerator,
    prefix: &'static str,
}

impl Schemas {
    fn new(contract: Contract, prefix: &'static str) -> Self {
        let generator = SchemaSettings::draft2020_12()
            .with(|settings| {
                settings.contract = contract;
                settings.definitions_path = "/components/schemas".into();
            })
            .into_generator();
        Self { generator, prefix }
    }

    fn schema<T: JsonSchema>(&mut self) -> Value {
        namespaced(self.generator.subschema_for::<T>(), self.prefix)
    }

    fn finish(mut self, components: &mut Map<String, Value>) {
        for (name, schema) in self.generator.take_definitions(true) {
            let name = format!("{}{name}", self.prefix);
            let schema = Schema::try_from(schema).expect("Schemars definitions are schemas");
            assert!(
                components
                    .insert(name, namespaced(schema, self.prefix))
                    .is_none()
            );
        }
    }
}

// Use the schema-aware visitor rather than walking arbitrary JSON: a user
// default/example containing a literal "$ref" must never be rewritten.
fn namespaced(mut schema: Schema, prefix: &str) -> Value {
    RecursiveTransform(|schema: &mut Schema| {
        if let Some(Value::String(reference)) = schema.get_mut("$ref") {
            if let Some(name) = reference.strip_prefix(COMPONENTS) {
                *reference = format!("{COMPONENTS}{prefix}{name}");
            }
        }
    })
    .transform(&mut schema);
    schema.to_value()
}

fn json_response(status: u16, schema: Option<&Value>) -> Value {
    let mut response = json!({
        "description": StatusCode::from_u16(status)
            .expect("documented HTTP status")
            .canonical_reason()
            .unwrap_or("Response")
    });
    if let Some(schema) = schema {
        response["content"] = json!({"application/json": {"schema": schema}});
    }
    response
}

fn operation(
    method: &str,
    id: &str,
    summary: &str,
    request: Option<Value>,
    response: Option<Value>,
    success: u16,
    errors: &[u16],
    error_schema: &Value,
) -> Value {
    let mut responses = Map::new();
    responses.insert(
        success.to_string(),
        json_response(success, response.as_ref()),
    );
    // api_boundary checks Host on every registered route, and Origin plus
    // Content-Type on mutations before body extraction or handler execution.
    responses.insert("400".into(), json_response(400, Some(error_schema)));
    if matches!(method, "post" | "put" | "patch" | "delete") {
        responses.insert("403".into(), json_response(403, Some(error_schema)));
        if method != "delete" {
            responses.insert("415".into(), json_response(415, Some(error_schema)));
        }
    }
    for &status in errors {
        responses.insert(
            status.to_string(),
            json_response(status, Some(error_schema)),
        );
    }
    let mut operation = json!({
        "operationId": id,
        "summary": summary,
        "responses": responses
    });
    if let Some(schema) = request {
        operation["requestBody"] = json!({
            "required": true,
            "content": {"application/json": {"schema": schema}}
        });
    }
    operation
}

/// Generate a complete OpenAPI 3.1 document without accessing a database,
/// starting a server, discovering credentials, or spawning backend processes.
pub fn document() -> Value {
    let mut requests = Schemas::new(Contract::Deserialize, "Request_");
    let mut responses = Schemas::new(Contract::Serialize, "Response_");
    let error_schema = responses.schema::<ErrorBody>();
    let mut paths = Map::new();

    macro_rules! body_schema {
        ($schemas:ident;) => {
            None
        };
        ($schemas:ident; $body:ty) => {
            Some($schemas.schema::<$body>())
        };
    }
    macro_rules! describe_api_routes {
        ($($path:literal $([$scope:ident])? {
            $($method:ident $handler:ident [$($input:ty)?] => [$($output:ty)?],
                $status:literal, [$($error:literal),*], $summary:literal;)+
        })+) => {
            $(
                let mut item = Map::new();
                let mut parameters = Vec::new();
                let scope = stringify!($($scope)?);
                let native_agent = matches!(scope, "native_agent" | "native_agent_focus");
                if $path.contains("{id}") {
                    parameters.push(json!({
                        "name": "id", "in": "path", "required": true,
                        "schema": if native_agent {
                            json!({"type": "string", "minLength": 1})
                        } else {
                            json!({"type": "string", "format": "uuid"})
                        },
                        "description": if native_agent {
                            "Exact opaque native agent pane ID, URL-encoded as one path segment"
                        } else {
                            "UUID parsed and validated by Rust"
                        }
                    }));
                }
                if $path.contains("{context_id}") {
                    parameters.push(json!({
                        "name": "context_id", "in": "path", "required": true,
                        "schema": {"type": "string", "format": "uuid"},
                        "description": "Context-space UUID parsed and validated by Rust"
                    }));
                }
                if $path.contains("{instance_id}") {
                    parameters.push(json!({
                        "name": "instance_id", "in": "path", "required": true,
                        "schema": {"type": "string", "format": "uuid"},
                        "description": "Exact enrolled OMP instance UUID; never a selected project"
                    }));
                }
                for (name, description) in [
                    ("project_id", "Explicit owning project UUID; never selected/default project"),
                    ("source_id", "Exact native todo source UUID"),
                    ("binding_id", "Exact project todo binding UUID"),
                    ("list_id", "Exact project todo list UUID, including historical lists"),
                ] {
                    if $path.contains(&format!("{{{name}}}")) {
                        parameters.push(json!({
                            "name": name, "in": "path", "required": true,
                            "schema": {"type": "string", "format": "uuid"},
                            "description": description
                        }));
                    }
                }
                if stringify!($($scope)?) == "todo_history" {
                    item.insert("x-query-schema".into(), requests.schema::<TodoHistoryQuery>());
                    parameters.push(json!({
                        "name": "limit", "in": "query", "required": false,
                        "schema": {"type": "integer", "minimum": 1, "maximum": 100, "default": 50},
                        "description": "Maximum history events; bounded by the authoritative todo core"
                    }));
                    parameters.push(json!({
                        "name": "cursor", "in": "query", "required": false,
                        "schema": {"type": "integer", "minimum": 0},
                        "description": "Return events after this immutable event ID in ascending order; use next_cursor for the next page"
                    }));
                }
                if stringify!($($scope)?) == "project_changes" {
                    item.insert("x-query-schema".into(), requests.schema::<crate::types::ProjectChangesQuery>());
                    parameters.push(json!({
                        "name": "after", "in": "query", "required": false,
                        "schema": {"type": "string", "format": "uuid"},
                        "description": "Opaque last-observed revision; unchanged revisions wait up to 20 seconds. Omit for an immediate snapshot."
                    }));
                }
                let explicit_project = matches!(scope, "explicit_project" | "native_agent_focus");
                let scoped = matches!(scope, "project" | "native_read" | "native_create") || explicit_project || native_agent;
                if scoped {
                    parameters.push(json!({
                        "name": "project_id", "in": "query", "required": explicit_project,
                        "schema": {"type": "string", "format": "uuid"},
                        "description": if explicit_project { "Required persisted project UUID; never inferred from selection." }
                            else if scope == "native_read" { "Select only this project's configured native source/workspace. Omit to read the historical primary." }
                            else if scope == "native_create" { "Required in coexistence: overlapping native handles are not project identities. Single-source installations retain their historical unscoped behavior." }
                            else if native_agent { "Required in coexistence for native mutations. Single-source installations retain their historical optional project scope." }
                            else { "Optional persisted project scope; omitted requests use the selected project." }
                    }));
                }
                if !parameters.is_empty() {
                    item.insert("parameters".into(), Value::Array(parameters));
                }
                $(
                    let method = stringify!($method);
                    let mut operation = self::operation(
                        method, stringify!($handler), $summary,
                        body_schema!(requests; $($input)?),
                        body_schema!(responses; $($output)?),
                        $status, &[$($error),*], &error_schema,
                    );
                    if scope == "projects" && method == "post" {
                        operation["x-query-schema"] = requests.schema::<crate::types::CreateProjectQuery>();
                        operation["parameters"] = json!([{
                            "name": "native_source", "in": "query", "required": false,
                            "schema": requests.schema::<crate::types::NativeSourceChoice>(),
                            "deprecated": true,
                            "description": "Omit for normal creation. An older client's assertion must match the installation-selected source: private_editor for Editable in coexistence, legacy for a single source. A mismatch returns 409 without mutation."
                        }]);
                    }
                    if native_agent && method == "delete" {
                        operation["parameters"] = json!([
                            {
                                "name": "workspace_id", "in": "query", "required": true,
                                "schema": {"type": "string", "minLength": 1},
                                "description": "Exact current project-bound native workspace ID"
                            },
                            {
                                "name": "tab_id", "in": "query", "required": true,
                                "schema": {"type": "string", "minLength": 1},
                                "description": "Exact native agent tab ID from the accepted hierarchy"
                            },
                            {
                                "name": "expected_name", "in": "query", "required": true,
                                "schema": {"type": "string", "minLength": 1, "maxLength": 512},
                                "description": "Exact currently observed name; a stale name rejects before closing the pane"
                            },
                            {
                                "name": "expected_occupancy_id", "in": "query", "required": false,
                                "schema": {"type": "string", "format": "uuid"},
                                "description": "Required for live deletion: retain occupancy_id from the originally selected hierarchy row. Omit only to reconcile a historical, genuinely absent pane."
                            }
                        ]);
                    }
                    if scoped {
                        for status in [404, 500] {
                            operation["responses"][status.to_string()] =
                                json_response(status, Some(&error_schema));
                        }
                    }
                    // Axum's get() also serves HEAD, stripping every body.
                    if method == "get" {
                        let mut head = operation.clone();
                        head["operationId"] = json!(concat!("head_", stringify!($handler)));
                        for response in head["responses"].as_object_mut().unwrap().values_mut() {
                            response.as_object_mut().unwrap().remove("content");
                        }
                        assert!(item.insert("head".into(), head).is_none());
                    }
                    assert!(item.insert(method.into(), operation).is_none());
                )+
                assert!(paths.insert($path.into(), Value::Object(item)).is_none());
            )+
        };
    }
    crate::api_routes::api_routes!(describe_api_routes);

    let mut components = Map::new();
    requests.finish(&mut components);
    responses.finish(&mut components);
    json!({
        "openapi": "3.1.0",
        "jsonSchemaDialect": "https://spec.openapis.org/oas/3.1/dialect/base",
        "info": {
            "title": "Trackr Rust API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Rust is the authoritative runtime validator and state owner. Schemas describe Serde wire structure, not every semantic acceptance rule. Rust additionally normalizes text and validates model selectors, task-kind/config consistency, loop bounds and conditional fields, graph topology and logical arrow limits, finite scalar return mappings, revision ownership, code approval and current persisted state. Structurally valid input can therefore still return 422 or 409. The adapter forwards original bytes without schema validation, coercion or write retries. Request_ components describe deserialization; Response_ components describe serialization, including present nullable fields. Omitted Patch fields preserve stored values; explicit null is distinct, and task_kind null is rejected by Rust normalization. Arbitrary JSON context, metadata and values remain arbitrary. The existing browser root and /static resources are forwarded outside this API contract. Unsupported HTTP methods return Axum's empty 405 response; unregistered paths return its empty 404 response."
        },
        "paths": paths,
        "components": {"schemas": components}
    })
}
