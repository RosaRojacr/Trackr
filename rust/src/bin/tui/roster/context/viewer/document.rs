//! Display-only index of the selection. Raw clipboard bytes never pass through this projection.
use super::*;
use std::ops::Range;
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use super::super::markdown::{self, InlineKind};

const STRING: Color = Color::Rgb(173, 201, 161);
const VALUE: Color = Color::Rgb(224, 187, 150);
const KEY: Color = Color::Rgb(159, 193, 222);

struct Logical {
    bytes: Range<usize>,
    color: Color,
    // Page-size checkpoints bound clipping work even on a megabyte-long output line.
    checkpoints: Range<usize>,
}
struct Ink { bytes: Range<usize>, color: Color }
struct Visual { line: usize, bytes: Range<usize>, indent: usize }

#[derive(Default)]
pub(crate) struct Document {
    pub(super) key: Option<(Option<Node>, usize, bool)>,
    pub(super) numbered: bool,
    pub(super) revision: i64,
    pub(super) widest: usize,
    pub(super) text: String,
    pub(super) first_tool: Option<usize>,
    folds: Vec<(usize, ToolFold)>, // sorted logical heading lines; wrapped rows share one fold
    fields: Vec<(Range<usize>, ToolField)>, // only the explicitly selected private reference
    logical: Vec<Logical>,
    inks: Vec<Ink>,
    checkpoints: Vec<(usize, usize)>, // (column, absolute byte)
    wrap: Option<usize>,
    measure: Option<(Option<usize>, usize)>,
    continuation_indent: usize,
    visual: Vec<Visual>,
}

/// Some rows describe a policy or a refusal rather than providing editable bytes.
/// The visible paper and formatted copy must agree about which they represent.
pub(super) fn request_help(row: &herdr_trackr::inspection::owner::RequestRow, tab: usize) -> Option<&str> {
    use herdr_trackr::inspection::owner::RequestEffect;
    match row.effect {
        _ if row.expired => row.reason.as_deref(),
        RequestEffect::Protected => row.reason.as_deref(),
        RequestEffect::Original if row.category == "presentation" && tab == 0 =>
            Some("No presentation override. The native renderer supplies this description; this empty editing slot is not the original prose."),
        RequestEffect::Excluded if row.category == "presentation" =>
            (tab == 0).then_some("Native description omitted for this owner. The tool, parameter schema and separately appended examples are unchanged. Restore to use the current renderer."),
        RequestEffect::Excluded => Some("Excluded from future requests. Restore to use the original source; history is unchanged."),
        _ => None,
    }
}

impl Document {
    fn line(&mut self, src: &str, color: Color) -> Range<usize> {
        if !self.logical.is_empty() { self.text.push('\n'); }
        let start = self.text.len();
        let mut col = 0;
        let marks = self.checkpoints.len();
        let mut checkpoint = 128;
        for g in src.graphemes(true) {
            if col >= checkpoint {
                self.checkpoints.push((col, self.text.len()));
                checkpoint = col + 128;
            }
            match g {
                "\t" => {
                    let spaces = 4 - col % 4;
                    self.text.push_str(&"    "[..spaces]);
                    col += spaces;
                }
                // Terminal control bytes are never commands. Use visible control pictures for C0.
                g if g.chars().any(char::is_control) => {
                    for c in g.chars() {
                        self.text.push(match c { '\0'..='\u{1f}' => char::from_u32(0x2400 + c as u32).unwrap(),
                            '\u{7f}' => '␡', _ => '�' });
                        col += 1;
                    }
                }
                _ => { self.text.push_str(g); col += g.width(); }
            }
        }
        self.widest = self.widest.max(col);
        let bytes = start..self.text.len();
        self.logical.push(Logical { bytes: bytes.clone(), color, checkpoints: marks..self.checkpoints.len() });
        bytes
    }

    fn plain(&mut self, src: &str, ink: Color) {
        for line in source_lines(src) { self.line(line, ink); }
    }

    pub(super) fn fold_at(&self, line: usize) -> Option<ToolFold> {
        self.folds.binary_search_by_key(&line, |&(n, _)| n).ok().map(|i| self.folds[i].1)
    }

