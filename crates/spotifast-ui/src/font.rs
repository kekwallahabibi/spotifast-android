//! Embedded Figtree (Regular & Bold) baked from TrueType outlines into
//! per-DPI anti-aliased glyph atlases on demand (zero disk I/O, zero external
//! crates).
//!
//! Each density bucket ([`AtlasBucket`]) rasterizes both faces at an em height
//! large enough that UI text up through titles is minified rather than
//! upscaled at that density, packing glyphs into one RGBA texture
//! ([`ATLAS_TEXTURE_ID`], id 1) with at least 2 px padding between cells so
//! bilinear filtering never bleeds neighbours. Only the bucket matching the
//! active display density is built, and each bucket is cached once in a
//! `OnceLock`. Glyph metrics stay in logical UI pixels (scale 1.0) across all
//! buckets, so layout never shifts when density changes.

use std::sync::OnceLock;

use spotifast_codec::image::RgbaImage;

use crate::draw_list::{DrawCmd, DrawList};
use crate::ttf::{self, TrueTypeFont};

/// Texture registry id reserved for the glyph atlas.
pub const ATLAS_TEXTURE_ID: u32 = 1;
/// Line height at scale 1.0.
pub const LINE_HEIGHT: f32 = 16.0;
/// Figtree `OS/2.sCapHeight` (700/1000 em) mapped into `LINE_HEIGHT` (1200 units):
/// `700 / 1200 * 16.0`. Shared by header/empty-state vertical alignment.
const CAP_HEIGHT_UI: f32 = 9.333_333;
/// Blank space from the line box top to cap-top for Figtree (`(950 - 700) / 1200 * 16.0`).
const CAP_TOP_OFFSET_UI: f32 = 3.333_333;
/// Distance from baseline to descender bottom for Figtree (`250 / 1200 * 16.0`).
const DESCENT_UI: f32 = 3.333_333;

/// Maximum atlas height allowed for any bucket (GLES 2.0/3.0 safe minimum).
const MAX_ATLAS_HEIGHT: u32 = 2048;
/// Transparent gutter between packed glyphs, in texels.
const PADDING: u32 = 2;

/// Discrete density buckets for glyph atlas rasterization.
///
/// Picking a bucket instead of a continuous key prevents per-frame or
/// jitter-triggered regeneration while keeping text sharp at phone densities
/// (e.g. Pixel 9a ~2.625x) without allocating huge textures on low-DPI hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtlasBucket {
    /// `dpi <= 1.5` (headless 1.35x, mdpi/hdpi): 36 px em in a 1024-wide atlas.
    Standard,
    /// `1.5 < dpi <= 2.25` (xhdpi / 2x): 56 px em in a 1024-wide atlas.
    High,
    /// `dpi > 2.25` (xxhdpi / Pixel 9a 2.625x / xxxhdpi): 80 px em in a 2048-wide atlas.
    XHigh,
}

impl AtlasBucket {
    /// Chooses the atlas bucket for a display density scale factor.
    pub fn for_dpi(dpi: f32) -> Self {
        let dpi = if dpi.is_finite() { dpi } else { 1.0 };
        if dpi <= 1.5 {
            Self::Standard
        } else if dpi <= 2.25 {
            Self::High
        } else {
            Self::XHigh
        }
    }

    /// Rasterized em height in texels for this bucket.
    ///
    /// Sized so title text (`scale = 1.9`, `em_ui = 13.33 dp`) is minified at
    /// the bucket's representative density (Pixel-class 2.625x in [`Self::XHigh`]).
    /// Exact bucket maxima can upscale slightly: up to ~5% in [`Self::Standard`]
    /// and [`Self::High`], and [`Self::XHigh`] covers `dpi <= 3.15x` for titles
    /// (`<= 2.7x` for the largest 2.2x UI text) before upscaling.
    pub const fn em_px(self) -> f32 {
        match self {
            Self::Standard => 36.0,
            Self::High => 56.0,
            Self::XHigh => 80.0,
        }
    }

    /// Atlas texture width in texels for this bucket.
    const fn atlas_width(self) -> u32 {
        match self {
            Self::Standard => 1024,
            Self::High => 1024,
            Self::XHigh => 2048,
        }
    }
}

const REGULAR_TTF: &[u8] = include_bytes!("../assets/fonts/Figtree-Regular.ttf");
const BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/Figtree-Bold.ttf");

/// Extra punctuation beyond ASCII + Latin-1 that the UI wants to render.
const EXTRA_CHARS: [char; 5] = ['–', '—', '’', '•', '…'];

/// One baked glyph: atlas UV rect plus metrics in UI pixels at scale 1.0.
#[derive(Clone, Copy, Default)]
struct Glyph {
    uv: (f32, f32, f32, f32),
    /// Pen-to-bitmap left bearing.
    x_off: f32,
    /// Line-top-to-bitmap top offset.
    y_off: f32,
    /// Bitmap width.
    w: f32,
    /// Bitmap height.
    h: f32,
    /// Horizontal pen advance.
    advance: f32,
}

