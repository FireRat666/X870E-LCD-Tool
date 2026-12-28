//! Bitmap fonts: the form all renderers use. Outline fonts are turned into one.

use std::collections::{BTreeMap, HashMap};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use image::GrayImage;
use serde::{Deserialize, Serialize};

use crate::roles::FontRole;
use crate::{AssetError, Result};

/// Largest font, glyph and table sizes accepted from a file.
const MAX_FONT_HEIGHT: u32 = 1024;
const MAX_GLYPH_SIDE: u32 = 1024;
/// All glyphs of a font together: they can overlap in the atlas, so its size is no limit.
const MAX_FONT_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_GLYPHS: usize = 20_000;
const MAX_KERNING: usize = 200_000;

/// Unit symbols the firmware's fonts draw as one small glyph, with the text they show.
/// 0x218A to 0x218F are ASUS's own use of the code points.
const UNITS: [(u32, &str); 13] = [
    (0x2103, "\u{b0}C"),
    (0x218A, "V"),
    (0x218B, "FPS"),
    (0x218C, "RPM"),
    (0x218D, "L/M"),
    (0x218F, "W"),
    (0x3383, "mA"),
    (0x3386, "MB"),
    (0x3390, "Hz"),
    (0x3391, "KHz"),
    (0x3392, "MHz"),
    (0x3393, "GHz"),
    (0x33B7, "mV"),
];
/// Height of the capital letters of a unit symbol, as part of the font's own.
const UNIT_SCALE: f32 = 0.47;

/// One character: `coverage` has `width * height` bytes, 0 transparent to 255 opaque.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Glyph {
    pub width: u32,
    pub height: u32,
    /// Rows from the baseline up to the glyph's first row.
    pub top: i32,
    /// Columns from the pen position to the glyph's first column.
    pub left: i32,
    pub advance: i32,
    pub coverage: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BitmapFont {
    pub height: u32,
    pub baseline: u32,
    /// Character drawn for one the font does not have.
    pub fallback: u32,
    pub glyphs: BTreeMap<u32, Glyph>,
    /// Extra advance between (first, second).
    pub kerning: HashMap<(u32, u32), i32>,
}