    pub(super) fn field(&self, slot: usize) -> Option<&ToolField> { Some(&self.fields.get(slot)?.1) }
    pub(super) fn field_at(&self, line: usize) -> Option<usize> {
        let i = self.fields.partition_point(|(lines, _)| lines.end <= line);
        self.fields.get(i).filter(|(lines, _)| lines.contains(&line)).map(|_| i)
    }

    fn fold_heading(&mut self, label: &str, fold: ToolFold, open: bool, expand_all: bool) {
        if expand_all {
            self.line(label, LILAC);
        } else {
            self.folds.push((self.logical.len(), fold));
            self.line(&format!("{} {label}", if open { "▾" } else { "▸" }), LILAC);
        }
    }

    fn tool(&mut self, entry: usize, label: &str, source: &str, tool: &ToolView, expand_all: bool, editable: bool) {
        let first = *self.first_tool.get_or_insert(entry) == entry;
        let open = expand_all || tool.open.unwrap_or(first);
        let details = open.then(|| tool.details(source));
        // The producer's label is the compact identifier before lazy expansion.
        let name = details.or_else(|| tool.details.get().map(Box::as_ref))
            .and_then(|d| d.doc.as_ref()?.name()).unwrap_or(label);
        self.fold_heading(name, ToolFold { entry, section: None }, open, expand_all);
        let Some(details) = details else { return };
        let Some(doc) = &details.doc else { self.plain(source, FG); return };
        if editable && !expand_all && let Some(field) = doc.name_field() {
            let line = self.logical.len();
            self.fields.push((line..line + 1, field.clone()));
            self.line(&format!("  Name: {name}"), KEY);
        }
        let expanded = |i| expand_all || details.sections.contains(&i);
        doc.render_fields(expanded, |row, section, field| {
            if let Some(i) = section {
                self.fold_heading(row, ToolFold { entry, section }, expanded(i), expand_all);
            } else {
                let line = self.logical.len();
                if editable && !expand_all && let Some(field) = field {
                    if let Some((range, _)) = self.fields.last_mut().filter(|(r, f)| r.end == line && f == field) {
                        range.end += 1;
                    } else { self.fields.push((line..line + 1, field.clone())); }
                }
                self.line(row, if editable && field.is_some() { KEY } else { FG });
            }
        });
    }

    pub(super) fn formatted_copy(owner: &Inspector) -> Self {
        Self::project(owner, 0, true)
    }

    pub(super) fn build(owner: &Inspector, tab: usize) -> Self {
        Self::project(owner, tab, false)
    }

