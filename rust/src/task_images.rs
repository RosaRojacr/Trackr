//! Local image imports shared by authoring surfaces. No persistence or execution.
//!
//! Paste-path extraction ports the anchored/whole-text strategy from OMP's
//! packages/tui/src/prompt/custom-editor.ts, under the MIT License:
//! Copyright (c) 2025 Mario Zechner
//! Copyright (c) 2025-2026 Can Bölük
//! Copyright (c) 2026 Stencil Labs, Inc.
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use std::{fs::OpenOptions, io::Read, path::PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::types::{
    MAX_TASK_IMAGE_BYTES, MAX_TASK_IMAGE_TOTAL_BYTES, MAX_TASK_IMAGES, TaskImage, ValidationError,
};

/// Read one atomic batch of explicit regular local files, in order. Only absolute
/// paths/local file URIs are accepted; `~/` intentionally expands the reading host HOME.
/// Image magic determines MIME type; names/extensions never determine content.
pub fn import_task_image_paths(paths: &[String]) -> Result<Vec<TaskImage>, ValidationError> {
    if paths.is_empty() || paths.len() > MAX_TASK_IMAGES {
        return Err(ValidationError::new(
            "paths must contain 1..=20 image files",
        ));
    }
    let mut images = Vec::with_capacity(paths.len());
    let mut total = 0usize;
    for input in paths {
        let path = local_path(input)?;
        let fail = |error: std::io::Error| {
            ValidationError::new(format!("Cannot read image {path:?}: {error}"))
        };
        // Reject FIFOs/devices before open. O_NONBLOCK also closes the race where
        // an otherwise regular path is replaced by a FIFO between these calls.
        let metadata = std::fs::metadata(&path).map_err(&fail)?;
        if !metadata.is_file() {
            return Err(ValidationError::new(format!(
                "Image {path:?} is not a regular local file"
            )));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(&path).map_err(&fail)?;
        let metadata = file.metadata().map_err(&fail)?;
        if !metadata.is_file() {
            return Err(ValidationError::new(format!(
                "Image {path:?} is not a regular local file"
            )));
        }
        if metadata.len() > MAX_TASK_IMAGE_BYTES as u64 {
            return Err(ValidationError::new(
                "Cannot add image. 10 MiB max per image.",
            ));
        }
        let allowance = MAX_TASK_IMAGE_BYTES.min(MAX_TASK_IMAGE_TOTAL_BYTES - total);
        let mut bytes = Vec::with_capacity((metadata.len() as usize).min(allowance + 1));
        file.take(allowance as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(&fail)?;
        if bytes.len() > MAX_TASK_IMAGE_BYTES {
            return Err(ValidationError::new(
                "Cannot add image. 10 MiB max per image.",
            ));
        }
        total += bytes.len();
        if total > MAX_TASK_IMAGE_TOTAL_BYTES {
            return Err(ValidationError::new(
                "Cannot add image. 32 MiB max memory for image attachments.",
            ));
        }
        let mime_type = image_mime(&bytes).ok_or_else(|| ValidationError::new(format!(
            "Image {path:?} is empty or has unsupported image magic; expected PNG, JPEG, GIF or WebP"
        )))?;
        images.push(TaskImage {
            kind: "image".to_owned(),
            data: STANDARD.encode(&bytes),
            mime_type: mime_type.to_owned(),
        });
    }
    Ok(images)
}

pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn local_path(input: &str) -> Result<PathBuf, ValidationError> {
    if input.trim().is_empty() || input.contains('\0') {
        return Err(ValidationError::new(
            "Image paths must be nonblank and NUL-free",
        ));
    }
    let path = if input
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        decode_file_uri(input)?
    } else {
        if input.contains("://") {
            return Err(ValidationError::new(
                "Image imports accept local files only; URLs are not fetched",
            ));
        }
        input.to_owned()
    };
    if let Some(suffix) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ValidationError::new("Cannot expand ~/ image path: backend HOME is unavailable")
            })?;
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err(ValidationError::new(
                "Cannot expand ~/ image path: backend HOME must be absolute",
            ));
        }
        Ok(home.join(suffix))
    } else if PathBuf::from(&path).is_absolute() {
        Ok(PathBuf::from(path))
    } else {
        Err(ValidationError::new(
            "Image paths must be absolute local paths, ~/ paths or local file:// URIs; relative paths are not accepted",
        ))
    }
}