/// File form of a bitmap font: metrics, with the glyphs in one PNG ("atlas").
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontFile {
    pub height: u32,
    pub baseline: u32,
    pub fallback: u32,
    /// Path of the atlas in the pack. Its grey level (or alpha, if it has one) is the
    /// coverage of the glyph.
    pub atlas: String,
    pub glyphs: Vec<GlyphEntry>,
    #[serde(default)]
    pub kerning: Vec<KerningEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlyphEntry {
    pub code: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub top: i32,
    pub left: i32,
    pub advance: i32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KerningEntry {
    pub first: u32,
    pub second: u32,
    pub distance: i32,
}

impl BitmapFont {
    /// The glyph drawn for `code`: its own or the fallback character's.
    pub fn glyph(&self, code: u32) -> Option<(u32, &Glyph)> {
        // ConstFont::getGlyph (touchgfx_lib/ConstFont.cpp:16)
        [code, self.fallback]
            .into_iter()
            .find_map(|c| self.glyphs.get(&c).map(|g| (c, g)))
    }

    /// Calls `draw(x, glyph)` for each character, x being the pen position from the start
    /// of the text, and returns the width of the text (LCD::stringWidth and
    /// LCD::drawStringInternal, touchgfx_lib/LCD.cpp:335 and :380).
    pub fn layout<'a>(&'a self, text: &[u32], mut draw: impl FnMut(i32, &'a Glyph)) -> i32 {
        let mut x = 0i32;
        let mut previous = None;
        for &code in text {
            let Some((code, glyph)) = self.glyph(code) else { continue };
            if let Some(previous) = previous {
                let kerning = self.kerning.get(&(previous, code)).copied().unwrap_or(0);
                x = x.saturating_add(kerning);
            }
            draw(x, glyph);
            x = x.saturating_add(glyph.advance);
            previous = Some(code);
        }
        x
    }

    pub fn text_width(&self, text: &[u32]) -> i32 {
        self.layout(text, |_, _| {})
    }

    /// What `scaled` would make: the longest side of a glyph, and the pixels of all together.
    pub fn scaled_size(&self, num: u32, den: u32) -> (u64, u64) {
        let (num, den) = (u64::from(num.clamp(1, 1024)), u64::from(den.clamp(1, 1024)));
        let side = |v: u32| (u64::from(v) * num).div_ceil(den);
        self.glyphs.values().map(|g| (side(g.width), side(g.height))).fold((0, 0), |(longest, pixels), (w, h)| {
            (longest.max(w).max(h), pixels.saturating_add(w.saturating_mul(h)))
        })
    }

    /// The font at another size: `num / den` of its own.
    pub fn scaled(&self, num: u32, den: u32) -> Self {
        let (num, den) = (num.clamp(1, 1024), den.clamp(1, 1024));
        let side = |v: u32| (v * num).div_ceil(den);
        let offset = |v: i32| (v * num as i32 + den as i32 / 2).div_euclid(den as i32);
        let glyph = |g: &Glyph| {
            let (width, height) = (side(g.width), side(g.height));
            let source = GrayImage::from_raw(g.width, g.height, g.coverage.clone());
            let coverage = match source {
                Some(source) if g.width > 0 && g.height > 0 => {
                    let filter = image::imageops::FilterType::Triangle;
                    image::imageops::resize(&source, width, height, filter).into_raw()
                }
                _ => Vec::new(),
            };
            let (top, left, advance) = (offset(g.top), offset(g.left), offset(g.advance));
            Glyph { width, height, top, left, advance, coverage }
        };
        Self {
            height: side(self.height),
            baseline: offset(self.baseline as i32) as u32,
            fallback: self.fallback,
            glyphs: self.glyphs.iter().map(|(&code, g)| (code, glyph(g))).collect(),
            kerning: self.kerning.iter().map(|(&pair, &d)| (pair, offset(d))).collect(),
        }
    }

    /// Packs the glyphs into an atlas. `atlas` is the path the file form names.
    pub fn to_file(&self, atlas: &str) -> (FontFile, GrayImage) {
        const GAP: u32 = 1;
        let widest = self.glyphs.values().map(|g| g.width).max().unwrap_or(0);
        let atlas_width = (widest + 2 * GAP).max(1024);
        let (mut x, mut y, mut row) = (GAP, GAP, 0);
        let mut glyphs = Vec::with_capacity(self.glyphs.len());
        for (&code, g) in &self.glyphs {
            if x + g.width + GAP > atlas_width {
                x = GAP;
                y += row + GAP;
                row = 0;
            }
            glyphs.push(GlyphEntry {
                code,
                x,
                y,
                w: g.width,
                h: g.height,
                top: g.top,
                left: g.left,
                advance: g.advance,
            });
            x += g.width + GAP;
            row = row.max(g.height);
        }
        let mut image = GrayImage::new(atlas_width, y + row + GAP);
        for (entry, g) in glyphs.iter().zip(self.glyphs.values()) {
            for (i, &c) in g.coverage.iter().enumerate() {
                let i = i as u32;
                image.put_pixel(entry.x + i % g.width, entry.y + i / g.width, image::Luma([c]));
            }
        }
        let mut kerning: Vec<_> = self
            .kerning
            .iter()
            .map(|(&(first, second), &distance)| KerningEntry { first, second, distance })
            .collect();
        kerning.sort_by_key(|k| (k.second, k.first));
        let file = FontFile {
            height: self.height,
            baseline: self.baseline,
            fallback: self.fallback,
            atlas: atlas.to_string(),
            glyphs,
            kerning,
        };
        (file, image)
    }

    /// Builds the font from its file form, checking every number.
    pub fn from_file(file: &FontFile, atlas: &image::DynamicImage) -> Result<Self> {
        let error = |text: String| Err(AssetError::Font(text));
        if file.height == 0 || file.height > MAX_FONT_HEIGHT || file.baseline > file.height {
            return error(format!("height {} / baseline {}", file.height, file.baseline));
        }
        if file.glyphs.is_empty() || file.glyphs.len() > MAX_GLYPHS {
            return error(format!("{} glyphs", file.glyphs.len()));
        }
        if file.kerning.len() > MAX_KERNING {
            return error(format!("{} kerning pairs", file.kerning.len()));
        }
        let coverage: GrayImage = if atlas.color().has_alpha() {
            let rgba = atlas.to_rgba8();
            GrayImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                image::Luma([rgba.get_pixel(x, y)[3]])
            })
        } else {
            atlas.to_luma8()
        };
        let in_range = |v: i32| v.unsigned_abs() <= 2 * MAX_GLYPH_SIDE;
        let area = |g: &GlyphEntry| u64::from(g.w) * u64::from(g.h);
        let pixels = file.glyphs.iter().map(area).fold(0, u64::saturating_add);
        if pixels > MAX_FONT_PIXELS {
            return error(format!("its glyphs have {pixels} pixels, the limit is {MAX_FONT_PIXELS}"));
        }
        let mut glyphs = BTreeMap::new();
        for g in &file.glyphs {
            let fits = g.w <= MAX_GLYPH_SIDE
                && g.h <= MAX_GLYPH_SIDE
                && g.x.checked_add(g.w).is_some_and(|r| r <= coverage.width())
                && g.y.checked_add(g.h).is_some_and(|b| b <= coverage.height());
            if !fits || !in_range(g.top) || !in_range(g.left) || !in_range(g.advance) {
                return error(format!("glyph {:#06x} is out of range", g.code));
            }
            let mut pixels = Vec::with_capacity((g.w * g.h) as usize);
            for y in g.y..g.y + g.h {
                for x in g.x..g.x + g.w {
                    pixels.push(coverage.get_pixel(x, y)[0]);
                }
            }
            let glyph = Glyph {
                width: g.w,
                height: g.h,
                top: g.top,
                left: g.left,
                advance: g.advance,
                coverage: pixels,
            };
            if glyphs.insert(g.code, glyph).is_some() {
                return error(format!("glyph {:#06x} is there twice", g.code));
            }
        }
        if let Some(k) = file.kerning.iter().find(|k| !in_range(k.distance)) {
            return error(format!("kerning distance {}", k.distance));
        }
        Ok(Self {
            height: file.height,
            baseline: file.baseline,
            fallback: file.fallback,
            glyphs,
            kerning: file.kerning.iter().map(|k| ((k.first, k.second), k.distance)).collect(),
        })
    }

    /// Renders a TTF/OTF font for a role, at the size where its capitals are as high as
    /// the role's. With `fit_width` its characters are also stretched to the width of the
    /// role's digits and spaced by their own shape: the stand-in for the firmware's fonts.
    pub fn from_outline(data: &[u8], role: &FontRole, fit_width: bool) -> Result<Self> {
        let font = FontRef::try_from_slice(data).map_err(|e| AssetError::Font(e.to_string()))?;
        let probe = PxScale::from(1000.0);
        let bounds = |c: char| {
            font.outline_glyph(font.glyph_id(c).with_scale(probe)).map(|g| g.px_bounds())
        };
        let cap = bounds('E').or_else(|| bounds('0')).map(|b| -b.min.y).unwrap_or(0.0);
        if cap < 1.0 {
            return Err(AssetError::Font("it has neither an E nor a 0".to_string()));
        }
        let y = 1000.0 * role.cap_height as f32 / cap;
        // Space on each side of a fitted character.
        let bearing = role.digit_advance as f32 * 0.06;
        let mut x = y;
        if fit_width {
            if let Some(zero) = bounds('0') {
                x = 1000.0 * (role.digit_advance as f32 - 2.0 * bearing) / zero.width().max(1.0);
            }
        }
        let scale = PxScale { x, y };
        let bearing = fit_width.then_some(bearing);
        let mut glyphs = BTreeMap::new();
        let mut budget = MAX_FONT_PIXELS;
        for code in (0x20..0x7F).chain(0xA0..0x180) {
            let Some(c) = char::from_u32(code) else { continue };
            if font.glyph_id(c).0 == 0 {
                continue;
            }
            let glyph = if c == ' ' && fit_width {
                Glyph { advance: role.digit_advance as i32 / 2, ..Glyph::default() }
            } else {
                rasterize(&font, &c.to_string(), scale, bearing, &mut budget)?
            };
            glyphs.insert(code, glyph);
        }
        let small = PxScale { x: x * UNIT_SCALE, y: y * UNIT_SCALE };
        for (code, text) in UNITS {
            let bearing = bearing.map(|b| b * UNIT_SCALE);
            glyphs.insert(code, rasterize(&font, text, small, bearing, &mut budget)?);
        }
        Ok(Self {
            height: role.height,
            baseline: role.baseline,
            fallback: '?' as u32,
            glyphs,
            kerning: HashMap::new(),
        })
    }
}

