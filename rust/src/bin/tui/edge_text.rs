//! Color-independent glyph tiles for the narrow project-tab clipping strips.
//!
//! Foot's configuration is read once. Point sizes use 96 DPI as the reference;
//! the measured terminal cell rescales that reference for desktop scaling, DPI
//! and terminal zoom. We cannot observe command-line font overrides, Fontconfig
//! substitutions/features or Foot's FreeType hinting; those remain approximate.

use super::super::Metrics;
use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics as TextMetrics, Shaping, Style, SwashCache,
    SwashContent, Weight, Wrap, fontdb,
};
use ratatui::style::Modifier;
use std::{collections::HashMap, env, fs, path::Path};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_TILES: usize = 1024;
const MAX_TILE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum GlyphPixel {
    Mask(u8),
    Color([u8; 4]),
}

pub(super) struct GlyphBitmap {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<GlyphPixel>,
}

#[derive(Clone)]
struct Face {
    family: String,
    size: f32,
    weight: Weight,
    style: Style,
}

impl Face {
    fn parse(pattern: &str, bold: bool, italic: bool) -> Self {
        // Foot's first font is primary; cosmic-text supplies Unicode fallbacks.
        let primary = pattern.split(',').next().unwrap_or("monospace:size=8");
        let mut parts = primary.split(':');
        let family = parts.next().unwrap_or("monospace").trim();
        let mut face = Self {
            family: if family.is_empty() {
                "monospace"
            } else {
                family
            }
            .to_owned(),
            size: 8.0 * 96.0 / 72.0,
            weight: if bold { Weight::BOLD } else { Weight::NORMAL },
            style: if italic { Style::Italic } else { Style::Normal },
        };
        let mut pixel_size = None;
        for part in parts {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "family" => face.family = value.to_owned(),
                "size" => {
                    if let Some(size) = positive(value) {
                        face.size = size * 96.0 / 72.0;
                    }
                }
                "pixelsize" => pixel_size = positive(value),
                "weight" => {
                    face.weight = match value.to_ascii_lowercase().as_str() {
                        "thin" => Weight(100),
                        "extralight" | "ultralight" => Weight(200),
                        "light" => Weight(300),
                        "normal" | "regular" | "book" => Weight::NORMAL,
                        "medium" => Weight(500),
                        "demibold" | "semibold" => Weight(600),
                        "bold" => Weight::BOLD,
                        "extrabold" | "ultrabold" => Weight(800),
                        "black" | "heavy" => Weight(900),
                        _ => face.weight,
                    };
                }
                "slant" => {
                    face.style = match value.to_ascii_lowercase().as_str() {
                        "roman" | "normal" | "0" => Style::Normal,
                        "italic" | "100" => Style::Italic,
                        "oblique" | "110" => Style::Oblique,
                        _ => face.style,
                    };
                }
                _ => {}
            }
        }
        if let Some(size) = pixel_size {
            face.size = size;
        }
        face
    }

    fn resolve(&mut self, system: &FontSystem) -> Option<fontdb::ID> {
        let family = match self.family.as_str() {
            "monospace" => Family::Monospace,
            "sans-serif" => Family::SansSerif,
            "serif" => Family::Serif,
            name => Family::Name(name),
        };
        let id = system.db().query(&fontdb::Query {
            families: &[family, Family::Monospace],
            weight: self.weight,
            style: self.style,
            ..fontdb::Query::default()
        });
        if let Some(name) = id
            .and_then(|id| system.db().face(id))
            .and_then(|face| face.families.first())
        {
            self.family = name.0.clone();
        }
        id
    }
}

fn positive(value: &str) -> Option<f32> {
    value
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn dimension(value: &str) -> Option<f32> {
    let (number, scale) = value
        .strip_suffix("px")
        .map_or((value, 96.0 / 72.0), |v| (v, 1.0));
    number
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|v| v * scale)
}

#[derive(Default)]
struct FootConfig {
    fonts: [Option<String>; 4],
    spacing: f32,
    line_height: Option<f32>,
    x_offset: f32,
    y_offset: f32,
}

