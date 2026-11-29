use std::{
    collections::{HashMap, HashSet},
    sync::mpsc::Sender,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::questions::{Question, QuestionAnswer, QuestionSource, QuestionStatus};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::Color,
    text::Line,
    widgets::{Block, BorderType, Borders, Paragraph, Widget, Wrap},
};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Clipboard, input::Input, keycaps, menu, menu_layout, network::Work, view};

const JSON_LIMIT: usize = 262_144;

#[derive(Clone, Debug)]
pub enum Purpose {
    Definitions,
    Runs,
    Definition,
    Run,
    Validate,
    Save,
    Start,
    Control,
    Complete(Uuid),
    Delete(String),
}

pub struct Request {
    pub purpose: Purpose,
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
}

pub struct WorkflowFailure {
    pub message: String,
    pub uncertain: bool,
}

pub struct Response {
    pub purpose: Purpose,
    pub result: Result<Value, WorkflowFailure>,
}

#[derive(Clone)]
enum EditorPurpose {
    Create,
    Revise { id: String, revision: u64 },
    Inputs(String),
    Control(String),
    Complete(Uuid),
    Delete(String),
}

struct Editor {
    purpose: EditorPurpose,
    title: String,
    // Presentation identity is pinned by the opener, independent of editable JSON.
    title_icon: Option<super::graphics::IconKind>,
    hint: String,
    input: Input,
    structured: Option<super::structured::Editor>,
    completion_attempt: Option<Value>,
    first_row: usize,
    width: usize,
    area: Rect,
}

#[derive(Clone, Debug, PartialEq)]
enum Hit {
    Action(char),
    Definition(String),
    Run(String),
    Node(String),
    Editor,
    ResizeEditor,
    Ordinary,
    Create,
}

struct PreparedGraph {
    workflow_id: Option<String>,
    run_id: Option<String>,
    source: Value,
    logical: Value,
}

#[derive(Default)]
pub struct State {
    pub scene: super::graphics::Scene,
    pub active: bool,
    definitions: Vec<Value>,
    runs: Vec<Value>,
    definition_id: Option<String>,
    run_id: Option<String>,
    node_id: Option<String>,
    pub selection_hidden: bool,
    pending: usize,
    writing: bool,
    uncertain: bool,
    message: String,
    error: bool,
    editor: Option<Editor>,
    manual_questions: Vec<(Uuid, Uuid, Uuid)>,
    question_refresh: u64,
    dag: bool,
    zoom: u8,
    // Signed around the canonical 100% DAG level; Kanban keeps its own zoom and pan.
    dag_zoom: i8,
    dag_pan_x: i32,
    dag_pan_y: i32,
    pan_x: i32,
    pan_y: i32,
    reveal: bool,
    inspect: u8,
    scroll: u16,
    hits: Vec<(Rect, Hit)>,
    keyboard_action: Option<char>,
    pub(super) pressed_action: Option<char>,
    graph_area: Rect,
    detail_area: Rect,
    help: bool,
    scope_open: bool,
    scope_index: usize,
    pub hovered_node: Option<String>,
    pub routing: super::connection::RoutingGeometry,
    pub authored_edges: Vec<super::connection::WorldEdge>,
    models: Vec<super::models::Model>,
    hierarchy: herdr_trackr::types::HerdrHierarchy,
    prepared_graph: Option<PreparedGraph>,
    graph_model_changed: bool,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("?")
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|error| format!("JSON error: {error}"))
}

fn display_value(value: &Value) -> Value {
    match value {
        Value::Object(map)
            if map.get("type").and_then(Value::as_str) == Some("image")
                && map.get("data").is_some_and(Value::is_string)
                && map.get("mimeType").is_some_and(Value::is_string) =>
        {
            json!({"type":"image","mimeType":map["mimeType"],"data":"[attachment retained; base64 omitted from inspector]"})
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), display_value(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(display_value).collect()),
        _ => value.clone(),
    }
}

fn gate(node: &Value) -> bool {
    node["metadata"]["connection_gate"] == true || node["operation"]["type"] == "connection_gate"
}

fn logical_definition(definition: &Value) -> Value {
    let ids: HashSet<_> = array(definition, "nodes")
        .iter()
        .filter(|node| gate(node))
        .map(|node| text(node, "id"))
        .collect();
    let mut logical = definition.clone();
    logical["nodes"] = Value::Array(
        array(definition, "nodes")
            .iter()
            .filter(|node| !gate(node))
            .cloned()
            .collect(),
    );
    logical["edges"] = Value::Array(
        array(definition, "edges")
            .iter()
            .filter_map(|edge| {
                if ids.contains(&text(edge, "target")) {
                    return None;
                }
                let sources: Vec<_> = array(edge, "sources")
                    .iter()
                    .filter(|source| !source.as_str().is_some_and(|source| ids.contains(&source)))
                    .cloned()
                    .collect();
                if sources.is_empty() {
                    return None;
                }
                let mut edge = edge.clone();
                edge["sources"] = Value::Array(sources);
                Some(edge)
            })
            .collect(),
    );
    logical
}

fn authoring_definition(mut definition: Value) -> Value {
    if let Some(nodes) = definition.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            let Some(operation) = node.get_mut("operation").and_then(Value::as_object_mut) else {
                continue;
            };
            match operation.get("type").and_then(Value::as_str) {
                Some("task") => {
                    if let Some(task) = operation.get_mut("task").and_then(Value::as_object_mut) {
                        task.remove("space_id");
                        task.remove("space_name");
                    }
                }
                Some("command") => {
                    operation.remove("cwd");
                }
                _ => {}
            }
        }
    }
    definition
}

fn definition_edges(definition: &Value, workflow_id: &str) -> Vec<super::connection::WorldEdge> {
    let gates: HashSet<_> = array(definition, "nodes")
        .iter()
        .filter(|node| gate(node))
        .map(|node| text(node, "id"))
        .collect();
    array(definition, "edges")
        .iter()
        .filter(|edge| !gates.contains(text(edge, "target")))
        .flat_map(|edge| {
            array(edge, "sources")
                .iter()
                .filter_map(Value::as_str)
                .filter(|source| !gates.contains(source))
                .map(move |source| {
                    let target = text(edge, "target");
                    super::connection::WorldEdge {
                        source: super::connection::node_ref(workflow_id, source),
                        target: super::connection::node_ref(workflow_id, target),
                        id: text(edge, "id").into(),
                        key: format!(
                            "workflow:{workflow_id}:{source}:{target}:{}",
                            text(edge, "id")
                        ),
                        loop_back: edge["loop_back"] == true,
                    }
                })
        })
        .collect()
}

pub fn example() -> Value {
    serde_json::from_str(include_str!("../../../examples/workflow-loop.json"))
        .expect("bundled workflow example must be valid JSON")
}

impl State {
    fn definition_record(&self) -> Option<&Value> {
        self.definitions
            .iter()
            .find(|value| Some(text(value, "id")) == self.definition_id.as_deref())
    }

    fn run(&self) -> Option<&Value> {
        self.runs
            .iter()
            .find(|value| Some(text(value, "id")) == self.run_id.as_deref())
    }

    fn definition(&self) -> Option<&Value> {
        self.run()
            .or_else(|| self.definition_record())
            .and_then(|value| value.get("definition"))
    }

    fn prepare_graph(&mut self) {
        if !self.graph_model_changed
            && self.prepared_graph.as_ref().is_some_and(|prepared| {
                prepared.workflow_id == self.definition_id && prepared.run_id == self.run_id
            })
        {
            return;
        }
        self.graph_model_changed = false;
        let Some(definition) = self.definition() else {
            self.prepared_graph = None;
            self.routing.edges.clear();
            return;
        };
        // Compare actual content at model changes, not just the server revision:
        // pinned definitions and same-revision response updates must remain distinct.
        if self.prepared_graph.as_ref().is_some_and(|prepared| {
            prepared.workflow_id == self.definition_id
                && prepared.run_id == self.run_id
                && prepared.source == *definition
        }) {
            return;
        }
        let edges = definition_edges(definition, self.definition_id.as_deref().unwrap_or(""));
        let prepared = PreparedGraph {
            workflow_id: self.definition_id.clone(),
            run_id: self.run_id.clone(),
            source: definition.clone(),
            logical: logical_definition(definition),
        };
        self.prepared_graph = Some(prepared);
        self.routing.edges = edges;
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.error = true;
    }

    fn send(&mut self, work: &Sender<Work>, request: Request) {
        let writing =
            request.method != Method::GET && !matches!(request.purpose, Purpose::Validate);
        if writing && (self.writing || self.uncertain) {
            self.fail(if self.uncertain {
                "Previous write outcome UNKNOWN. Refresh and inspect persisted state; ! explicitly acknowledges reconciliation. No automatic retry."
            } else {
                "A workflow write is still pending. Wait for its result."
            });
            return;
        }
        if work.send(Work::Workflow(request)).is_err() {
            self.fail("The API worker stopped. Restart the dashboard.");
        } else {
            self.pending += 1;
            self.writing |= writing;
        }
    }

    fn get(&mut self, work: &Sender<Work>, purpose: Purpose, path: String) {
        self.send(
            work,
            Request {
                purpose,
                method: Method::GET,
                path,
                body: None,
            },
        );
    }

    pub fn refresh(&mut self, work: &Sender<Work>) {
        if self.pending != 0 {
            return;
        }
        self.get(work, Purpose::Definitions, "/api/workflows".into());
        self.get(work, Purpose::Runs, "/api/workflow-runs".into());
    }

    pub fn open_scope(&mut self, work: &Sender<Work>) {
        self.scope_open = true;
        self.scope_index = 0;
        self.refresh(work);
    }

    pub fn modal(&self) -> bool {
        self.editor.is_some() || self.scope_open
    }
    pub fn paused(&self) -> bool {
        self.run().is_none_or(|run| run["paused"] == true)
    }
    pub fn selected_run_id(&self) -> Option<String> {
        self.run_id.clone()
    }
    pub fn label(&self) -> String {
        if !self.active {
            return "Ordinary tasks".into();
        }
        let name = self
            .definition()
            .map(|v| text(v, "name"))
            .unwrap_or("No definition");
        self.run()
            .map(|run| {
                format!(
                    "{name} · run {} · {}",
                    text(run, "id").chars().take(8).collect::<String>(),
                    text(run, "status")
                )
            })
            .unwrap_or_else(|| format!("{name} · definition"))
    }
    pub fn selected_ref(&self) -> Option<Value> {
        if self.selection_hidden {
            return None;
        }
        Some(super::connection::node_ref(
            self.definition_id.as_deref()?,
            self.node_id.as_deref()?,
        ))
    }
    pub fn can_edit(&self) -> bool {
        self.selected_ref().is_some() && self.definition_record().is_some()
    }
    pub fn at_first_node(&self) -> bool {
        if self.keyboard_action.is_some() {
            return false;
        }
        self.definition()
            .and_then(|definition| array(definition, "nodes").iter().find(|node| !gate(node)))
            .is_none_or(|node| Some(text(node, "id")) == self.node_id.as_deref())
    }
    pub fn select_reference(&mut self, reference: &Value) {
        if reference["workflow_id"].as_str() == self.definition_id.as_deref() {
            self.selection_hidden = false;
            self.node_id = reference["node_id"].as_str().map(str::to_owned);
        }
    }
    pub fn ref_at(&self, x: u16, y: u16) -> Option<Value> {
        let definition_id = self.definition_id.as_deref()?;
        self.hits.iter().rev().find_map(|(rect, hit)| {
            if let Hit::Node(id) = hit {
                view::contains(*rect, x, y).then(|| super::connection::node_ref(definition_id, id))
            } else {
                None
            }
        })
    }

    fn pan_by(&mut self, x: i32, y: i32) {
        let (pan_x, pan_y) = if self.dag {
            (&mut self.dag_pan_x, &mut self.dag_pan_y)
        } else {
            (&mut self.pan_x, &mut self.pan_y)
        };
        *pan_x = pan_x.saturating_add(x).max(0);
        *pan_y = pan_y.saturating_add(y).max(0);
        self.reveal = false;
    }

