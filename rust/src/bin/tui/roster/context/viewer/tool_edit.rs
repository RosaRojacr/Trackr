//! Address an existing string token in the explicitly selected authored descriptor.
//! Borrow the original JSON slices: a parsed Value map would lose duplicate keys,
//! whitespace, order, number spelling and escape sequences.
use super::ToolField;
use serde::{Deserialize, Deserializer, de::{IgnoredAny, MapAccess, SeqAccess, Visitor}};
use std::{borrow::Cow, cell::Cell, collections::HashSet, fmt, ops::Range};

const JSON_SPACE: &[char] = &[' ', '\n', '\r', '\t'];

// The descriptor is already parsed for display. Read individual JSON tokens, not a
// normalized object: byte_offset is the end of each successfully decoded token.
fn take_value(rest: &str) -> Option<(&str, &str)> {
    let rest = rest.trim_start_matches(JSON_SPACE);
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<IgnoredAny>();
    values.next()?.ok()?;
    let (token, tail) = rest.split_at(values.byte_offset());
    Some((token.trim_end_matches(JSON_SPACE), tail.trim_start_matches(JSON_SPACE)))
}
fn member<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let raw = raw.trim_matches(JSON_SPACE);
    if let Some(mut rest) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let index = key.parse::<usize>().ok()?;
        for i in 0..=index {
            let (token, tail) = take_value(rest)?;
            if i == index { return Some(token); }
            rest = tail.strip_prefix(',')?;
        }
        return None;
    }
    let mut rest = raw.strip_prefix('{')?.strip_suffix('}')?;
    let mut found = None;
    loop {
        let mut keys = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let name = keys.next()?.ok()?;
        rest = rest[keys.byte_offset()..].trim_start_matches(JSON_SPACE).strip_prefix(':')?;
        let (token, tail) = take_value(rest)?;
        if name == key && found.replace(token).is_some() { return None; }
        if tail.is_empty() { return found; }
        rest = tail.strip_prefix(',')?;
    }
}

