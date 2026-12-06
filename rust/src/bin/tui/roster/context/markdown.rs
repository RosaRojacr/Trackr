//! Small, literal-safe Context Markdown subset. Offsets always name source bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineKind { Emphasis, Strong, Code }

pub(super) struct Inline {
    pub start: usize,
    pub end: usize,
    pub mark: usize,
    pub kind: InlineKind,
}

pub(super) fn heading(line: &str) -> Option<usize> {
    let count = line.bytes().take_while(|&b| b == b'#').count();
    ((1..=6).contains(&count) && line.as_bytes().get(count) == Some(&b' ')).then_some(count + 1)
}

pub(super) fn fence(line: &str) -> Option<(usize, &str)> {
    let line = line.trim_start_matches(' ');
    let count = line.bytes().take_while(|&b| b == b'`').count();
    (count >= 3 && !line[count..].contains('`')).then_some((count, line[count..].trim()))
}

pub(super) fn inline(line: &str) -> impl Iterator<Item = Inline> + '_ {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        while let Some(i) = line[cursor..].find(['*', '`', '\\']) {
            let start = cursor + i;
            let src = &line[start..];
            if src.starts_with('\\') {
                cursor = start + 1 + src[1..].chars().next().map_or(0, char::len_utf8);
                continue;
            }
            let count = src.bytes().take_while(|&b| b == src.as_bytes()[0]).count();
            cursor = start + count;
            let kind = match (src.as_bytes()[0], count) {
                (b'*', 1) => InlineKind::Emphasis,
                (b'*', 2) => InlineKind::Strong,
                (b'`', 1) => InlineKind::Code,
                _ => continue,
            };
            if line[cursor..].starts_with(char::is_whitespace) { continue; }
            let marker = &src[..count];
            for (offset, _) in line[cursor..].match_indices(marker) {
                let end = cursor + offset;
                let escaped = line[..end].bytes().rev().take_while(|&b| b == b'\\').count() % 2 != 0;
                let longer = line.as_bytes().get(end + count) == src.as_bytes().first()
                    || line.as_bytes().get(end.saturating_sub(1)) == src.as_bytes().first();
                if offset == 0 || longer || (kind != InlineKind::Code && escaped) { continue; }
                cursor = end + count;
                return Some(Inline { start, end: cursor, mark: count, kind });
            }
        }
        None
    })
}