impl FootConfig {
    fn load() -> Self {
        let mut config = Self::default();
        let home = env::var_os("XDG_CONFIG_HOME")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".config")));
        let dirs = env::var_os("XDG_CONFIG_DIRS")
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/etc/xdg".into());
        for directory in home.into_iter().chain(env::split_paths(&dirs)) {
            if config.read(&directory.join("foot/foot.ini"), 0) {
                break;
            }
        }
        config
    }

    fn read(&mut self, path: &Path, depth: usize) -> bool {
        if depth >= 8 {
            return false;
        }
        let Ok(contents) = fs::read_to_string(path) else {
            return false;
        };
        let mut main = true;
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                main = line
                    .split_once(']')
                    .is_some_and(|(section, _)| section == "[main");
                continue;
            }
            if !main {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            // Foot permits trailing comments separated from the value by space.
            let value = value
                .split(" #")
                .next()
                .unwrap_or(value)
                .trim()
                .trim_matches('"');
            match key.trim() {
                "font" => self.fonts[0] = Some(value.to_owned()),
                "font-bold" => self.fonts[1] = Some(value.to_owned()),
                "font-italic" => self.fonts[2] = Some(value.to_owned()),
                "font-bold-italic" => self.fonts[3] = Some(value.to_owned()),
                "letter-spacing" => self.spacing = dimension(value).unwrap_or(self.spacing),
                "line-height" => self.line_height = dimension(value).filter(|v| *v > 0.0),
                "horizontal-letter-offset" => {
                    self.x_offset = dimension(value).unwrap_or(self.x_offset)
                }
                "vertical-letter-offset" => {
                    self.y_offset = dimension(value).unwrap_or(self.y_offset)
                }
                "include" => {
                    if let Some(relative) = value.strip_prefix("~/") {
                        if let Some(home) = env::var_os("HOME") {
                            self.read(&Path::new(&home).join(relative), depth + 1);
                        }
                    } else if Path::new(value).is_absolute() {
                        self.read(Path::new(value), depth + 1);
                    }
                }
                _ => {}
            }
        }
        true
    }
}

pub(super) struct EdgeText {
    faces: [Face; 4],
    buffer: Buffer,
    config: FootConfig,
    advance: f32,
    ascent: f32,
    descent: f32,
    // A borrowed str lookup avoids constructing an owned text key on hits.
    tiles: HashMap<(Metrics, u8, u16, u8, (usize, usize)), HashMap<String, GlyphBitmap>>,
    tile_count: usize,
    tile_bytes: usize,
}

impl EdgeText {
    pub(super) fn new(system: &mut FontSystem) -> Self {
        let config = FootConfig::load();
        let regular = config.fonts[0].as_deref().unwrap_or("monospace:size=8");
        let mut faces = std::array::from_fn(|index| {
            let pattern = config.fonts[index].as_deref().unwrap_or(regular);
            // An explicitly identical font disables Foot's automatic bold/italic.
            let automatic = index != 0 && config.fonts[index].as_deref() != Some(regular);
            Face::parse(
                pattern,
                automatic && index & 1 != 0,
                automatic && index & 2 != 0,
            )
        });
        let mut advance = 0.6;
        let mut ascent = 0.8;
        let mut descent = 0.2;
        for (index, face) in faces.iter_mut().enumerate() {
            let id = face.resolve(system);
            if index != 0 {
                continue;
            }
            if let Some(font) = id.and_then(|id| system.get_font(id)) {
                let face = font.rustybuzz();
                let em = face.units_per_em() as f32;
                ascent = face.ascender() as f32 / em;
                descent = -(face.descender() as f32) / em;
                if let Some(width) = face
                    .glyph_index('M')
                    .and_then(|id| face.glyph_hor_advance(id))
                {
                    advance = width as f32 / em;
                }
            }
        }
        let mut buffer = Buffer::new(system, TextMetrics::new(faces[0].size, faces[0].size * 1.5));
        buffer.set_wrap(system, Wrap::None);
        buffer.set_size(system, None, None);
        Self {
            faces,
            buffer,
            config,
            advance,
            ascent,
            descent,
            tiles: HashMap::new(),
            tile_count: 0,
            tile_bytes: 0,
        }
    }