    fn project(owner: &Inspector, tab: usize, expand_all: bool) -> Self {
        let mut doc = Self::default();
        let mut missing = BTreeMap::<&str, usize>::new();
        if tab == 2 {
            doc.continuation_indent = 14;
            let mut field = |name: &str, value: &str| {
                for (i, line) in source_lines(value).enumerate() {
                    let label = if i == 0 { name } else { "" };
                    let bytes = doc.line(&format!("{label:<12}  {line}"), FG);
                    if !label.is_empty() { doc.inks.push(Ink { bytes: bytes.start..bytes.start + name.len(), color: LINE_NUMBER }); }
                }
            };
            if owner.selected().is_some() { field("Selection", &owner.selection_path()); }
            field("Agent", &owner.agent);
            if owner.page == Page::History { field("Task", &owner.task); }
            if let Some(id) = owner.task_id { field("Task ID", &id.to_string()); }
            field("Source", owner.selection_source());
            if let Some(id) = &owner.runtime.session_id { field("Session", id); }
            if owner.page == Page::Live && let Some(panel) = &owner.owner_panel && let Some(d) = panel.document() {
                if let Some(s) = &d.live_scope { field("Epoch", &s.epoch.to_string()); }
                field("Owner rev", &d.revision.to_string());
                field("Policy rev", &d.policy_revision.to_string());
                if let Some(n) = d.applied_revision { field("Witnessed", &n.to_string()); }
                if let Some(t) = owner.rows.get(owner.row).and_then(|&n| owner.owner_tree.target(n)) {
                    match t {
                        owner::Target::Entry(id) | owner::Target::Category(id) | owner::Target::Note(id) => field("Owner ID", &id.to_string()),
                        owner::Target::Origin(s,id) | owner::Target::Exclusion(s,id) => { field("Origin", id); field("Origin root", s); }
                        owner::Target::Live(id) => field("OMP target", id),
                        owner::Target::Request(_,id) => {
                            if let Some(inputs) = panel.request_inputs() && let Some(row) = inputs.row(id) {
                                field("Request row", id);
                                field("Kind", owner::kind_label(row.kind));
                                field("Revision", &inputs.revision);
                                field("Effect", row.effect.label());
                                if let Some(reason) = &row.reason { field("Reason",reason); }
                                if let Some(media) = &row.media {
                                    field("Media", &media.mime);
                                    field("Bytes",&media.byte_len().unwrap_or_default().to_string());
                                }
                                if let Some(receipt) = &inputs.receipt {
                                    field("Request",&receipt.id);
                                    if let Some(hash) = &receipt.sha256 { field("Local SHA256", hash); }
                                    for b in receipt.bindings.iter().filter(|b| b.row == *id) { field("Wire path",&b.location()); }
                                } else { field("Request","Preview · not a sent-request receipt"); }
                            }
                            return doc;
                        }
                        owner::Target::Add => field("OMP target", "add"),
                        _ => {}
                    }
                }
            }
            if let Some(id) = owner.runtime.attempt { field("Attempt", &id.to_string()); }
            if let Some(ms) = owner.runtime.sampled_at_ms { field("Sample (ms)", &ms.to_string()); }
            if let Some(w) = &owner.usage.reported && let Some(n) = w.threshold {
                field("Threshold", &n.to_string());
            }
            let (count, bytes) = owner.items().fold((0usize, 0usize), |(n,b), e| {
                if !e.available { *missing.entry(e.label.as_ref()).or_default() += 1; }
                (n+1, b+e.text.len())
            });
            let (tokens, share) = owner.selected_amounts();
            field(if tokens.starts_with('~') { "Est. tokens" } else { "Tokens" },
                if tokens == "—" { "Not measured in this sample" } else { tokens.as_ref() });
            field("Capacity %", if share == "—" { "Unavailable" } else { share.as_ref() });
            if tokens.ends_with('+') { field("Coverage", "Subtotal of measured items; other items have no estimate."); }
            if count != 0 {
                field("Items", &count.to_string());
                field("Shown bytes", &bytes.to_string());
                if let Some(entry) = owner.items().next().filter(|_| count == 1) {
                    if let Some(ms) = entry.timestamp_ms { field("Time (ms)", &ms.to_string()); }
                    if entry.truncated { field("Raw", "Truncated; copying disabled"); }
                    if !entry.available { field("Raw", "Not disclosed"); }
                }
            }
            doc.missing_summary(missing);
            return doc;
        }
        let Some(&node) = owner.rows.get(owner.row) else {
            doc.line(if owner.runtime.basis == Some(UNKNOWN) { "Selected context is unavailable." }
                else { "No context entry selected." }, LINE_NUMBER);
            return doc;
        };
        if let Some(target) = owner.owner_tree.target(node) {
            if tab == 1 && let owner::Target::Request(_,id) = target
                && let Some(row) = owner.owner_panel.as_ref().and_then(|p| p.request_row(id))
                && row.category == "presentation" && !row.expired
            {
                // Raw is the owner's policy value, never the mixed native description
                // (nor the formatted explanation of an unset/omitted policy).
                if let Some(text) = row.text.as_deref() { doc.numbered = true; doc.plain(text, FG); }
                return doc;
            }
            let help = match target {
                owner::Target::Add => Some("No body at this destination. Edit to insert into the selected OMP notebook or conversation."),
                owner::Target::Exclusion(_, _) => Some("This exact origin is excluded on eligible future requests. Restore it to allow future use; history was not removed."),
                owner::Target::RequestRoot | owner::Target::RequestGroup if owner.observation_index() =>
                    Some("Select an input to inspect its serialized value or protected status. This index is not the request body."),
                owner::Target::RequestRoot if owner.owner_panel.as_ref().and_then(owner::Panel::request_inputs).is_none() =>
                    Some("No private request inventory is available from this producer. Loaded entries are not a final request receipt."),
                owner::Target::Request(_,id) => owner.owner_panel.as_ref().and_then(|p| p.request_row(id)).and_then(|r| request_help(r, tab)),
                _ => None,
            };
            if let Some(help) = help { doc.line(help, LINE_NUMBER); return doc; }
        }
        for (index,e) in owner.entries.iter().enumerate().filter(|(n,e)|node.contains(*n,e,&owner.grouping)) {
            if !e.available {
                *missing.entry(e.label.as_ref()).or_default() += 1;
                continue;
            }
            if !doc.logical.is_empty() { doc.line("", FG); }
            if e.truncated { doc.line("Partial text (truncated by owner).", LINE_NUMBER); }
            let source=owner.working.paper_text(index,&e.text);
            if tab == 1 {
                doc.numbered = true;
                doc.plain(source, FG);
            } else if let Some(Presentation::Tool(tool)) = &e.formatted {
                doc.tool(index, &e.label, source, tool, expand_all, false);
            } else if node == Node::Entry(index) && let Some((id, tool)) = &owner.reference_view
                && owner.owner_tree.target(node) == Some(&owner::Target::Entry(*id)) {
                let writable = owner.owner_panel.as_ref().is_some_and(|p| p.editable_reference(*id, source));
                doc.tool(index, &e.label, source, tool, expand_all, writable);
            } else {
                doc.line(&e.label, LILAC);
                match &e.formatted {
                    Some(Presentation::Checklist(value)) if source==e.text => doc.plain(value, FG),
                    Some(Presentation::Message | Presentation::Checklist(_)) => doc.message(source),
                    _ => doc.plain(source, FG),
                }
            }
        }
        let no_text = doc.logical.is_empty();
        if no_text && let Node::Category(g) = node {
            if owner.grouping.id(g) == "reasoning" {
                doc.line("Private reasoning is not collected.", LINE_NUMBER);
            } else if owner.entries.iter().any(|e| e.group == g && e.local_source().is_some()) {
                doc.line("Expand this category to read its separately disclosed sources.", LINE_NUMBER);
            }
        }
        // Keep Raw Text free of invented bytes when any actual text is available.
        // Otherwise explain the absence once, with the labels the source did send.
        if tab == 0 || no_text { doc.missing_summary(missing); }
        if doc.logical.is_empty() {
            doc.line(if owner.owner_tree.is_private(Some(node)) { "No entries in this owner grouping." }
                else if owner.grouping.local() { "No entries in this grouping." }
                else if owner.runtime.basis.is_some() { "No disclosed entry in this sample." }
                else { "Unavailable in this task snapshot." }, LINE_NUMBER);
        }
        doc
    }