fn decode_file_uri(input: &str) -> Result<String, ValidationError> {
    let invalid = || {
        ValidationError::new(
            "Image file:// URI must name a local absolute path with valid UTF-8 escapes and no query or fragment",
        )
    };
    let rest = input.get(7..).ok_or_else(invalid)?;
    let path = if rest.starts_with('/') {
        rest
    } else {
        let (host, tail) = rest.split_once('/').ok_or_else(invalid)?;
        if !host.eq_ignore_ascii_case("localhost") {
            return Err(invalid());
        }
        &rest[host.len()..host.len() + 1 + tail.len()]
    };
    if path.contains(['?', '#']) {
        return Err(invalid());
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes
                .next()
                .and_then(|byte| (byte as char).to_digit(16))
                .ok_or_else(invalid)?;
            let low = bytes
                .next()
                .and_then(|byte| (byte as char).to_digit(16))
                .ok_or_else(invalid)?;
            let byte = ((high << 4) | low) as u8;
            // Encoded separators are ambiguous in file URIs, and NUL is never a path.
            if byte == 0 || byte == b'/' || byte == b'\\' {
                return Err(invalid());
            }
            decoded.push(byte);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid())
}

fn explicit_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with("~/")
        || path.starts_with("./")
        || path.starts_with("../")
        || path
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

fn image_extension(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        [
            "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "avif", "heic", "svg",
        ]
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    })
}

fn shell_segments(text: &str) -> Result<Vec<String>, ValidationError> {
    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' && quote != Some('\'') {
            let next = chars
                .next()
                .ok_or_else(|| ValidationError::new("Incomplete shell escape in image path"))?;
            // Inside double quotes, shell only unescapes these special bytes.
            if quote == Some('"') && !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                segment.push('\\');
            }
            if next != '\n' {
                segment.push(next);
            }
        } else if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else {
                segment.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !segment.is_empty() {
                segments.push(std::mem::take(&mut segment));
            }
        } else {
            segment.push(ch);
        }
    }
    if quote.is_some() {
        return Err(ValidationError::new("Unclosed shell quote in image path"));
    }
    if !segment.is_empty() {
        segments.push(segment);
    }
    Ok(segments)
}

/// Recognize only a whole explicit image-path paste/drop, never a path fragment
/// in prose. Shell quoting/escaping and local file URIs are normalized. A single
/// anchored path may contain unescaped spaces (desktop screenshot filenames).
/// Malformed explicit image input errors rather than silently becoming prose.
pub fn parse_image_paths(text: &str) -> Result<Option<Vec<String>>, ValidationError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let candidate = text.trim_start_matches(['\'', '"']);
    if !explicit_path(candidate) {
        if let Ok(segments) = shell_segments(text) {
            if segments.len() == 1 && image_extension(&segments[0]) {
                // An unambiguous bare/relative image filename is not prose, but
                // it cannot acquire an implicit backend cwd or project scope.
                local_path(&segments[0])?;
            }
        }
        return Ok(None);
    }
    let mut segments = shell_segments(text)?;
    for path in &mut segments {
        if path
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
        {
            *path = decode_file_uri(path)?;
        }
    }
    if !segments.is_empty()
        && segments
            .iter()
            .all(|path| explicit_path(path) && image_extension(path))
    {
        if segments.len() > MAX_TASK_IMAGES {
            return Err(ValidationError::new(
                "paths must contain 1..=20 image files",
            ));
        }
        for path in &segments {
            local_path(path)?;
        }
        return Ok(Some(segments));
    }
    if segments.iter().all(|path| explicit_path(path))
        && segments.iter().any(|path| image_extension(path))
    {
        return Err(ValidationError::new(
            "Every dropped image path must have a PNG, JPEG, GIF or WebP extension",
        ));
    }
    // Match OMP's whole-path fallback, refusing a second anchored path. A mixed
    // image drop is an error instead of losing an explicit path as plain text.
    if image_extension(text.trim_end_matches(['\'', '"'])) {
        if text.contains(['\r', '\n']) || segments.iter().skip(1).any(|path| explicit_path(path)) {
            return Err(ValidationError::new(
                "Ambiguous image paths; quote or shell-escape each complete image path",
            ));
        }
        if !text.starts_with(['\'', '"']) && explicit_path(text) {
            let normalized = if text
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
            {
                decode_file_uri(text)?
            } else {
                text.to_owned()
            };
            local_path(&normalized)?;
            return Ok(Some(vec![normalized]));
        }
    }
    Ok(None)
}