/// One font face: glyphs sorted by code point.
struct Face {
    glyphs: Vec<(u32, Glyph)>,
}

impl Face {
    fn glyph(&self, ch: char) -> Option<&Glyph> {
        let code = ch as u32;
        self.glyphs
            .binary_search_by_key(&code, |&(c, _)| c)
            .ok()
            .map(|index| &self.glyphs[index].1)
    }
}

/// The single shared atlas texture and the per-face glyph tables.
struct Atlas {
    image: RgbaImage,
    regular: Face,
    bold: Face,
}

impl Atlas {
    fn face(&self, bold: bool) -> &Face {
        if bold {
            &self.bold
        } else {
            &self.regular
        }
    }
}

/// A rasterized glyph waiting to be packed into the atlas.
struct PendingGlyph {
    face: usize,
    slot: usize,
    raster: ttf::RasterGlyph,
}

/// Every character the atlas contains, sorted and deduplicated.
fn charset() -> Vec<char> {
    let mut chars: Vec<char> = (32u32..=126)
        .chain(0xA0..=0xFF)
        .filter_map(char::from_u32)
        .collect();
    chars.extend(EXTRA_CHARS);
    chars.sort_unstable();
    chars.dedup();
    chars
}

/// Advance widths per face in UI pixels, sorted by code point.
///
/// Bucket-independent: measuring text only needs pen advances, so it must
/// never rasterize a glyph atlas.
fn build_advances() -> [Face; 2] {
    let charset = charset();
    let mut faces = [Face { glyphs: Vec::new() }, Face { glyphs: Vec::new() }];
    for (face_index, bytes) in [REGULAR_TTF, BOLD_TTF].into_iter().enumerate() {
        let font = TrueTypeFont::parse(bytes).expect("embedded Figtree parses");
        let upem = f32::from(font.units_per_em());
        let line_units = font.line_units() as f32;
        // Em size in UI pixels such that one line is exactly LINE_HEIGHT.
        let em_ui = if line_units > 0.0 {
            LINE_HEIGHT * upem / line_units
        } else {
            LINE_HEIGHT
        };
        let ui_scale = em_ui / upem;
        for &ch in &charset {
            let mut gid = font.glyph_index(ch);
            if gid == 0 {
                gid = font.glyph_index('?');
            }
            faces[face_index].glyphs.push((
                ch as u32,
                Glyph {
                    advance: f32::from(font.advance_width(gid)) * ui_scale,
                    ..Glyph::default()
                },
            ));
        }
    }
    faces
}

fn advances() -> &'static [Face; 2] {
    static ADVANCES: OnceLock<[Face; 2]> = OnceLock::new();
    ADVANCES.get_or_init(build_advances)
}

