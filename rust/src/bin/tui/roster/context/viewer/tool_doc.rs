//! Readable projection of an explicitly typed tool. Raw clipboard and persistence use the source.
use super::super::markdown;
use serde_json::Value;
use std::ops::Range;

mod description;
mod schema;
mod unique;

/// Logical field addresses, never a grant. Parameter-description paths run from the descriptor root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in super::super) enum ToolField {
    Name,
    Parameters,
    Description,
    ParameterDescription(Vec<String>),
    FormatDefinition,
}

#[derive(Debug, Default)]
pub(super) struct ToolDoc {
    heading: Option<Heading>,
    parameters: Range<usize>,
    body: String,
    fields: Vec<(Range<usize>, ToolField)>,
    sections: Vec<Section>,
}

#[derive(Debug)]
enum Heading { Name(String), Descriptor(String) }

#[derive(Debug)]
struct Section {
    title: String,
    body: String,
    field: Option<ToolField>,
}

impl ToolDoc {
    pub(super) fn name(&self) -> Option<&str> {
        match self.heading.as_ref()? { Heading::Name(s) | Heading::Descriptor(s) => Some(s) }
    }

    pub(super) fn name_field(&self) -> Option<&ToolField> {
        matches!(self.heading, Some(Heading::Name(_))).then_some(&ToolField::Name)
    }

    #[cfg(test)]
    pub(super) fn render(&self, open: impl Fn(usize) -> bool, mut emit: impl FnMut(&str, Option<usize>)) {
        self.render_fields(open, |row, fold, _| emit(row, fold));
    }

    pub(super) fn render_fields<'a>(
        &'a self, open: impl Fn(usize) -> bool,
        mut emit: impl FnMut(&'a str, Option<usize>, Option<&'a ToolField>),
    ) {
        // Source fields cover whole rendered rows. No identity comes from matching rendered text.
        let mut fields = self.fields.iter().peekable();
        let mut offset = 0;
        for row in self.body.split_terminator('\n') {
            while fields.peek().is_some_and(|(r, _)| r.end <= offset) { fields.next(); }
            let field = fields.peek().copied().filter(|(r, _)| r.contains(&offset)).map(|item| &item.1)
                .or_else(|| self.parameters.contains(&offset).then_some(&ToolField::Parameters));
            emit(row, None, field);
            offset += row.len() + 1;
        }
        for (index, section) in self.sections.iter().enumerate() {
            emit(&section.title, Some(index), section.field.as_ref());
            if open(index) {
                for row in section.body.split_terminator('\n') { emit(row, None, section.field.as_ref()); }
            }
        }
    }

    fn section(&mut self, title: &str, field: Option<ToolField>) -> usize {
        self.sections.push(Section { title: format!("  {title}"), body: String::new(), field });
        self.sections.len() - 1
    }
}

// Callers decide whether the entry is a tool from its native category, never from its text.
// Returning None keeps malformed or unrecognized definitions on the caller's literal-text path.
pub(super) fn parse(raw: &str) -> Option<ToolDoc> {
    let Value::Object(mut obj) = unique::parse(raw)? else { return None };
    fn heading(v: &Value) -> Option<&str> {
        v.as_str().filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
    }
    let named = obj.get("name").and_then(heading).is_some();
    let descriptor_type = obj.get("type").and_then(heading);
    if !(named && ["description", "parameters", "format"].iter().any(|k| obj.contains_key(*k)))
        && descriptor_type.is_none() { return None; }
    let mut doc = ToolDoc::default();
    doc.heading = if named {
        match obj.remove("name") { Some(Value::String(s)) => Some(Heading::Name(s)), _ => unreachable!() }
    } else { descriptor_type.map(|s| Heading::Descriptor(s.to_owned())) };
    if let Some(s) = obj.get("description").and_then(Value::as_str) { doc.description(s); }
    if let Some(params) = obj.get("parameters") {
        let start = doc.body.len();
        schema::parameters(&mut doc, params);
        if params.is_object() { doc.parameters = start..doc.body.len(); }
    }
    if let Some(format) = obj.get("format").and_then(Value::as_object) {
        line(&mut doc.body, 1, "Format");
        for (key, value) in format {
            if key == "definition" && let Some(grammar) = value.as_str() {
                let i = doc.section("Format definition", Some(ToolField::FormatDefinition));
                for row in rows(grammar) { line(&mut doc.sections[i].body, 2, row); }
            } else { field(&mut doc.body, 2, key, value); }
        }
    }
    for (key, value) in &obj {
        match key.as_str() {
            "description" if value.is_string() => (),
            "parameters" => (),
            "format" if value.is_object() => (),
            "type" => field(&mut doc.body, 1, "Tool type", value),
            _ => field(&mut doc.body, 1, key, value),
        }
    }
    Some(doc)
}

fn rows(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive('\n')
        .map(|row| row.strip_suffix("\r\n").or_else(|| row.strip_suffix('\n')).unwrap_or(row))
        .chain((text.is_empty() || text.ends_with('\n')).then_some(""))
}