/// Read metadata directly from the bounded encoded attachment. Segment offsets
/// skip JPEG metadata and WebP chunks without allocating decoded image buffers
/// or decoding pixels, including when dimensions follow large metadata blocks.
pub fn task_image_dimensions(image: &TaskImage) -> Option<(u32, u32)> {
    if image.kind != "image"
        || image.data.len() % 4 != 0
        || image.data.len() > MAX_TASK_IMAGE_BYTES.div_ceil(3) * 4
    {
        return None;
    }
    let encoded = image.data.as_bytes();
    let padding = if encoded.ends_with(b"==") {
        2
    } else {
        usize::from(encoded.ends_with(b"="))
    };
    let length = encoded.len() / 4 * 3 - padding;
    let header = image_header::<12>(encoded, 0)?;
    let dimensions = match image_mime(&header)? {
        "image/png" if image_header::<8>(encoded, 8)? == *b"\0\0\0\x0dIHDR" => (
            u32::from_be_bytes(image_header::<4>(encoded, 16)?),
            u32::from_be_bytes(image_header::<4>(encoded, 20)?),
        ),
        "image/gif" => (
            u16::from_le_bytes(image_header::<2>(encoded, 6)?) as u32,
            u16::from_le_bytes(image_header::<2>(encoded, 8)?) as u32,
        ),
        "image/jpeg" => jpeg_dimensions(encoded, length)?,
        "image/webp" => webp_dimensions(encoded, length)?,
        _ => return None,
    };
    (dimensions.0 > 0 && dimensions.1 > 0).then_some(dimensions)
}

fn image_header<const N: usize>(encoded: &[u8], offset: usize) -> Option<[u8; N]> {
    let decode = |byte| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut result = [0; N];
    for (index, output) in result.iter_mut().enumerate() {
        let position = offset.checked_add(index)?;
        let part = position % 3;
        let start = position / 3 * 4 + part;
        let first = decode(*encoded.get(start)?)?;
        let second = decode(*encoded.get(start + 1)?)?;
        *output = match part {
            0 => first << 2 | second >> 4,
            1 => (first & 15) << 4 | second >> 2,
            _ => (first & 3) << 6 | second,
        };
    }
    Some(result)
}

fn jpeg_dimensions(encoded: &[u8], length: usize) -> Option<(u32, u32)> {
    let mut offset = 2usize;
    while offset < length {
        if image_header::<1>(encoded, offset)?[0] != 0xff {
            return None;
        }
        while image_header::<1>(encoded, offset)?[0] == 0xff {
            offset += 1;
        }
        let marker = image_header::<1>(encoded, offset)?[0];
        offset += 1;
        if matches!(marker, 0xd9 | 0xda | 0x00) {
            return None;
        }
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let size = u16::from_be_bytes(image_header::<2>(encoded, offset)?) as usize;
        if size < 2 || offset.checked_add(size)? > length {
            return None;
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if size < 8 {
                return None;
            }
            return Some((
                u16::from_be_bytes(image_header::<2>(encoded, offset + 5)?) as u32,
                u16::from_be_bytes(image_header::<2>(encoded, offset + 3)?) as u32,
            ));
        }
        offset = offset.checked_add(size)?;
    }
    None
}

fn webp_dimensions(encoded: &[u8], length: usize) -> Option<(u32, u32)> {
    let mut offset = 12usize;
    let riff_end = (u32::from_le_bytes(image_header::<4>(encoded, 4)?) as usize).checked_add(8)?;
    while offset.checked_add(8)? <= length.min(riff_end) {
        let kind = image_header::<4>(encoded, offset)?;
        let size = u32::from_le_bytes(image_header::<4>(encoded, offset + 4)?) as usize;
        let start = offset + 8;
        let end = start.checked_add(size)?;
        if end > riff_end || end > length {
            return None;
        }
        if kind == *b"VP8X" && size >= 10 {
            let data = image_header::<10>(encoded, start)?;
            let le24 = |b: &[u8]| b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
            return Some((1 + le24(&data[4..7]), 1 + le24(&data[7..10])));
        }
        if kind == *b"VP8L" && size >= 5 {
            let data = image_header::<5>(encoded, start)?;
            if data[0] != 0x2f || data[4] >> 5 != 0 {
                return None;
            }
            let bits = u32::from_le_bytes(data[1..5].try_into().ok()?);
            return Some((1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff)));
        }
        if kind == *b"VP8 " && size >= 10 {
            let data = image_header::<10>(encoded, start)?;
            if data[0] & 1 != 0 || data.get(3..6) != Some(b"\x9d\x01\x2a") {
                return None;
            }
            return Some((
                (u16::from_le_bytes(data[6..8].try_into().ok()?) & 0x3fff) as u32,
                (u16::from_le_bytes(data[8..10].try_into().ok()?) & 0x3fff) as u32,
            ));
        }
        offset = end.checked_add(size & 1)?;
    }
    None
}