/// Draws a short text as one glyph. `bearing`: replaces the font's own spacing. `budget`: how
/// many pixels the font may still draw.
fn rasterize(
    font: &FontRef,
    text: &str,
    scale: PxScale,
    bearing: Option<f32>,
    budget: &mut u64,
) -> Result<Glyph> {
    let scaled = font.as_scaled(scale);
    let mut pen = 0.0f32;
    let mut parts = Vec::new();
    for c in text.chars() {
        let id = font.glyph_id(c);
        let outline = font.outline_glyph(id.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0)));
        let (offset, advance) = match (&outline, bearing) {
            (Some(o), Some(b)) => {
                let bounds = o.px_bounds();
                (b - bounds.min.x, bounds.width() + 2.0 * b)
            }
            _ => (0.0, scaled.h_advance(id)),
        };
        if let Some(o) = outline {
            // Drawing needs memory for the whole outline, and a font can ask for any size.
            let bounds = o.px_bounds();
            let side = 0.0..=MAX_GLYPH_SIDE as f32;
            if !side.contains(&bounds.width()) || !side.contains(&bounds.height()) {
                return Err(AssetError::Font(format!(
                    "the character {c:?} is drawn with {} x {} pixels, the limit is {MAX_GLYPH_SIDE}",
                    bounds.width(),
                    bounds.height()
                )));
            }
            let pixels = bounds.width() as u64 * bounds.height() as u64;
            *budget = budget.checked_sub(pixels).ok_or_else(|| {
                AssetError::Font(format!("its characters need more than {MAX_FONT_PIXELS} pixels"))
            })?;
            parts.push(((pen + offset).round() as i32, o));
        }
        pen += advance;
    }
    let mut glyph = Glyph { advance: pen.round() as i32, ..Glyph::default() };
    let edge = |f: fn(ab_glyph::Rect) -> f32| parts.iter().map(move |(x, o)| (*x, f(o.px_bounds()) as i32));
    let left = edge(|b| b.min.x).map(|(x, v)| x + v).min().unwrap_or(0);
    let right = edge(|b| b.max.x).map(|(x, v)| x + v).max().unwrap_or(0);
    let top = edge(|b| b.min.y).map(|(_, v)| v).min().unwrap_or(0);
    let bottom = edge(|b| b.max.y).map(|(_, v)| v).max().unwrap_or(0);
    // Several characters side by side; more than this is not text for this panel.
    let side = |v: i32| (v.max(0) as u32).min(MAX_GLYPH_SIDE);
    glyph.width = side(right - left);
    glyph.height = side(bottom - top);
    glyph.left = left;
    glyph.top = -top;
    glyph.coverage = vec![0; (glyph.width * glyph.height) as usize];
    for (x, o) in &parts {
        let bounds = o.px_bounds();
        let (dx, dy) = (x + bounds.min.x as i32 - left, bounds.min.y as i32 - top);
        o.draw(|px, py, c| {
            let (px, py) = (px as i32 + dx, py as i32 + dy);
            if px >= 0 && py >= 0 && (px as u32) < glyph.width && (py as u32) < glyph.height {
                let i = py as usize * glyph.width as usize + px as usize;
                glyph.coverage[i] = glyph.coverage[i].max((c.clamp(0.0, 1.0) * 255.0) as u8);
            }
        });
    }
    Ok(glyph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::FONT_ROLES;

    #[test]
    fn an_outline_that_would_need_too_much_memory_is_refused() {
        let font = epaint_default_fonts::HACK_REGULAR;
        assert!(BitmapFont::from_outline(font, &FONT_ROLES[0], false).is_ok());
        // Each character is too large; all of them together are
        for (cap_height, words) in [(5000, "is drawn with"), (600, "need more than")] {
            let role = FontRole { cap_height, ..FONT_ROLES[0] };
            let error = BitmapFont::from_outline(font, &role, false).unwrap_err().to_string();
            assert!(error.contains(words), "{error}");
        }
    }
}