fn build_atlas(bucket: AtlasBucket) -> Atlas {
    let em_px = bucket.em_px();
    let atlas_width = bucket.atlas_width();
    let regular_font = TrueTypeFont::parse(REGULAR_TTF).expect("embedded Figtree Regular parses");
    let bold_font = TrueTypeFont::parse(BOLD_TTF).expect("embedded Figtree Bold parses");
    let charset = charset();
    let metrics = advances();
    let mut faces = [Face { glyphs: Vec::new() }, Face { glyphs: Vec::new() }];
    let mut pending: Vec<PendingGlyph> = Vec::new();

    for (face_index, font) in [&regular_font, &bold_font].into_iter().enumerate() {
        let upem = f32::from(font.units_per_em());
        let line_units = font.line_units() as f32;
        // Em size in UI pixels such that one line is exactly LINE_HEIGHT.
        let em_ui = if line_units > 0.0 {
            LINE_HEIGHT * upem / line_units
        } else {
            LINE_HEIGHT
        };
        let ui_scale = em_ui / upem;
        // Baked pixels -> UI pixels.
        let ratio = em_ui / em_px;
        let ascent = f32::from(font.ascent()) * ui_scale;
        faces[face_index].glyphs = metrics[face_index].glyphs.clone();

        for (slot, &ch) in charset.iter().enumerate() {
            let mut gid = font.glyph_index(ch);
            if gid == 0 {
                gid = font.glyph_index('?');
            }
            if let Some(raster) = font.rasterize(gid, em_px) {
                let glyph = &mut faces[face_index].glyphs[slot].1;
                glyph.x_off = raster.left as f32 * ratio;
                glyph.y_off = ascent - raster.top as f32 * ratio;
                glyph.w = raster.width as f32 * ratio;
                glyph.h = raster.height as f32 * ratio;
                pending.push(PendingGlyph {
                    face: face_index,
                    slot,
                    raster,
                });
            }
        }
        debug_assert!(faces[face_index]
            .glyphs
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0));
    }

    // Shelf-pack tallest first; RGB stays 255 everywhere so only alpha matters.
    // Assign positions first so we can allocate only the height actually used
    // (trimmed to a 16 px boundary) instead of wasting GPU/RAM on empty rows.
    pending.sort_by(|a, b| {
        b.raster
            .height
            .cmp(&a.raster.height)
            .then(b.raster.width.cmp(&a.raster.width))
    });
    let mut positions: Vec<(u32, u32)> = Vec::with_capacity(pending.len());
    let (mut pen_x, mut pen_y, mut row_height) = (0u32, 0u32, 0u32);
    for item in &pending {
        let (gw, gh) = (item.raster.width, item.raster.height);
        if pen_x + gw > atlas_width {
            pen_x = 0;
            pen_y += row_height + PADDING;
            row_height = 0;
        }
        assert!(
            pen_y + gh <= MAX_ATLAS_HEIGHT,
            "Figtree glyph atlas ({bucket:?}) exceeds {atlas_width}x{MAX_ATLAS_HEIGHT}"
        );
        positions.push((pen_x, pen_y));
        pen_x += gw + PADDING;
        row_height = row_height.max(gh);
    }
    let used_height = (pen_y + row_height + PADDING).max(16);
    let atlas_height = used_height.div_ceil(16) * 16;
    assert!(
        atlas_height <= MAX_ATLAS_HEIGHT,
        "Figtree glyph atlas ({bucket:?}) height {atlas_height} exceeds {MAX_ATLAS_HEIGHT}"
    );

    let mut image = RgbaImage::new(atlas_width, atlas_height);
    for pixel in image.pixels.as_chunks_mut::<4>().0 {
        pixel[0] = 255;
        pixel[1] = 255;
        pixel[2] = 255;
    }
    for (item, &(dst_x, dst_y)) in pending.iter().zip(positions.iter()) {
        let (gw, gh) = (item.raster.width, item.raster.height);
        for row in 0..gh {
            for col in 0..gw {
                let coverage = item.raster.coverage[(row * gw + col) as usize];
                if coverage == 0 {
                    continue;
                }
                let index = (((dst_y + row) * atlas_width + dst_x + col) * 4) as usize;
                image.pixels[index + 3] = coverage;
            }
        }
        faces[item.face].glyphs[item.slot].1.uv = (
            dst_x as f32 / atlas_width as f32,
            dst_y as f32 / atlas_height as f32,
            gw as f32 / atlas_width as f32,
            gh as f32 / atlas_height as f32,
        );
    }

    let [regular, bold] = faces;
    Atlas {
        image,
        regular,
        bold,
    }
}

fn atlas_for_bucket(bucket: AtlasBucket) -> &'static Atlas {
    static STANDARD: OnceLock<Atlas> = OnceLock::new();
    static HIGH: OnceLock<Atlas> = OnceLock::new();
    static XHIGH: OnceLock<Atlas> = OnceLock::new();
    match bucket {
        AtlasBucket::Standard => STANDARD.get_or_init(|| build_atlas(AtlasBucket::Standard)),
        AtlasBucket::High => HIGH.get_or_init(|| build_atlas(AtlasBucket::High)),
        AtlasBucket::XHigh => XHIGH.get_or_init(|| build_atlas(AtlasBucket::XHigh)),
    }
}

fn atlas() -> &'static Atlas {
    atlas_for_bucket(AtlasBucket::Standard)
}

/// Returns the standard-density glyph atlas (used by tests and low-DPI hosts).
pub fn atlas_image() -> &'static RgbaImage {
    &atlas().image
}

/// Returns the glyph atlas rasterized for `dpi`'s density bucket (cached once
/// per bucket).
pub fn atlas_image_for_dpi(dpi: f32) -> &'static RgbaImage {
    &atlas_for_bucket(AtlasBucket::for_dpi(dpi)).image
}

fn measure_text_impl(text: &str, scale: f32, bold: bool) -> f32 {
    if scale <= 0.0 {
        return 0.0;
    }
    let face = &advances()[if bold { 1 } else { 0 }];
    let mut widest: f32 = 0.0;
    let mut line: f32 = 0.0;
    for ch in text.chars() {
        if ch == '\n' {
            widest = widest.max(line);
            line = 0.0;
        } else if let Some(glyph) = face.glyph(ch) {
            line += glyph.advance * scale;
        }
    }
    widest.max(line)
}

/// Width in pixels of `text` at `scale` in the regular face (the widest line
/// of multi-line text).
pub fn measure_text(text: &str, scale: f32) -> f32 {
    measure_text_impl(text, scale, false)
}

/// Width in pixels of `text` at `scale` in the bold face.
pub fn measure_text_bold(text: &str, scale: f32) -> f32 {
    measure_text_impl(text, scale, true)
}

