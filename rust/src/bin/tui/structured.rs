use super::{Clipboard, composer, form::NativePlan, input::Input, menu, view};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::types::{MAX_SUBAGENTS, MAX_TODO_ITEMS, MAX_TODO_PHASES, TaskConfig, TaskImage};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier},
    text::Line,
    widgets::{Paragraph, Wrap},
};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Structured tree form for definitions, input maps and exact manual receipts.
/// The serialized document remains the existing workflow contract; advanced JSON is optional.
pub struct Editor {
    value: Value,
    rows: Vec<String>,
    focus: usize,
    first: usize,
    input: Input,
    input_path: String,
    heights: HashMap<String, u16>,
    dirty: bool,
    area: Rect,
    hits: Vec<(Rect, usize)>,
    resize_hit: Rect,
    input_area: Rect,
    input_first: usize,
    pub error: String,
    rename: bool,
    models: Vec<super::models::Model>,
    hierarchy: herdr_trackr::types::HerdrHierarchy,
    task_drafts: HashMap<(String, String), Value>,
    operation_drafts: HashMap<(String, String), Value>,
    execution_drafts: HashMap<(String, String), Value>,
    images: Vec<TaskImage>,
    image_dimensions: Vec<Option<(u32, u32)>>,
    image_positions_notice: bool,
    image_error: Option<String>,
}
fn escape(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}
fn task_images_path(path: &str) -> bool {
    path.ends_with("/operation/task/images") && !dynamic(path)
}

fn task_description(path: &str) -> bool {
    path.ends_with("/operation/task/description") && !dynamic(path)
}

fn ensure_task_fields(value: &mut Value) {
    if let Some(nodes) = value.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            let Some(operation) = node.get_mut("operation") else {
                continue;
            };
            if operation["type"] == "task"
                && let Some(task) = operation.get_mut("task").and_then(Value::as_object_mut)
            {
                task.entry("images").or_insert_with(|| json!([]));
                task.entry("description").or_insert(Value::Null);
            }
        }
    }
}
fn collect(value: &Value, path: String, rows: &mut Vec<String>) {
    if task_images_path(&path) {
        return;
    }
    if !path.is_empty() {
        rows.push(path.clone());
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                collect(v, format!("{path}/{}", escape(k)), rows)
            }
            // Present an omitted Standard plan as a selector, without changing
            // the definition of this or any sibling node until it is edited.
            if path.ends_with("/operation/task") && !dynamic(&path)
                && !map.contains_key("task_config")
                && map.get("task_kind").is_none_or(|kind| kind == "standard")
            {
                rows.push(format!("{path}/task_config"));
            }
        }
        Value::Array(values) => {
            for (i, v) in values.iter().enumerate() {
                collect(v, format!("{path}/{i}"), rows)
            }
        }
        _ => {}
    }
}

fn todo_phases_path(path: &str) -> Option<&str> {
    if dynamic(path) {
        return None;
    }
    let (prefix, rest) = path.split_once("/task_config/phases")?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    Some(&path[..prefix.len() + "/task_config/phases".len()])
}

fn subagent_list(path: &str) -> bool {
    path.ends_with("/operation/task/task_config/agents") && !dynamic(path)
}

fn subagent_field(path: &str) -> bool {
    path.contains("/operation/task/task_config/agents/") && !dynamic(path)
}

fn todo_identity(path: &str) -> bool {
    todo_phases_path(path).is_some() && path.ends_with("/id")
}

fn todo_execution(path: &str) -> bool {
    todo_phases_path(path).is_some() && path.ends_with("/execution")
}

fn new_todo_item() -> Value {
    json!({"id":uuid::Uuid::new_v4(),"content":"","execution":null})
}
impl Editor {
    pub fn new(value: Value) -> Self {
        let mut editor = Self {
            value,
            rows: vec![],
            focus: 0,
            first: 0,
            input: Input::default(),
            input_path: String::new(),
            heights: HashMap::new(),
            dirty: false,
            area: Rect::default(),
            hits: vec![],
            resize_hit: Rect::default(),
            input_area: Rect::default(),
            input_first: 0,
            error: String::new(),
            rename: false,
            models: vec![],
            hierarchy: Default::default(),
            task_drafts: HashMap::new(),
            operation_drafts: HashMap::new(),
            execution_drafts: HashMap::new(),
            images: Vec::new(),
            image_dimensions: Vec::new(),
            image_positions_notice: false,
            image_error: None,
        };
        editor.rebuild();
        editor
    }
    pub fn catalog(
        &mut self,
        models: &[super::models::Model],
        hierarchy: &herdr_trackr::types::HerdrHierarchy,
    ) {
        self.models = models.to_vec();
        self.hierarchy = hierarchy.clone();
    }
    fn rebuild(&mut self) {
        ensure_task_fields(&mut self.value);
        self.rows.clear();
        collect(&self.value, String::new(), &mut self.rows);
        self.focus = self.focus.min(self.rows.len().saturating_sub(1));
        self.load();
    }
    fn focus_path(&mut self, path: &str) {
        if let Some(index) = self.rows.iter().position(|row| row == path) {
            self.focus = index;
            self.load();
        }
    }
    fn path(&self) -> &str {
        self.rows.get(self.focus).map(String::as_str).unwrap_or("")
    }
    fn remember_height(&mut self) {
        if let Some(height) = self.input.preferred_height() {
            self.heights.insert(self.input_path.clone(), height);
        }
    }