    fn missing_summary(&mut self, labels: BTreeMap<&str, usize>) {
        if labels.is_empty() { return; }
        if !self.logical.is_empty() { self.line("", FG); }
        self.line("Metadata only — text was not disclosed for:", LINE_NUMBER);
        for (label, count) in labels {
            if count == 1 { self.line(label, KEY); }
            else { self.line(&format!("{label} ×{count}"), KEY); }
        }
    }

    // The snapshot has no MIME classifier. Format explicit blocks in authored requests only;
    // never infer a language from commands, braces in prose, filenames, or a task result.
    fn message(&mut self, src: &str) {
        let mut lines = source_lines(src);
        while let Some(line) = lines.next() {
            if let Some((ticks, info)) = markdown::fence(line) {
                let lang = info.split_whitespace().next().unwrap_or("");
                let block = lines.by_ref().take_while(|l| {
                    let s = l.trim(); !(s.len() >= ticks && s.bytes().all(|b| b == b'`'))
                });
                if lang == "json" {
                    let payload = block.collect::<Vec<_>>().join("\n");
                    let pretty = serde_json::from_str::<serde_json::Value>(&payload).ok()
                        .and_then(|v| serde_json::to_string_pretty(&v).ok());
                    for l in source_lines(pretty.as_deref().unwrap_or(&payload)) { self.code(l, lang); }
                } else {
                    for l in block { self.code(l, lang); }
                }
            } else {
                if let Some(prefix) = markdown::heading(line) {
                    self.inline(&line[prefix..], LILAC);
                } else if let Some(bullet) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                    self.inline(&format!("• {bullet}"), FG);
                } else if let Some(quote) = line.strip_prefix("> ") {
                    self.inline(&format!("│ {quote}"), LINE_NUMBER);
                } else { self.inline(line, FG); }
            }
        }
    }

    // Common inline Markdown spans. Unknown or unmatched markup remains readable verbatim.
    fn inline(&mut self, src: &str, base: Color) {
        if !src.contains(['*', '`']) || src.chars().any(char::is_control) {
            self.line(src, base);
            return;
        }
        let mut from = 0;
        let mut out = String::with_capacity(src.len());
        let mut spans = Vec::new();
        for token in markdown::inline(src) {
            out.push_str(&src[from..token.start]);
            let start = out.len();
            out.push_str(&src[token.start + token.mark..token.end - token.mark]);
            spans.push(Ink { bytes: start..out.len(), color: if token.kind == InlineKind::Code { STRING } else { LILAC } });
            from = token.end;
        }
        out.push_str(&src[from..]);
        let start = self.line(&out, base).start;
        self.inks.extend(spans.into_iter().map(|ink| Ink { bytes: start+ink.bytes.start..start+ink.bytes.end, ..ink }));
    }

    fn code(&mut self, line: &str, lang: &str) {
        let bytes = self.line(line, FG);
        let json = lang == "json";
        if !(json || matches!(lang, "rust" | "rs" | "js" | "javascript" | "ts" | "typescript" | "py" | "python" | "sh" | "bash")) { return; }
        let text = &self.text[bytes.clone()];
        let raw = text.as_bytes();
        let mut i = 0;
        while i < raw.len() {
            let start = i;
            let c = raw[i];
            i += 1;
            let color = if c == b'"' || (!json && c == b'\'') {
                while i < raw.len() {
                    let v = raw[i]; i += 1;
                    if v == c { break; }
                    if v == b'\\' && i < raw.len() { i += 1; }
                }
                if json && text[i..].trim_start().starts_with(':') { KEY } else { STRING }
            } else if c.is_ascii_digit() || (json && c == b'-') {
                while i < raw.len() && matches!(raw[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') { i += 1; }
                VALUE
            } else if c.is_ascii_alphabetic() || c == b'_' {
                while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') { i += 1; }
                match &text[start..i] {
                    "true" | "false" | "null" | "None" | "True" | "False" => VALUE,
                    "fn" | "let" | "mut" | "pub" | "use" | "impl" | "struct" | "match" | "return" | "async" | "await" | "const" | "class" | "function" | "import" | "from" | "def" | "for" | "in" | "if" | "else" | "while" | "then" | "fi" | "do" | "done" if !json => LILAC,
                    _ => continue,
                }
            } else if (matches!(lang, "py" | "python" | "sh" | "bash") && c == b'#') ||
                (matches!(lang, "rust" | "rs" | "js" | "javascript" | "ts" | "typescript") && raw[start..].starts_with(b"//")) {
                i = raw.len(); LINE_NUMBER
            } else { continue; };
            self.inks.push(Ink { bytes: bytes.start+start..bytes.start+i, color });
        }
    }

    pub(super) fn mark(&self, row: usize, column: usize) -> Option<(usize, usize)> {
        if row >= self.height() { return None; }
        let (line, _, bytes) = self.clip(row, column, 0);
        Some((line, bytes.start))
    }

    pub(super) fn position(&self, line: usize, byte: usize) -> Option<(usize, usize)> {
        let logical = self.logical.get(line)?;
        let byte = byte.clamp(logical.bytes.start, logical.bytes.end);
        if self.wrap.is_some() {
            let n = self.visual.partition_point(|v| v.line < line || (v.line == line && v.bytes.start <= byte));
            Some((n.saturating_sub(1), 0))
        } else {
            Some((line, self.text.get(logical.bytes.start..byte)?.width()))
        }
    }
    pub(super) fn viewport(&mut self, area: Rect, wrap: bool, scroll: &mut usize) -> scrollbar::Viewport {
        let width = wrap.then_some(usize::from(area.width.max(1)));
        let anchor = self.visual.get(*scroll).map(|v| (v.line, v.bytes.start))
            .or_else(|| self.logical.get(*scroll).map(|l| (*scroll, l.bytes.start)));
        let old_width = self.wrap;
        let rows = match self.measure {
            Some((w, rows)) if w == width => rows,
            _ => {
                self.layout(width);
                let rows = self.height();
                self.measure = Some((width, rows));
                rows
            }
        };
        let viewport = scrollbar::Viewport::new(area, self.widest, rows, wrap);
        let width = wrap.then_some(usize::from(viewport.text.width.max(1)));
        self.layout(width);
        if old_width != width && let Some((line, byte)) = anchor {
            *scroll = if wrap {
                self.visual.partition_point(|v| v.line < line || (v.line == line && v.bytes.start <= byte)).saturating_sub(1)
            } else { line };
        }
        viewport
    }

    pub(super) fn first_segment(&self, row: usize) -> bool {
        row == 0 || self.wrap.is_none() || self.visual[row - 1].line != self.visual[row].line
    }

    pub(super) fn layout(&mut self, width: Option<usize>) {
        if self.wrap == width { return; }
        self.wrap = width;
        self.visual.clear();
        let Some(w) = width else { return; };
        for (i, line) in self.logical.iter().enumerate() {
            let mut from = line.bytes.start;
            loop {
                let remaining = &self.text[from..line.bytes.end];
                let indent = if from != line.bytes.start && w > self.continuation_indent + 8 { self.continuation_indent } else { 0 };
                let prefix = view::text_prefix(remaining, w.saturating_sub(indent).max(1));
                let end = if prefix.len() == remaining.len() { line.bytes.end }
                    else if prefix.is_empty() { from + remaining.graphemes(true).next().unwrap().len() }
                    else {
                        let split = prefix.rmatch_indices(char::is_whitespace).next().map(|(at, ch)| at + ch.len());
                        from + split.unwrap_or(prefix.len())
                    };
                self.visual.push(Visual { line: i, bytes: from..end, indent });
                if end == line.bytes.end { break; }
                from = end;
            }
        }
    }

    pub(super) fn height(&self) -> usize { if self.wrap.is_some() { self.visual.len() } else { self.logical.len() } }
    pub(super) fn line_count(&self) -> usize { self.logical.len() }

    pub(super) fn locate_line(&self, input: &str) -> Option<(usize, usize)> {
        let line = input.parse::<usize>().ok()?.checked_sub(1).filter(|&n| n < self.logical.len())?;
        if self.wrap.is_some() {
            let n = self.visual.partition_point(|v| v.line < line || (v.line == line && v.bytes.start <= self.logical[line].bytes.start));
            Some((n.saturating_sub(1), 0))
        } else { Some((line, 0)) }
    }

    // (logical line, leading gap if a wide glyph straddled the left edge, visible byte range).
    pub(super) fn clip(&self, row: usize, column: usize, width: usize) -> (usize, usize, Range<usize>) {
        if let Some(v) = self.visual.get(row).filter(|_| self.wrap.is_some()) {
            let gap = v.indent.min(width);
            let prefix = view::text_prefix(&self.text[v.bytes.clone()], width-gap);
            return (v.line, gap, v.bytes.start..v.bytes.start + prefix.len());
        }
        let line = &self.logical[row];
        let marks = &self.checkpoints[line.checkpoints.clone()];
        let (mut x, mut from) = marks.partition_point(|&(col,_)| col <= column).checked_sub(1)
            .map_or((0, line.bytes.start), |i| marks[i]);
        if x < column {
            for g in self.text[from..line.bytes.end].graphemes(true) {
                from += g.len(); x += g.width();
                if x >= column { break; }
            }
        }
        let gap = x.saturating_sub(column).min(width);
        let prefix = view::text_prefix(&self.text[from..line.bytes.end], width-gap);
        (row, gap, from..from+prefix.len())
    }

    pub(super) fn paint(&self, row: usize, bytes: Range<usize>, mut draw: impl FnMut(&str, Color)) {
        let mut start = bytes.start;
        let base = self.logical[row].color;
        let first = self.inks.partition_point(|i| i.bytes.end <= start);
        for ink in self.inks[first..].iter().take_while(|i| i.bytes.start < bytes.end) {
            if start < ink.bytes.start { draw(&self.text[start..ink.bytes.start], base); }
            let end = ink.bytes.end.min(bytes.end);
            draw(&self.text[start.max(ink.bytes.start)..end], ink.color);
            start = end;
        }
        if start < bytes.end { draw(&self.text[start..bytes.end], base); }
    }
}

// split_inclusive retains CR not paired with LF and preserves the empty final display line.
fn source_lines(s: &str) -> impl Iterator<Item = &str> {
    s.split_inclusive('\n').map(|l| l.strip_suffix("\r\n").or_else(|| l.strip_suffix('\n')).unwrap_or(l))
        .chain((s.is_empty() || s.ends_with('\n')).then_some(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(group: usize, label: &'static str, text: &str) -> Inspector {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "A".into());
        v.entries.push(Entry { group, label: label.into(), tool: None, text: text.into(),
            estimate: Some(text.len().div_ceil(4)), formatted: (group == 5).then_some(Presentation::Message),
            timestamp_ms: None, available: true, truncated: false });
        v.rows = vec![Node::Entry(0)];
        v.row = 0;
        v
    }

    #[test]
    fn metadata_only_category_names_missing_entries_once_and_preserves_available_bytes() {
        let group = runtime::group("system_context").unwrap();
        let mut v = viewer(group, "Protected system block 2", "");
        v.entries[0].available = false;
        for label in ["Compaction summary", "Protected provider metadata", "Protected provider metadata"] {
            v.entries.push(Entry { group, label: label.into(), text: String::new(), tool: None,
                formatted: None, estimate: None, available: false, truncated: false, timestamp_ms: None });
        }
        v.rows[0] = Node::Category(group);
        for tab in [0, 1, 2] {
            let shown = Document::build(&v, tab).text;
            assert_eq!(shown.matches("Metadata only").count(), 1);
            for label in ["Compaction summary", "Protected system block 2", "Protected provider metadata ×2"] {
                assert_eq!(shown.matches(label).count(), 1, "{shown}");
            }
        }
        let mut clipboard = Clipboard::Memory("untouched".into());
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert_eq!(clipboard.paste().unwrap(), "untouched");
        let raw = "my notes  \r\n\tλ\r\n";
        v.entries.push(Entry { group, label: "Context notes".into(), text: raw.into(), tool: None,
            formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        v.set_tab(0);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        term.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0; 4]); }).unwrap();
        let buf = term.backend().buffer();
        let screen: String = (0..20).flat_map(|y| (0..100).map(move |x| buf[(x,y)].symbol())).collect();
        for label in ["my notes", "Metadata only", "Compaction summary", "Protected system block 2", "Protected provider metadata ×2"] {
            assert_eq!(screen.matches(label).count(), 1, "{label}");
        }
        assert_eq!(Document::build(&v, 1).text, "my notes  \n    λ\n");
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert_eq!(clipboard.paste().unwrap().as_bytes(), raw.as_bytes());
        assert_eq!(v.notice, "Partial copy: 1 readable, 4 metadata-only.");
        v.rows.push(Node::Entry(4));
        v.select_tree_row(1);
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert_eq!(clipboard.paste().unwrap().as_bytes(), raw.as_bytes());
        assert_eq!(v.notice, "Copied");
        v.entries[4].truncated = true;
        clipboard.copy("untouched").unwrap();
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert_eq!(clipboard.paste().unwrap(), "untouched");
    }

    #[test]
    fn horizontally_clipped_wide_raw_text_does_not_change_copied_bytes() {
        let raw = format!("{}\t界e\u{301}x  \r\n\n\tlast\x1b[31m\r\n", " ".repeat(256));
        let v = viewer(5, "Task request", &raw);
        let doc = Document::build(&v, 1);
        assert_eq!(doc.line_count(), 4);
        let (_, gap, bytes) = doc.clip(0, 261, 3);
        assert_eq!((gap, &doc.text[bytes]), (1, "e\u{301}x"));
        assert!(doc.numbered);
        assert!(doc.text.contains("    last␛[31m\n"));
        assert_eq!(v.copy_text(false).as_bytes(), raw.as_bytes());
    }

    #[test]
    fn focused_raw_paper_pans_without_changing_tree_or_clipboard_source() {
        use ratatui::{Terminal, backend::TestBackend};
        let raw = format!("1234VISIBLE{}  \r\nlast\n", "x".repeat(96));
        let mut v = viewer(5, "Task request", &raw);
        let mut term = Terminal::new(TestBackend::new(48, 10)).unwrap();
        let mut scene = Scene::default();
        let mut clipboard = Clipboard::Memory(String::new());
        v.focus = 2;
        assert!(!v.working.nowrap);
        v.key(KeyEvent::from(KeyCode::F(8)), &mut clipboard);
        for scrolled in [false, true] {
            v.hits.clear();
            term.draw(|f| {
                let area = f.area();
                v.draw_viewer(f, &mut scene, area, [0;4]);
            }).unwrap();
            let body = v.hits.iter().find(|(_,h)| *h == Hit::Body).unwrap().0;
            let buf = term.backend().buffer();
            let row: String = (body.left()..body.right()).map(|x| buf[(x,body.y+1)].symbol()).collect();
            assert_eq!(row.contains("1234VISIBLE"), !scrolled);
            assert!(row.contains("VISIBLE"));
            if !scrolled { v.key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), &mut clipboard); }
        }
        assert_eq!((v.tab, v.row, v.tree_offset, v.horizontal), (1, 0, 0, 4));
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert!(matches!(clipboard, Clipboard::Memory(text) if text == raw));
    }

    #[test]
    fn formatting_respects_request_markup_and_explicit_fences_only() {
        let src = "# Heading\n- Use `value` and **count**\n```json\n{\"x\":true}\n```\n```rust\nlet n = 3;\n```";
        let v = viewer(5, "Task request", src);
        let mut doc = Document::build(&v, 0);
        assert!(doc.text.contains("Heading\n• Use value and count\n{\n  \"x\": true\n}\nlet n = 3;"));
        for (text, color) in [("\"x\"", KEY), ("true", VALUE), ("let", LILAC), ("value", STRING)] {
            assert!(doc.inks.iter().any(|i| &doc.text[i.bytes.clone()] == text && i.color == color));
        }
        doc.layout(Some(8));
        assert!(doc.height() > doc.line_count());
        let row = doc.visual.iter().position(|v| doc.text[v.bytes.clone()].contains("count")).unwrap();
        let (_,_,r) = doc.clip(row, 0, 8);
        assert!(doc.text[r].contains("count"));
        assert_eq!(v.copy_text(false), src);

        let shell = viewer(6, "Task result", "# Heading\n```json\n{\"x\":true}\n```\n\x1b[2J");
        let output = Document::build(&shell, 0);
        assert!(output.text.contains("# Heading\n```json\n{\"x\":true}\n```\n␛[2J"));
        assert!(output.inks.is_empty());
    }

    #[test]
    fn metadata_wraps_values_beneath_the_value_column() {
        let mut v = viewer(5, "Task request", "Hello");
        v.task = "one two three four five six seven eight nine ten".into();
        let mut doc = Document::build(&v, 2);
        assert!(doc.text.contains("Est. tokens   ~2"));
        assert!(!doc.numbered);
        assert!(doc.text.contains("Capacity %    Unavailable"));
        doc.layout(Some(34));
        let row = doc.visual.iter().position(|v| doc.text[v.bytes.clone()].contains("eight")).unwrap();
        let (_, gap, _) = doc.clip(row, 0, 34);
        assert_eq!(gap, 14);
    }
}