/// Number of leading characters of a single-line string that [`push_text`]
/// actually draws inside `max_width` (same truncation rule: a glyph that
/// would cross the limit stops the line). `max_width <= 0` means unbounded.
pub fn visible_char_count(text: &str, max_width: f32, scale: f32) -> usize {
    if scale <= 0.0 {
        return 0;
    }
    let face = &advances()[0];
    let mut pen = 0.0_f32;
    let mut count = 0usize;
    for ch in text.chars() {
        match ch {
            '\n' => {
                pen = 0.0;
                count += 1;
            }
            '\r' => {
                count += 1;
            }
            _ => {
                let Some(glyph) = face.glyph(ch) else {
                    count += 1;
                    continue;
                };
                let advance = glyph.advance * scale;
                if max_width > 0.0 && pen + advance > max_width {
                    break;
                }
                pen += advance;
                count += 1;
            }
        }
    }
    count
}

/// Pen offset (px from the text start) of the caret before char `char_idx`
/// of a single-line string at `scale`, using real per-glyph advances.
/// Characters without a glyph advance by zero, matching [`measure_text`].
pub fn x_for_char_index(text: &str, char_idx: usize, scale: f32) -> f32 {
    if scale <= 0.0 {
        return 0.0;
    }
    let face = &advances()[0];
    text.chars()
        .take(char_idx)
        .map(|ch| face.glyph(ch).map_or(0.0, |glyph| glyph.advance * scale))
        .sum()
}

/// Char index of the drawn glyph whose advance span contains pen offset `x`,
/// clamped to the drawn prefix (`visible_char_count`). Used by long-press
/// word selection so pressing the right half of a glyph selects that glyph's
/// word instead of the following character.
pub fn glyph_index_at_x(text: &str, x: f32, max_width: f32, scale: f32) -> usize {
    if scale <= 0.0 {
        return 0;
    }
    let face = &advances()[0];
    let mut pen = 0.0_f32;
    let mut visible = 0usize;
    for (index, ch) in text.chars().enumerate() {
        match ch {
            '\n' => {
                pen = 0.0;
                visible += 1;
            }
            '\r' => {
                visible += 1;
            }
            _ => {
                let Some(glyph) = face.glyph(ch) else {
                    visible += 1;
                    continue;
                };
                let advance = glyph.advance * scale;
                if max_width > 0.0 && pen + advance > max_width {
                    break;
                }
                if x < pen + advance {
                    return index;
                }
                pen += advance;
                visible += 1;
            }
        }
    }
    visible
}

/// Char index whose caret boundary is nearest to pen offset `x` (the same
/// coordinate [`x_for_char_index`] returns): before the first glyph is 0,
/// past the last glyph is the char count.
pub fn char_index_at_x(text: &str, x: f32, scale: f32) -> usize {
    if scale <= 0.0 {
        return 0;
    }
    let face = &advances()[0];
    let mut pen = 0.0_f32;
    for (index, ch) in text.chars().enumerate() {
        let advance = face.glyph(ch).map_or(0.0, |glyph| glyph.advance * scale);
        if x < pen + advance * 0.5 {
            return index;
        }
        pen += advance;
    }
    text.chars().count()
}

/// Vertical centre of `ch`'s ink measured down from the line-box top at
/// `scale`, for optical centring of single glyphs (the clear button's `x`
/// sits lower than caps of the same size, so cap-height centring is off).
/// Uses the atlas bucket for `dpi`, the same bucket the glyph is drawn from.
pub fn glyph_center_y_offset(ch: char, scale: f32, dpi: f32) -> f32 {
    let atlas = atlas_for_bucket(AtlasBucket::for_dpi(dpi));
    match atlas.face(false).glyph(ch) {
        Some(glyph) if glyph.h > 0.0 => (glyph.y_off + glyph.h * 0.5) * scale,
        _ => cap_top_offset(scale) + cap_height(scale) * 0.5,
    }
}

/// Height of a single line of text at `scale`.
pub fn line_height(scale: f32) -> f32 {
    LINE_HEIGHT * scale
}

/// Height of capital letters (`OS/2.sCapHeight`) at `scale`.
pub fn cap_height(scale: f32) -> f32 {
    CAP_HEIGHT_UI * scale
}

/// Blank vertical space from line-box top down to cap-top at `scale`.
pub fn cap_top_offset(scale: f32) -> f32 {
    CAP_TOP_OFFSET_UI * scale
}

/// Distance from baseline down to descender bottom at `scale`.
pub fn descent(scale: f32) -> f32 {
    DESCENT_UI * scale
}

