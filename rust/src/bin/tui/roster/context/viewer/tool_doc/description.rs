use super::{ToolDoc, ToolField, indent, inline, line, markdown, rows};

#[derive(Clone, Copy)]
struct Place { section: usize, literal: bool }

fn tag(s: &str) -> Option<(&'static str, &'static str, bool)> {
    Some(match s {
        "<instruction>" => ("</instruction>", "Instructions", false),
        "<instructions>" => ("</instructions>", "Instructions", false),
        "<example>" => ("</example>", "Example", true),
        "<examples>" => ("</examples>", "Examples", true),
        "<critical>" => ("</critical>", "Critical", false),
        _ => return None,
    })
}

fn section_label(title: &str) -> bool {
    ["example", "examples", "when to use", "instructions", "form instructions", "usage", "rules"]
        .iter().any(|k| title.eq_ignore_ascii_case(k))
}

fn heading(s: &str) -> Option<(&str, bool)> {
    let atx = markdown::heading(s);
    let title = atx.map_or(s, |n| &s[n..]).trim().trim_end_matches(':');
    let literal = ["example", "examples"].iter().any(|k| title.eq_ignore_ascii_case(k));
    (!title.is_empty() && (atx.is_some() || section_label(title))).then_some((title, literal))
}

#[derive(Clone, Copy)]
struct Fence { marker: u8, len: usize }

impl Fence {
    fn open(row: &str) -> Option<(Self, &str)> {
        let s = row.trim_start_matches(' ');
        let &marker = s.as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') { return None; }
        let len = s.bytes().take_while(|&c| c == marker).count();
        let info = s[len..].trim();
        (len >= 3 && (marker != b'`' || !info.contains('`'))).then_some((Self { marker, len }, info))
    }

    fn closes(self, row: &str) -> bool {
        let s = row.trim();
        s.len() >= self.len && s.bytes().all(|b| b == self.marker)
    }
}

impl ToolDoc {
    fn description_body(&mut self, place: Option<Place>) -> &mut String {
        match place { Some(p) => &mut self.sections[p.section].body, None => &mut self.body }
    }

    pub(super) fn description(&mut self, text: &str) {
        let start = self.body.len();
        line(&mut self.body, 1, "Description");
        self.description_sections(text, 2, &ToolField::Description);
        self.fields.push((start..self.body.len(), ToolField::Description));
    }

    fn description_sections(&mut self, text: &str, depth: usize, field: &ToolField) {
        let mut src = rows(text);
        let mut place: Option<Place> = None;
        let mut tags = Vec::new();
        while let Some(row) = src.next() {
            let s = row.trim();
            if let Some((fence, info)) = Fence::open(row) {
                // A fence already inside an explicit example stays in that example: expanding
                // it must show the code, not a second empty heading. Never parse its contents.
                let in_example = place.is_some_and(|p| p.literal);
                let out = if in_example {
                    let out = self.description_body(place);
                    line(out, depth, row);
                    out
                } else {
                    let language = info.split_whitespace().next().unwrap_or("");
                    let title = if language.is_empty() { "Example".to_owned() }
                        else { format!("{} example", language.to_ascii_uppercase()) };
                    let n = self.section(&title, Some(field.clone()));
                    let out = &mut self.sections[n].body;
                    if info != language { line(out, depth, info); }
                    out
                };
                for code in src.by_ref() {
                    let close = fence.closes(code);
                    if !close || in_example { line(out, depth, code); }
                    if close { break; }
                }
                continue;
            }
            if tags.last().is_some_and(|&(close, _)| s == close) {
                place = tags.pop().unwrap().1;
                continue;
            }
            if place.is_some_and(|p| p.literal) {
                // XML has an explicit terminator. For a prose Examples heading, only another
                // explicit section delimiter ends the example; `# shell comment` is literal.
                let tagged_example = tags.last().is_some_and(|&(c, _)| matches!(c, "</example>" | "</examples>"));
                let boundary = row == s && (tag(s).is_some() || (s.ends_with(':') || markdown::heading(s).is_some())
                    && heading(s).is_some_and(|(title, _)| section_label(title)));
                if tagged_example || !boundary {
                    line(self.description_body(place), depth, row);
                    continue;
                }
            }
            if row.starts_with("    ") || row.starts_with('\t') {
                line(self.description_body(place), depth, row);
                continue;
            }
            if let Some((close, title, literal)) = tag(s) {
                tags.push((close, place));
                place = Some(Place { section: self.section(title, Some(field.clone())), literal });
            } else if let Some((title, literal)) = heading(s) {
                place = Some(Place { section: self.section(title, Some(field.clone())), literal });
            } else {
                prose_line(self.description_body(place), depth, row);
            }
        }
    }
}

fn quoted_item(s: &str) -> Option<(&str, &str)> {
    let quote = *s.as_bytes().first()?;
    if !matches!(quote, b'`' | b'\'' | b'"') { return None; }
    let mut escaped = false;
    for (i, b) in s.bytes().enumerate().skip(1) {
        if b == quote && !escaped {
            let rest = &s[i + 1..];
            let next = rest.trim_start();
            let tail = if next.is_empty() { "" }
                else if let Some(tail) = next.strip_prefix([',', ';']) {
                    let tail = tail.trim_start();
                    if tail.is_empty() { return None; }
                    tail
                } else if next.len() < rest.len() { next }
                else { return None };
            return Some((&s[1..i], tail));
        }
        escaped = b == b'\\' && !escaped;
    }
    None
}

fn path_list(s: &str) -> Option<(&str, &str)> {
    let (label, list) = s.split_once(':')?;
    let list = list.trim();
    (!list.is_empty() && ["paths", "files", "file paths"].iter().any(|k| label.trim().eq_ignore_ascii_case(k)))
        .then_some((label, list))
}

fn paths(out: &mut String, depth: usize, s: &str) -> bool {
    let Some((label, list)) = path_list(s) else { return false };
    let start = out.len();
    indent(out, depth); out.push_str(label); out.push_str(":\n");
    // Brackets here are prose delimiters, not another JSON input. The descriptor decoder
    // already handled JSON escapes; e.g. a Windows `\new` directory must stay one line.
    let mut rest = list.strip_prefix('[').and_then(|s| s.strip_suffix(']')).map_or(list, str::trim);
    while let Some((path, tail)) = quoted_item(rest) {
        line(out, depth + 1, path);
        if tail.is_empty() { return true; }
        rest = tail;
    }
    // Never split arbitrary whitespace or a comma embedded in an unquoted filename.
    out.truncate(start);
    false
}

fn prose_line(out: &mut String, depth: usize, s: &str) {
    if s.is_empty() { out.push('\n'); return; }
    if paths(out, depth, s) { return; }
    indent(out, depth);
    let trimmed = s.trim_start();
    out.push_str(&s[..s.len() - trimmed.len()]);
    if let Some(bullet) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
        out.push_str("• "); inline(out, bullet);
    } else { inline(out, trimmed); }
    out.push('\n');
}

pub(super) fn parameter(doc: &mut ToolDoc, depth: usize, text: &str, field: &ToolField) {
    // Keep short descriptions on their parameter row. Multiline help and literal code keep
    // their own lines; never run inline Markdown transformations over a fenced payload.
    if !text.contains('\n') && !text.starts_with("    ") && !text.starts_with('\t') && Fence::open(text).is_none() && path_list(text).is_none() {
        if !text.is_empty() { doc.body.push_str("   "); inline(&mut doc.body, text); }
        doc.body.push('\n');
        return;
    }
    doc.body.push('\n');
    doc.description_sections(text, depth, field);
}
