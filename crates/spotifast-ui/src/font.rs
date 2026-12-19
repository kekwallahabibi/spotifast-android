//! Embedded Figtree (Regular & Bold) baked from TrueType outlines into one
//! anti-aliased glyph atlas at startup (zero disk I/O, zero external crates).
//!
//! Both faces are rasterized by [`crate::ttf`] at a high em resolution and
//! packed into a single RGBA atlas texture ([`ATLAS_TEXTURE_ID`], id 1) with
//! at least 2 px padding between cells so bilinear filtering never bleeds
//! neighbours. Glyph quads are emitted as
//! [`DrawKind::GlyphRect`](crate::draw_list::DrawKind::GlyphRect) commands and
//! tinted with the command color by both renderers.

use std::sync::OnceLock;

use spotifast_codec::image::RgbaImage;

use crate::draw_list::{DrawCmd, DrawList};
use crate::ttf::{self, TrueTypeFont};

/// Texture registry id reserved for the glyph atlas.
pub const ATLAS_TEXTURE_ID: u32 = 1;
/// Line height at scale 1.0.
pub const LINE_HEIGHT: f32 = 16.0;

/// Width and height of the square glyph atlas, in texels.
const ATLAS_SIZE: u32 = 1024;
/// Em height the outlines are rasterized at before being filtered down to UI
/// sizes; larger than any UI text so glyphs are always minified, never blurry.
const EM_PX: f32 = 32.0;
/// Transparent gutter between packed glyphs, in texels.
const PADDING: u32 = 2;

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

fn build_atlas() -> Atlas {
    let regular_font = TrueTypeFont::parse(REGULAR_TTF).expect("embedded Figtree Regular parses");
    let bold_font = TrueTypeFont::parse(BOLD_TTF).expect("embedded Figtree Bold parses");
    let charset = charset();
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
        let ratio = em_ui / EM_PX;
        let ascent = f32::from(font.ascent()) * ui_scale;

        for &ch in &charset {
            let mut gid = font.glyph_index(ch);
            if gid == 0 {
                gid = font.glyph_index('?');
            }
            let advance = f32::from(font.advance_width(gid)) * ui_scale;
            let mut glyph = Glyph {
                advance,
                ..Glyph::default()
            };
            if let Some(raster) = font.rasterize(gid, EM_PX) {
                glyph.x_off = raster.left as f32 * ratio;
                glyph.y_off = ascent - raster.top as f32 * ratio;
                glyph.w = raster.width as f32 * ratio;
                glyph.h = raster.height as f32 * ratio;
                pending.push(PendingGlyph {
                    face: face_index,
                    slot: faces[face_index].glyphs.len(),
                    raster,
                });
            }
            faces[face_index].glyphs.push((ch as u32, glyph));
        }
        debug_assert!(faces[face_index]
            .glyphs
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0));
    }

    // Shelf-pack tallest first; RGB stays 255 everywhere so only alpha matters.
    pending.sort_by(|a, b| {
        b.raster
            .height
            .cmp(&a.raster.height)
            .then(b.raster.width.cmp(&a.raster.width))
    });
    let mut image = RgbaImage::new(ATLAS_SIZE, ATLAS_SIZE);
    for pixel in image.pixels.as_chunks_mut::<4>().0 {
        pixel[0] = 255;
        pixel[1] = 255;
        pixel[2] = 255;
    }
    let (mut pen_x, mut pen_y, mut row_height) = (0u32, 0u32, 0u32);
    for item in &pending {
        let (gw, gh) = (item.raster.width, item.raster.height);
        if pen_x + gw > ATLAS_SIZE {
            pen_x = 0;
            pen_y += row_height + PADDING;
            row_height = 0;
        }
        assert!(
            pen_y + gh <= ATLAS_SIZE,
            "Figtree glyph atlas exceeds {ATLAS_SIZE}x{ATLAS_SIZE}"
        );
        for row in 0..gh {
            for col in 0..gw {
                let coverage = item.raster.coverage[(row * gw + col) as usize];
                if coverage == 0 {
                    continue;
                }
                let index = (((pen_y + row) * ATLAS_SIZE + pen_x + col) * 4) as usize;
                image.pixels[index + 3] = coverage;
            }
        }
        faces[item.face].glyphs[item.slot].1.uv = (
            pen_x as f32 / ATLAS_SIZE as f32,
            pen_y as f32 / ATLAS_SIZE as f32,
            gw as f32 / ATLAS_SIZE as f32,
            gh as f32 / ATLAS_SIZE as f32,
        );
        pen_x += gw + PADDING;
        row_height = row_height.max(gh);
    }

    let [regular, bold] = faces;
    Atlas {
        image,
        regular,
        bold,
    }
}

fn atlas() -> &'static Atlas {
    static ATLAS: OnceLock<Atlas> = OnceLock::new();
    ATLAS.get_or_init(build_atlas)
}

/// Returns the shared glyph atlas (built once at startup).
pub fn atlas_image() -> &'static RgbaImage {
    &atlas().image
}

fn measure_text_impl(text: &str, scale: f32, bold: bool) -> f32 {
    if scale <= 0.0 {
        return 0.0;
    }
    let face = atlas().face(bold);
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

/// Height of a single line of text at `scale`.
pub fn line_height(scale: f32) -> f32 {
    LINE_HEIGHT * scale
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
) {
    if scale <= 0.0 {
        return;
    }
    let face = atlas().face(bold);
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

/// Appends regular-weight text glyphs to `dl` starting at `(x, y)` (top-left
/// of the line).
///
/// `max_width` clips the run horizontally (`<= 0.0` means unlimited). The
/// current (last pushed) clip of `dl` is applied to every glyph.
pub fn push_text(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
) {
    push_text_impl(dl, x, y, text, scale, color, max_width, false);
}

/// Like [`push_text`], but using the bold face.
pub fn push_text_bold(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
) {
    push_text_impl(dl, x, y, text, scale, color, max_width, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_list::{ClipRect, DrawKind};

    /// Atlas texel rectangle covered by one glyph.
    fn uv_rect(ch: char, bold: bool) -> (u32, u32, u32, u32) {
        let glyph = atlas()
            .face(bold)
            .glyph(ch)
            .unwrap_or_else(|| panic!("missing glyph {ch:?}"));
        (
            (glyph.uv.0 * ATLAS_SIZE as f32).round() as u32,
            (glyph.uv.1 * ATLAS_SIZE as f32).round() as u32,
            (glyph.uv.2 * ATLAS_SIZE as f32).round() as u32,
            (glyph.uv.3 * ATLAS_SIZE as f32).round() as u32,
        )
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
        let image = atlas_image();
        assert_eq!((image.width, image.height), (ATLAS_SIZE, ATLAS_SIZE));
        assert_eq!(image.pixels.len(), (ATLAS_SIZE * ATLAS_SIZE * 4) as usize);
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
    fn push_text_bold_uses_the_bold_face() {
        let mut dl = DrawList::new(400, 100);
        push_text_bold(&mut dl, 0.0, 0.0, "M", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 1);
        let bold = atlas().face(true).glyph('M').unwrap();
        assert_eq!(dl.cmds[0].uv_x, bold.uv.0);
        assert_eq!(dl.cmds[0].texture_id, ATLAS_TEXTURE_ID);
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