    pub(super) fn primary_family(&self) -> &str {
        &self.faces[0].family
    }

    pub(super) fn glyph(
        &mut self,
        system: &mut FontSystem,
        swash: &mut SwashCache,
        text: &str,
        metrics: Metrics,
        modifiers: Modifier,
    ) -> &GlyphBitmap {
        self.scaled_glyph(
            system,
            swash,
            text,
            metrics,
            modifiers,
            100,
            100,
            (usize::MAX, usize::MAX),
        )
    }

    pub(super) fn scaled_glyph(
        &mut self,
        system: &mut FontSystem,
        swash: &mut SwashCache,
        text: &str,
        metrics: Metrics,
        modifiers: Modifier,
        scale_percent: u16,
        advance_percent: u8,
        bounds: (usize, usize),
    ) -> &GlyphBitmap {
        let style = u8::from(modifiers.contains(Modifier::BOLD))
            | (u8::from(modifiers.contains(Modifier::ITALIC)) << 1);
        let key = (metrics, style, scale_percent, advance_percent, bounds);
        if !self
            .tiles
            .get(&key)
            .is_some_and(|tiles| tiles.contains_key(text))
        {
            let tile = self.rasterize(
                system,
                swash,
                text,
                metrics,
                style as usize,
                scale_percent,
                advance_percent,
                bounds,
            );
            let bytes = tile.pixels.len() * std::mem::size_of::<GlyphPixel>() + text.len();
            if self.tile_count >= MAX_TILES
                || self.tile_bytes.saturating_add(bytes) > MAX_TILE_BYTES
            {
                self.tiles.clear();
                self.tile_count = 0;
                self.tile_bytes = 0;
            }
            self.tiles
                .entry(key)
                .or_default()
                .insert(text.to_owned(), tile);
            self.tile_count += 1;
            self.tile_bytes += bytes;
        }
        &self.tiles[&key][text]
    }