#[allow(clippy::too_many_arguments)]
fn push_text_impl(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
    bold: bool,
    dpi: f32,
) {
    if scale <= 0.0 {
        return;
    }
    let face = atlas_for_bucket(AtlasBucket::for_dpi(dpi)).face(bold);
    let limit = if max_width > 0.0 {
        x + max_width
    } else {
        f32::INFINITY
    };
    let clip = dl.current_clip_idx();
    let mut pen_x = x;
    let mut pen_y = y;
    for ch in text.chars() {
        match ch {
            '\n' => {
                pen_x = x;
                pen_y += LINE_HEIGHT * scale;
            }
            '\r' => {}
            _ => {
                let Some(glyph) = face.glyph(ch) else {
                    continue;
                };
                let advance = glyph.advance * scale;
                if pen_x + advance > limit {
                    return;
                }
                if glyph.w > 0.0 && glyph.h > 0.0 {
                    let mut cmd = DrawCmd::glyph(
                        pen_x + glyph.x_off * scale,
                        pen_y + glyph.y_off * scale,
                        glyph.w * scale,
                        glyph.h * scale,
                        ATLAS_TEXTURE_ID,
                        glyph.uv,
                        color,
                    );
                    cmd.clip_idx = clip;
                    dl.push(cmd);
                }
                pen_x += advance;
            }
        }
    }
}

/// Appends regular-weight text glyphs using the standard-density atlas.
#[cfg(test)]
pub fn push_text(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
) {
    push_text_impl(dl, x, y, text, scale, color, max_width, false, 1.0);
}

/// Appends regular-weight text glyphs using the atlas bucket matching `dpi`.
///
/// The caller must upload [`atlas_image_for_dpi`] for the same `dpi` so the
/// emitted UV coordinates match the bound texture.
#[allow(clippy::too_many_arguments)]
pub fn push_text_with_dpi(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
    dpi: f32,
) {
    push_text_impl(dl, x, y, text, scale, color, max_width, false, dpi);
}