    pub(super) fn settle_zoom_camera(&mut self) {
        if !self.dag || !self.scene.enabled || self.routing.anchors.is_empty() {
            return;
        }
        // DAG routing anchors are canonical, independent of zoom. Resolve
        // each key's reveal against them without rebuilding or rasterizing
        // the scene; the next draw refreshes physical hit rectangles.
        let selected = self.routing.anchors.iter().find_map(|anchor| {
            (self.reveal && anchor.reference["node_id"].as_str() == self.node_id.as_deref())
                .then_some(anchor.rect)
        });
        let scale = view::dag_scale((self.dag_zoom + view::DAG_DEFAULT_ZOOM as i8) as u8);
        self.dag_pan_x = dag_camera_axis(
            self.dag_pan_x,
            selected.map(|rect| (rect.x, rect.right())),
            self.graph_area.width,
            self.routing.bounds.width,
            scale,
        );
        self.dag_pan_y = dag_camera_axis(
            self.dag_pan_y,
            selected.map(|rect| (rect.y, rect.bottom())),
            self.graph_area.height,
            self.routing.bounds.height,
            scale,
        );
        self.reveal = false;
    }
    pub fn blank_board_point(&self, x: u16, y: u16) -> bool {
        view::contains(self.graph_area, x, y)
            && self
                .hits
                .iter()
                .all(|(rect, _)| !view::contains(*rect, x, y))
    }
    pub fn candidates(&self) -> Vec<super::connection::Candidate> {
        let Some(definition) = self.definition() else {
            return vec![];
        };
        let Some(id) = self.definition_id.as_deref() else {
            return vec![];
        };
        array(definition, "nodes")
            .iter()
            .filter(|n| !gate(n))
            .map(|n| super::connection::Candidate {
                reference: super::connection::node_ref(id, text(n, "id")),
                label: text(n, "title").into(),
                native_observation: false,
            })
            .collect()
    }
    pub fn presentation_connections(&self) -> Vec<Value> {
        self.definition()
            .map(|d| {
                array(d, "nodes")
                    .iter()
                    .filter(|n| gate(n))
                    .filter_map(|n| n.pointer("/metadata/connection").cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn capacity_edges(&self) -> Vec<super::connection::WorldEdge> {
        self.definitions
            .iter()
            .flat_map(|record| definition_edges(&record["definition"], text(record, "id")))
            .collect()
    }

    pub fn questions(&mut self, serial: u64, questions: &[Question]) {
        if serial < self.question_refresh {
            return;
        }
        self.question_refresh = serial;
        self.manual_questions = questions
            .iter()
            .filter_map(|question| match question.source {
                QuestionSource::Manual { run_id, attempt_id }
                    if question.status == QuestionStatus::Pending =>
                {
                    Some((run_id, attempt_id, question.id))
                }
                _ => None,
            })
            .collect();
        if self.editor.as_ref().is_some_and(|editor| {
            matches!(editor.purpose, EditorPurpose::Complete(id)
                if !self.manual_questions.iter().any(|(_, _, pending)| *pending == id))
        }) {
            self.editor = None;
            self.keyboard_action = None;
            self.message =
                "This manual question was resolved or cancelled elsewhere. The editor was closed."
                    .into();
            self.error = false;
        }
    }

    pub(super) fn unchanged_listing(&self, response: &Response) -> bool {
        let Ok(value) = &response.result else { return false };
        match response.purpose {
            Purpose::Definitions => value["workflows"].as_array() == Some(&self.definitions)
                && (self.definitions.is_empty() || self.definition_id.is_some()),
            Purpose::Runs => value["runs"].as_array() == Some(&self.runs),
            _ => false,
        }
    }

    pub(super) fn settle_listing(&mut self) {
        self.pending = self.pending.saturating_sub(1);
    }

    pub fn receive(&mut self, response: Response) {
        self.settle_listing();
        let mutation = matches!(
            response.purpose,
            Purpose::Save
                | Purpose::Start
                | Purpose::Control
                | Purpose::Complete(_)
                | Purpose::Delete(_)
        );
        if mutation {
            self.writing = false;
        }
        let value = match response.result {
            Ok(value) => value,
            Err(failure) => {
                self.uncertain |= failure.uncertain;
                self.fail(if failure.uncertain {
                    format!("{} WRITE OUTCOME UNKNOWN. No retry was sent. Refresh, inspect run/history, then ! to acknowledge reconciliation.", failure.message)
                } else { failure.message });
                return;
            }
        };
        match response.purpose {
            Purpose::Definitions | Purpose::Runs => {
                let definitions = matches!(response.purpose, Purpose::Definitions);
                let key = if definitions { "workflows" } else { "runs" };
                let Some(items) = value.get(key).and_then(Value::as_array) else {
                    self.fail(format!("Invalid backend response: missing {key} array."));
                    return;
                };
                if definitions {
                    self.definitions = items.clone();
                    if self.definition_id.is_none() {
                        self.definition_id = self
                            .definitions
                            .first()
                            .map(|item| text(item, "id").to_owned());
                    }
                } else {
                    self.runs = items.clone();
                }
            }
            Purpose::Definition | Purpose::Save => {
                if value.get("id").and_then(Value::as_str).is_none()
                    || !value["definition"].is_object()
                {
                    self.uncertain |= mutation;
                    self.fail("Invalid workflow response: expected id and definition. If this was a write, its outcome is UNKNOWN; refresh and reconcile before !.");
                    return;
                }
                let id = text(&value, "id").to_owned();
                upsert(&mut self.definitions, value);
                if mutation {
                    self.definition_id = Some(id);
                    self.run_id = None;
                }
            }
            Purpose::Run | Purpose::Start | Purpose::Control => {
                if value.get("id").and_then(Value::as_str).is_none() || !value["nodes"].is_array() {
                    self.uncertain |= mutation;
                    self.fail("Invalid run response: expected id and node states. If this was a write, its outcome is UNKNOWN; refresh and reconcile before !.");
                    return;
                }
                if mutation || self.run_id.as_deref() == Some(text(&value, "id")) {
                    self.definition_id = Some(text(&value, "workflow_id").to_owned());
                    self.run_id = Some(text(&value, "id").to_owned());
                }
                upsert(&mut self.runs, value);
            }
            Purpose::Complete(id) => {
                let question = serde_json::from_value::<Question>(value);
                if !question.is_ok_and(|question| {
                    question.id == id && question.status != QuestionStatus::Pending
                }) {
                    self.uncertain = true;
                    self.fail("Manual answer outcome unknown. Refresh the canonical question before retrying.");
                    return;
                }
                self.manual_questions
                    .retain(|(_, _, pending)| *pending != id);
            }
            Purpose::Validate => {
                if value["valid"] != true {
                    self.fail("Validation response did not confirm valid:true.");
                    return;
                }
                if !self.uncertain {
                    self.message =
                        "Definition validated by backend. No definition or run was created.".into();
                    self.error = false;
                }
            }
            Purpose::Delete(id) => {
                self.definitions.retain(|value| text(value, "id") != id);
                if self.definition_id.as_deref() == Some(&id) {
                    self.definition_id = None;
                }
            }
        }
        self.graph_model_changed = true;
        if mutation {
            self.editor = None;
            self.keyboard_action = None;
            self.message = "Workflow operation confirmed. Runs start paused; Resume or Step explicitly dispatches work.".into();
            self.error = false;
        }
        let selected_exists = self.definition().is_some_and(|definition| {
            array(definition, "nodes")
                .iter()
                .any(|node| Some(text(node, "id")) == self.node_id.as_deref())
        });
        if !selected_exists {
            self.node_id = self
                .definition()
                .and_then(|definition| array(definition, "nodes").iter().find(|node| !gate(node)))
                .map(|node| text(node, "id").to_owned());
            self.reveal = true;
        }
    }

    pub fn catalog(
        &mut self,
        models: &[super::models::Model],
        hierarchy: &herdr_trackr::types::HerdrHierarchy,
    ) {
        self.models = models.to_vec();
        self.hierarchy = hierarchy.clone();
        if let Some(editor) = &mut self.editor {
            if let Some(form) = &mut editor.structured {
                form.catalog(models, hierarchy);
            }
        }
    }

    fn open_editor(
        &mut self,
        purpose: EditorPurpose,
        title: &str,
        title_icon: Option<super::graphics::IconKind>,
        hint: &str,
        value: Value,
    ) {
        if self.writing {
            self.fail("Wait for the pending write before opening another editor.");
            return;
        }
        let value = if matches!(purpose, EditorPurpose::Revise { .. }) {
            authoring_definition(value)
        } else {
            value
        };
        let mut structured = super::structured::Editor::new(value.clone());
        structured.catalog(&self.models, &self.hierarchy);
        self.keyboard_action = None;
        self.editor = Some(Editor {
            completion_attempt: matches!(purpose, EditorPurpose::Complete(_))
                .then(|| value["attempt_id"].clone()),
            title: title.into(),
            title_icon,
            hint: if matches!(
                purpose,
                EditorPurpose::Create | EditorPurpose::Revise { .. }
            ) {
                format!(
                    "{hint} Workspace and command working directory are inherited from the project. Historical authority fields are omitted when opening a revision; caller-authored overrides are rejected. Each node permits five outgoing and five incoming authored arrows; destination branches count, FIFO does not."
                )
            } else {
                hint.into()
            },
            purpose,
            input: Input::new(pretty(&value)),
            structured: Some(structured),
            first_row: 0,
            width: 80,
            area: Rect::default(),
        });
        if !self.uncertain {
            self.message.clear();
            self.error = false;
        }
    }

    fn validate(&mut self, work: &Sender<Work>) {
        if let Err(error) = self.sync_editor() {
            self.fail(error);
            return;
        }
        let value = match &self.editor {
            Some(editor)
                if matches!(
                    editor.purpose,
                    EditorPurpose::Create | EditorPurpose::Revise { .. }
                ) =>
            {
                serde_json::from_str(&editor.input.text).map_err(|error| error.to_string())
            }
            Some(_) => Err(
                "Validation accepts a WorkflowDefinition, not a completion/control/input envelope."
                    .into(),
            ),
            None => self
                .definition()
                .cloned()
                .ok_or_else(|| "Select a definition first.".into()),
        };
        match value {
            Ok(body)
                if super::connection::max_degree(definition_edges(&body, "").iter())
                    > herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE =>
            {
                self.fail("Five outgoing and five incoming authored arrows maximum per node. Remove or reconnect edges; this draft and existing history are retained.");
            }
            Ok(body) => self.send(
                work,
                Request {
                    purpose: Purpose::Validate,
                    method: Method::POST,
                    path: "/api/workflows/validate".into(),
                    body: Some(body),
                },
            ),
            Err(error) => self.fail(error),
        }
    }

    fn submit(&mut self, work: &Sender<Work>) {
        if let Err(error) = self.sync_editor() {
            self.fail(error);
            return;
        }
        let Some(editor) = &self.editor else {
            return;
        };
        let body: Value = match serde_json::from_str(&editor.input.text) {
            Ok(value) => value,
            Err(error) => {
                self.fail(format!("Invalid JSON: {error}"));
                return;
            }
        };
        if matches!(
            editor.purpose,
            EditorPurpose::Create | EditorPurpose::Revise { .. }
        ) && super::connection::max_degree(definition_edges(&body, "").iter())
            > herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE
        {
            self.fail("Five outgoing and five incoming authored arrows maximum per node. Remove or reconnect edges; this draft and existing history are retained.");
            return;
        }
        if editor
            .completion_attempt
            .as_ref()
            .is_some_and(|attempt| attempt != &body["attempt_id"])
        {
            self.fail("Manual receipt is bound to the exact attempt shown when this form opened. Cancel to inspect another attempt.");
            return;
        }
        let (purpose, method, path, body) = match &editor.purpose {
            EditorPurpose::Create => (Purpose::Save, Method::POST, "/api/workflows".into(), body),
            EditorPurpose::Revise { id, revision } => (
                Purpose::Save,
                Method::PUT,
                format!("/api/workflows/{id}"),
                json!({"expected_revision":revision,"definition":body}),
            ),
            EditorPurpose::Inputs(id) => (
                Purpose::Start,
                Method::POST,
                format!("/api/workflows/{id}/runs"),
                body,
            ),
            EditorPurpose::Control(id) => (
                Purpose::Control,
                Method::POST,
                format!("/api/workflow-runs/{id}/control"),
                body,
            ),
            EditorPurpose::Complete(id) => {
                let completion =
                    match serde_json::from_value::<herdr_trackr::workflow::Completion>(body) {
                        Ok(completion) => completion,
                        Err(error) => {
                            self.fail(format!("Invalid manual completion: {error}"));
                            return;
                        }
                    };
                let answer = QuestionAnswer::Manual {
                    output: completion.output,
                    error: completion.error,
                };
                let body = match serde_json::to_value(answer) {
                    Ok(body) => body,
                    Err(error) => {
                        self.fail(format!("Cannot encode manual answer: {error}"));
                        return;
                    }
                };
                (
                    Purpose::Complete(*id),
                    Method::POST,
                    format!("/api/questions/{id}/answer"),
                    body,
                )
            }
            EditorPurpose::Delete(id) => {
                if body["delete_workflow_id"].as_str() != Some(id.as_str())
                    || body["confirm"] != true
                {
                    self.fail("Set confirm:true and retain the exact workflow id to delete. Referenced definitions cannot be deleted.");
                    return;
                }
                (
                    Purpose::Delete(id.clone()),
                    Method::DELETE,
                    format!("/api/workflows/{id}"),
                    Value::Null,
                )
            }
        };
        self.send(
            work,
            Request {
                purpose,
                method,
                path,
                body: Some(body),
            },
        );
    }

    fn sync_editor(&mut self) -> Result<(), String> {
        if let Some(editor) = &mut self.editor {
            if let Some(form) = &mut editor.structured {
                editor.input = Input::new(pretty(&form.value()?));
            }
        }
        Ok(())
    }

    fn control(&mut self, work: &Sender<Work>, action: &str) {
        let Some(id) = self.run_id.clone() else {
            self.fail("Select a run first.");
            return;
        };
        self.send(
            work,
            Request {
                purpose: Purpose::Control,
                method: Method::POST,
                path: format!("/api/workflow-runs/{id}/control"),
                body: Some(json!({"action":action})),
            },
        );
    }

    fn select_definition(&mut self, id: String, work: &Sender<Work>) {
        self.selection_hidden = false;
        self.active = true;
        self.scope_open = false;
        self.definition_id = Some(id.clone());
        self.run_id = None;
        self.node_id = None;
        self.reveal = true;
        self.scroll = 0;
        self.get(work, Purpose::Definition, format!("/api/workflows/{id}"));
    }

    fn select_run(&mut self, id: String, work: &Sender<Work>) {
        self.selection_hidden = false;
        self.active = true;
        self.scope_open = false;
        self.run_id = Some(id.clone());
        self.definition_id = self.run().map(|run| text(run, "workflow_id").to_owned());
        self.node_id = None;
        self.reveal = true;
        self.scroll = 0;
        self.get(work, Purpose::Run, format!("/api/workflow-runs/{id}"));
    }

    fn cycle(&mut self, definitions: bool, forward: bool, work: &Sender<Work>) {
        let items = if definitions {
            &self.definitions
        } else {
            &self.runs
        };
        let selected = if definitions {
            self.definition_id.as_deref()
        } else {
            self.run_id.as_deref()
        };
        if items.is_empty() {
            self.fail(if definitions {
                "No definitions. N opens an editable example."
            } else {
                "No runs. S opens run inputs for the selected definition."
            });
            return;
        }
        let index = items
            .iter()
            .position(|item| Some(text(item, "id")) == selected);
        let index = match (index, forward) {
            (Some(index), true) => (index + 1) % items.len(),
            (Some(index), false) => (index + items.len() - 1) % items.len(),
            (None, _) => 0,
        };
        let id = text(&items[index], "id").to_owned();
        if definitions {
            self.select_definition(id, work);
        } else {
            self.select_run(id, work);
        }
    }

    fn select_node(&mut self, forward: bool) {
        self.selection_hidden = false;
        let Some(definition) = self.definition() else {
            return;
        };
        let nodes: Vec<_> = array(definition, "nodes")
            .iter()
            .filter(|node| !gate(node))
            .collect();
        if nodes.is_empty() {
            return;
        }
        let index = nodes
            .iter()
            .position(|node| Some(text(node, "id")) == self.node_id.as_deref())
            .unwrap_or(0);
        let next = if forward {
            (index + 1) % nodes.len()
        } else {
            (index + nodes.len() - 1) % nodes.len()
        };
        self.node_id = Some(text(&nodes[next], "id").to_owned());
        self.scroll = 0;
        self.reveal = true;
    }

    pub fn action(&mut self, action: char, work: &Sender<Work>) {
        if matches!(action, 'e' | 'd' | 'y' | 'i' | 'm') && self.selected_ref().is_none() {
            return;
        }
        match action {
            '?' => { self.help = !self.help; self.scroll = 0; }
            'r' => self.refresh(work),
            '[' => self.cycle(true, false, work),
            ']' => self.cycle(true, true, work),
            '{' => self.cycle(false, false, work),
            '}' => self.cycle(false, true, work),
            'n' => self.open_editor(EditorPurpose::Create, "Create workflow definition", Some(super::graphics::IconKind::New), "Editable bounded review example. C is manual: false loops; true follows CD to D. Ctrl+T validates; Ctrl+S creates; Escape cancels only this draft.", example()),
            'e' => {
                let Some(record) = self.definition_record() else { self.fail("Select a workflow definition first."); return; };
                let Some(revision) = record["revision"].as_u64() else { self.fail("Definition is missing its revision."); return; };
                self.open_editor(EditorPurpose::Revise { id: text(record, "id").into(), revision }, "Revise workflow definition", Some(super::graphics::IconKind::Edit), "Optimistic expected_revision is pinned when this editor opens. Existing runs keep their definition; U adopts a revision while paused.", record["definition"].clone());
            }
            't' => self.validate(work),
            's' => {
                let Some(id) = self.definition_id.clone() else { self.fail("Select or create a workflow definition first."); return; };
                self.open_editor(EditorPurpose::Inputs(id), "Start a paused workflow run", None, "Edit the inputs envelope. Creating a run never dispatches. Pause the ordinary task queue before Resume/Step.", json!({"inputs":{}}));
            }
            ' ' => self.control(work, "resume"),
            'p' => self.control(work, "pause"),
            '.' => self.control(work, "step"),
            'x' | 'y' | 'i' | 'u' => {
                let Some(id) = self.run_id.clone() else { self.fail("Select a run first."); return; };
                let body = match action {
                    'x' => json!({"action":"cancel"}),
                    'y' => json!({"action":"retry","node_id":self.node_id,"evidence":""}),
                    'i' => json!({"action":"invalidate","node_id":self.node_id}),
                    _ => json!({"action":"revise","revision":self.definition_record().and_then(|record| record["revision"].as_u64())}),
                };
                // Retry/revise reuse Refresh/Edit; text-only cancel/invalidate have no artwork.
                let title_icon = match action {
                    'y' => Some(super::graphics::IconKind::Refresh),
                    'u' => Some(super::graphics::IconKind::Edit),
                    _ => None,
                };
                self.open_editor(EditorPurpose::Control(id), "Workflow control JSON", title_icon, "Ctrl+S explicitly submits. Retry needs reconciliation evidence; invalidate and adopt revision require pause. Cancel never deletes history.", body);
            }
            'm' => {
                let Some(run) = self.run() else { self.fail("Select a run first."); return; };
                let state = array(run, "nodes").iter().find(|node| Some(text(node, "id")) == self.node_id.as_deref());
                let Some(state) = state.filter(|node| text(node, "status") == "waiting" && node["attempt_id"].is_string()) else { self.fail("Select a waiting manual node. Its current attempt id is required."); return; };
                let run_id = text(run, "id").parse::<Uuid>().ok();
                let attempt_id = text(state, "attempt_id").parse::<Uuid>().ok();
                let question_id = self.manual_questions.iter().find_map(|(run, attempt, id)| {
                    (Some(*run) == run_id && Some(*attempt) == attempt_id).then_some(*id)
                });
                let Some(question_id) = question_id else {
                    self.fail("This attempt has no current canonical question. Refresh Decisions before completing it.");
                    return;
                };
                let body = json!({"attempt_id":state["attempt_id"],"output":{},"error":null});
                self.open_editor(EditorPurpose::Complete(question_id), "Complete manual question", Some(super::graphics::IconKind::Decisions), "Supply typed output JSON, or set error to a string. This editor is bound to one canonical question and exact attempt. Ctrl+S submits.", body);
            }
            'd' => {
                let Some(id) = self.definition_id.clone() else { self.fail("Select a definition first."); return; };
                self.open_editor(EditorPurpose::Delete(id.clone()), "Delete unreferenced definition", Some(super::graphics::IconKind::Delete), "Set confirm:true to delete. Any definition referenced by a run is retained; backend rejects deletion.", json!({"delete_workflow_id":id,"confirm":false}));
            }
            'h' => { self.inspect = (self.inspect + 1) % 4; self.scroll = 0; }
            '!' => {
                if self.uncertain && self.pending == 0 {
                    self.uncertain = false;
                    self.message = "Reconciliation acknowledged by user. No retry sent. Confirm persisted history before issuing any new write.".into();
                    self.error = false;
                }
            }
            '+' | '=' => {
                if self.dag {
                    self.dag_zoom = (self.dag_zoom + 1)
                        .min((view::DAG_ZOOM_LEVELS - 1 - view::DAG_DEFAULT_ZOOM) as i8);
                } else {
                    self.zoom = (self.zoom + 1).min(3);
                }
                self.reveal = true;
            }
            '-' => {
                if self.dag {
                    self.dag_zoom = (self.dag_zoom - 1).max(-(view::DAG_DEFAULT_ZOOM as i8));
                } else {
                    self.zoom = self.zoom.saturating_sub(1);
                }
                self.reveal = true;
            }
            '0' => {
                if self.dag {
                    self.dag_pan_x = 0;
                    self.dag_pan_y = 0;
                } else {
                    self.pan_x = 0;
                    self.pan_y = 0;
                }
                self.reveal = true;
            }
            _ => {}
        }
    }

    pub fn cancel_input_resize(&mut self) {
        if let Some(editor) = &mut self.editor {
            editor.input.cancel_resize();
            if let Some(form) = &mut editor.structured {
                form.cancel_input_resize();
            }
        }
    }

    fn activate_button(&mut self, action: char, work: &Sender<Work>) {
        if self.editor.is_some() && self.writing {
            return;
        }
        self.keyboard_action = Some(action);
        match action {
            'S' => self.submit(work),
            'T' => self.validate(work),
            'E' => {
                self.editor = None;
                self.keyboard_action = None;
            }
            action => self.action(action, work),
        }
    }

    pub fn key(&mut self, key: KeyEvent, work: &Sender<Work>, clipboard: &mut Clipboard) {
        if !self.scope_open && !self.writing && self.keyboard_action.is_none() {
            if let Some(editor) = &mut self.editor {
                let resized = if let Some(form) = &mut editor.structured {
                    form.resize_key(key)
                } else {
                    editor.input.resize_key(key)
                };
                if resized {
                    return;
                }
            }
        } else {
            self.cancel_input_resize();
        }
        if !self.scope_open && key.modifiers.is_empty() {
            let actions: &[char] = if self.editor.is_some() {
                &['S', 'T', 'E']
            } else {
                &['s', 't', '.', 'p', 'x', 'y', 'i', 'u', 'm', 'h', '?', '!']
            };
            if let Some(selected) = self.keyboard_action {
                let index = actions
                    .iter()
                    .position(|action| *action == selected)
                    .unwrap_or(0);
                match key.code {
                    KeyCode::Left | KeyCode::Right | KeyCode::Down => {
                        let next = if key.code == KeyCode::Left {
                            index.saturating_sub(1)
                        } else {
                            (index + 1).min(actions.len() - 1)
                        };
                        self.keyboard_action = Some(actions[next]);
                        return;
                    }
                    KeyCode::Up => {
                        self.keyboard_action = None;
                        return;
                    }
                    KeyCode::Enter => {
                        self.activate_button(selected, work);
                        return;
                    }
                    _ => {}
                }
            } else if key.code == KeyCode::Down {
                let at_boundary = if let Some(editor) = &self.editor {
                    editor
                        .structured
                        .as_ref()
                        .is_some_and(|form| form.at_last_field())
                        || editor.structured.is_none()
                            && !editor.input.keeps_arrow(key, editor.width, true)
                } else {
                    self.definition().is_none_or(|definition| {
                        array(definition, "nodes")
                            .iter()
                            .filter(|node| !gate(node))
                            .last()
                            .is_none_or(|node| Some(text(node, "id")) == self.node_id.as_deref())
                    })
                };
                if at_boundary {
                    self.keyboard_action = Some(actions[0]);
                    return;
                }
            }
        }
        if self.scope_open {
            let len = self.definitions.len() + self.runs.len() + 2;
            match key.code {
                KeyCode::Esc => self.scope_open = false,
                KeyCode::Down | KeyCode::Tab => self.scope_index = (self.scope_index + 1) % len,
                KeyCode::Up | KeyCode::BackTab => {
                    self.scope_index = (self.scope_index + len - 1) % len
                }
                KeyCode::Enter => {
                    let index = self.scope_index;
                    if index == 0 {
                        self.active = false;
                        self.scope_open = false;
                    } else if index == len - 1 {
                        self.scope_open = false;
                        self.active = true;
                        self.action('n', work);
                    } else if index <= self.definitions.len() {
                        self.select_definition(
                            text(&self.definitions[index - 1], "id").into(),
                            work,
                        );
                    } else {
                        let run = index - self.definitions.len() - 1;
                        self.select_run(text(&self.runs[run], "id").into(), work);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.editor.is_some() {
            if key.code == KeyCode::Esc && !self.writing {
                self.editor = None;
                self.keyboard_action = None;
                return;
            }
            if self.writing {
                return;
            }
            if Input::expansion_key(key) {
                if self.keyboard_action.is_none() {
                    let editor = self.editor.as_mut().unwrap();
                    if let Some(form) = &mut editor.structured {
                        form.key(key, clipboard);
                    } else {
                        editor.input.toggle_expanded();
                    }
                }
                return;
            }
            if key.code == KeyCode::F(2) {
                let editor = self.editor.as_mut().unwrap();
                if let Some(form) = &mut editor.structured {
                    match form.value() {
                        Ok(value) => {
                            editor.input = Input::new(pretty(&value));
                            editor.structured = None;
                        }
                        Err(error) => self.fail(error),
                    }
                } else {
                    match serde_json::from_str(&editor.input.text) {
                        Ok(value) => {
                            if matches!(
                                editor.purpose,
                                EditorPurpose::Create | EditorPurpose::Revise { .. }
                            ) && array(&value, "nodes").iter().any(|node| {
                                let operation = &node["operation"];
                                match operation["type"].as_str() {
                                    Some("task") => {
                                        operation["task"].get("space_id").is_some()
                                            || operation["task"].get("space_name").is_some()
                                    }
                                    Some("command") => operation.get("cwd").is_some(),
                                    _ => false,
                                }
                            }) {
                                self.fail("Workspace and command working directory are inherited from the project. Remove task space_id/space_name and command cwd before switching to structured editing; the JSON draft is retained.");
                                return;
                            }
                            let mut form = super::structured::Editor::new(value);
                            form.catalog(&self.models, &self.hierarchy);
                            editor.structured = Some(form);
                        }
                        Err(error) => self.fail(error.to_string()),
                    }
                }
                return;
            }
            if self.keyboard_action.is_some()
                && !(key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('s' | 'S' | 't' | 'T')))
            {
                return;
            }
            if self.editor.as_ref().is_some_and(|e| e.structured.is_some())
                && !(key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('s' | 'S' | 't' | 'T')))
            {
                self.editor
                    .as_mut()
                    .unwrap()
                    .structured
                    .as_mut()
                    .unwrap()
                    .key(key, clipboard);
                return;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('s' | 'S') => {
                        self.submit(work);
                        return;
                    }
                    KeyCode::Char('t' | 'T') => {
                        self.validate(work);
                        return;
                    }
                    KeyCode::Char('c' | 'C' | 'x' | 'X') => {
                        let editor = self.editor.as_mut().unwrap();
                        if let Some(value) = editor.input.selected_text() {
                            match clipboard.copy(&value) {
                                Ok(()) => {
                                    if matches!(key.code, KeyCode::Char('x' | 'X')) {
                                        editor.input.delete_selection();
                                    }
                                }
                                Err(error) => self.fail(error),
                            }
                        }
                        return;
                    }
                    KeyCode::Char('v' | 'V') => {
                        match clipboard.paste() {
                            Ok(value) => self.paste(&value),
                            Err(error) => self.fail(error),
                        }
                        return;
                    }
                    _ => {}
                }
            }
            let editor = self.editor.as_mut().unwrap();
            if matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
            ) {
                let steps = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    editor.area.height.max(1)
                } else {
                    1
                };
                for _ in 0..steps {
                    editor.input.move_vertical_selecting(
                        matches!(key.code, KeyCode::Down | KeyCode::PageDown),
                        editor.width,
                        key.modifiers.contains(KeyModifiers::SHIFT),
                    );
                }
            } else {
                editor.input.key(key, JSON_LIMIT, true);
            }
            return;
        }
        if self.help && key.code == KeyCode::Esc {
            self.help = false;
            return;
        }
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Tab | KeyCode::Down => self.select_node(true),
            KeyCode::BackTab | KeyCode::Up => self.select_node(false),
            KeyCode::Left => self.pan_by(-8, 0),
            KeyCode::Right => self.pan_by(8, 0),
            KeyCode::PageDown if key.modifiers.contains(KeyModifiers::SHIFT) => self.pan_by(0, 5),
            KeyCode::PageUp if key.modifiers.contains(KeyModifiers::SHIFT) => self.pan_by(0, -5),
            KeyCode::PageDown => {
                self.scroll = self
                    .scroll
                    .saturating_add(self.detail_area.height.saturating_sub(2).max(1))
            }
            KeyCode::PageUp => {
                self.scroll = self
                    .scroll
                    .saturating_sub(self.detail_area.height.saturating_sub(2).max(1))
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.action(character.to_ascii_lowercase(), work)
            }
            _ => {}
        }
    }

    pub fn paste(&mut self, value: &str) {
        if self.writing || self.keyboard_action.is_some() {
            return;
        }
        if let Some(editor) = &mut self.editor {
            if let Some(form) = &mut editor.structured {
                form.paste(value);
                return;
            }
            let replaced = editor
                .input
                .selection()
                .map_or(0, |(start, end)| end - start);
            if editor.input.text.chars().count() - replaced + value.chars().count() > JSON_LIMIT {
                self.fail("JSON editor limit is 262144 characters; paste was rejected rather than truncated.");
                return;
            }
            editor.input.insert(value, JSON_LIMIT, true);
        }
    }

    pub fn mouse(&mut self, mouse: MouseEvent, work: &Sender<Work>) {
        if self.writing {
            self.cancel_input_resize();
        }
        if let Some(editor) = &mut self.editor {
            let captured = if let Some(form) = &mut editor.structured {
                form.resize_mouse(mouse)
            } else {
                editor.input.resize_mouse(mouse)
            };
            if captured {
                return;
            }
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            self.cancel_input_resize();
        }
        if let Some(editor) = &mut self.editor {
            if let Some(form) = &mut editor.structured {
                if self.hits.iter().all(|(rect, hit)| {
                    !matches!(hit, Hit::Action(_))
                        || !view::contains(*rect, mouse.column, mouse.row)
                }) {
                    if !self.writing {
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left) && form.hit_at(mouse.column, mouse.row) {
                            self.keyboard_action = None;
                        }
                        form.mouse(mouse);
                    }
                    return;
                }
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = mouse.kind == MouseEventKind::ScrollDown;
                if let Some(editor) = &mut self.editor {
                    for _ in 0..3 {
                        editor
                            .input
                            .move_vertical_selecting(down, editor.width, false);
                    }
                    return;
                }
                if view::contains(self.graph_area, mouse.column, mouse.row)
                    && self.editor.is_none()
                    && !self.help
                {
                    self.pan_by(0, if down { 3 } else { -3 });
                } else {
                    self.scroll = if down {
                        self.scroll.saturating_add(3)
                    } else {
                        self.scroll.saturating_sub(3)
                    };
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(rect, _)| view::contains(*rect, mouse.column, mouse.row))
                    .map(|(_, hit)| hit.clone());
                if let Some(Hit::Action(action)) = hit.as_ref() {
                    if self.editor.is_some() && self.writing {
                        return;
                    }
                    self.pressed_action = Some(*action);
                } else if hit.is_some() || view::contains(self.graph_area, mouse.column, mouse.row) {
                    self.keyboard_action = None;
                }
                match hit {
                    Some(Hit::ResizeEditor) if !self.writing && mouse.modifiers.is_empty() => {
                        if let Some(editor) = &mut self.editor {
                            editor.input.begin_resize(mouse.row);
                            self.keyboard_action = None;
                        }
                    }
                    Some(Hit::Action(action)) => self.activate_button(action, work),
                    Some(Hit::Definition(id)) => self.select_definition(id, work),
                    Some(Hit::Ordinary) => {
                        self.active = false;
                        self.scope_open = false;
                    }
                    Some(Hit::Create) => {
                        self.active = true;
                        self.scope_open = false;
                        self.action('n', work);
                    }
                    Some(Hit::Run(id)) => self.select_run(id, work),
                    Some(Hit::Node(id)) => {
                        self.selection_hidden = false;
                        self.node_id = Some(id);
                        self.scroll = 0;
                    }
                    Some(Hit::Editor) if !self.writing => {
                        if let Some(editor) = &mut self.editor {
                            let lines = editor.input.lines(editor.width);
                            editor.input.place_cursor_selecting(
                                &lines,
                                editor.first_row
                                    + usize::from(mouse.row.saturating_sub(editor.area.y)),
                                usize::from(mouse.column.saturating_sub(editor.area.x)),
                                mouse.modifiers.contains(KeyModifiers::SHIFT),
                            );
                        }
                    }
                    None if view::contains(self.graph_area, mouse.column, mouse.row) => {
                        self.selection_hidden = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn upsert(values: &mut Vec<Value>, value: Value) {
    if let Some(old) = values
        .iter_mut()
        .find(|old| text(old, "id") == text(&value, "id"))
    {
        *old = value;
    } else {
        values.push(value);
    }
}

fn panel(title: impl Into<Line<'static>>) -> Block<'static> {
    let title: Line<'static> = title.into();
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(view::normal().fg(view::MUTED))
        .title(title)
}

fn status_color(status: &str) -> Color {
    match status {
        "succeeded" => view::GREEN,
        "failed" | "interrupted" => view::RED,
        "running" | "waiting" => view::YELLOW,
        "skipped" => Color::DarkGray,
        _ => view::CYAN,
    }
}

impl State {
    fn buttons(&mut self, frame: &mut Frame, area: Rect, controls: &[(&str, char)]) -> u16 {
        let mut x = area.x;
        let mut y = area.y;
        let selected = self
            .keyboard_action
            .and_then(|selected| controls.iter().position(|(_, action)| *action == selected))
            .unwrap_or(0);
        let required: usize = controls
            .iter()
            .map(|(label, _)| label.chars().count() + 2)
            .sum();
        let start = if required > usize::from(area.width) * usize::from(area.height) {
            selected
        } else {
            0
        };
        for (label, action) in controls.iter().skip(start) {
            let width = (label.chars().count() as u16 + 2).min(area.width);
            if x + width > area.right() {
                x = area.x;
                y += 1;
            }
            if y >= area.bottom() {
                break;
            }
            let rect = Rect::new(x, y, width, 1);
            let selected = self.keyboard_action == Some(*action);
            let content = view::menu_control_line(
                label,
                if selected {
                    view::MAUVE
                } else {
                    view::MENU_BORDER
                },
                None,
                0,
            );
            let state = menu::ButtonState::new(selected, self.pressed_action == Some(*action));
            let enabled = self.editor.is_none() || !self.writing;
            menu::scene_button(frame, &mut self.scene, content, rect, state, enabled, true);
            if enabled {
                self.hits.push((rect, Hit::Action(*action)));
            }
            x += width;
        }
        (y.saturating_sub(area.y) + u16::from(!controls.is_empty())).min(area.height)
    }

    pub fn draw_modal(&mut self, frame: &mut Frame) {
        self.hits.clear();
        if self.editor.is_some() {
            self.draw_editor(frame);
            return;
        }
        let inner =
            // Workflow scope has a text-only opener and no corresponding artwork.
            menu::editor_header(frame, &mut self.scene, Line::from(" WORKFLOW SCOPE "), None, None);
        let hint = "↑↓ / Enter · Esc Cancel";
        let hint_height = keycaps::hint_rows(hint, inner.width).min(inner.height);
        keycaps::draw_scene_hint(
            frame,
            &mut self.scene,
            Rect::new(inner.x, inner.y, inner.width, hint_height),
            hint,
        );
        let list = Rect::new(
            inner.x,
            inner.y.saturating_add(hint_height),
            inner.width,
            inner.height.saturating_sub(hint_height),
        );
        let mut entries = vec![("Ordinary tasks".to_owned(), Hit::Ordinary)];
        entries.extend(self.definitions.iter().map(|d| {
            (
                format!(
                    "{} · definition r{}",
                    text(&d["definition"], "name"),
                    d["revision"]
                ),
                Hit::Definition(text(d, "id").into()),
            )
        }));
        entries.extend(self.runs.iter().map(|r| {
            (
                format!(
                    "{} · run {} · {} · pinned r{}",
                    text(&r["definition"], "name"),
                    text(r, "id"),
                    text(r, "status"),
                    r["revision"]
                ),
                Hit::Run(text(r, "id").into()),
            )
        }));
        entries.push(("Create named workflow definition…".into(), Hit::Create));
        let first = self
            .scope_index
            .saturating_sub(list.height.saturating_sub(1) as usize);
        for (row, (index, (label, hit))) in entries
            .into_iter()
            .enumerate()
            .skip(first)
            .take(list.height as usize)
            .enumerate()
        {
            let rect = Rect::new(list.x, list.y + row as u16, list.width, 1);
            let selected = index == self.scope_index;
            let mut content = Line::from(format!("{} {label}", if selected { "›" } else { " " }));
            content.style = view::normal().fg(if selected { view::FOCUS } else { view::MUTED });
            let state = if matches!(hit, Hit::Create) {
                menu::ButtonState::from(selected)
            } else {
                menu::ButtonState::new(false, selected)
            };
            menu::scene_button(frame, &mut self.scene, content, rect, state, true, true);
            self.hits.push((rect, hit));
        }
    }

    pub fn draw_board(
        &mut self,
        frame: &mut Frame,
        graph: Rect,
        details: Rect,
        dag: bool,
        locked: bool,
        elapsed: u128,
    ) {
        self.hits.clear();
        if self.dag != dag {
            self.reveal = true;
            self.dag = dag;
        }
        self.detail_area = details;
        let controls = Rect::new(graph.x, graph.y, graph.width, 2.min(graph.height));
        if !locked {
            self.buttons(
                frame,
                controls,
                &[
                    ("S Start paused", 's'),
                    ("T Validate", 't'),
                    (". Step", '.'),
                    ("P Pause", 'p'),
                    ("X Cancel", 'x'),
                    ("Y Retry", 'y'),
                    ("I Invalidate", 'i'),
                    ("U Adopt revision", 'u'),
                    ("M Complete", 'm'),
                    ("H Inspect", 'h'),
                    ("? Help", '?'),
                    ("! Reconcile", '!'),
                ],
            );
        }
        let canvas = Rect::new(
            graph.x,
            graph.y + controls.height,
            graph.width,
            graph.height.saturating_sub(controls.height),
        );
        if self.help {
            self.draw_detail(frame, canvas, "Workflow contracts", help_text(), true);
        } else {
            self.draw_graph(frame, canvas, elapsed);
        }
        let detail = self.details();
        let detail = if self.message.is_empty() {
            detail
        } else {
            format!("{}\n{detail}", self.message)
        };
        self.draw_detail(
            frame,
            details,
            [
                "Node / attempt / edges",
                "Immutable attempts",
                "History / decisions",
                "Pinned definition / provenance",
            ][usize::from(self.inspect)],
            detail,
            false,
        );
    }

    fn details(&mut self) -> String {
        self.prepare_graph();
        let Some(definition) = self.definition() else {
            return "N: author a definition, T: validate, Ctrl+S: create. S: supply run inputs, then Resume or Step.\nAll mutations report backend errors; unknown writes are never retried.".into();
        };
        let run = self.run();
        if self.inspect == 1 {
            return run
                .map(|run| pretty(&display_value(&run["attempts"])))
                .unwrap_or_else(|| "No run selected.".into());
        }
        if self.inspect == 2 {
            return run.map(|run| pretty(&json!({"status":run["status"],"error":run["error"],"loop_iterations":run["loop_iterations"],"events":display_value(&run["events"])}))).unwrap_or_else(|| "No run selected.".into());
        }
        if self.inspect == 3 {
            return pretty(
                &json!({"definition":display_value(definition),"run_id":self.run_id,"revision":run.map(|run| &run["revision"]),"inputs":run.map(|run| display_value(&run["inputs"]))}),
            );
        }
        if self.selection_hidden {
            return "Select a node to inspect it.".into();
        }
        let definition = &self.prepared_graph.as_ref().unwrap().logical;
        let node = array(definition, "nodes")
            .iter()
            .find(|node| Some(text(node, "id")) == self.node_id.as_deref());
        let state = run.and_then(|run| {
            array(run, "nodes")
                .iter()
                .find(|node| Some(text(node, "id")) == self.node_id.as_deref())
        });
        let mut detail = String::from(
            "Persisted edge legend (all endpoints; ? typed guard, ↺ bounded loop; ALL/ANY join):\n",
        );
        for edge in array(definition, "edges") {
            detail.push_str(&edge_label(edge));
            if let Some(run) = run {
                if let Some(event) = array(run, "events")
                    .iter()
                    .rev()
                    .find(|event| event["detail"]["edge_id"] == edge["id"])
                {
                    detail.push_str(&format!(
                        "  [{} #{}]",
                        text(event, "kind"),
                        event["sequence"]
                    ));
                }
            }
            detail.push('\n');
        }
        detail.push_str(&pretty(
            &json!({"node":node.map(display_value),"state":state.map(display_value)}),
        ));
        detail
    }

    fn draw_detail(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        title: &str,
        content: String,
        menu_title: bool,
    ) {
        let inner = if menu_title {
            // Workflow contracts is opened by the text-only Help action.
            menu::header_at(frame, &mut self.scene, area, Line::raw(title), None, None)
        } else {
            let block = panel(title.to_owned());
            let inner = block.inner(area);
            frame.render_widget(block, area);
            inner
        };
        let paragraph = Paragraph::new(content).wrap(Wrap { trim: false });
        self.scroll = self.scroll.min(
            paragraph
                .line_count(inner.width.max(1))
                .saturating_sub(usize::from(inner.height))
                .min(usize::from(u16::MAX)) as u16,
        );
        frame.render_widget(paragraph.scroll((self.scroll, 0)), inner);
    }

    fn draw_editor(&mut self, frame: &mut Frame) {
        let editor = self.editor.as_ref().unwrap();
        let hint = editor.hint.clone();
        let inner = menu::editor_header(
            frame,
            &mut self.scene,
            Line::raw(editor.title.as_str()),
            editor.title_icon,
            None,
        );
        let measured_help_rows = if hint.is_empty() {
            0
        } else {
            Paragraph::new(hint.as_str())
                .wrap(Wrap { trim: false })
                .line_count(inner.width.max(1))
                .min(3) as u16
        };
        let minimum_body_rows = 1 + menu::LABEL_CONTROL_BLANK_ROWS + view::MENU_CONTROL_HEIGHT;
        let editor = self.editor.as_mut().unwrap();
        if let Some(form) = &mut editor.structured {
            let has_error = !form.error.is_empty();
            let mut feedback_lines = Vec::new();
            for text in [form.error.as_str(), self.message.as_str()] {
                if !text.is_empty() {
                    feedback_lines.extend(text.split('\n').map(Line::from));
                }
            }
            let has_feedback = !feedback_lines.is_empty();
            let feedback = Paragraph::new(feedback_lines).wrap(Wrap { trim: false });
            let feedback_rows = if has_feedback {
                feedback.line_count(inner.width.max(1)).min(3) as u16
            } else {
                0
            };
            let hint_height = measured_help_rows.min(
                inner.height.saturating_sub(
                    minimum_body_rows
                        .saturating_add(feedback_rows)
                        .saturating_add(view::MENU_CONTROL_HEIGHT),
                ),
            );
            frame.render_widget(
                Paragraph::new(hint).wrap(Wrap { trim: false }),
                Rect::new(inner.x, inner.y, inner.width, hint_height),
            );
            let content = Rect::new(
                inner.x,
                inner.y.saturating_add(hint_height),
                inner.width,
                inner.height.saturating_sub(hint_height),
            );
            let keyboard_hint = "Ctrl+S Submit · Ctrl+T Validate · Esc Cancel · Arrows/Tab Focus · Enter Activate · Insert Add · Ctrl+Delete Remove · F4 Type · F2 JSON · Ctrl+E Maximize · Alt+↑/↓ Resize";
            let footer = menu_layout::action_bar(
                content,
                feedback_rows,
                keycaps::hint_rows(keyboard_hint, content.width),
                minimum_body_rows,
            );
            if footer.divider.height > 0 {
                frame.render_widget(
                    Block::default()
                        .borders(Borders::TOP)
                        .border_style(view::normal().fg(view::MENU_DIVIDER)),
                    footer.divider,
                );
            }
            frame.render_widget(
                feedback.style(view::normal().fg(if has_error { view::RED } else { view::MUTED })),
                footer.feedback,
            );
            form.draw(frame, footer.body, self.keyboard_action.is_none() && !self.writing);
            keycaps::draw_scene_hint(frame, &mut self.scene, footer.hints, keyboard_hint);
            self.buttons(
                frame,
                footer.actions,
                &[("Submit", 'S'), ("Validate", 'T'), ("Cancel", 'E')],
            );
            return;
        }
        let feedback = if self.writing {
            "Write pending; do not resubmit."
        } else {
            self.message.as_str()
        };
        let has_feedback = !feedback.is_empty();
        let feedback = Paragraph::new(feedback).wrap(Wrap { trim: false });
        let feedback_rows = if has_feedback {
            feedback.line_count(inner.width.max(1)).min(3) as u16
        } else {
            0
        };
        let hint_height = measured_help_rows.min(
            inner.height.saturating_sub(
                minimum_body_rows
                    .saturating_add(feedback_rows)
                    .saturating_add(view::MENU_CONTROL_HEIGHT),
            ),
        );
        frame.render_widget(
            Paragraph::new(hint).wrap(Wrap { trim: false }),
            Rect::new(inner.x, inner.y, inner.width, hint_height),
        );
        let content = Rect::new(
            inner.x,
            inner.y.saturating_add(hint_height),
            inner.width,
            inner.height.saturating_sub(hint_height),
        );
        let keyboard_hint = "Ctrl+S Submit · Ctrl+T Validate · Esc Cancel · F2 Structured · Ctrl+E Maximize · Alt+↑/↓ Resize · Ctrl+A/C/X/V Clipboard · Shift+arrows Select";
        let footer = menu_layout::action_bar(
            content,
            feedback_rows,
            keycaps::hint_rows(keyboard_hint, content.width),
            minimum_body_rows,
        );
        let label_height = 1.min(footer.body.height);
        frame.render_widget(
            Paragraph::new(view::menu_label(
                "JSON",
                Some("Required"),
                Some((editor.input.text.chars().count(), JSON_LIMIT, "")),
                footer.body.width,
            )),
            Rect::new(
                footer.body.x,
                footer.body.y,
                footer.body.width,
                label_height,
            ),
        );
        let control = Rect::new(
            footer.body.x,
            footer.body.y.saturating_add(label_height),
            footer.body.width,
            editor
                .input
                .presentation_height(6, footer.body.height.saturating_sub(label_height)),
        );
        let selected = !self.writing && self.keyboard_action.is_none();
        let selection = menu::selection_style(selected, selected);
        let block = view::rounded()
            .border_style(view::normal().fg(selection.fg.unwrap_or(view::MENU_BORDER)));
        let inner = block.inner(control);
        frame.render_widget(block, control);
        editor.area = inner;
        editor.width = usize::from(inner.width.max(1));
        let lines = editor.input.lines(editor.width);
        let cursor = menu::input_lines(
            frame.buffer_mut(),
            &editor.input,
            &lines,
            inner,
            selected,
            &mut editor.first_row,
            true,
            0,
            view::normal(),
        );
        let handle = menu::input_affordance(
            frame.buffer_mut(),
            &editor.input,
            control,
            selected,
            selected,
        );
        self.hits.push((inner, Hit::Editor));
        self.hits.push((handle, Hit::ResizeEditor));
        if let Some(cursor) = cursor {
            frame.set_cursor_position(cursor);
        }
        if footer.divider.height > 0 {
            frame.render_widget(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(view::normal().fg(view::MENU_DIVIDER)),
                footer.divider,
            );
        }
        frame.render_widget(
            feedback.style(view::normal().fg(if self.error || self.uncertain {
                view::RED
            } else {
                view::MUTED
            })),
            footer.feedback,
        );
        keycaps::draw_scene_hint(frame, &mut self.scene, footer.hints, keyboard_hint);
        self.buttons(
            frame,
            footer.actions,
            &[("Submit", 'S'), ("Validate", 'T'), ("Cancel", 'E')],
        );
    }
}

fn edge_label(edge: &Value) -> String {
    let sources = array(edge, "sources")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" + ");
    let guard = if edge["condition"].is_object() {
        format!(
            " ? {}{} == {}",
            text(&edge["condition"], "node"),
            text(&edge["condition"], "pointer"),
            edge["condition"]["equals"]
        )
    } else {
        String::new()
    };
    format!(
        "{}: ({sources}) —{}→ {}{}{}",
        text(edge, "id"),
        text(edge, "join").to_ascii_uppercase(),
        text(edge, "target"),
        guard,
        if edge["loop_back"] == true {
            " ↺ LOOP"
        } else {
            ""
        }
    )
}

fn help_text() -> String {
    r#"WORKFLOW CONTROLS
Scope (F3): ordinary tasks, named definitions and pinned runs without changing Kanban/DAG.
F3 then arrows/Enter: select a definition or run. Mouse selectors also work.
N: editable canonical A→B→C example, false→A and true→D. Ctrl+T validates; Ctrl+S creates.
E: revise selected definition with expected_revision fence. Runs remain pinned.
S: start run using {"inputs":{}}; created paused. Space: resume. P: pause. .: one step.
X: cancel confirmation JSON. Y: retry JSON, must supply reconciliation evidence.
I: invalidate selected node and descendants while paused, preserving old attempts.
U: adopt specified definition revision while paused. Completed output/attempts are retained.
M: waiting manual node completion JSON. Use its current attempt_id; output JSON or error string.
D: delete only unreferenced definition, explicit confirm:true. History is never silently deleted.
R: refresh. !: acknowledge that an uncertain write has been reconciled by inspecting persisted state.
H: cycle node/edge legend, attempts, history/decisions, full pinned definition/provenance.
Tab / Shift+Tab or ↑↓: select node by stable id. V: Kanban/DAG. +/-: zoom. 0: reveal selection.
←→: horizontal pan; Shift+PgUp/PgDn or mouse wheel: vertical graph pan.
PgUp/PgDn or wheel over details: inspect all content. ?: toggle this help.
JSON editor: Ctrl+A, Ctrl+C/X/V, bracketed paste, Shift+arrows selection, Up/Down, Home/End.
Ctrl+S explicitly submits; Ctrl+T validates definitions only; Escape cancels only the draft.

DEFINITION JSON
{"name":"Name","nodes":[{"id":"A","title":"Title","operation":{"type":"value","value":{}},"metadata":{}}],
 "edges":[{"id":"AB","sources":["A"],"target":"B","join":"all","condition":null,"loop_back":false}],
 "loops":[],"max_steps":1000,"time_limit_seconds":3600,"metadata":{}}
Edges name persisted identities. ALL/ANY selects multi-source dependency semantics.
Multiple incoming edges are alternatives. Forward edges must be acyclic.
Each node permits five outgoing and five incoming authored arrows, counting each source→target branch.
Connection gates are hidden plumbing, not extra arrows. Ordinary FIFO links never count.
Guard {"node":"C","pointer":"/approved","equals":true} is exact typed equality, not code.
Missing output/pointer is an error, never false. A guard reads current-visit output only.
Loop {"id":"review","edge_id":"CA","nodes":["A","B","C"],"max_iterations":3} is bounded.
Nodes support operations:
  {"type":"value","value": JSON}
  {"type":"manual","prompt":"Typed completion required"}
  {"type":"command","program":"/absolute/program","args":[],"timeout_seconds":60}
  {"type":"task","task": CreateTask JSON using the existing Trackr task API schema}
Task workspace and command working directory come from the selected project's ready binding.
Command stdin is JSON context; stdout must be exactly one JSON value. No external adapter is implied.
Manual {"attempt_id":"UUID","output":{"approved":false},"error":null} repeats the example.
On the next C attempt, {"approved":true} follows guarded CD and completes D.
Use the new attempt_id after every visit. Identical receipts are read-only; stale/conflicting ones reject.
Control {"action":"resume|pause|step|cancel"}; retry/invalidate add node_id and evidence.
Adopt revision {"action":"revise","revision":2} changes an existing paused run under core validation.

SAFETY AND DISPLAY
The ordinary queue must be paused/inactive before workflow dispatch. Run selection never dispatches.
Requests use the background API worker. Timeout/unknown write results lock new writes; never retried.
Refresh and inspect full ids/history before explicitly acknowledging reconciliation with !.
Kanban columns are Pending / Active+errors / Finished. Cards retain node id and visit across moves.
Arrows join real source/destination cards. Multi-source edges have one incoming connector per source.
The legend labels guarded and loop-back edges and preserves clipped endpoint names.
Graph clipping is visual only; use pan/zoom/reveal or the full edge legend/JSON for large workflows.
Completed effects and history are retained across retry, invalidation, and restart reconciliation.
Metadata/inputs carry provenance, never external authority. Generic workflow support, no ALMA adapter."#.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Card {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Card {
    fn right(self) -> i32 {
        self.x + self.width - 1
    }
    fn bottom(self) -> i32 {
        self.y + self.height - 1
    }
}

fn dag_camera_axis(
    pan: i32,
    selected: Option<(i32, i32)>,
    extent: u16,
    world_extent: i32,
    scale: f64,
) -> i32 {
    let extent = f64::from(extent);
    let pan = if let Some((start, end)) = selected {
        let start = f64::from(start) * scale;
        let end = f64::from(end) * scale;
        let margin = 2.0 * scale;
        if end - start + 2.0 * margin > extent {
            ((start + end - extent) / 2.0).round() as i32
        } else if start < f64::from(pan) + margin {
            (start - margin).floor() as i32
        } else if end > f64::from(pan) + extent - margin {
            (end + margin - extent).ceil() as i32
        } else {
            pan
        }
    } else {
        pan
    };
    pan.clamp(
        0,
        ((f64::from(world_extent) * scale).ceil() - extent).max(0.0) as i32,
    )
}

fn positions(
    definition: &Value,
    states: &HashMap<&str, &Value>,
    dag: bool,
    zoom: u8,
    degree: usize,
) -> Vec<Card> {
    let nodes = array(definition, "nodes");
    let (width, height, gap, vertical_gap) = if dag {
        let metrics = view::dag_routing_metrics(degree);
        (
            metrics.node_width,
            metrics.node_height,
            metrics.horizontal_gutter,
            metrics.vertical_gutter,
        )
    } else {
        (
            15 + i32::from(zoom) * 6,
            5.max(super::connection::port_height(degree)),
            16,
            if degree > 0 {
                super::connection::ROUTE_ROW_GUTTER
            } else {
                3
            },
        )
    };
    let mut columns = vec![0usize; nodes.len()];
    if dag {
        for (index, column) in columns.iter_mut().enumerate() {
            *column = index / 5;
        }
    } else {
        for (index, node) in nodes.iter().enumerate() {
            let status = states
                .get(text(node, "id"))
                .map(|state| text(state, "status"))
                .unwrap_or("pending");
            columns[index] = match status {
                "running" | "waiting" | "failed" | "interrupted" => 1,
                "succeeded" | "skipped" => 2,
                _ => 0,
            };
        }
    }
    let mut rows = vec![0; columns.iter().max().copied().unwrap_or(0) + 1];
    columns
        .into_iter()
        .map(|column| {
            let row = rows[column];
            rows[column] += 1;
            Card {
                x: 8 + column as i32 * (width + gap),
                y: 2 + row * (height + vertical_gap),
                width,
                height,
            }
        })
        .collect()
}

fn screen_rect(card: Card, area: Rect, pan_x: i32, pan_y: i32) -> Rect {
    let x = card.x - pan_x;
    let y = card.y - pan_y;
    let left = x.max(0).min(i32::from(area.width));
    let top = y.max(0).min(i32::from(area.height));
    let right = (x + card.width).max(0).min(i32::from(area.width));
    let bottom = (y + card.height).max(0).min(i32::from(area.height));
    Rect::new(
        area.x + left as u16,
        area.y + top as u16,
        (right - left).max(0) as u16,
        (bottom - top).max(0) as u16,
    )
}

struct Canvas<'a> {
    buffer: &'a mut Buffer,
    area: Rect,
    pan_x: i32,
    pan_y: i32,
}

impl Canvas<'_> {
    fn put(&mut self, x: i32, y: i32, symbol: &str, color: Color) {
        let x = x - self.pan_x;
        let y = y - self.pan_y;
        if x >= 0 && y >= 0 && x < i32::from(self.area.width) && y < i32::from(self.area.height) {
            let cell = &mut self.buffer[(self.area.x + x as u16, self.area.y + y as u16)];
            if !matches!(
                symbol,
                "─" | "│"
                    | "╭"
                    | "╮"
                    | "╯"
                    | "╰"
                    | "┼"
                    | "┤"
                    | "├"
                    | "┬"
                    | "┴"
                    | "▶"
                    | "⬮"
            ) && matches!(
                cell.symbol(),
                "─" | "│" | "╭" | "╮" | "╯" | "╰" | "┼" | "┤" | "├" | "┬" | "┴"
            ) {
                return;
            }
            let preserve_vertical = matches!(cell.symbol(), "│" | "┼" | "┤" | "├")
                && matches!(symbol, "─" | "│" | "╭" | "╮" | "╯" | "╰" | "┼" | "┤" | "├");
            let color = if preserve_vertical { cell.fg } else { color };
            let symbol = super::connection::crossing_symbol(cell.symbol(), symbol);
            cell.set_symbol(symbol).set_style(view::normal().fg(color));
        }
    }

    fn label(&mut self, x: i32, y: i32, value: &str, color: Color, maximum: usize) {
        let mut offset = 0;
        for character in value.chars().take(maximum) {
            let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
            if width == 0 {
                continue;
            }
            self.put(x + offset, y, &character.to_string(), color);
            offset += width as i32;
        }
    }
}

impl State {
    fn draw_graph(&mut self, frame: &mut Frame, area: Rect, elapsed: u128) {
        self.scene.reset(self.scene.enabled);
        self.scene.elapsed_ms = elapsed;
        self.hits.retain(|(_, hit)| !matches!(hit, Hit::Node(_)));
        let raster_dag = self.dag && self.scene.enabled;
        if self.dag && !raster_dag {
            self.dag_zoom = 0;
        }
        let zoom = if self.dag {
            (self.dag_zoom + view::DAG_DEFAULT_ZOOM as i8) as u8
        } else {
            self.zoom
        };
        let scale = if self.dag { view::dag_scale(zoom) } else { 1.0 };
        let title = if self.dag {
            format!(
                "Workflow DAG · {} · ? guarded · ↺ loop · clipped edges in inspector",
                if raster_dag {
                    format!("+/- zoom {:.0}%", scale * 100.0)
                } else {
                    "100% · zoom unavailable (complete raster required)".into()
                }
            )
        } else {
            format!(
                "Workflow Kanban · +/- zoom {} · ? guarded · ↺ loop · clipped edges in inspector",
                zoom + 1
            )
        };
        let block = panel(title);
        let inner = block.inner(area);
        self.scene.clip = inner;
        frame.render_widget(block, area);
        self.graph_area = inner;
        self.prepare_graph();
        // Native edges belong to the prepared definition, not to the camera.
        let edges = std::mem::take(&mut self.routing.edges);
        self.routing = super::connection::RoutingGeometry {
            edges,
            ..Default::default()
        };
        let Some(prepared) = &self.prepared_graph else {
            frame.render_widget(
                Paragraph::new(
                    "Create a workflow with N, then Ctrl+T to validate and Ctrl+S to save.",
                ),
                inner,
            );
            return;
        };
        let definition = &prepared.logical;
        let nodes = array(definition, "nodes");
        let states = self
            .runs
            .iter()
            .find(|run| Some(text(run, "id")) == self.run_id.as_deref())
            .map(|run| array(run, "nodes"))
            .unwrap_or(&[]);
        let mut states_by_id = HashMap::with_capacity(states.len());
        for state in states {
            // Match the original first-match lookup even for duplicate IDs.
            states_by_id.entry(text(state, "id")).or_insert(state);
        }
        let degree = super::connection::max_degree(self.routing.edges.iter().chain(
            self.authored_edges.iter().filter(|edge| {
                edge.source["workflow_id"].as_str() == self.definition_id.as_deref()
            }),
        ));
        let cards = positions(definition, &states_by_id, self.dag, zoom, degree);
        let column_width = if self.dag {
            let metrics = view::dag_routing_metrics(degree);
            metrics.node_width + metrics.horizontal_gutter
        } else {
            15 + i32::from(self.zoom) * 6 + 16
        };
        let max_right = cards.iter().map(|card| card.right()).max().unwrap_or(0);
        let max_bottom = cards.iter().map(|card| card.bottom()).max().unwrap_or(0);
        let outer_lane_limit = herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE as i32;
        let selected_card = nodes
            .iter()
            .position(|node| Some(text(node, "id")) == self.node_id.as_deref())
            .and_then(|index| cards.get(index))
            .copied();
        let (mut pan_x, mut pan_y) = if self.dag {
            (self.dag_pan_x, self.dag_pan_y)
        } else {
            (self.pan_x, self.pan_y)
        };
        if self.dag {
            let selected = selected_card.filter(|_| self.reveal);
            pan_x = dag_camera_axis(
                pan_x,
                selected.map(|card| (card.x, card.right() + 1)),
                inner.width,
                max_right + 7,
                scale,
            );
            pan_y = dag_camera_axis(
                pan_y,
                selected.map(|card| (card.y, card.bottom() + 1)),
                inner.height,
                max_bottom + 4 + outer_lane_limit * 2,
                scale,
            );
        } else {
            if let Some(card) = selected_card.filter(|_| self.reveal) {
                let reveal_axis = |pan: i32, start: i32, end: i32, extent: u16| {
                    let pan = if start < pan {
                        start.saturating_sub(2)
                    } else {
                        pan
                    };
                    if end >= pan + i32::from(extent) {
                        (end + 2 - i32::from(extent)).max(0)
                    } else {
                        pan
                    }
                };
                pan_x = reveal_axis(pan_x, card.x, card.right(), inner.width);
                pan_y = reveal_axis(pan_y, card.y, card.bottom(), inner.height);
            }
            pan_x = pan_x.clamp(0, (max_right + 7 - i32::from(inner.width)).max(0));
            pan_y = pan_y.clamp(
                0,
                (max_bottom + 4 + outer_lane_limit * 2 - i32::from(inner.height)).max(0),
            );
        }
        // Route in a bounded, integral slice of the canonical world. The residual
        // translation is kept fractional until rasterization, never cell-rounded.
        let (draw_area, origin_x, origin_y, transform) = if raster_dag {
            const MARGIN: i32 = 2;
            let origin_x = (f64::from(pan_x) / scale).floor() as i32 - MARGIN;
            let origin_y = (f64::from(pan_y) / scale).floor() as i32 - MARGIN;
            let source_extent = |extent: u16| {
                ((f64::from(extent) / scale).ceil() as u32 + (2 * MARGIN + 1) as u32)
                    .min(u32::from(u16::MAX)) as u16
            };
            (
                Rect::new(
                    0,
                    0,
                    source_extent(inner.width),
                    source_extent(inner.height),
                ),
                origin_x,
                origin_y,
                Some(super::graphics::GraphTransform {
                    viewport: inner,
                    scale,
                    offset_x: f64::from(origin_x) * scale - f64::from(pan_x),
                    offset_y: f64::from(origin_y) * scale - f64::from(pan_y),
                }),
            )
        } else {
            (inner, pan_x, pan_y, None)
        };
        self.scene.clip = draw_area;
        let mut graph_buffer = transform.map(|_| {
            let mut buffer = self.scene.take_graph_buffer();
            buffer.resize(draw_area);
            buffer.reset();
            buffer
        });
        let mut canvas = Canvas {
            buffer: match graph_buffer.as_mut() {
                Some(buffer) => buffer,
                None => frame.buffer_mut(),
            },
            area: draw_area,
            pan_x: origin_x,
            pan_y: origin_y,
        };
        if !self.dag {
            let width = 15 + i32::from(self.zoom) * 6;
            for (index, title) in ["PENDING", "ACTIVE / ERRORS", "FINISHED"]
                .iter()
                .enumerate()
            {
                let left = index as i32 * column_width;
                let right = left + column_width - 1;
                let bottom = max_bottom + 3 + outer_lane_limit * 2;
                // These are the same world-space sides supplied to routing.columns.
                // Clip iteration, not the border geometry, when the canvas is panned.
                for y in 1.max(origin_y)..bottom.min(origin_y + i32::from(draw_area.height)) {
                    canvas.put(left, y, "│", Color::Gray);
                    canvas.put(right, y, "│", Color::Gray);
                }
                for x in (left + 1).max(origin_x)..right.min(origin_x + i32::from(draw_area.width))
                {
                    if x < left + 7 || x >= left + 9 + title.len() as i32 {
                        canvas.put(x, 0, "─", Color::Gray);
                    }
                    canvas.put(x, bottom, "─", Color::Gray);
                }
                for (x, y, glyph) in [
                    (left, 0, "╭"),
                    (right, 0, "╮"),
                    (left, bottom, "╰"),
                    (right, bottom, "╯"),
                ] {
                    canvas.put(x, y, glyph, Color::Gray);
                }
                canvas.label(
                    8 + index as i32 * (width + 16),
                    0,
                    title,
                    view::MAUVE,
                    width as usize,
                );
            }
        }
        let mut hits = Vec::new();
        let mut visible = 0;
        let mut buffer = Buffer::empty(Rect::default());
        for (node, card) in nodes.iter().zip(cards.iter().copied()) {
            let rect = screen_rect(card, draw_area, origin_x, origin_y);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            visible += 1;
            let state = states_by_id.get(text(node, "id")).copied();
            let status = state
                .map(|state| text(state, "status"))
                .unwrap_or("definition");
            let selected =
                !self.selection_hidden && Some(text(node, "id")) == self.node_id.as_deref();
            let hovered = self.hovered_node.as_deref() == Some(text(node, "id"));
            let local = Rect::new(0, 0, card.width as u16, card.height as u16);
            buffer.resize(local);
            buffer.reset();
            let status_line = state
                .map(|state| format!("{status} v{}", state["visit"]))
                .unwrap_or_else(|| "not started".into());
            let kind = node
                .pointer("/operation/task/task_kind")
                .cloned()
                .and_then(|value| {
                    serde_json::from_value::<herdr_trackr::types::TaskKind>(value).ok()
                })
                .unwrap_or(herdr_trackr::types::TaskKind::Standard);
            let title_rows = self.dag.then(|| {
                view::dag_title_lines(
                    text(node, "title"),
                    card.width.saturating_sub(2) as usize,
                    card.height.saturating_sub(2) as usize,
                )
            });
            let mut lines = if let Some(rows) = &title_rows {
                rows.iter()
                    .map(|row| {
                        if selected || hovered {
                            view::task_kind_hover_line(row, kind, elapsed)
                        } else {
                            Line::raw(row.as_str())
                        }
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![if selected || hovered {
                    view::task_kind_hover_line(text(node, "title"), kind, elapsed)
                } else {
                    Line::raw(text(node, "title"))
                }]
            };
            if !self.dag || lines.len() < card.height.saturating_sub(2) as usize {
                lines.push(Line::styled(
                    status_line,
                    view::normal().fg(status_color(status)),
                ));
            }
            if !self.dag || lines.len() < card.height.saturating_sub(2) as usize {
                lines.push(Line::raw(text(&node["operation"], "type")));
            }
            Paragraph::new(lines)
                .block(
                    panel(format!(
                        "{}{}",
                        if selected { "› " } else { "" },
                        text(node, "id")
                    ))
                    .border_style(view::normal().fg(if selected {
                        view::button_border(true)
                    } else {
                        status_color(status)
                    })),
                )
                .render(local, &mut buffer);
            for y in 0..card.height {
                for x in 0..card.width {
                    let screen_x = card.x + x - origin_x;
                    let screen_y = card.y + y - origin_y;
                    if screen_x >= 0
                        && screen_y >= 0
                        && screen_x < i32::from(draw_area.width)
                        && screen_y < i32::from(draw_area.height)
                    {
                        canvas.buffer
                            [(draw_area.x + screen_x as u16, draw_area.y + screen_y as u16)] =
                            buffer[(x as u16, y as u16)].clone();
                    }
                }
            }
            if selected {
                self.scene.border(
                    canvas.buffer,
                    super::connection::WorldRect::new(
                        card.x - origin_x + i32::from(draw_area.x),
                        card.y - origin_y + i32::from(draw_area.y),
                        card.width,
                        card.height,
                    ),
                    draw_area,
                    view::button_border(true),
                );
            }
            let rect = transform.map_or(rect, |transform| transform.rect(rect));
            if rect.width > 0 && rect.height > 0 {
                hits.push((rect, Hit::Node(text(node, "id").into())));
            } else {
                visible -= 1;
            }
        }
        if let Some(transform) = transform {
            self.scene.clear_glyphs(canvas.buffer);
            self.scene
                .set_graph(graph_buffer.take().unwrap(), transform);
        }
        let total = nodes.len();
        self.hits.extend(hits);
        self.routing.anchors = nodes
            .iter()
            .zip(&cards)
            .filter_map(|(node, card)| {
                let id = self.definition_id.as_deref()?;
                Some(super::connection::Anchor {
                    reference: super::connection::node_ref(id, text(node, "id")),
                    rect: super::connection::WorldRect::new(
                        card.x,
                        card.y,
                        card.width,
                        card.height,
                    ),
                    column: ((card.x - 8) / column_width).max(0) as usize,
                })
            })
            .collect();
        self.routing.bounds = super::connection::WorldRect::new(
            0,
            0,
            max_right + 7,
            max_bottom + 4 + outer_lane_limit * 2,
        );
        self.routing.viewport = super::connection::RouteViewport {
            area: draw_area,
            offset_x: i32::from(draw_area.x) - origin_x,
            offset_y: i32::from(draw_area.y) - origin_y,
        };
        let column_count = if self.dag { nodes.len().div_ceil(5) } else { 3 };
        self.routing.columns = (0..column_count)
            .map(|index| {
                super::connection::WorldRect::new(
                    index as i32 * column_width,
                    0,
                    column_width,
                    self.routing.bounds.height,
                )
            })
            .collect();
        if self.dag {
            self.dag_pan_x = pan_x;
            self.dag_pan_y = pan_y;
        } else {
            self.pan_x = pan_x;
            self.pan_y = pan_y;
        }
        self.reveal = false;
        if visible < total && area.height > 0 {
            frame.render_widget(
                Paragraph::new(format!(
                    " {visible}/{total} cards visible · Tab reveals · edge legend below "
                ))
                .style(view::normal().fg(view::YELLOW)),
                Rect::new(
                    area.x + 1,
                    area.bottom() - 1,
                    area.width.saturating_sub(2),
                    1,
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::collections::{HashSet, VecDeque};
    #[test]
    fn structured_editor_keeps_focused_field_and_submit_visible_at_40x16() {
        let mut state = State::default();
        state.open_editor(
            EditorPurpose::Inputs("workflow".into()),
            "Start a paused workflow run",
            None,
            "Edit workflow inputs.",
            json!({"inputs":{"approval":"approved"}}),
        );
        state
            .editor
            .as_mut()
            .unwrap()
            .structured
            .as_mut()
            .unwrap()
            .key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut Clipboard::Memory(String::new()),
            );
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        terminal.draw(|frame| state.draw_editor(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..16 {
            for x in 0..40 {
                rendered.push_str(buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(rendered.contains("approval"), "{rendered}");
        assert!(rendered.contains("approved"), "{rendered}");
        assert!(rendered.contains("Submit"), "{rendered}");
        assert!(rendered.contains("Validate"), "{rendered}");
        assert!(rendered.contains("Cancel"), "{rendered}");
        let validate = state.hits.iter().find_map(|(rect, hit)| {
            matches!(hit, Hit::Action('T')).then_some(*rect)
        }).unwrap();
        let (work, requests) = std::sync::mpsc::channel();
        state.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), column: validate.x,
            row: validate.y, modifiers: KeyModifiers::NONE,
        }, &work);
        let mut clipboard = Clipboard::Memory(String::new());
        assert_eq!(state.keyboard_action, Some('T'));
        state.key(KeyEvent::from(KeyCode::Right), &work, &mut clipboard);
        assert!(state.editor.is_some());
        assert_eq!(state.keyboard_action, Some('E'));
        state.key(KeyEvent::from(KeyCode::Enter), &work, &mut clipboard);
        assert!(state.editor.is_none() && state.keyboard_action.is_none());
        assert!(requests.try_recv().is_err(), "validating an input envelope or cancelling must not submit");
    }

    #[test]
    fn workflow_native_and_authored_routes_survive_clipped_endpoints() {
        for authored in [false, true] {
            let nodes: Vec<_> = (0..6)
                .map(|index| {
                    json!({
                        "id":format!("node-{index}"), "title":format!("Node {index}"),
                        "operation":{"type":"value","value":{}}, "metadata":{}
                    })
                })
                .collect();
            let edges = if authored {
                json!([])
            } else {
                json!([{"id":"native","sources":["node-0"],"target":"node-5","join":"all"}])
            };
            let mut state = State::default();
            state.receive(Response {
                purpose: Purpose::Save,
                result: Ok(json!({"id":"definition","revision":1,
                    "definition":{"nodes":nodes,"edges":edges}})),
            });
            state.dag = true;
            state.reveal = false;
            let mut connections = super::super::connection::State::default();
            if authored {
                connections.connections.push(json!({
                    "id":"authored",
                    "configuration":{
                        "source":super::super::connection::node_ref("definition","node-0"),
                        "options":[{"target":super::super::connection::node_ref("definition","node-5")}]
                    }
                }));
            }
            state.authored_edges = connections.world_edges(&[]);
            let mut full_terminal = Terminal::new(TestBackend::new(120, 80)).unwrap();
            full_terminal
                .draw(|frame| {
                    let area = frame.area();
                    state.draw_graph(frame, area, 0);
                    connections.draw_arrows(frame.buffer_mut(), &state.routing, true, &[], 0);
                })
                .unwrap();
            let full = full_terminal.backend().buffer().clone();
            let full_hits = connections.arrow_hits.clone();
            let source = state.routing.anchors[0].rect;
            let target = state.routing.anchors[5].rect;
            // Both endpoints outside; only destination outside; only source outside.
            for (pan_x, width) in [
                (source.right() + 1, (target.x - source.right()) as u16),
                (0, target.x as u16),
                (
                    source.right() + 1,
                    (target.right() - source.right() + 2) as u16,
                ),
            ] {
                state.dag_pan_x = pan_x;
                state.dag_pan_y = 0;
                let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        state.draw_graph(frame, area, 0);
                        connections.draw_arrows(frame.buffer_mut(), &state.routing, true, &[], 0);
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                for y in 1..9 {
                    for x in 1..width - 1 {
                        assert_eq!(
                            buffer[(x, y)].symbol(),
                            full[(x + state.dag_pan_x as u16, y)].symbol()
                        );
                    }
                }
                if authored {
                    let expected: Vec<_> = full_hits
                        .iter()
                        .filter_map(|(rect, _)| {
                            state
                                .routing
                                .viewport
                                .screen_point(i32::from(rect.x) - 1, i32::from(rect.y) - 1)
                        })
                        .collect();
                    let actual: Vec<_> = connections
                        .arrow_hits
                        .iter()
                        .map(|(rect, _)| (rect.x, rect.y))
                        .collect();
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn visible_workflow_nodes_fill_five_rows_without_gate_slots() {
        for count in [3, 5, 6, 7, 11] {
            let mut nodes: Vec<_> = (0..count)
                .map(|index| {
                    json!({
                        "id":format!("node-{index}"),"title":format!("Node {index}"),
                        "operation":{"type":"value","value":{}},"metadata":{}
                    })
                })
                .collect();
            nodes.insert(
                1,
                json!({"id":"internal","operation":{"type":"connection_gate"}}),
            );
            let definition = logical_definition(&json!({"nodes":nodes,"edges":[]}));
            for zoom in 0..view::DAG_ZOOM_LEVELS {
                for degree in [0, 1, 3, 5] {
                    let cards = positions(&definition, &HashMap::new(), true, zoom, degree);
                    let canonical = positions(
                        &definition,
                        &HashMap::new(),
                        true,
                        view::DAG_DEFAULT_ZOOM,
                        degree,
                    );
                    assert_eq!(cards, canonical, "zoom must not reflow the canonical graph");
                    assert_eq!(cards.len(), count);
                    for (index, card) in cards.iter().enumerate() {
                        assert!(card.height >= super::super::connection::port_height(degree));
                        assert_eq!(card.x, cards[index / 5 * 5].x);
                        assert_eq!(card.y, cards[index % 5].y);
                        if index % 5 > 0 {
                            assert!(card.y - cards[index - 1].bottom() > 1);
                        } else if index > 0 {
                            assert!(cards[index - 1].right() < card.x);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn workflow_dag_preserves_wrapping_and_scaled_selection_at_every_zoom() {
        let title = "Review workflow dependency connections before approving release";
        let mut canonical_rows = None;
        for zoom in 0..view::DAG_ZOOM_LEVELS {
            for (highlighted, hovered) in [(false, false), (false, true), (true, true)] {
                let mut state = State::default();
                state.receive(Response {
                    purpose: Purpose::Save,
                    result: Ok(json!({"id":"definition","revision":1,"definition":{
                        "nodes":[{"id":"review","title":title,
                            "operation":{"type":"value","value":{}}}],
                        "edges":[]
                    }})),
                });
                state.dag = true;
                state.scene.enabled = true;
                state.dag_zoom = zoom as i8 - view::DAG_DEFAULT_ZOOM as i8;
                state.reveal = false;
                state.node_id = Some("review".into());
                state.selection_hidden = !highlighted;
                state.hovered_node = hovered.then(|| "review".into());
                let mut terminal = Terminal::new(TestBackend::new(160, 45)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        state.draw_graph(frame, area, 0);
                    })
                    .unwrap();
                let transform = state.scene.graph_transform().unwrap();
                let buffer = state.scene.take_graph_buffer();
                let card = state.routing.anchors[0].rect;
                if !highlighted {
                    let rim = state.routing.viewport.screen_point(card.x, card.y + 1).unwrap();
                    assert_eq!(buffer[rim].fg, status_color("definition"),
                        "hover animates the title, not the node outline");
                }
                let rows: Vec<String> = (card.y + 1..card.bottom() - 1)
                    .map(|y| {
                        (card.x + 1..card.right() - 1)
                            .map(|x| {
                                let point = state.routing.viewport.screen_point(x, y).unwrap();
                                buffer[point].symbol()
                            })
                            .collect()
                    })
                    .collect();
                if let Some(canonical) = &canonical_rows {
                    assert_eq!(
                        &rows, canonical,
                        "title placement and wrapping must not change"
                    );
                } else {
                    canonical_rows = Some(rows.clone());
                }
                let compact = |text: &str| {
                    text.chars()
                        .filter(|character| !character.is_whitespace())
                        .collect::<String>()
                };
                assert!(compact(&rows.concat()).starts_with(&compact(title)));
                assert!(!rows.concat().contains('…'));
                let center = state
                    .routing
                    .viewport
                    .screen_point(card.x + card.width / 2, card.y + card.height / 2)
                    .unwrap();
                let (x, y) = transform.point(f64::from(center.0), f64::from(center.1));
                let (x, y) = (x.floor() as u16, y.floor() as u16);
                assert_eq!(
                    state.ref_at(x, y),
                    Some(super::super::connection::node_ref("definition", "review"))
                );
                assert!(!state.blank_board_point(x, y));
                let physical = terminal.backend().buffer();
                assert!(
                    (state.graph_area.y..state.graph_area.bottom()).all(|y| {
                        (state.graph_area.x..state.graph_area.right())
                            .all(|x| physical[(x, y)].symbol() == " ")
                    }),
                    "DAG text must only be rasterized from the canonical source"
                );
            }
        }
    }

    #[test]
    fn workflow_dag_pan_and_reveal_preserve_world_routes_and_kanban_camera() {
        let nodes: Vec<_> = (0..21)
            .map(|index| {
                json!({
                    "id":format!("node-{index}"), "title":format!("Node {index}"),
                    "operation":{"type":"value","value":{}}
                })
            })
            .collect();
        let mut state = State::default();
        state.receive(Response {
            purpose: Purpose::Save,
            result: Ok(json!({"id":"definition","revision":1,
            "definition":{"nodes":nodes,"edges":[
                {"id":"edge","sources":["node-0"],"target":"node-20","join":"all"}
            ]}})),
        });
        state.zoom = 2;
        state.pan_x = 13;
        state.pan_y = 7;
        state.dag = true;
        state.scene.enabled = true;
        state.node_id = Some("node-20".into());
        let mut canonical = None;
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        for zoom in 0..view::DAG_ZOOM_LEVELS {
            state.dag_zoom = zoom as i8 - view::DAG_DEFAULT_ZOOM as i8;
            state.dag_pan_x = 7;
            state.dag_pan_y = 3;
            state.reveal = false;
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    state.draw_graph(frame, area, 0);
                })
                .unwrap();
            let transform = state.scene.graph_transform().unwrap();
            let viewport = state.routing.viewport;
            let world = (
                state
                    .routing
                    .anchors
                    .iter()
                    .map(|anchor| anchor.rect)
                    .collect::<Vec<_>>(),
                state.routing.bounds,
                state.routing.columns.clone(),
            );
            if let Some(canonical) = &canonical {
                assert_eq!(&world, canonical);
            } else {
                canonical = Some(world);
            }
            let (x, y) = transform.point(
                f64::from(25 + viewport.offset_x),
                f64::from(10 + viewport.offset_y),
            );
            let pan_x = 7.0_f64.min(
                ((f64::from(state.routing.bounds.width) * transform.scale).ceil()
                    - f64::from(state.graph_area.width))
                .max(0.0),
            );
            let pan_y = 3.0_f64.min(
                ((f64::from(state.routing.bounds.height) * transform.scale).ceil()
                    - f64::from(state.graph_area.height))
                .max(0.0),
            );
            assert!(
                (x - (f64::from(state.graph_area.x) - pan_x + 25.0 * transform.scale)).abs() < 1e-9
            );
            assert!(
                (y - (f64::from(state.graph_area.y) - pan_y + 10.0 * transform.scale)).abs() < 1e-9
            );
            assert!(
                f64::from(viewport.area.width)
                    <= (f64::from(state.graph_area.width) / transform.scale).ceil() + 8.0
            );
            assert!(
                f64::from(viewport.area.height)
                    <= (f64::from(state.graph_area.height) / transform.scale).ceil() + 8.0
            );

            state.reveal = true;
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    state.draw_graph(frame, area, 0);
                })
                .unwrap();
            let rect = node_rect(&state, "node-20");
            assert_eq!(
                state.ref_at(rect.x + rect.width / 2, rect.y + rect.height / 2),
                Some(super::super::connection::node_ref("definition", "node-20"))
            );
            assert_eq!((state.zoom, state.pan_x, state.pan_y), (2, 13, 7));
        }
    }

    #[test]
    fn workflow_and_saved_branches_share_five_centered_ports_in_both_views() {
        for dag in [false, true] {
            for outgoing in [false, true] {
                let nodes: Vec<_> = (0..6)
                    .map(|index| {
                        json!({
                            "id":format!("node-{index}"),"title":format!("Node {index}"),
                            "operation":{"type":"value","value":{}},"metadata":{}
                        })
                    })
                    .collect();
                let endpoints = |index: usize| {
                    if outgoing {
                        ("node-0".to_owned(), format!("node-{}", index + 1))
                    } else {
                        (format!("node-{index}"), "node-5".to_owned())
                    }
                };
                let edges: Vec<_> = (0..2).map(|index| {
                    let (source, target) = endpoints(index);
                    json!({"id":format!("native-{index}"),"sources":[source],"target":target,"join":"all"})
                }).collect();
                let mut state = State::default();
                state.receive(Response {
                    purpose: Purpose::Save,
                    result: Ok(json!({"id":"definition","revision":1,"definition":{"nodes":nodes,"edges":edges}})),
                });
                state.dag = dag;
                state.reveal = false;
                let mut connections = super::super::connection::State::default();
                for index in 2..5 {
                    let (source, target) = endpoints(index);
                    connections.connections.push(json!({
                        "id":format!("saved-{index}"),"configuration":{
                            "source":super::super::connection::node_ref("definition",&source),
                            "options":[{"id":"choice","target":super::super::connection::node_ref("definition",&target)}]
                        }
                    }));
                }
                state.authored_edges = connections.world_edges(&[]);
                let mut terminal = Terminal::new(TestBackend::new(120, 100)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        state.draw_graph(frame, area, 0);
                        connections.draw_arrows(frame.buffer_mut(), &state.routing, dag, &[], 0);
                    })
                    .unwrap();
                let anchor = state.routing.anchors[if outgoing { 0 } else { 5 }].rect;
                let side = if outgoing {
                    anchor.right()
                } else {
                    anchor.x - 1
                };
                let center = anchor.y + anchor.height / 2;
                for offset in -2..=2 {
                    let point = state
                        .routing
                        .viewport
                        .screen_point(side, center + offset)
                        .unwrap();
                    let symbol = terminal.backend().buffer()[point].symbol();
                    if outgoing {
                        assert!(matches!(symbol, "─" | "┼" | "┬" | "┴"));
                    } else {
                        assert_eq!(symbol, "▶");
                    }
                }
                for index in 2..5 {
                    assert!(
                        connections
                            .arrow_hits
                            .iter()
                            .any(|(_, id)| id == &format!("saved-{index}"))
                    );
                }
            }
        }
    }

    fn reviewing() -> State {
        let definition = example();
        let mut state = State::default();
        state.receive(Response {
            purpose: Purpose::Save,
            result: Ok(json!({"id":"definition","revision":1,"definition":definition})),
        });
        state.receive(Response { purpose: Purpose::Start, result: Ok(json!({
            "id":"run","workflow_id":"definition","revision":1,"definition":definition,
            "status":"waiting","paused":false,"inputs":{},
            "nodes":[
                {"id":"A","status":"succeeded","visit":1,"output":{"prepared":true},"attempt_id":"attempt-A"},
                {"id":"B","status":"succeeded","visit":1,"output":{"checked":true},"attempt_id":"attempt-B"},
                {"id":"C","status":"waiting","visit":1,"output":null,"attempt_id":"attempt-C"},
                {"id":"D","status":"pending","visit":1,"output":null,"attempt_id":null}
            ],
            "attempts":[],"events":[],"loop_iterations":{},"error":null
        })) });
        state.node_id = Some("C".into());
        state
    }

    fn render(state: &mut State, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut connections = super::super::connection::State::default();
        let pinned = state.presentation_connections();
        state.authored_edges = connections.world_edges(&pinned);
        terminal
            .draw(|frame| {
                let area = frame.area();
                let graph = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(8));
                let detail = Rect::new(area.x, graph.bottom(), area.width, 8);
                state.draw_board(frame, graph, detail, state.dag, false, 0);
                connections.draw_arrows(frame.buffer_mut(), &state.routing, state.dag, &pinned, 0);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn node_rect(state: &State, id: &str) -> Rect {
        state
            .hits
            .iter()
            .find_map(|(rect, hit)| matches!(hit, Hit::Node(node) if node == id).then_some(*rect))
            .expect("node card must be visible")
    }

    fn assert_connected(
        state: &State,
        buffer: &Buffer,
        source: &str,
        target: &str,
        arrow_color: Color,
    ) {
        let source = node_rect(state, source);
        let target = node_rect(state, target);
        let ends: HashSet<_> = (target.y..target.bottom())
            .map(|y| (target.x - 1, y))
            .filter(|&(x, y)| buffer[(x, y)].symbol() == "▶" && buffer[(x, y)].fg == arrow_color)
            .collect();
        assert!(
            !ends.is_empty(),
            "destination card must have a directional arrowhead immediately outside its rim"
        );
        assert!((target.y..target.bottom()).all(|y| {
            (target.x..target.right()).all(|x| !matches!(buffer[(x, y)].symbol(), "▶" | "◀"))
        }));
        let cards: Vec<Rect> = state
            .hits
            .iter()
            .filter_map(|(rect, hit)| matches!(hit, Hit::Node(_)).then_some(*rect))
            .collect();
        let mut pending = VecDeque::new();
        let mut seen = HashSet::new();
        for y in source.y..source.bottom() {
            pending.push_back((source.right(), y));
        }
        while let Some((x, y)) = pending.pop_front() {
            if !view::contains(state.graph_area, x, y) || !seen.insert((x, y)) {
                continue;
            }
            if ends.contains(&(x, y)) {
                return;
            }
            if cards.iter().any(|rect| view::contains(*rect, x, y)) {
                continue;
            }
            if !matches!(
                buffer[(x, y)].symbol(),
                "─" | "│" | "╭" | "╮" | "╯" | "╰" | "┼" | "┤" | "├" | "┬" | "┴" | "▶"
            ) {
                continue;
            }
            if x > 0 {
                pending.push_back((x - 1, y));
            }
            pending.push_back((x + 1, y));
            if y > 0 {
                pending.push_back((x, y - 1));
            }
            pending.push_back((x, y + 1));
        }
        panic!("persisted edge must connect source and target cards, not just appear in details");
    }

    fn assert_portals(state: &State, buffer: &Buffer, source: &str, target: &str, edge: &str) {
        let column = |id: &str| {
            let anchor = state
                .routing
                .anchors
                .iter()
                .find(|anchor| anchor.reference["node_id"] == id)
                .unwrap();
            state
                .routing
                .viewport
                .clipped_rect(state.routing.columns[anchor.column])
        };
        let source_column = column(source);
        let target_column = column(target);
        let target = node_rect(state, target);
        let color = super::super::connection::rainbow(edge);
        let has_rim = |column: Rect, x: u16| {
            (column.y..column.bottom())
                .any(|y| buffer[(x, y)].symbol() == "⬮" && buffer[(x, y)].fg == color)
        };
        assert!(
            has_rim(source_column, source_column.right() - 1),
            "source retains its own matched portal despite other routes"
        );
        assert!(
            has_rim(target_column, target_column.x),
            "destination retains its own matched portal despite other routes"
        );
        assert!((target.y..target.bottom()).any(|y| {
            buffer[(target.x - 1, y)].symbol() == "▶" && buffer[(target.x - 1, y)].fg == color
        }));
    }

    #[test]
    fn conditional_edges_connect_cards_in_both_workflow_views() {
        let mut state = reviewing();
        for dag in [false, true] {
            state.dag = dag;
            state.reveal = true;
            let buffer = render(&mut state, 160, 80);
            if dag {
                assert_connected(
                    &state,
                    &buffer,
                    "C",
                    "D",
                    super::super::connection::rainbow("CD"),
                );
                assert_connected(
                    &state,
                    &buffer,
                    "C",
                    "A",
                    super::super::connection::rainbow("CA"),
                );
            } else {
                assert_portals(&state, &buffer, "C", "D", "CD");
                assert_portals(&state, &buffer, "C", "A", "CA");
            }
        }
        let mut run = state.run().unwrap().clone();
        let edge = run["definition"]["edges"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|edge| edge["id"] == "CD")
            .unwrap();
        edge["sources"] = json!(["A", "C"]);
        state.receive(Response {
            purpose: Purpose::Runs,
            result: Ok(json!({"runs":[run]})),
        });
        for dag in [false, true] {
            state.dag = dag;
            state.reveal = true;
            let buffer = render(&mut state, 160, 80);
            if dag {
                assert_connected(
                    &state,
                    &buffer,
                    "A",
                    "D",
                    super::super::connection::rainbow("CD"),
                );
                assert_connected(
                    &state,
                    &buffer,
                    "C",
                    "D",
                    super::super::connection::rainbow("CD"),
                );
            } else {
                assert_portals(&state, &buffer, "A", "D", "CD");
                assert_portals(&state, &buffer, "C", "D", "CD");
            }
        }
    }

    #[test]
    fn same_revision_definition_updates_refresh_labels_gates_and_routes() {
        let mut definition = json!({
            "nodes":[
                {"id":"A","title":"Before","operation":{"type":"value"}},
                {"id":"B","title":"Becomes a gate","operation":{"type":"value"}},
                {"id":"C","title":"Destination","operation":{"type":"value"}}
            ],
            "edges":[{"id":"route","sources":["A"],"target":"B","join":"all"}]
        });
        let mut state = State::default();
        state.receive(Response {
            purpose: Purpose::Save,
            result: Ok(json!({"id":"definition","revision":1,"definition":definition})),
        });
        state.dag = true;
        render(&mut state, 160, 80);
        let former_node = node_rect(&state, "B");

        definition["nodes"][0]["title"] = json!("After");
        definition["nodes"][1]["metadata"] = json!({"connection_gate":true});
        definition["edges"][0]["sources"] = json!(["A", "B"]);
        definition["edges"][0]["target"] = json!("C");
        state.receive(Response {
            purpose: Purpose::Definition,
            result: Ok(json!({"id":"definition","revision":1,"definition":definition})),
        });
        let updated = render(&mut state, 160, 80);
        let mut fresh = State::default();
        fresh.receive(Response {
            purpose: Purpose::Save,
            result: Ok(json!({"id":"definition","revision":1,"definition":definition})),
        });
        fresh.dag = true;
        assert_eq!(updated, render(&mut fresh, 160, 80));
        assert_eq!(
            state.ref_at(former_node.x, former_node.y),
            Some(super::super::connection::node_ref("definition", "C"))
        );
        assert_connected(
            &state,
            &updated,
            "A",
            "C",
            super::super::connection::rainbow("route"),
        );
    }

    #[test]
    fn prepared_run_keeps_pinned_definition_until_run_content_changes() {
        let mut state = reviewing();
        state.dag = true;
        let pinned = render(&mut state, 160, 80);
        let mut latest = state.definition_record().unwrap().clone();
        latest["definition"]["nodes"][2]["title"] = json!("Unpinned title");
        latest["definition"]["nodes"][1]["metadata"] = json!({"connection_gate":true});
        latest["definition"]["edges"] = json!([]);
        state.receive(Response {
            purpose: Purpose::Definition,
            result: Ok(latest),
        });
        assert_eq!(pinned, render(&mut state, 160, 80));

        let mut run = state.run().unwrap().clone();
        run["definition"]["nodes"][2]["title"] = json!("Updated pinned title");
        run["definition"]["nodes"][1]["metadata"] = json!({"connection_gate":true});
        run["nodes"][2]["status"] = json!("succeeded");
        run["nodes"][2]["visit"] = json!(2);
        for edge in run["definition"]["edges"].as_array_mut().unwrap() {
            if edge["id"] == "CD" {
                edge["sources"] = json!(["A"]);
            }
        }
        state.receive(Response {
            purpose: Purpose::Runs,
            result: Ok(json!({"runs":[run]})),
        });
        let mut fresh = reviewing();
        fresh.receive(Response {
            purpose: Purpose::Runs,
            result: Ok(json!({"runs":[run]})),
        });
        for dag in [true, false] {
            state.dag = dag;
            fresh.dag = dag;
            assert_eq!(render(&mut state, 160, 80), render(&mut fresh, 160, 80));
        }
    }

    #[test]
    fn selection_camera_and_resize_never_dispatch_and_keep_node_identity() {
        let mut state = reviewing();
        let (work, requests) = std::sync::mpsc::channel();
        let mut clipboard = Clipboard::Memory(String::new());
        for key in [
            KeyCode::Char('v'),
            KeyCode::Char('+'),
            KeyCode::Right,
            KeyCode::Tab,
            KeyCode::BackTab,
        ] {
            state.key(
                KeyEvent::new(key, KeyModifiers::NONE),
                &work,
                &mut clipboard,
            );
        }
        assert_eq!(state.node_id.as_deref(), Some("C"));
        let mut run = state.run().unwrap().clone();
        run["nodes"][2]["status"] = json!("succeeded");
        run["nodes"][2]["visit"] = json!(2);
        state.receive(Response {
            purpose: Purpose::Runs,
            result: Ok(json!({"runs":[run]})),
        });
        render(&mut state, 50, 24);
        assert_eq!(state.node_id.as_deref(), Some("C"));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn uncertain_control_locks_writes_until_explicit_reconciliation() {
        let mut state = reviewing();
        let (work, requests) = std::sync::mpsc::channel();
        state.control(&work, "resume");
        assert!(matches!(requests.try_recv().unwrap(), Work::Workflow(_)));
        state.receive(Response {
            purpose: Purpose::Control,
            result: Err(WorkflowFailure {
                message: "Connection lost".into(),
                uncertain: true,
            }),
        });
        state.control(&work, "resume");
        state.control(&work, "step");
        assert!(requests.try_recv().is_err());
        state.action('!', &work);
        assert!(
            requests.try_recv().is_err(),
            "reconciliation acknowledgment must not retry"
        );
        state.control(&work, "pause");
        let Work::Workflow(request) = requests.try_recv().unwrap() else {
            panic!("workflow control expected");
        };
        assert_eq!(request.body.unwrap()["action"], "pause");
    }
}