/// Validate the replacement schema without collecting a normalized copy. A Value
/// map would silently discard an earlier duplicate, including inside combinators.
struct Unique;
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> { d.deserialize_any(Unique) }
}
impl<'de> Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("JSON with unique object keys") }
    fn visit_bool<E>(self, _: bool) -> Result<Self,E> { Ok(self) }
    fn visit_i64<E>(self, _: i64) -> Result<Self,E> { Ok(self) }
    fn visit_u64<E>(self, _: u64) -> Result<Self,E> { Ok(self) }
    fn visit_f64<E>(self, _: f64) -> Result<Self,E> { Ok(self) }
    fn visit_unit<E>(self) -> Result<Self,E> { Ok(self) }
    fn visit_str<E>(self, _: &str) -> Result<Self,E> { Ok(self) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self,A::Error> {
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(self)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self,A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) { return Err(serde::de::Error::custom("duplicate schema key")); }
            map.next_value::<Unique>()?;
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Encoding { Text, Name, Object }

pub(in super::super) struct FieldEdit {
    pub(in super::super) label: String,
    pub(in super::super) original: String,
    source: String,
    token: Range<usize>,
    encoding: Encoding,
    checked: Cell<Option<(u64, Option<&'static str>)>>,
}
impl FieldEdit {
    pub(in super::super) fn capture(source: &str, field: &ToolField) -> Option<Self> {
        let mut raw = source;
        let mut label = String::new();
        let mut descend = |key: &str| -> Option<()> {
            raw = member(raw, key)?;
            label.push('/');
            for ch in key.chars() { match ch { '/' => label.push_str("~1"), '~' => label.push_str("~0"), c => label.push(c) } }
            Some(())
        };
        match field {
            ToolField::Name => descend("name")?,
            ToolField::Parameters => descend("parameters")?,
            ToolField::Description => descend("description")?,
            ToolField::ParameterDescription(path) => for key in path { descend(key)?; },
            ToolField::FormatDefinition => { descend("format")?; descend("definition")?; }
        }
        let encoding = match field { ToolField::Name => Encoding::Name, ToolField::Parameters => Encoding::Object, _ => Encoding::Text };
        let original = if encoding == Encoding::Object {
            if !raw.starts_with('{') { return None; }
            raw.to_owned()
        } else { serde_json::from_str::<String>(raw).ok()? };
        // member returns a subslice of this exact source, never a decoded allocation.
        let offset = raw.as_ptr() as usize - source.as_ptr() as usize;
        Some(Self { label, original, source: source.into(), token: offset..offset + raw.len(), encoding, checked: Cell::default() })
    }
    pub(in super::super) fn problem(&self, text: &str, generation: u64, limit: usize) -> Option<&'static str> {
        if let Some((g, problem)) = self.checked.get() && g == generation { return problem; }
        let outside = self.source.len() - self.token.len();
        let size = if self.encoding == Encoding::Object { text.len() } else {
            2 + text.bytes().map(|b| match b {
                b'"' | b'\\' | 8 | 9 | 10 | 12 | 13 => 2, 0..=31 => 6, _ => 1,
            }).sum::<usize>()
        };
        let problem = if outside + size > limit { Some("Tool definition too large. Shorten this field before saving.") }
            else if self.encoding == Encoding::Name && (text.trim().is_empty() || text.chars().any(char::is_control)) {
                Some("Enter a tool name without control characters. It can’t be blank.")
            } else if self.encoding == Encoding::Object && (!text.trim_start_matches(JSON_SPACE).starts_with('{') || serde_json::from_str::<Unique>(text).is_err()) {
                Some("Parameters must be one JSON object with unique keys")
            } else { None };
        self.checked.set(Some((generation, problem)));
        problem
    }
    pub(in super::super) fn matches_source(&self, source: &str) -> bool { self.source == source }
    pub(in super::super) fn replaced(&self, text: &str) -> String {
        let replacement = if self.encoding == Encoding::Object { Cow::Borrowed(text) }
            else { Cow::Owned(serde_json::to_string(text).expect("JSON string serialization is infallible")) };
        let mut body = String::with_capacity(self.source.len() - self.token.len() + replacement.len());
        body.push_str(&self.source[..self.token.start]);
        body.push_str(&replacement);
        body.push_str(&self.source[self.token.end..]);
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combinator_indices_and_numeric_property_names_follow_the_actual_container() {
        let raw = r#"{"parameters":{"oneOf":[false, {"properties":{"0":{"description":"second"}}},null]}}"#;
        let field = ToolField::ParameterDescription(["parameters","oneOf","1","properties","0","description"].map(String::from).into());
        let edit = FieldEdit::capture(raw, &field).unwrap();
        assert_eq!(edit.original, "second");
        assert_eq!(edit.replaced("ok"), raw.replace("second", "ok"));
    }

    #[test]
    fn splices_only_the_addressed_token_and_refuses_ambiguous_paths() {
        let field = ToolField::ParameterDescription(["parameters", "properties", "a/~ β", "description"].map(String::from).into());
        let raw = " {\r\n \"description\" : \"same\", \"parameters\":{\"properties\":{\"a/~ β\":{\"de\\u0073cription\" : \"s\\u0061me\"}, \"a\":{\"description\":\"same\"}}}, \"x\": 1.00e5 } \n";
        let edit = FieldEdit::capture(raw, &field).unwrap();
        assert_eq!(edit.original, "same");
        assert_eq!(edit.label, "/parameters/properties/a~1~0 β/description");
        assert_eq!(edit.replaced("\"\nβ"), raw.replace(r#""s\u0061me""#, r#""\"\nβ""#));
        for bad in [raw.replace("\"parameters\":", "\"parameters\":{},\"parameters\":"),
            raw.replace(r#""de\u0073cription""#, r#""description":"first","de\u0073cription""#),
            raw.replace(r#""s\u0061me""#, "null")] {
            assert!(FieldEdit::capture(&bad, &field).is_none());
        }
    }

    #[test]
    fn grouped_schema_edits_preserve_other_bytes_and_validate_nested_objects() {
        let raw = r#" { "name" : "\u0061", "parameters" : { "type": "object" }, "x":1.20 } "#;
        let edit = FieldEdit::capture(raw, &ToolField::Parameters).unwrap();
        assert_eq!(edit.original, r#"{ "type": "object" }"#);
        let schema = "{\r\n \"properties\":{\"renamed\":{\"type\":[\"integer\",\"null\"]}}, \"required\":[\"renamed\"]\r\n}";
        assert!(edit.problem(schema, 1, 4096).is_none());
        assert_eq!(edit.replaced(schema), raw.replace(&edit.original, schema));
        for (n, bad) in ["[]", "{", "{}{}", r#"{"anyOf":[{"x":1,"\u0078":2}]}"#].iter().enumerate() {
            assert!(edit.problem(bad, 2+n as u64, 4096).is_some());
        }
        let name = FieldEdit::capture(raw, &ToolField::Name).unwrap();
        assert!(name.problem("\n", 1, 4096).is_some());
        assert_eq!(name.replaced("new-name"), raw.replace(r#""\u0061""#, r#""new-name""#));
    }
}