/// Like [`push_text_with_dpi`], but using the bold face.
#[allow(clippy::too_many_arguments)]
pub fn push_text_bold_with_dpi(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
    dpi: f32,
) {
    push_text_impl(dl, x, y, text, scale, color, max_width, true, dpi);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_list::{ClipRect, DrawKind};

    /// Atlas texel rectangle covered by one glyph in `bucket`.
    fn uv_rect_in(bucket: AtlasBucket, ch: char, bold: bool) -> (u32, u32, u32, u32) {
        let a = atlas_for_bucket(bucket);
        let glyph = a
            .face(bold)
            .glyph(ch)
            .unwrap_or_else(|| panic!("missing glyph {ch:?}"));
        let (aw, ah) = (a.image.width as f32, a.image.height as f32);
        (
            (glyph.uv.0 * aw).round() as u32,
            (glyph.uv.1 * ah).round() as u32,
            (glyph.uv.2 * aw).round() as u32,
            (glyph.uv.3 * ah).round() as u32,
        )
    }

    fn uv_rect(ch: char, bold: bool) -> (u32, u32, u32, u32) {
        uv_rect_in(AtlasBucket::Standard, ch, bold)
    }

    fn glyph_alpha_sum(ch: char, bold: bool) -> u32 {
        let (x0, y0, w, h) = uv_rect(ch, bold);
        let image = atlas_image();
        let mut sum = 0u32;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                sum += u32::from(image.pixel(x, y).unwrap()[3]);
            }
        }
        sum
    }

    #[test]
    fn atlas_has_expected_dimensions_and_covers_charset() {
        for bucket in [AtlasBucket::Standard, AtlasBucket::High, AtlasBucket::XHigh] {
            let a = atlas_for_bucket(bucket);
            let image = &a.image;
            assert_eq!(image.width, bucket.atlas_width());
            assert!(
                image.height > 0 && image.height <= MAX_ATLAS_HEIGHT,
                "{bucket:?} height {} out of range",
                image.height
            );
            assert_eq!(
                image.pixels.len(),
                (image.width * image.height * 4) as usize
            );
        }
        for code in 32..=126u32 {
            let ch = char::from_u32(code).unwrap();
            let glyph = atlas()
                .face(false)
                .glyph(ch)
                .unwrap_or_else(|| panic!("missing glyph for {ch:?}"));
            if ch == ' ' {
                assert_eq!(glyph.w, 0.0, "space must be blank");
                assert!(glyph.advance > 0.0, "space must still advance");
            } else {
                assert!(glyph.w > 0.0 && glyph.h > 0.0, "blank glyph for {ch:?}");
            }
        }
        for ch in ['é', 'ñ', 'ü', 'ß', '×', '°', '·', '–', '—', '’', '•', '…'] {
            let glyph = atlas()
                .face(false)
                .glyph(ch)
                .unwrap_or_else(|| panic!("missing glyph for {ch:?}"));
            assert!(glyph.w > 0.0 && glyph.h > 0.0, "blank glyph for {ch:?}");
        }
    }

    #[test]
    fn advance_metrics_match_every_atlas_bucket() {
        for bucket in [AtlasBucket::Standard, AtlasBucket::High, AtlasBucket::XHigh] {
            let atlas = atlas_for_bucket(bucket);
            for (index, bold) in [false, true].into_iter().enumerate() {
                for &(code, glyph) in &advances()[index].glyphs {
                    let ch = char::from_u32(code).unwrap();
                    let atlas_glyph = atlas.face(bold).glyph(ch).unwrap();
                    assert!(
                        (atlas_glyph.advance - glyph.advance).abs() < 1e-4,
                        "{bucket:?} {ch:?} bold={bold}: atlas {} vs metrics {}",
                        atlas_glyph.advance,
                        glyph.advance
                    );
                }
            }
        }
    }

    #[test]
    fn density_buckets_cover_rendered_em_at_representative_densities() {
        let upem = 1000.0_f32;
        let line_units = 1200.0_f32;
        let em_ui = LINE_HEIGHT * upem / line_units;
        // Title text is 1.9x logical scale; at these densities the bucket's em
        // must be >= the rendered physical em (minified, never upscaled).
        for (dpi, expected_bucket) in [
            (1.0, AtlasBucket::Standard),
            (1.35, AtlasBucket::Standard),
            (2.0, AtlasBucket::High),
            (2.625, AtlasBucket::XHigh),
            (3.0, AtlasBucket::XHigh),
        ] {
            let bucket = AtlasBucket::for_dpi(dpi);
            assert_eq!(bucket, expected_bucket, "dpi {dpi}");
            let title_em_px = em_ui * 1.9 * dpi;
            assert!(
                bucket.em_px() >= title_em_px,
                "dpi {dpi} title em {title_em_px:.1}px exceeds bucket {bucket:?} ({}px)",
                bucket.em_px()
            );
        }
        // Documented XHigh ceiling from `em_px`'s contract: beyond it the
        // clamped display density upscales the atlas slightly.
        assert!(AtlasBucket::XHigh.em_px() >= em_ui * 1.9 * 3.15);
        assert!(AtlasBucket::XHigh.em_px() < em_ui * 1.9 * 3.3);
        // Higher density bucket produces a strictly higher-resolution bitmap
        // for the same glyph (accounting for the 1 px AA pad on each side)
        // while keeping logical UI metrics consistent.
        let (_, _, std_w, std_h) = uv_rect_in(AtlasBucket::Standard, 'H', true);
        let (_, _, xhi_w, xhi_h) = uv_rect_in(AtlasBucket::XHigh, 'H', true);
        assert!(
            xhi_w - 2 >= (std_w - 2) * 2 && xhi_h - 2 >= (std_h - 2) * 2,
            "expected XHigh ({xhi_w}x{xhi_h}) >= 2x Standard ({std_w}x{std_h}) unpadded"
        );

        let g_std = atlas_for_bucket(AtlasBucket::Standard)
            .face(true)
            .glyph('H')
            .unwrap();
        let g_xhi = atlas_for_bucket(AtlasBucket::XHigh)
            .face(true)
            .glyph('H')
            .unwrap();
        assert!((g_std.advance - g_xhi.advance).abs() < 1e-4);
        let std_ink_w = g_std.w - 2.0 * em_ui / AtlasBucket::Standard.em_px();
        let xhi_ink_w = g_xhi.w - 2.0 * em_ui / AtlasBucket::XHigh.em_px();
        assert!(
            (std_ink_w - xhi_ink_w).abs() < 0.6,
            "unpadded width std={std_ink_w:.2} vs xhigh={xhi_ink_w:.2}"
        );
    }

    #[test]
    fn cap_metrics_match_rendered_capital_glyph() {
        let g = atlas_for_bucket(AtlasBucket::XHigh)
            .face(true)
            .glyph('H')
            .unwrap();
        // Raster has 1 texel of AA padding on each side.
        let pad_ui = (LINE_HEIGHT * 1000.0 / 1200.0) / AtlasBucket::XHigh.em_px();
        let inked_top = g.y_off + pad_ui;
        let inked_height = g.h - 2.0 * pad_ui;
        assert!(
            (inked_top - cap_top_offset(1.0)).abs() < 0.35,
            "inked_top={inked_top} vs cap_top_offset={}",
            cap_top_offset(1.0)
        );
        assert!(
            (inked_height - cap_height(1.0)).abs() < 0.45,
            "inked_height={inked_height} vs cap_height={}",
            cap_height(1.0)
        );
    }

    #[test]
    fn glyph_edges_have_intermediate_antialiased_coverage() {
        let (x0, y0, w, h) = uv_rect('O', false);
        let image = atlas_image();
        let mut partial = 0usize;
        let mut solid = 0usize;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                match image.pixel(x, y).unwrap()[3] {
                    255 => solid += 1,
                    a if a > 0 => partial += 1,
                    _ => {}
                }
            }
        }
        assert!(solid > 0, "glyph must have a solid interior");
        assert!(partial > 0, "glyph must have anti-aliased edges");
    }

    #[test]
    fn advances_are_proportional_and_scale_linearly() {
        assert!(measure_text("W", 1.0) > measure_text("i", 1.0));
        assert_eq!(measure_text("", 1.0), 0.0);
        assert_eq!(measure_text("abc", 0.0), 0.0);
        let sum = measure_text("a", 1.0) + measure_text("b", 1.0) + measure_text("c", 1.0);
        assert!((measure_text("abc", 1.0) - sum).abs() < 1e-3);
        assert!((measure_text("abc", 2.0) - 2.0 * measure_text("abc", 1.0)).abs() < 1e-3);
        // Multi-line text measures the widest line.
        assert!((measure_text("ab\nabcd", 1.0) - measure_text("abcd", 1.0)).abs() < 1e-3);
        // Unsupported characters are skipped rather than counted.
        assert!((measure_text("a\u{1F600}b", 1.0) - measure_text("ab", 1.0)).abs() < 1e-3);
        assert_eq!(line_height(1.0), 16.0);
        assert_eq!(line_height(1.5), 24.0);
    }

    #[test]
    fn bold_face_is_present_and_heavier_than_regular() {
        assert!(measure_text_bold("Hello", 1.0) > 0.0);
        let regular = glyph_alpha_sum('M', false);
        let bold = glyph_alpha_sum('M', true);
        assert!(bold > regular, "bold ink {bold} vs regular {regular}");
        // Both faces live in the one atlas texture but occupy distinct cells.
        assert_ne!(uv_rect('M', false), uv_rect('M', true));
    }

    #[test]
    fn glyphs_sit_inside_the_line_box() {
        for ch in ['A', 'g', 'y', 'É'] {
            let glyph = atlas().face(false).glyph(ch).unwrap();
            assert!(glyph.y_off >= -0.5, "{ch:?} above line top");
            assert!(
                glyph.y_off + glyph.h <= LINE_HEIGHT + 1.0,
                "{ch:?} overflows line box: {} + {}",
                glyph.y_off,
                glyph.h
            );
        }
    }

    #[test]
    fn push_text_emits_proportional_glyph_quads() {
        let mut dl = DrawList::new(400, 100);
        push_text(&mut dl, 10.0, 20.0, "Hi!", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 3);
        let h = *atlas().face(false).glyph('H').unwrap();
        let i = *atlas().face(false).glyph('i').unwrap();
        for cmd in &dl.cmds {
            assert_eq!(cmd.kind, DrawKind::GlyphRect.as_u32());
            assert_eq!(cmd.texture_id, ATLAS_TEXTURE_ID);
            assert_eq!(cmd.color0, 0xFFFF_FFFF);
        }
        assert!((dl.cmds[1].x - (10.0 + h.advance + i.x_off)).abs() < 1e-3);
        assert!(dl.cmds[1].w < dl.cmds[0].w, "i narrower than H");
        assert_eq!(dl.cmds[0].y, 20.0 + h.y_off);
    }

    #[test]
    fn push_text_respects_max_width_and_clip() {
        let mut dl = DrawList::new(400, 100);
        let clip = dl.push_clip(ClipRect::new(0.0, 0.0, 50.0, 50.0));
        let budget = measure_text("abc", 1.0) + 0.01;
        push_text(&mut dl, 0.0, 0.0, "abcdef", 1.0, 0xFFFF_FFFF, budget);
        assert_eq!(dl.cmds.len(), 3);
        assert!(dl.cmds.iter().all(|cmd| cmd.clip_idx == clip));

        // A space advances the pen without emitting a quad.
        let mut dl = DrawList::new(400, 100);
        push_text(&mut dl, 0.0, 0.0, "a b", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 2);
    }

    #[test]
    fn push_text_bold_with_dpi_uses_matching_atlas_bucket() {
        let mut dl = DrawList::new(400, 100);
        push_text_bold_with_dpi(&mut dl, 0.0, 0.0, "M", 1.0, 0xFFFF_FFFF, 0.0, 2.625);
        assert_eq!(dl.cmds.len(), 1);
        let bold = atlas_for_bucket(AtlasBucket::XHigh)
            .face(true)
            .glyph('M')
            .unwrap();
        assert_eq!(dl.cmds[0].uv_x, bold.uv.0);
        assert_eq!(dl.cmds[0].texture_id, ATLAS_TEXTURE_ID);
    }

    #[test]
    fn caret_hit_test_uses_real_advances() {
        // "Wi": W is wide, i is narrow — boundaries are glyph midpoints,
        // not a monospace grid.
        let w_w = measure_text("W", 1.0);
        let w_i = measure_text("i", 1.0);
        assert!(w_w > w_i * 2.0, "fixture needs a wide/narrow contrast");
        assert_eq!(char_index_at_x("Wi", -5.0, 1.0), 0, "before first glyph");
        assert_eq!(char_index_at_x("Wi", 0.0, 1.0), 0);
        assert_eq!(char_index_at_x("Wi", w_w * 0.49, 1.0), 0);
        assert_eq!(char_index_at_x("Wi", w_w * 0.51, 1.0), 1);
        assert_eq!(char_index_at_x("Wi", w_w + w_i * 0.49, 1.0), 1);
        assert_eq!(char_index_at_x("Wi", w_w + w_i * 0.51, 1.0), 2, "past last");
        assert_eq!(char_index_at_x("Wi", 10_000.0, 1.0), 2);
        assert_eq!(char_index_at_x("", 10.0, 1.0), 0);
        // Caret offsets round-trip the boundary positions.
        assert_eq!(x_for_char_index("Wi", 0, 1.0), 0.0);
        assert!((x_for_char_index("Wi", 1, 1.0) - w_w).abs() < 1e-3);
        assert!((x_for_char_index("Wi", 2, 1.0) - (w_w + w_i)).abs() < 1e-3);
        assert!((x_for_char_index("Wi", 9, 1.0) - (w_w + w_i)).abs() < 1e-3);
        // Scale applies to both directions.
        assert_eq!(char_index_at_x("Wi", w_w * 2.0 * 0.51, 2.0), 1);
        assert!((x_for_char_index("Wi", 1, 2.0) - w_w * 2.0).abs() < 1e-3);
        // The containing glyph stays on a glyph's right half, unlike the
        // nearest caret boundary.
        assert_eq!(glyph_index_at_x("Wi", -5.0, 0.0, 1.0), 0);
        assert_eq!(glyph_index_at_x("Wi", w_w * 0.9, 0.0, 1.0), 0);
        assert_eq!(glyph_index_at_x("Wi", w_w + w_i * 0.1, 0.0, 1.0), 1);
        assert_eq!(glyph_index_at_x("Wi", w_w + w_i, 0.0, 1.0), 2);
        assert_eq!(
            glyph_index_at_x("Wi", w_w + w_i * 0.5, w_w + w_i * 0.2, 1.0),
            1,
            "clamped to the drawn prefix"
        );
    }

    #[test]
    fn visible_char_count_matches_the_drawn_prefix() {
        // The limit stops the line at the first glyph that would cross it.
        let width = measure_text("Wi", 1.0);
        assert_eq!(visible_char_count("Wi", width - 0.01, 1.0), 1);
        assert_eq!(visible_char_count("Wi", width, 1.0), 2);
        assert_eq!(visible_char_count("Wi", 0.0, 1.0), 2, "0 is unbounded");
        assert_eq!(visible_char_count("Wi", -1.0, 1.0), 2);
        assert_eq!(visible_char_count("Wi", 0.0, 0.0), 0);
        assert_eq!(visible_char_count("", 10.0, 1.0), 0);
        assert_eq!(
            visible_char_count("abc", measure_text("a", 1.0) - 0.01, 1.0),
            0
        );
        // A newline resets the pen like push_text_impl does: the first line
        // does not shrink the width left for the second.
        let w_a = measure_text("a", 1.0);
        let w_b = measure_text("b", 1.0);
        assert!(visible_char_count("a\nb", w_a.max(w_b) + 0.1, 1.0) == 3);
        // A carriage return and unsupported glyphs are counted with zero
        // advance (push_text_impl skips them without drawing).
        assert!(atlas().face(false).glyph('\u{4E2D}').is_none());
        assert_eq!(
            visible_char_count("a\rb", measure_text("ab", 1.0) + 0.001, 1.0),
            3
        );
        assert_eq!(
            visible_char_count("a\u{4E2D}b", measure_text("ab", 1.0) + 0.001, 1.0),
            3
        );
    }

    #[test]
    fn lowercase_x_centre_sits_below_cap_centre() {
        // The clear-button invariant: optical centring must use the x
        // glyph's own ink centre, not the cap-height centre.
        for dpi in [1.0, 2.0, 2.625] {
            let x_centre = glyph_center_y_offset('x', 1.0, dpi);
            let cap_centre = cap_top_offset(1.0) + cap_height(1.0) * 0.5;
            assert!(
                x_centre > cap_centre + 0.5,
                "dpi {dpi}: x centre {x_centre} vs cap centre {cap_centre}"
            );
            assert!(x_centre < LINE_HEIGHT);
        }
    }

    #[test]
    fn newline_moves_pen_to_next_line() {
        let mut dl = DrawList::new(400, 100);
        push_text(&mut dl, 5.0, 5.0, "a\nb", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 2);
        assert_eq!(
            dl.cmds[1].y,
            5.0 + LINE_HEIGHT + atlas().face(false).glyph('b').unwrap().y_off
        );
        let b = atlas().face(false).glyph('b').unwrap();
        assert!((dl.cmds[1].x - (5.0 + b.x_off)).abs() < 1e-3);
    }
}