    fn rasterize(
        &mut self,
        system: &mut FontSystem,
        swash: &mut SwashCache,
        text: &str,
        metrics: Metrics,
        style: usize,
        scale_percent: u16,
        advance_percent: u8,
        bounds: (usize, usize),
    ) -> GlyphBitmap {
        let text_scale = f32::from(scale_percent) / 100.0;
        let natural_slot = metrics.width as f32 * text_scale;
        let cell_width = natural_slot * f32::from(advance_percent) / 100.0;
        // Tracking changes origins, not glyph size. Allow the final glyph
        // its natural extent rather than clipping it to its tighter advance.
        let width = (((text.width().max(1) - 1) as f32 * cell_width + natural_slot).ceil() as usize).min(bounds.0);
        let height = ((metrics.height as f32 * text_scale).ceil() as usize).min(bounds.1);
        let mut tile = GlyphBitmap {
            width,
            height,
            pixels: vec![GlyphPixel::Mask(0); width * height],
        };
        let regular = &self.faces[0];
        // Foot rounds its primary cell advance to whole pixels. Use that cell,
        // not a fixed fraction of row height (which changes with line-height).
        let nominal_width = (regular.size * self.advance + self.config.spacing)
            .round()
            .max(1.0);
        let scale = self
            .config
            .line_height
            .map_or(metrics.width as f32 / nominal_width, |height| {
                metrics.height as f32 / height.round().max(1.0)
            })
            * text_scale;
        let face = &self.faces[style];
        let size = face.size * scale;
        let ascent = (self.ascent * regular.size * scale).ceil();
        let descent = (self.descent * regular.size * scale).ceil();
        let baseline = ascent
            + ((height as f32 - ascent - descent) * 0.5).floor()
            + (self.config.y_offset * scale).round();
        self.buffer
            .set_metrics(system, TextMetrics::new(size, height as f32));
        let attrs = Attrs::new()
            .family(Family::Name(&face.family))
            .weight(face.weight)
            .style(face.style);
        self.buffer
            .set_text(system, text, &attrs, Shaping::Advanced);
        self.buffer.shape_until_scroll(system, false);
        let mut columns = Vec::new();
        let mut column = 0;
        for (start, grapheme) in text.grapheme_indices(true) {
            columns.push((start, column));
            column += grapheme.width();
        }
        for run in self.buffer.layout_runs() {
            let mut clusters: HashMap<usize, (f32, f32, usize)> = HashMap::new();
            for glyph in run.glyphs {
                clusters
                    .entry(glyph.start)
                    .and_modify(|(left, advance, end)| {
                        *left = left.min(glyph.x);
                        *advance += glyph.w;
                        *end = (*end).max(glyph.end);
                    })
                    .or_insert((glyph.x, glyph.w, glyph.end));
            }
            for glyph in run.glyphs {
                let at = columns
                    .partition_point(|(start, _)| *start <= glyph.start)
                    .saturating_sub(1);
                let column = columns.get(at).map_or(0, |(_, column)| *column);
                let (left, advance, end) = clusters[&glyph.start];
                let slots = text[glyph.start..end].width().max(1) as f32 * natural_slot;
                let fit = (slots / advance.max(f32::EPSILON)).min(1.0);
                let mut positioned = glyph.clone();
                positioned.font_size *= fit;
                positioned.x = column as f32 * cell_width
                    + (glyph.x - left) * fit
                    + (self.config.x_offset * scale).round();
                positioned.y *= fit;
                let physical = positioned.physical((0.0, baseline), 1.0);
                let Some(image) = swash.get_image(system, physical.cache_key) else {
                    continue;
                };
                let left = physical.x + image.placement.left;
                let top = physical.y - image.placement.top;
                for y in 0..image.placement.height as usize {
                    let target_y = top + y as i32;
                    if target_y < 0 || target_y >= height as i32 {
                        continue;
                    }
                    for x in 0..image.placement.width as usize {
                        let target_x = left + x as i32;
                        if target_x < 0 || target_x >= width as i32 {
                            continue;
                        }
                        let at = y * image.placement.width as usize + x;
                        let pixel = match image.content {
                            SwashContent::Mask => GlyphPixel::Mask(image.data[at]),
                            SwashContent::SubpixelMask => {
                                let at = at * 4;
                                GlyphPixel::Mask(
                                    image.data[at]
                                        .max(image.data[at + 1])
                                        .max(image.data[at + 2]),
                                )
                            }
                            SwashContent::Color => {
                                let at = at * 4;
                                GlyphPixel::Color([
                                    image.data[at],
                                    image.data[at + 1],
                                    image.data[at + 2],
                                    image.data[at + 3],
                                ])
                            }
                        };
                        let target =
                            &mut tile.pixels[target_y as usize * width + target_x as usize];
                        overlay(target, pixel);
                    }
                }
            }
        }
        tile
    }
}

fn overlay(target: &mut GlyphPixel, source: GlyphPixel) {
    match (source, *target) {
        (GlyphPixel::Mask(0), _) | (GlyphPixel::Color([_, _, _, 0]), _) => {}
        (GlyphPixel::Mask(alpha), GlyphPixel::Mask(previous)) => {
            *target = GlyphPixel::Mask(
                (u32::from(alpha) + (u32::from(previous) * (255 - u32::from(alpha)) + 127) / 255)
                    as u8,
            );
        }
        (GlyphPixel::Color(source), GlyphPixel::Color(previous)) => {
            let alpha = u32::from(source[3]);
            let remainder = (u32::from(previous[3]) * (255 - alpha) + 127) / 255;
            let combined = alpha + remainder;
            let mut color = [0; 4];
            for channel in 0..3 {
                color[channel] = ((u32::from(source[channel]) * alpha
                    + u32::from(previous[channel]) * remainder
                    + combined / 2)
                    / combined) as u8;
            }
            color[3] = combined as u8;
            *target = GlyphPixel::Color(color);
        }
        // A single pixel cannot hold both an untinted mask and intrinsic color.
        // Preserve emoji color where a monochrome fallback mark overlaps it.
        (GlyphPixel::Mask(_), GlyphPixel::Color(_)) => {}
        _ => *target = source,
    }
}