    fn load(&mut self) {
        self.remember_height();
        self.input_path = self.path().to_owned();
        let v = self.value.pointer(self.path()).unwrap_or(&Value::Null);
        self.input = Input::new(match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            Value::Object(_) | Value::Array(_) => String::new(),
            _ => v.to_string(),
        });
        self.images.clear();
        self.image_dimensions.clear();
        self.image_positions_notice = false;
        self.image_error = None;
        self.dirty = false;
        if task_description(self.path()) {
            if self
                .value
                .pointer(&self.input_path)
                .is_some_and(|value| !value.is_string() && !value.is_null())
            {
                let error =
                    "Task Description must be text or null; repair it in Advanced JSON.".to_owned();
                self.error = error.clone();
                self.image_error = Some(error);
                return;
            }
            let parent = self.input_path.trim_end_matches("/description");
            let images_path = format!("{parent}/images");
            let loaded = self
                .value
                .pointer(&images_path)
                .ok_or_else(|| "Task images are missing; repair them in Advanced JSON.".to_owned())
                .and_then(|value| {
                    serde_json::from_value::<Vec<TaskImage>>(value.clone())
                        .map_err(|error| error.to_string())
                })
                .and_then(|images| {
                    herdr_trackr::types::validate_task_images(&images)
                        .map_err(|error| error.to_string())?;
                    Ok(images)
                });
            match loaded {
                Ok(images) => {
                    self.images = images;
                    (self.image_dimensions, self.image_positions_notice) =
                        composer::reopen(&mut self.input, &self.images);
                    self.dirty = self.image_positions_notice;
                }
                Err(error) => {
                    self.error = error.clone();
                    self.image_error = Some(error);
                }
            }
        }
        if let Some(&height) = self.heights.get(&self.input_path) {
            self.input.restore_height(height);
        }
        self.input_first = 0;
    }
    fn commit(&mut self) -> Result<(), String> {
        if todo_identity(self.path()) || self.native_plan_type(self.path()) {
            self.dirty = false;
            return Ok(());
        }
        if task_description(self.path())
            && let Some(error) = &self.image_error
        {
            return Err(error.clone());
        }
        if !self.dirty {
            return Ok(());
        }
        if self.rename {
            let path = self.path().to_owned();
            let (parent, key) = path
                .rsplit_once('/')
                .ok_or("Select a map field to rename")?;
            let new = self.input.text.trim().to_owned();
            if new.is_empty() {
                return Err("Map field name cannot be empty.".into());
            }
            let map = self
                .value
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .ok_or("Select a map field to rename")?;
            let old = key.replace("~1", "/").replace("~0", "~");
            if new != old && map.contains_key(&new) {
                return Err("That field already exists.".into());
            }
            let next_path = format!("{parent}/{}", escape(&new));
            if let Some(value) = map.remove(&old) {
                map.insert(new, value);
            }
            self.rename = false;
            self.dirty = false;
            self.rebuild();
            self.focus = self
                .rows
                .iter()
                .position(|row| row == &next_path)
                .unwrap_or(self.focus);
            self.load();
            return Ok(());
        }
        let path = self.path().to_owned();
        if task_description(&path) {
            composer::sync(
                &mut self.input,
                &mut self.images,
                &mut self.image_dimensions,
            );
            if self.input.expanded_len() > 5_000 {
                return Err("Description exceeds 5000 characters, including image markers.".into());
            }
            herdr_trackr::types::validate_task_images(&self.images)
                .map_err(|error| error.to_string())?;
            let images = serde_json::to_value(&self.images).map_err(|error| error.to_string())?;
            let parent = path.trim_end_matches("/description");
            let task = self
                .value
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .ok_or("Task must be an object.")?;
            task.insert(
                "description".into(),
                Value::String(self.input.expanded_text()),
            );
            task.insert("images".into(), images);
            self.dirty = false;
            return Ok(());
        }
        let old = self.value.pointer(&path).cloned().unwrap_or(Value::Null);
        let new = match old {
            Value::Number(_) => serde_json::from_str::<Value>(&self.input.text)
                .ok()
                .filter(Value::is_number)
                .ok_or_else(|| format!("{path}: enter a JSON number"))?,
            Value::Bool(_) => match self.input.text.as_str() {
                "true" => json!(true),
                "false" => json!(false),
                _ => return Err(format!("{path}: choose true or false")),
            },
            Value::Null if self.input.text.is_empty() => Value::Null,
            Value::Object(_) | Value::Array(_) => return Ok(()),
            _ => Value::String(self.input.text.clone()),
        };
        if let Some(v) = self.value.pointer_mut(&path) {
            *v = new;
        }
        self.dirty = false;
        Ok(())
    }
    pub fn value(&mut self) -> Result<Value, String> {
        self.commit()?;
        let mut output = self.value.clone();
        for path in self
            .rows
            .iter()
            .filter(|path| path.ends_with("/task_config") && !dynamic(path))
        {
            let Some(config) = output.pointer_mut(path) else { continue; };
            let subagents = config["type"] == "subagents";
            if subagents || config["type"] == "todo_list" {
                let draft = if subagents { config.take() } else { config.clone() };
                let normalized = serde_json::from_value::<TaskConfig>(draft)
                    .map_err(|error| format!("{path}: {error}"))?
                    .normalize()
                    .map_err(|error| format!("{path}: {error}"))?;
                if subagents {
                    *config = serde_json::to_value(normalized).map_err(|error| format!("{path}: {error}"))?;
                }
            }
        }
        Ok(output)
    }
    pub fn paste(&mut self, s: &str) {
        let child = subagent_field(self.path());
        let image_paths = if child {
            Ok(None)
        } else {
            herdr_trackr::task_images::parse_image_paths(s)
        };
        match image_paths {
            Err(error) => {
                self.error = error.to_string();
                return;
            }
            Ok(Some(paths)) => {
                if !task_description(self.path()) || self.rename {
                    self.error =
                        "Paste or drop images into a task Description at the desired position."
                            .into();
                    return;
                }
                if let Some(error) = &self.image_error {
                    self.error = error.clone();
                    return;
                }
                match composer::import_paths(
                    &mut self.input,
                    &mut self.images,
                    &mut self.image_dimensions,
                    &paths,
                    5_000,
                ) {
                    Ok(()) => {
                        self.error.clear();
                        self.dirty = true;
                    }
                    Err(error) => self.error = error,
                }
                return;
            }
            Ok(None) => {}
        }
        if todo_identity(self.path())
            || todo_execution(self.path())
            || self.native_plan_type(self.path())
            || self.native_plan(self.path()).is_some()
        {
            return;
        }
        if self.rename
            || self
                .value
                .pointer(self.path())
                .is_some_and(|v| !v.is_object() && !v.is_array())
        {
            self.input.insert(
                s,
                if task_description(self.path()) {
                    5_000
                } else if child || todo_phases_path(self.path()).is_some() {
                    usize::MAX
                } else {
                    262_144
                },
                !child || self.path().ends_with("/task"),
            );
            if task_description(self.path()) {
                composer::sync(
                    &mut self.input,
                    &mut self.images,
                    &mut self.image_dimensions,
                );
            }
            self.dirty = true;
        }
    }
    fn navigate(&mut self, next: bool) {
        if let Err(e) = self.commit() {
            self.error = e;
            return;
        }
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        self.focus = if next {
            (self.focus + 1) % len
        } else {
            (self.focus + len - 1) % len
        };
        self.load();
    }
    fn scope(&self, path: &str) -> String {
        if let Some(rest) = path.strip_prefix("/nodes/") {
            if let Some((index, suffix)) = rest.split_once('/') {
                if let Some(id) = self
                    .value
                    .pointer(&format!("/nodes/{index}/id"))
                    .and_then(Value::as_str)
                {
                    return format!("node:{id}/{suffix}");
                }
            }
        }
        path.to_owned()
    }

    fn assign(&mut self, path: &str, assigned: bool) {
        let Some((parent, _)) = path.rsplit_once('/') else {
            return;
        };
        let id = self
            .value
            .pointer(&format!("{parent}/id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(config) = todo_phases_path(path).and_then(|path| path.strip_suffix("/phases"))
        else {
            return;
        };
        let key = (self.scope(config), id);
        let Some(value) = self.value.pointer_mut(path) else {
            return;
        };
        if assigned && value.is_null() {
            *value = self.execution_drafts.remove(&key).unwrap_or_else(|| {
                json!({
                    "instructions":"","agent":"task",
                    "model":self.models.first().map(|m| m.selector.as_str()).unwrap_or("")
                })
            });
        } else if !assigned && value.is_object() {
            self.execution_drafts
                .insert(key, std::mem::replace(value, Value::Null));
        }
        self.rebuild();
        self.focus_path(path);
    }
    fn native_plan(&self, path: &str) -> Option<NativePlan> {
        let parent = path.strip_suffix("/operation/task/task_config")?;
        if dynamic(path) { return None; }
        let task = self.value.pointer(parent)?.get("operation")?.get("task")?;
        if task.get("task_kind").is_some_and(|kind| kind != "standard") { return None; }
        match task["task_config"].get("type").and_then(Value::as_str) {
            Some("todo_list") => Some(NativePlan::Checklist),
            Some("subagents") => Some(NativePlan::Subagents),
            None if task["task_config"].is_null() => Some(NativePlan::None),
            _ => None,
        }
    }

    fn native_plan_type(&self, path: &str) -> bool {
        path.strip_suffix("/type").is_some_and(|parent| self.native_plan(parent).is_some())
    }

    fn set_native_plan(&mut self, path: &str, plan: NativePlan) {
        if self.native_plan(path) == Some(plan) { return; }
        let scope = self.scope(path);
        let Some(task) = path.strip_suffix("/task_config")
            .and_then(|parent| self.value.pointer_mut(parent))
            .and_then(Value::as_object_mut)
        else { return; };
        let value = task.entry("task_config").or_insert(Value::Null);
        if let Some(key) = value["type"].as_str().map(str::to_owned) {
            self.task_drafts.insert((scope.clone(), key), value.take());
        }
        let key = match plan {
            NativePlan::None => None,
            NativePlan::Checklist => Some("todo_list"),
            NativePlan::Subagents => Some("subagents"),
        };
        if let Some(key) = key {
            *value = self.task_drafts.remove(&(scope, key.to_owned())).unwrap_or_else(|| {
                if plan == NativePlan::Checklist { json!({"type":"todo_list","phases":[]}) }
                else { json!({"type":"subagents","agents":[]}) }
            });
        }
        self.rebuild();
        self.focus_path(path);
    }
    fn add(&mut self) {
        if let Err(e) = self.commit() {
            self.error = e;
            return;
        }
        let path = self.path().to_owned();
        if let Some(plan) = self.native_plan(&path) {
            if plan == NativePlan::None { self.set_native_plan(&path, NativePlan::Checklist); }
            return;
        }
        if todo_execution(&path) {
            self.assign(&path, true);
            return;
        }
        if let Some(phases_path) = todo_phases_path(&path) {
            let phases = self.value.pointer(phases_path).and_then(Value::as_array);
            let total = phases
                .into_iter()
                .flatten()
                .map(|phase| phase["items"].as_array().map_or(0, Vec::len))
                .sum::<usize>();
            if (path == phases_path && phases.is_some_and(|phases| phases.len() >= MAX_TODO_PHASES))
                || ((path == phases_path || path.ends_with("/items")) && total >= MAX_TODO_ITEMS)
            {
                self.error = format!(
                    "At most {MAX_TODO_PHASES} phases and {MAX_TODO_ITEMS} items are allowed."
                );
                return;
            }
        }
        let value = self.value.pointer_mut(&path);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let id = &id[..8];
        let mut added_plan_row = None;
        match value {
            Some(Value::Array(values)) => {
                let item = if path == "/nodes" {
                    json!({"id":format!("node_{id}"),"title":"New node","operation":{"type":"manual","prompt":"Enter instructions"},"metadata":{}})
                } else if path == "/edges" {
                    json!({"id":format!("edge_{id}"),"sources":[""],"target":"","join":"all","condition":null,"loop_back":false})
                } else if path == "/loops" {
                    json!({"id":format!("loop_{id}"),"edge_id":"","nodes":[""],"max_iterations":3})
                } else if subagent_list(&path) {
                    if values.len() >= MAX_SUBAGENTS {
                        self.error = format!("At most {MAX_SUBAGENTS} children may be requested.");
                        return;
                    }
                    json!({"name":"","agent":"","task":""})
                } else if todo_phases_path(&path) == Some(path.as_str()) {
                    json!({"id":uuid::Uuid::new_v4(),"title":"","items":[new_todo_item()]})
                } else if todo_phases_path(&path).is_some() && path.ends_with("/items") {
                    new_todo_item()
                } else {
                    Value::String(String::new())
                };
                values.push(item);
                if todo_phases_path(&path).is_some() || subagent_list(&path) {
                    added_plan_row = Some(format!("{path}/{}", values.len() - 1));
                }
            }
            Some(Value::Object(map)) if dynamic(&path) => {
                let mut i = 1;
                while map.contains_key(&format!("field_{i}")) {
                    i += 1;
                }
                map.insert(format!("field_{i}"), Value::String(String::new()));
            }
            Some(v) if path.ends_with("/condition") => {
                *v = json!({"node":"","pointer":"/approved","equals":true})
            }
            _ => {
                self.error =
                    "Select a list/map to add an item, or a condition to add a guard.".into();
                return;
            }
        }
        self.rebuild();
        if let Some(path) = added_plan_row {
            self.focus_path(&path);
        } else {
            self.navigate(true);
        }
    }
    fn remove(&mut self) {
        if let Err(e) = self.commit() {
            self.error = e;
            return;
        }
        let path = self.path().to_owned();
        if self.native_plan(&path).is_some() {
            self.set_native_plan(&path, NativePlan::None);
            return;
        }
        if todo_execution(&path) {
            self.assign(&path, false);
            return;
        }
        let Some((parent, key)) = path.rsplit_once('/') else {
            return;
        };
        // Removing typed structural fields would corrupt the form; array items and dynamic maps are editable.
        if let Some(Value::Array(values)) = self.value.pointer_mut(parent) {
            if todo_phases_path(parent).is_some() && parent.ends_with("/items") && values.len() <= 1
            {
                self.error =
                    "A phase needs at least one item. Remove the phase to remove its last item."
                        .into();
                return;
            }
            if let Ok(index) = key.parse::<usize>() {
                if index < values.len() {
                    values.remove(index);
                }
            }
        } else if dynamic(parent) {
            if let Some(Value::Object(map)) = self.value.pointer_mut(parent) {
                map.remove(&key.replace("~1", "/").replace("~0", "~"));
            }
        } else if path.ends_with("/condition") {
            if let Some(v) = self.value.pointer_mut(&path) {
                *v = Value::Null;
            }
        } else {
            self.error="Delete removes a selected array item, map field or optional guard, not required fields.".into();
            return;
        }
        self.rebuild();
    }
    fn change(&mut self, forward: bool) {
        if let Err(error) = self.commit() {
            self.error = error;
            return;
        }
        let path = self.path().to_owned();
        if let Some(plan) = self.native_plan(&path) {
            let next = if forward && plan == NativePlan::Subagents { NativePlan::None } else { plan.step(forward) };
            self.set_native_plan(&path, next);
            return;
        }
        if todo_execution(&path) {
            self.assign(&path, forward);
            return;
        }
        let Some(value) = self.value.pointer(&path).cloned() else {
            return;
        };
        let choices: Vec<String> = if path.ends_with("/model") || path.ends_with("/fallback_model")
        {
            self.models.iter().map(|m| m.selector.clone()).collect()
        } else if path.ends_with("/tab_id") {
            self.hierarchy.tabs.iter().map(|t| t.id.clone()).collect()
        } else if path.ends_with("/agent_id") {
            self.hierarchy.agents.iter().map(|a| a.id.clone()).collect()
        } else {
            vec![]
        };
        if !choices.is_empty() {
            let index = choices
                .iter()
                .position(|s| value.as_str() == Some(s.as_str()))
                .unwrap_or(choices.len() - 1);
            let next = choices[if forward {
                (index + 1) % choices.len()
            } else {
                (index + choices.len() - 1) % choices.len()
            }]
            .clone();
            *self.value.pointer_mut(&path).unwrap() = json!(next);
            if path.ends_with("/agent_id") {
                if let Some(agent) = self.hierarchy.agents.iter().find(|a| a.id == next) {
                    let parent = path.trim_end_matches("/agent_id");
                    if let Some(config) = self
                        .value
                        .pointer_mut(parent)
                        .and_then(Value::as_object_mut)
                    {
                        config.insert("agent_name".into(), json!(agent.name));
                        config.insert("tab_id".into(), json!(agent.tab_id));
                    }
                }
            }
            self.load();
            return;
        }
        let choices: &[&str] = if path.ends_with("/operation/type") {
            &["value", "manual", "command", "task"]
        } else if path.ends_with("/join") {
            &["all", "any"]
        } else if path.ends_with("/task_kind") {
            &[
                "standard",
                "agentic_loop",
                "prompt_user_to_complete_task",
                "ask_user",
            ]
        } else if path.ends_with("/loop_pattern") {
            &[
                "autonomous",
                "evaluator_optimizer",
                "retry_recovery",
                "monitor",
                "plan_execute_replan",
                "verify_repair",
                "human_checkpoint",
                "escalation_fallback",
            ]
        } else if !subagent_field(&path) && (path.ends_with("/agent") || path.ends_with("/fallback_agent")) {
            &["scout", "sonic", "task", "reviewer", "security_reviewer"]
        } else {
            &[]
        };
        if !choices.is_empty() {
            let i = choices
                .iter()
                .position(|s| value.as_str() == Some(*s))
                .unwrap_or(0);
            let next = choices[if forward {
                (i + 1) % choices.len()
            } else {
                (i + choices.len() - 1) % choices.len()
            }];
            if path.ends_with("/operation/type") {
                let parent = path.trim_end_matches("/type");
                let scope = self.scope(parent);
                let current = self.value.pointer(parent).cloned().unwrap_or(Value::Null);
                let old_kind = current["type"].as_str().unwrap_or("").to_owned();
                self.operation_drafts
                    .insert((scope.clone(), old_kind), current);
                let operation = match next {
                    "value" => json!({"type":"value","value":{}}),
                    "manual" => json!({"type":"manual","prompt":""}),
                    "command" => {
                        json!({"type":"command","program":"","args":[],"timeout_seconds":60})
                    }
                    _ => {
                        json!({"type":"task","task":{"title":"","description":"","images":[],"model":null,"task_kind":"standard","task_config":null}})
                    }
                };
                let operation = self
                    .operation_drafts
                    .remove(&(scope, next.to_owned()))
                    .unwrap_or(operation);
                *self.value.pointer_mut(parent).unwrap() = operation;
            } else if path.ends_with("/task_kind") {
                let parent = path.trim_end_matches("/task_kind");
                let scope = self.scope(parent);
                let task = self.value.pointer(parent).unwrap();
                let old_kind = task["task_kind"].as_str().unwrap_or("").to_owned();
                self.task_drafts
                    .insert((scope.clone(), old_kind), task["task_config"].clone());
                let config = match next {
                    "agentic_loop" => {
                        json!({"type":"agentic_loop","loop_pattern":"autonomous","end_condition":"","time_limit_minutes":60,"max_iterations":10,"poll_interval_seconds":null,"verification_command":null,"verification_timeout_seconds":null,"fallback_agent":null,"fallback_model":null,"escalate_after_iterations":null})
                    }
                    "ask_user" => {
                        json!({"type":"ask_user","tab_id":"","agent_id":"","agent_name":""})
                    }
                    _ => Value::Null,
                };
                let config = self
                    .task_drafts
                    .remove(&(scope, next.to_owned()))
                    .unwrap_or(config);
                let task = self.value.pointer_mut(parent).unwrap();
                task["task_kind"] = json!(next);
                task["task_config"] = config;
            } else if path.ends_with("/loop_pattern") {
                let parent = path.trim_end_matches("/loop_pattern");
                let scope = self.scope(parent);
                let old_config = self.value.pointer(parent).unwrap();
                let old_pattern = old_config["loop_pattern"].as_str().unwrap_or("").to_owned();
                self.task_drafts.insert(
                    (scope.clone(), format!("loop:{old_pattern}")),
                    old_config.clone(),
                );
                let restored = self.task_drafts.remove(&(scope, format!("loop:{next}")));
                let config = self.value.pointer_mut(parent).unwrap();
                config["loop_pattern"] = json!(next);
                config["poll_interval_seconds"] = if next == "monitor" {
                    json!(30)
                } else {
                    Value::Null
                };
                config["verification_command"] = if next == "verify_repair" {
                    json!("")
                } else {
                    Value::Null
                };
                config["verification_timeout_seconds"] = if next == "verify_repair" {
                    json!(60)
                } else {
                    Value::Null
                };
                config["fallback_agent"] = if next == "escalation_fallback" {
                    json!("task")
                } else {
                    Value::Null
                };
                config["fallback_model"] = if next == "escalation_fallback" {
                    json!(
                        self.models
                            .first()
                            .map(|m| m.selector.as_str())
                            .unwrap_or("")
                    )
                } else {
                    Value::Null
                };
                config["escalate_after_iterations"] = if next == "escalation_fallback" {
                    json!(3)
                } else {
                    Value::Null
                };
                if let Some(restored) = restored {
                    for field in [
                        "poll_interval_seconds",
                        "verification_command",
                        "verification_timeout_seconds",
                        "fallback_agent",
                        "fallback_model",
                        "escalate_after_iterations",
                    ] {
                        config[field] = restored[field].clone();
                    }
                }
            } else {
                *self.value.pointer_mut(&path).unwrap() = json!(next);
            }
            self.rebuild();
            self.focus_path(&path);
        } else if let Value::Bool(b) = value {
            *self.value.pointer_mut(&path).unwrap() = json!(!b);
            self.load();
        }
    }
    fn type_value(&mut self) {
        if let Err(e) = self.commit() {
            self.error = e;
            return;
        }
        let path = self.path().to_owned();
        if !dynamic(&path) && !path.ends_with("/equals") {
            self.error =
                "F4 changes the JSON type of dynamic values / condition equality only.".into();
            return;
        }
        if let Some(value) = self.value.pointer_mut(&path) {
            *value = match value {
                Value::String(_) => json!(0),
                Value::Number(_) => json!(false),
                Value::Bool(_) => json!({}),
                Value::Object(_) => json!([]),
                Value::Array(_) => Value::Null,
                Value::Null => json!(""),
            };
        }
        self.rebuild();
    }
    fn choice(&self, path: &str) -> bool {
        if subagent_field(path) { return false; }
        self.value.pointer(path).is_some_and(Value::is_boolean)
            || [
                "type",
                "join",
                "task_kind",
                "model",
                "fallback_model",
                "tab_id",
                "agent_id",
                "agent",
                "fallback_agent",
                "loop_pattern",
                "execution",
                "task_config",
            ]
            .iter()
            .any(|name| path.rsplit('/').next() == Some(*name))
    }

    fn multiline(&self, path: &str) -> bool {
        !self.rename
            && !self.choice(path)
            && !todo_identity(path)
            && !matches!(path.rsplit('/').next(), Some("title" | "name" | "id"))
            && !(subagent_field(path) && path.ends_with("/agent"))
            && !path.rsplit('/').next().is_some_and(|name| {
                matches!(name, "path" | "cwd" | "directory" | "file") || name.ends_with("_path")
            })
            && !path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.ends_with("_id"))
            && self.value.pointer(path).is_some_and(|value| {
                value.is_string()
                    || value.is_null()
                        && matches!(
                            path.rsplit('/').next(),
                            Some(
                                "description"
                                    | "instructions"
                                    | "content"
                                    | "end_condition"
                                    | "verification_command"
                                    | "prompt"
                                    | "command"
                                    | "reason"
                                    | "error"
                                    | "message"
                            )
                        )
            })
    }

    pub fn at_last_field(&self) -> bool {
        self.focus + 1 >= self.rows.len()
            && (self.choice(self.path())
                || !self.input.keeps_arrow(
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    usize::from(self.input_area.width.max(1)),
                    true,
                ))
    }

    pub fn cancel_input_resize(&mut self) {
        self.input.cancel_resize();
    }

    pub fn resize_key(&mut self, key: KeyEvent) -> bool {
        self.multiline(self.path()) && self.input.resize_key(key)
    }

    pub fn resize_mouse(&mut self, mouse: MouseEvent) -> bool {
        self.input.resize_mouse(mouse)
    }

    pub fn key(&mut self, key: KeyEvent, clipboard: &mut Clipboard) {
        if self.resize_key(key) {
            return;
        }
        if Input::expansion_key(key) {
            if self.multiline(self.path()) {
                self.input.toggle_expanded();
            }
            return;
        }
        if key.code == KeyCode::F(3) {
            let path = self.path().to_owned();
            let Some((parent, key)) = path.rsplit_once('/') else {
                return;
            };
            if dynamic(parent) && self.value.pointer(parent).is_some_and(Value::is_object) {
                self.rename = true;
                self.remember_height();
                self.input = Input::new(key.replace("~1", "/").replace("~0", "~"));
                self.dirty = true;
            } else {
                self.error = "F3 renames an input, output, metadata or value map field.".into();
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('v' | 'V') => {
                    match clipboard.paste() {
                        Ok(s) => self.paste(&s),
                        Err(e) => self.error = e,
                    }
                    return;
                }
                KeyCode::Char('c' | 'C' | 'x' | 'X') => {
                    if let Some(s) = self.input.selected_text() {
                        match clipboard.copy(&s) {
                            Ok(()) => {
                                if matches!(key.code, KeyCode::Char('x' | 'X')) {
                                    self.input.delete_selection();
                                    if task_description(self.path()) {
                                        composer::sync(
                                            &mut self.input,
                                            &mut self.images,
                                            &mut self.image_dimensions,
                                        );
                                    }
                                    self.dirty = true;
                                }
                            }
                            Err(e) => self.error = e,
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        let choice = self.choice(self.path());
        if let Some(forward) = view::selector_adjustment(key)
            && self.native_plan(self.path()).is_some()
        {
            self.change(forward);
            return;
        }
        if key.modifiers.is_empty()
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
            )
            && (choice
                || !self
                    .input
                    .keeps_arrow(key, usize::from(self.input_area.width.max(1)), true))
        {
            self.navigate(matches!(key.code, KeyCode::Down | KeyCode::Right));
            return;
        }
        match key.code {
            KeyCode::Tab => self.navigate(true),
            KeyCode::BackTab => self.navigate(false),
            KeyCode::Insert => self.add(),
            KeyCode::Delete if key.modifiers.contains(KeyModifiers::CONTROL) => self.remove(),
            KeyCode::F(4) => self.type_value(),
            KeyCode::Enter if choice && !self.rename => self.change(true),
            KeyCode::PageDown => {
                for _ in 0..3 {
                    self.navigate(true);
                }
            }
            KeyCode::PageUp => {
                for _ in 0..3 {
                    self.navigate(false);
                }
            }
            _ => {
                if todo_identity(self.path())
                    || todo_execution(self.path())
                    || self.native_plan_type(self.path())
                    || self.native_plan(self.path()).is_some()
                {
                    return;
                }
                if self.rename
                    || self
                        .value
                        .pointer(self.path())
                        .is_some_and(|v| !v.is_object() && !v.is_array())
                {
                    if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                        self.input.move_vertical_selecting(
                            key.code == KeyCode::Down,
                            self.input_area.width.max(1) as usize,
                            key.modifiers.contains(KeyModifiers::SHIFT),
                        );
                    } else if self.input.key(
                        key,
                        if task_description(self.path()) {
                            5_000
                        } else if subagent_field(self.path()) || todo_phases_path(self.path()).is_some() {
                            usize::MAX
                        } else {
                            262_144
                        },
                        !subagent_field(self.path()) || self.path().ends_with("/task"),
                    ) {
                        self.dirty = true;
                        if task_description(self.path()) {
                            composer::sync(
                                &mut self.input,
                                &mut self.images,
                                &mut self.image_dimensions,
                            );
                        }
                    }
                }
            }
        }
    }
    pub fn hit_at(&self, column: u16, row: u16) -> bool {
        self.hits.iter().any(|(rect, _)| view::contains(*rect, column, row))
            || view::contains(self.resize_hit, column, row)
    }

    pub fn mouse(&mut self, event: MouseEvent) {
        if self.resize_mouse(event) {
            return;
        }
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            self.input.cancel_resize();
        }
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && event.modifiers.is_empty()
            && view::contains(self.resize_hit, event.column, event.row)
            && self.multiline(self.path())
        {
            self.input.begin_resize(event.row);
            return;
        }
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some((rect, index)) = self
                .hits
                .iter()
                .find(|(r, _)| view::contains(*r, event.column, event.row))
                .copied()
            {
                let same = self.focus == index;
                if !same {
                    if let Err(e) = self.commit() {
                        self.error = e;
                        return;
                    }
                    self.focus = index;
                    self.load();
                } else if self.choice(self.path()) {
                    self.change(true);
                    self.load();
                }
                let area = if same {
                    self.input_area
                } else {
                    view::rounded().inner(rect)
                };
                let lines = self.input.lines(area.width.max(1) as usize);
                self.input.place_cursor_selecting(
                    &lines,
                    self.input_first + usize::from(event.row.saturating_sub(area.y)),
                    usize::from(event.column.saturating_sub(area.x)),
                    event.modifiers.contains(KeyModifiers::SHIFT),
                );
            }
        } else if event.kind == MouseEventKind::ScrollDown {
            self.navigate(true);
        } else if event.kind == MouseEventKind::ScrollUp {
            self.navigate(false);
        }
    }
    pub fn draw(&mut self, frame: &mut Frame, area: Rect, has_focus: bool) {
        self.hits.clear();
        self.resize_hit = Rect::default();
        self.input_area = Rect::default();
        self.area = area;
        if area.height == 0 {
            return;
        }
        if self.focus < self.first {
            self.first = self.focus;
        }
        let image_band = if task_description(self.path()) {
            composer::description_band_height(
                area.width,
                self.images.len(),
                self.image_positions_notice,
                true,
            )
        } else {
            0
        };
        let reserved_image_rows = image_band.min(area.height.saturating_sub(4));
        let active_rows = if self.multiline(self.path()) {
            self.input
                .presentation_height(5, area.height.saturating_sub(1 + reserved_image_rows))
                .saturating_add(1)
                .saturating_add(image_band)
        } else {
            4
        };
        let visible = (usize::from(area.height.saturating_sub(active_rows)) / 4 + 1).max(1);
        if self.focus >= self.first + visible {
            self.first = self.focus + 1 - visible;
        }
        let mut y = area.y;
        for (index, path) in self.rows.iter().enumerate().skip(self.first) {
            if area.bottom().saturating_sub(y) < 4 {
                break;
            }
            let v = self.value.pointer(path).unwrap_or(&Value::Null);
            let selected = index == self.focus;
            let editing = selected
                && (self.rename
                    || (!v.is_array()
                        && !v.is_object()
                        && !todo_identity(path)
                        && !todo_execution(path)
                        && !self.native_plan_type(path)
                        && self.native_plan(path).is_none()));
            let text = if editing {
                self.input.text.as_str()
            } else {
                v.as_str().unwrap_or("")
            };
            let title = if selected && self.rename {
                "Rename map field".into()
            } else if path.ends_with("/model") || path.ends_with("/fallback_model") {
                "Model Selection".into()
            } else {
                path.replace('/', " › ")
            };
            let node_field = path.rsplit_once('/').and_then(|(parent, field)| {
                parent.strip_prefix("/nodes/").and_then(|index| {
                    (!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
                        .then_some(field)
                })
            });
            let byte_limit = if selected && self.rename || dynamic(path) {
                None
            } else if todo_phases_path(path).is_some() && path.ends_with("/content") {
                Some(herdr_trackr::types::MAX_TODO_ITEM_BYTES)
            } else if todo_phases_path(path).is_some() && path.ends_with("/title") {
                Some(herdr_trackr::types::MAX_TODO_PHASE_BYTES)
            } else if path == "/name" || node_field == Some("title") {
                Some(200)
            } else if node_field == Some("id") {
                Some(128)
            } else if path.ends_with("/operation/prompt") {
                Some(5000)
            } else if path.ends_with("/operation/program") {
                Some(4096)
            } else {
                None
            };
            let requirement = if path.ends_with("/model") || path.ends_with("/fallback_model") {
                None
            } else if selected && self.rename
                || subagent_field(path) && v.is_string()
                || todo_phases_path(path).is_some()
                    && (path.ends_with("/content")
                        || path.ends_with("/title")
                        || path.ends_with("/instructions"))
                || path.ends_with("/operation/task/title")
                || byte_limit.is_some()
            {
                Some("Required")
            } else if self.native_plan(path).is_some()
                || todo_execution(path)
                || path.ends_with("/operation/task/description")
                || v.is_null()
            {
                Some("Optional")
            } else {
                None
            };
            let counter = byte_limit.map(|limit| (text.len(), limit)).or_else(|| {
                if todo_phases_path(path).is_some() && path.ends_with("/instructions")
                    || subagent_field(path) && path.ends_with("/task")
                    || path.ends_with("/operation/task/description")
                {
                    Some((
                        if editing {
                            self.input.expanded_len()
                        } else {
                            text.chars().count()
                        },
                        5000,
                    ))
                } else if subagent_field(path) && path.ends_with("/name") {
                    Some((text.chars().count(), 32))
                } else if subagent_field(path) && path.ends_with("/agent") {
                    Some((text.chars().count(), 64))
                } else if path.ends_with("/operation/task/title") {
                    Some((text.chars().count(), 200))
                } else {
                    None
                }
            });
            let label = view::menu_label(
                &title,
                requirement,
                counter.map(|(used, maximum)| {
                    (
                        used,
                        maximum,
                        if byte_limit.is_some() { "bytes" } else { "" },
                    )
                }),
                area.width,
            );
            let content = if todo_identity(path) {
                format!("{} · stable identity (read-only)", v.as_str().unwrap_or(""))
            } else if todo_execution(path) {
                if v.is_null() {
                    "Owning OMP · Enter selects a specialist".into()
                } else {
                    format!(
                        "{} · {} · Enter switches to owning OMP",
                        v["agent"].as_str().unwrap_or("specialist"),
                        v["model"].as_str().unwrap_or("")
                    )
                }
            } else if let Some(plan) = self.native_plan(path) {
                match plan {
                    NativePlan::None => "No native plan · Enter: Todo checklist",
                    NativePlan::Checklist => "Todo checklist · Enter: Subagents. Native init first; every item runs sequentially. execution:null uses the owning OMP. Insert on phases/items; max 256 phases / 4096 items / 1 MiB.",
                    NativePlan::Subagents => "Subagents · Insert on agents; set name, exact OMP role and task · Enter: None",
                }.into()
            } else if editing {
                self.input.text.clone()
            } else {
                match v {
                    Value::Object(_) if subagent_field(path) => "Requested child · edit name, exact role and assignment; Ctrl+Delete removes child.".into(),
                    Value::Array(a) => format!(
                        "{} items · Insert add · Ctrl+Delete remove selected item",
                        a.len()
                    ),
                    Value::Object(o) => format!(
                        "{} fields · Insert add · F3 rename · F4 value type",
                        o.len()
                    ),
                    Value::String(s) => s.clone(),
                    _ => v.to_string(),
                }
            };
            frame.render_widget(
                Paragraph::new(label).style(view::normal().fg(view::MUTED)),
                Rect::new(area.x, y, area.width, 1),
            );
            let control_height = if selected && self.multiline(path) {
                self.input.presentation_height(
                    5,
                    area.bottom()
                        .saturating_sub(y.saturating_add(1).saturating_add(reserved_image_rows)),
                )
            } else {
                3
            };
            let rect = Rect::new(area.x, y + 1, area.width, control_height);
            let focused = has_focus && selected;
            let background = menu::selection_style(focused, true)
                .bg
                .unwrap_or(Color::Reset);
            menu::buffer_button(
                frame.buffer_mut(),
                Line::default(),
                rect,
                menu::ButtonState::new(false, focused),
                true,
                false,
                view::normal().fg(view::MENU_BORDER),
            );
            let inner = view::rounded().inner(rect);
            if editing {
                self.input_area = inner;
                let lines = self.input.lines(inner.width.max(1) as usize);
                if let Some(cursor) = menu::input_lines(
                    frame.buffer_mut(),
                    &self.input,
                    &lines,
                    inner,
                    focused,
                    &mut self.input_first,
                    true,
                    0,
                    view::normal().bg(background),
                ) {
                    frame.set_cursor_position(cursor);
                }
                if self.multiline(path) {
                    self.resize_hit = menu::input_affordance(
                        frame.buffer_mut(),
                        &self.input,
                        rect,
                        true,
                        focused,
                    );
                }
            } else {
                frame.render_widget(
                    Paragraph::new(content).wrap(Wrap { trim: false }).style(
                        view::normal().bg(background).add_modifier(if selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                    ),
                    inner,
                );
            }
            self.hits.push((rect, index));
            let band = if selected && task_description(path) {
                let rows = area.bottom().saturating_sub(rect.bottom()).min(image_band);
                composer::draw_band(
                    frame.buffer_mut(),
                    Rect::new(area.x, rect.bottom(), area.width, rows),
                    &self.image_dimensions,
                    self.image_positions_notice,
                    true,
                );
                rows
            } else {
                0
            };
            y = y
                .saturating_add(control_height)
                .saturating_add(1)
                .saturating_add(band);
        }
    }
}

fn dynamic(path: &str) -> bool {
    path.split('/').any(|segment| {
        matches!(
            segment,
            "metadata" | "inputs" | "output" | "value" | "equals"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo_editor() -> Editor {
        Editor::new(json!({"nodes":[
            {"id":"before","operation":{"type":"value","value":{}}},
            {"id":"review","operation":{"type":"task","task":{
                "title":"Review","task_kind":"standard","task_config":{"type":"todo_list","phases":[{
                    "id":uuid::Uuid::new_v4(),"title":"Checks","items":[{
                        "id":uuid::Uuid::new_v4(),"content":"Verify the release","execution":{
                            "instructions":"  Inspect 🦀\nwithout losing whitespace  ","agent":"reviewer","model":"provider/unavailable"
                        }
                    }]
                }]}
            }}}
        ]}))
    }

    #[test]
    fn shift_up_selects_the_rendered_wrapped_line() {
        let mut editor = Editor::new(json!({"metadata":{"note":""}}));
        editor.focus_path("/metadata/note");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 16)).unwrap();
        terminal
            .draw(|frame| editor.draw(frame, frame.area(), true))
            .unwrap();
        editor.paste(&"a".repeat(usize::from(editor.input_area.width) + 1));
        terminal
            .draw(|frame| editor.draw(frame, frame.area(), true))
            .unwrap();
        let mut clipboard = Clipboard::Memory(String::new());
        editor.key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT),
            &mut clipboard,
        );
        editor.key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            &mut clipboard,
        );
        assert_eq!(editor.value().unwrap()["metadata"]["note"], "aX");
    }

    #[test]
    fn workflow_subagent_plan_keeps_exact_roles_and_independent_checklist_drafts() {
        let mut editor = todo_editor();
        let path = "/nodes/1/operation/task/task_config";
        let original = editor.value.pointer(path).unwrap().clone();
        editor.focus_path(path);
        editor.change(true);
        assert!(editor.value().is_err());
        let list = format!("{path}/agents");
        for (index, name) in ["ScoutA", "ScoutB"].into_iter().enumerate() {
            editor.focus_path(&list);
            editor.add();
            for (field, value) in [("name", name), ("agent", "custom-Role_2"), ("task", "  Inspect\nrecords  ")] {
                editor.focus_path(&format!("{list}/{index}/{field}"));
                editor.paste(value);
                editor.commit().unwrap();
            }
        }
        let saved = editor.value().unwrap().pointer(path).unwrap().clone();
        assert_eq!(saved["agents"][0], json!({"name":"ScoutA","agent":"custom-Role_2","task":"Inspect\nrecords"}));
        assert_eq!(saved["agents"][1]["name"], "ScoutB");
        editor.focus_path(path);
        editor.change(false);
        assert_eq!(editor.value().unwrap().pointer(path), Some(&original));
        editor.change(true);
        assert_eq!(editor.value().unwrap().pointer(path), Some(&saved));
        editor.focus_path(&format!("{list}/0"));
        editor.remove();
        assert_eq!(editor.value().unwrap().pointer(&list).unwrap(), &json!([saved["agents"][1]]));
        editor.focus_path(path);
        editor.remove();
        assert!(editor.value().unwrap().pointer(path).unwrap().is_null());
    }

    #[test]
    fn workflow_optional_checklist_retains_full_and_explicit_empty_plans() {
        let mut editor = todo_editor();
        let path = "/nodes/1/operation/task/task_config";
        let original = editor.value.pointer(path).unwrap().clone();
        editor.focus_path(path);
        editor.remove();
        assert!(editor.value().unwrap().pointer(path).unwrap().is_null());
        editor.add();
        assert_eq!(editor.value().unwrap().pointer(path), Some(&original));

        editor.value.pointer_mut(path).unwrap()["phases"] = json!([]);
        editor.rebuild();
        editor.focus_path(path);
        editor.change(false);
        assert!(editor.value().unwrap().pointer(path).unwrap().is_null());
        editor.change(true);
        assert_eq!(
            editor.value().unwrap().pointer(path),
            Some(&json!({"type":"todo_list","phases":[]}))
        );
    }

    #[test]
    fn workflow_hidden_todo_drafts_follow_identity_across_mode_changes_and_node_removal() {
        let mut editor = todo_editor();
        let original = editor.value["nodes"][1]["operation"]["task"]["task_config"].clone();
        let path = "/nodes/1/operation/task/task_config/phases/0/items/0/execution";
        editor.focus_path(path);
        editor.change(false);
        assert!(editor.value.pointer(path).unwrap().is_null());
        editor.focus_path("/nodes/1/operation/task/task_kind");
        editor.change(true);
        editor.focus_path("/nodes/1/operation/type");
        editor.change(true);
        editor.focus_path("/nodes/0");
        editor.remove();
        editor.error = "Stale revision: draft retained".into();
        editor.focus_path("/nodes/0/operation/type");
        editor.change(false);
        editor.focus_path("/nodes/0/operation/task/task_kind");
        editor.change(false);
        editor.focus_path("/nodes/0/operation/task/task_config/phases/0/items/0/execution");
        editor.change(true);
        let saved = editor.value().unwrap();
        assert_eq!(
            saved["nodes"][0]["operation"]["task"]["task_config"],
            original
        );
        assert_eq!(editor.error, "Stale revision: draft retained");
    }

    #[test]
    fn workflow_assignment_drafts_are_scoped_even_when_authored_ids_are_reused() {
        let mut editor = todo_editor();
        let first = "/nodes/1/operation/task/task_config/phases/0/items/0/execution";
        let second = "/nodes/2/operation/task/task_config/phases/0/items/0/execution";
        let original = editor.value.pointer(first).unwrap().clone();
        let mut other = editor.value["nodes"][1].clone();
        other["id"] = json!("independent-node");
        let expected =
            json!({"instructions":"Different work","agent":"scout","model":"provider/other"});
        other["operation"]["task"]["task_config"]["phases"][0]["items"][0]["execution"] =
            expected.clone();
        editor.value["nodes"].as_array_mut().unwrap().push(other);
        editor.rebuild();
        editor.assign(first, false);
        editor.assign(second, false);
        editor.assign(first, true);
        editor.assign(second, true);
        let saved = editor.value().unwrap();
        assert_eq!(saved.pointer(first), Some(&original));
        assert_eq!(saved.pointer(second), Some(&expected));
    }

    #[test]
    fn workflow_todo_additions_are_typed_and_invalid_text_is_retained_for_correction() {
        let mut editor = todo_editor();
        let items_path = "/nodes/1/operation/task/task_config/phases/0/items";
        let original_id = editor
            .value
            .pointer(&format!("{items_path}/0/id"))
            .unwrap()
            .clone();
        for index in 1..7 {
            editor.focus_path(items_path);
            editor.add();
            editor.focus_path(&format!("{items_path}/{index}/content"));
            editor.paste(&format!("Check {index}"));
            editor.commit().unwrap();
        }
        let value = editor.value().unwrap();
        let items = value.pointer(items_path).unwrap().as_array().unwrap();
        assert_eq!(items.len(), 7);
        assert!(items[1..].iter().all(|item| item["execution"].is_null()));
        let ids = items
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), 7);
        editor.focus_path(&format!("{items_path}/0/id"));
        editor.paste("replacement");
        assert_eq!(
            editor
                .value()
                .unwrap()
                .pointer(&format!("{items_path}/0/id"))
                .unwrap(),
            &original_id
        );
        editor.focus_path(&format!("{items_path}/1/content"));
        editor.input = Input::default();
        let oversized = "🦀".repeat(herdr_trackr::types::MAX_TODO_ITEM_BYTES / 4 + 1);
        editor.paste(&oversized);
        assert!(editor.value().is_err());
        assert_eq!(editor.input.text, oversized);
        editor.input = Input::default();
        editor.paste(" Verify the release ");
        assert!(editor.value().is_err());
        editor.input = Input::default();
        editor.paste("Corrected unique item");
        assert_eq!(
            editor
                .value()
                .unwrap()
                .pointer(&format!("{items_path}/1/content"))
                .unwrap(),
            "Corrected unique item"
        );
    }

    #[test]
    fn workflow_image_edits_keep_description_and_images_on_their_own_node() {
        use base64::Engine;
        let data = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.gif");
        std::fs::write(
            &path,
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap(),
        )
        .unwrap();
        let sibling = json!({"operation":{"type":"task","task":{
            "description":"Unrelated description","images":[]
        }}});
        let mut editor = Editor::new(json!({"nodes":[
            {"operation":{"type":"task","task":{"description":"before REPLACE after","images":[]}}},
            sibling.clone()
        ]}));
        editor.focus_path("/nodes/0/operation/task/description");
        let mut clipboard = Clipboard::Memory(String::new());
        editor.key(
            KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
            &mut clipboard,
        );
        for _ in 0..7 {
            editor.key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                &mut clipboard,
            );
        }
        for _ in 0..7 {
            editor.key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
                &mut clipboard,
            );
        }
        editor.paste(path.to_str().unwrap());
        let saved = editor.value().unwrap();
        assert_eq!(
            saved["nodes"][0]["operation"]["task"]["description"],
            "before [Image #1, 1x1]  after"
        );
        assert_eq!(
            saved["nodes"][0]["operation"]["task"]["images"],
            json!([{"type":"image","data":data,"mimeType":"image/gif"}])
        );
        assert_eq!(saved["nodes"][1], sibling);

        editor.key(
            KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
            &mut clipboard,
        );
        for _ in 0..7 {
            editor.key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                &mut clipboard,
            );
        }
        editor.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut clipboard,
        );
        editor.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut clipboard,
        );
        let removed = editor.value().unwrap();
        assert_eq!(
            removed["nodes"][0]["operation"]["task"]["description"],
            "before   after"
        );
        assert_eq!(
            removed["nodes"][0]["operation"]["task"]["images"],
            json!([])
        );
        assert_eq!(removed["nodes"][1], sibling);
    }
}