fn indent(out: &mut String, depth: usize) { for _ in 0..depth { out.push_str("  "); } }

fn line(out: &mut String, depth: usize, s: &str) {
    if !s.is_empty() { indent(out, depth); out.push_str(s); }
    out.push('\n');
}

fn inline(out: &mut String, s: &str) {
    let mut from = 0;
    for span in markdown::inline(s) {
        out.push_str(&s[from..span.start]);
        out.push_str(&s[span.start + span.mark..span.end - span.mark]);
        from = span.end;
    }
    out.push_str(&s[from..]);
}


// Render extension keywords, enum/default values and unfamiliar schema shapes structurally. In
// particular an array of file names has one member per line and never gets whitespace-tokenized.
fn field(out: &mut String, depth: usize, key: &str, value: &Value) {
    indent(out, depth); out.push_str(key); out.push(':');
    match value {
        Value::Object(map) if !map.is_empty() => {
            out.push('\n');
            for (k, v) in map { field(out, depth + 1, k, v); }
        }
        Value::Array(items) if !items.is_empty() => {
            out.push('\n');
            for item in items {
                if let Some(s) = item.as_str() {
                    for row in rows(s) { line(out, depth + 1, row); }
                } else { field(out, depth + 1, "•", item); }
            }
        }
        Value::String(s) => {
            let mut lines = rows(s);
            out.push(' '); out.push_str(lines.next().unwrap_or_default()); out.push('\n');
            for row in lines { line(out, depth + 1, row); }
        }
        scalar => { out.push(' '); out.push_str(&scalar.to_string()); out.push('\n'); }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(doc: &ToolDoc, opens: &[usize]) -> String {
        let mut rows = Vec::new();
        doc.render(|i| opens.contains(&i), |line, _| { assert!(!line.contains('\n')); rows.push(line.to_owned()); });
        rows.join("\n")
    }

    #[test]
    fn prose_and_sections_are_independent_of_the_tool_name() {
        let doc = parse(&json!({"name":"arbitrary", "description":"Read **one** form.\n\n<instruction>\n- Use `form`.\n- Example:\n```html\n<form>\n  <input>\n</form>\n```\n- Afterwards, continue.\n</instruction>","parameters":{"type":"object","required":["html"],"properties":{"html":{"type":"string","description":"One HTML form"}}}}).to_string()).unwrap();
        let closed = text(&doc, &[]);
        assert!(closed.contains("Read one form.") && closed.contains("html  string · required   One HTML form"));
        assert!(!closed.contains("arbitrary") && !closed.contains("<instruction>") && !closed.contains("<input>"));
        assert!(closed.find("Parameters") < closed.find("Instructions"));
        let rules = text(&doc, &[0]);
        assert!(rules.contains("• Use form.") && rules.contains("Afterwards, continue.") && !rules.contains("<input>"));
        let example = text(&doc, &[1]);
        assert!(example.contains("HTML example\n    <form>\n      <input>\n    </form>") && !example.contains("Afterwards"));
    }

    #[test]
    fn nested_parameters_constraints_and_paths_stay_readable() {
        let doc = parse(&json!({"name":"list", "description":"Files: `src/a b.rs`, `src/c,d.rs`", "parameters":{"type":"object","properties":{"tasks":{"type":"array","items":{"type":"object","required":["id"],"properties":{"id":{"type":["integer","null"],"minimum":1}}}}},"additionalProperties":false},"x-files":["/a file","/b file"]}).to_string()).unwrap();
        let shown = text(&doc, &[]);
        for s in ["src/a b.rs\n      src/c,d.rs", "tasks  array · optional", "items[]  object", "id  integer | null · required", "minimum: 1", "additionalProperties: false", "x-files:\n    /a file\n    /b file"] { assert!(shown.contains(s), "{s} missing from {shown}"); }
    }

    #[test]
    fn grammar_native_and_unrepresentable_inputs() {
        let native = parse(r#"{"type":"computer"}"#).unwrap();
        assert_eq!(native.name(), Some("computer"));
        assert_eq!(native.name_field(), None);
        assert!(text(&native, &[]).contains("Tool type: computer"));
        let doc = parse(r#"{"name":"edit","format":{"type":"grammar","syntax":"lark","definition":"a: b\nb: C"}}"#).unwrap();
        assert!(text(&doc, &[]).contains("syntax: lark"));
        assert!(text(&doc, &[0]).contains("a: b\n    b: C"));
        for raw in ["{", "[]", "{}", r#"{"name":"only-name"}"#] { assert!(parse(raw).is_none()); }
    }

    #[test]
    fn tagged_examples_are_literal_and_restore_the_enclosing_instruction() {
        let description = concat!("First\r\n\r\n\r\nSecond\n<instructions>\nBefore\n<examples>\n",
            "# not a heading\n- **literal**\n~~~sh\n</examples>\n  printf '%s' `a`\n~~~\n",
            "</examples>\nAfter\n</instructions>\nEnd");
        let doc = parse(&json!({"name":"any.name","description":description}).to_string()).unwrap();
        assert_eq!(doc.name(), Some("any.name"));
        assert_eq!(doc.name_field(), Some(&ToolField::Name));
        assert!(text(&doc, &[]).contains("First\n\n\n    Second\n    End"));
        let instructions = text(&doc, &[0]);
        assert!(instructions.contains("Before\n    After") && !instructions.contains("printf"));
        let examples = text(&doc, &[1]);
        assert!(examples.contains("# not a heading\n    - **literal**\n    ~~~sh\n    </examples>\n      printf '%s' `a`\n    ~~~"));
        assert!(!examples.contains("Before"));
    }

    #[test]
    fn decode_json_once_and_keep_unfenced_example_rows_literal() {
        let raw = r##"{"name":"windows","description":"One\nTwo\nFiles: [\"C:\\new\\thing\", \"D:\\next\"]\n## Examples\n# shell comment\n- **not a bullet**\n    echo `keep` \\n\n## Instructions\n- real bullet","parameters":{"properties":{"file":{"type":"string","description":"C:\\new\\name"}}}}"##;
        let doc = parse(raw).unwrap();
        let shown = text(&doc, &[0, 1]);
        assert!(shown.contains("One\n    Two"));
        assert!(shown.contains("C:\\new\\thing\n      D:\\next"));
        assert!(shown.contains("file  string · optional   C:\\new\\name"));
        assert!(shown.contains("# shell comment\n    - **not a bullet**\n        echo `keep` \\n\n  Instructions\n    • real bullet"));
    }

    #[test]
    fn path_lists_respect_boundaries_and_do_not_guess_whitespace() {
        let doc = parse(&json!({"name":"paths","description":
            "Files: [\"a file\",\"c,d\",\"dir/日本\"]\nFile paths: `p x`; 'y,z'\nPaths: a name with spaces\nPaths: `one`, unfinished"
        }).to_string()).unwrap();
        let shown = text(&doc, &[]);
        assert!(shown.contains("Files:\n      a file\n      c,d\n      dir/日本"));
        assert!(shown.contains("File paths:\n      p x\n      y,z"));
        assert!(shown.contains("Paths: a name with spaces\n    Paths: one, unfinished"));
    }

    #[test]
    fn malformed_and_extension_members_never_vanish() {
        let doc = parse(&json!({"name":12,"type":"vendor_descriptor","description":null,
            "parameters":{"properties":{"switch":false},"required":["orphan","switch","switch"],"type":["ok",7]},
            "format":["v"],"provider":{"flags":[]}
        }).to_string()).unwrap();
        assert_eq!(doc.name(), Some("vendor_descriptor"));
        let shown = text(&doc, &[]);
        for s in ["name: 12","description: null","switch · required: false","required:","orphan","type:",
            "ok","7","format:","v","flags: []"] { assert!(shown.contains(s), "{s} missing from {shown}"); }
        for raw in [
            r#"{"name":"first","name":"last","parameters":{}}"#,
            r#"{"type":"vendor","parameters":{"properties":{"p":{},"\u0070":{}}}}"#,
        ] { assert!(parse(raw).is_none(), "ambiguous fields must stay literal: {raw}"); }
    }

    #[test]
    fn field_addresses_track_the_exact_schema_branch_not_the_displayed_value() {
        let doc = parse(&json!({
            "name":"x","description":"same\n# Instructions\nsame","format":{"definition":"literal"},
            "parameters":{"description":"root","properties":{
                "a/b~1":{"oneOf":[{"description":"same","type":"string"}]},
                "other":{"items":{"description":"same\n```text\n**code**\n```"}}
            },"x-unbound":{"description":"not parameter help"}}
        }).to_string()).unwrap();
        let mut paths = Vec::new();
        let mut headers = Vec::new();
        doc.render_fields(|_| true, |row, _, field| {
            if let Some(ToolField::ParameterDescription(p)) = field {
                if paths.last() != Some(&p) { paths.push(p); }
            }
            if row.trim() == "Parameters" || row.contains("not parameter help") {
                assert_eq!(field, Some(&ToolField::Parameters));
            }
            if row.contains("**code**") { headers.push("code"); }
            if row.contains("literal") {
                assert_eq!(field, Some(&ToolField::FormatDefinition)); headers.push("grammar");
            }
            if row.trim() == "Instructions" {
                assert_eq!(field, Some(&ToolField::Description)); headers.push("instructions");
            }
        });
        assert!(headers.contains(&"code") && headers.contains(&"grammar") && headers.contains(&"instructions"));
        assert_eq!(paths.len(), 3);
        assert!(paths.iter().any(|p| *p == &["parameters","description"]));
        assert!(paths.iter().any(|p| *p == &["parameters","properties","a/b~1","oneOf","0","description"]));
        assert!(paths.iter().any(|p| *p == &["parameters","properties","other","items","description"]));
    }
}
