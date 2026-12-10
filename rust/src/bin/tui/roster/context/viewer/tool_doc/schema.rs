use super::{ToolDoc, ToolField, Value, description, field, indent, line};
use std::collections::BTreeSet;

// Borrow keys while walking; materialize an address only for an actual string description.
#[derive(Clone, Copy)]
enum Segment<'a> { Key(&'a str), Index(usize) }

pub(super) fn parameters(doc: &mut ToolDoc, value: &Value) {
    let mut path = vec![Segment::Key("parameters")];
    schema(doc, &mut path, 1, "Parameters", value, None);
}

fn schema<'a>(doc: &mut ToolDoc, path: &mut Vec<Segment<'a>>, depth: usize, name: &str, value: &'a Value, required: Option<bool>) {
    let status = match required { Some(true) => " · required", Some(false) => " · optional", None => "" };
    let Some(obj) = value.as_object() else {
        if status.is_empty() { field(&mut doc.body, depth, name, value); }
        else { field(&mut doc.body, depth, &format!("{name}{status}"), value); }
        return;
    };
    let start = doc.body.len();
    indent(&mut doc.body, depth); doc.body.push_str(name);
    let kind = obj.get("type");
    let typed = if let Some(s) = kind.and_then(Value::as_str) {
        if !(depth == 1 && s == "object") { doc.body.push_str("  "); doc.body.push_str(s); }
        true
    } else if let Some(types) = kind.and_then(Value::as_array).filter(|a| !a.is_empty() && a.iter().all(Value::is_string)) {
        doc.body.push_str("  ");
        for (i, t) in types.iter().filter_map(Value::as_str).enumerate() {
            if i > 0 { doc.body.push_str(" | "); }
            doc.body.push_str(t);
        }
        true
    } else { false };
    doc.body.push_str(status);
    let desc = obj.get("description").and_then(Value::as_str);
    if let Some(s) = desc {
        // The root heading always addresses the structured schema, even when it too has help.
        let start = if depth == 1 {
            doc.body.push('\n');
            let start = doc.body.len();
            indent(&mut doc.body, depth + 1); doc.body.push_str("Description");
            start
        } else { start };
        let mut key = Vec::with_capacity(path.len() + 1);
        key.extend(path.iter().map(|step| match step { Segment::Key(s) => (*s).to_owned(), Segment::Index(i) => i.to_string() }));
        key.push("description".to_owned());
        let field = ToolField::ParameterDescription(key);
        description::parameter(doc, depth + 1, s, &field);
        doc.fields.push((start..doc.body.len(), field));
    } else { doc.body.push('\n'); }

    let props = obj.get("properties").and_then(Value::as_object);
    let req = obj.get("required").and_then(Value::as_array);
    let required_names: BTreeSet<&str> = req.into_iter().flatten().filter_map(Value::as_str).collect();
    let valid_required = !obj.contains_key("required") || req.is_some_and(|r| r.iter().all(Value::is_string));
    if let Some(props) = props {
        path.push(Segment::Key("properties"));
        for (key, prop) in props {
            path.push(Segment::Key(key));
            let status = if required_names.contains(key.as_str()) { Some(true) } else { valid_required.then_some(false) };
            schema(doc, path, depth + 1, key, prop, status);
            path.pop();
        }
        path.pop();
        if props.is_empty() { line(&mut doc.body, depth + 1, "No named properties."); }
    }
    for (key, v) in obj {
        match key.as_str() {
            "type" if typed => (),
            "description" if desc.is_some() => (),
            "properties" if props.is_some() => (),
            // Suppress only a fully represented list. Orphans, duplicates, empty and malformed
            // constraints still have their own row so a formatted copy never silently omits them.
            "required" if req.is_some_and(|r| !r.is_empty() && r.len() == required_names.len()
                && required_names.iter().all(|&n| props.is_some_and(|p| p.contains_key(n)))) => (),
            "items" | "not" | "if" | "then" | "else" | "contains" | "additionalProperties" | "propertyNames"
                | "unevaluatedItems" | "unevaluatedProperties" | "additionalItems" if v.is_object() => {
                path.push(Segment::Key(key));
                schema(doc, path, depth + 1, if key == "items" { "items[]" } else { key }, v, None);
                path.pop();
            }
            "oneOf" | "anyOf" | "allOf" | "items" | "prefixItems" if v.as_array().is_some_and(|a| !a.is_empty()) => {
                path.push(Segment::Key(key));
                for (i, item) in v.as_array().unwrap().iter().enumerate() {
                    path.push(Segment::Index(i));
                    schema(doc, path, depth + 1, &format!("{key}[{i}]"), item, None);
                    path.pop();
                }
                path.pop();
            }
            "patternProperties" | "$defs" | "definitions" | "dependentSchemas" if v.as_object().is_some_and(|m| !m.is_empty()) => {
                line(&mut doc.body, depth + 1, key);
                path.push(Segment::Key(key));
                for (name, item) in v.as_object().unwrap() {
                    path.push(Segment::Key(name));
                    schema(doc, path, depth + 2, name, item, None);
                    path.pop();
                }
                path.pop();
            }
            _ => field(&mut doc.body, depth + 1, key, v),
        }
    }
}
