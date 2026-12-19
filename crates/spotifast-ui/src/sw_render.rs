//! CPU rasterizer for [`DrawList`]s: exact SDF rounded rectangles,
//! vertical gradients, circles, vector SDF icons, textured album art,
//! anti-aliased glyph blitting, source-over alpha blending and scissor
//! clipping.
//!
//! This backend powers headless visual verification and PNG screenshot
//! generation on Linux; the Android GLES 3.0 backend consumes the same command
//! list.

use std::collections::HashMap;

use spotifast_codec::image::RgbaImage;

use crate::draw_list::{DrawCmd, DrawKind, DrawList};

/// One RGB(A) color in normalized `0..=1` components.
type Color = [f32; 4];

/// CPU renderer holding the uploaded texture registry.
pub struct SoftwareRenderer {
    width: u32,
    height: u32,
    textures: HashMap<u32, RgbaImage>,
}

impl SoftwareRenderer {
    /// Creates a renderer for a `width` x `height` surface.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            textures: HashMap::new(),
        }
    }

    /// Resizes the fallback surface (used when a [`DrawList`] has zero size).
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }

    /// Registers (or replaces) a texture by registry id.
    pub fn upload_texture(&mut self, id: u32, image: &RgbaImage) {
        self.textures.insert(id, image.clone());
    }

    /// Returns a previously uploaded texture.
    pub fn texture(&self, id: u32) -> Option<&RgbaImage> {
        self.textures.get(&id)
    }

    /// Rasterizes a complete [`DrawList`] into an RGBA8 image.
    pub fn render(&self, dl: &DrawList) -> RgbaImage {
        let width = if dl.width > 0 { dl.width } else { self.width };
        let height = if dl.height > 0 {
            dl.height
        } else {
            self.height
        };
        let mut img = RgbaImage::new(width, height);
        fill(&mut img, unpack_argb(dl.clear_color));

        let vw = width as i32;
        let vh = height as i32;
        for cmd in &dl.cmds {
            if cmd.w <= 0.0 || cmd.h <= 0.0 {
                continue;
            }
            let clip = dl.clip_for(cmd.clip_idx);
            let x0 = cmd.x.max(clip.x).max(0.0).floor() as i32;
            let y0 = cmd.y.max(clip.y).max(0.0).floor() as i32;
            let x1 = ((cmd.x + cmd.w).min(clip.right()).min(width as f32)).ceil() as i32;
            let y1 = ((cmd.y + cmd.h).min(clip.bottom()).min(height as f32)).ceil() as i32;
            if x1 <= x0 || y1 <= y0 || x1 <= 0 || y1 <= 0 || x0 >= vw || y0 >= vh {
                continue;
            }
            self.draw_cmd(&mut img, cmd, x0, y0, x1, y1);
        }
        img
    }

    fn draw_cmd(&self, img: &mut RgbaImage, cmd: &DrawCmd, x0: i32, y0: i32, x1: i32, y1: i32) {
        let stride = img.width as usize;
        let kind = cmd.kind;
        let texture =
            if kind == DrawKind::TexturedRect.as_u32() || kind == DrawKind::GlyphRect.as_u32() {
                match self.textures.get(&cmd.texture_id) {
                    Some(tex) if tex.width > 0 && tex.height > 0 => Some(tex),
                    _ => return,
                }
            } else {
                None
            };
        let base = unpack_argb(cmd.color0);
        let second = unpack_argb(cmd.color1);
        let is_gradient = kind == DrawKind::GradientRect.as_u32();

        for py in y0..y1 {
            let ly = py as f32 + 0.5 - cmd.y;
            let row = py as usize * stride;
            for px in x0..x1 {
                let lx = px as f32 + 0.5 - cmd.x;
                let (coverage, color) = match kind {
                    k if k == DrawKind::SolidRect.as_u32()
                        || k == DrawKind::GradientRect.as_u32() =>
                    {
                        let d = sd_round_box(
                            lx - cmd.w * 0.5,
                            ly - cmd.h * 0.5,
                            cmd.w * 0.5,
                            cmd.h * 0.5,
                            cmd.radius,
                        );
                        let color = if is_gradient {
                            lerp_color(base, second, (ly / cmd.h).clamp(0.0, 1.0))
                        } else {
                            base
                        };
                        ((0.5 - d).clamp(0.0, 1.0), color)
                    }
                    k if k == DrawKind::TexturedRect.as_u32() => {
                        let d = sd_round_box(
                            lx - cmd.w * 0.5,
                            ly - cmd.h * 0.5,
                            cmd.w * 0.5,
                            cmd.h * 0.5,
                            cmd.radius,
                        );
                        let cov = (0.5 - d).clamp(0.0, 1.0);
                        let tex = sample_bilinear(
                            texture.expect("checked above"),
                            cmd.uv_x + (lx / cmd.w) * cmd.uv_w,
                            cmd.uv_y + (ly / cmd.h) * cmd.uv_h,
                        );
                        (cov, modulate(tex, base))
                    }
                    k if k == DrawKind::GlyphRect.as_u32() => {
                        // Bilinear sampling keeps the anti-aliased atlas smooth
                        // at any UI scale.
                        let tex = sample_bilinear(
                            texture.expect("checked above"),
                            cmd.uv_x + (lx / cmd.w) * cmd.uv_w,
                            cmd.uv_y + (ly / cmd.h) * cmd.uv_h,
                        );
                        let alpha = tex[3] * base[3];
                        (1.0, [base[0], base[1], base[2], alpha])
                    }
                    k if k == DrawKind::Circle.as_u32() => {
                        let r = cmd.w.min(cmd.h) * 0.5;
                        let cx = cmd.w * 0.5;
                        let cy = cmd.h * 0.5;
                        let dx = lx - cx;
                        let dy = ly - cy;
                        let dist = (dx * dx + dy * dy).sqrt();
                        let cov = (0.5 - (dist - r)).clamp(0.0, 1.0);
                        let t = (dist / r.max(1.0)).clamp(0.0, 1.0);
                        (cov, lerp_color(base, second, t))
                    }
                    k => {
                        let s = cmd.w.min(cmd.h) * 0.5;
                        let p = (
                            if s > 0.0 { (lx - cmd.w * 0.5) / s } else { 0.0 },
                            if s > 0.0 { (ly - cmd.h * 0.5) / s } else { 0.0 },
                        );
                        let d = icon_distance(k, p);
                        ((0.5 - d * s).clamp(0.0, 1.0), base)
                    }
                };
                if coverage <= 0.0 || color[3] <= 0.0 {
                    continue;
                }
                let idx = (row + px as usize) * 4;
                blend_pixel(&mut img.pixels, idx, color, coverage);
            }
        }
    }
}

impl Default for SoftwareRenderer {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

/// Fills an image with a color.
fn fill(img: &mut RgbaImage, color: Color) {
    for px in img.pixels.as_chunks_mut::<4>().0 {
        px[0] = to_u8(color[0]);
        px[1] = to_u8(color[1]);
        px[2] = to_u8(color[2]);
        px[3] = to_u8(color[3]);
    }
}

fn to_u8(v: f32) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Unpacks `0xAARRGGBB` into normalized RGBA.
fn unpack_argb(color: u32) -> Color {
    [
        ((color >> 16) & 0xFF) as f32 / 255.0,
        ((color >> 8) & 0xFF) as f32 / 255.0,
        (color & 0xFF) as f32 / 255.0,
        ((color >> 24) & 0xFF) as f32 / 255.0,
    ]
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

/// Source-over blend of `src` onto the RGBA8 destination pixel at `idx`.
fn blend_pixel(pixels: &mut [u8], idx: usize, src: Color, coverage: f32) {
    let sa = (src[3] * coverage).clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let da = pixels[idx + 3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= f32::EPSILON {
        return;
    }
    for c in 0..3 {
        let dst = pixels[idx + c] as f32 / 255.0;
        let out = (src[c] * sa + dst * da * (1.0 - sa)) / out_a;
        pixels[idx + c] = to_u8(out);
    }
    pixels[idx + 3] = to_u8(out_a);
}

/// Bilinear texture sample with clamped edges; `u`/`v` are normalized.
fn sample_bilinear(tex: &RgbaImage, u: f32, v: f32) -> Color {
    let w = tex.width as f32;
    let h = tex.height as f32;
    let x = (u.clamp(0.0, 1.0) * w - 0.5).clamp(0.0, w - 1.0);
    let y = (v.clamp(0.0, 1.0) * h - 0.5).clamp(0.0, h - 1.0);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(tex.width - 1);
    let y1 = (y0 + 1).min(tex.height - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let stride = tex.width as usize;
    let at = |px: u32, py: u32| -> [f32; 4] {
        let i = (py as usize * stride + px as usize) * 4;
        [
            tex.pixels[i] as f32 / 255.0,
            tex.pixels[i + 1] as f32 / 255.0,
            tex.pixels[i + 2] as f32 / 255.0,
            tex.pixels[i + 3] as f32 / 255.0,
        ]
    };
    let top = lerp_color(at(x0, y0), at(x1, y0), fx);
    let bottom = lerp_color(at(x0, y1), at(x1, y1), fx);
    lerp_color(top, bottom, fy)
}

/// Multiplies a texture sample by a tint color.
fn modulate(tex: Color, tint: Color) -> Color {
    [
        tex[0] * tint[0],
        tex[1] * tint[1],
        tex[2] * tint[2],
        tex[3] * tint[3],
    ]
}

/// Signed distance to a rounded box centered at the origin.
fn sd_round_box(px: f32, py: f32, hw: f32, hh: f32, radius: f32) -> f32 {
    let r = radius.clamp(0.0, hw.min(hh));
    let qx = px.abs() - hw + r;
    let qy = py.abs() - hh + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Signed distance to a circle.
fn sd_circle(px: f32, py: f32, cx: f32, cy: f32, radius: f32) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    (dx * dx + dy * dy).sqrt() - radius
}

/// Signed distance to a capsule (thick line segment).
fn sd_capsule(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, radius: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt() - radius
}

/// Signed distance to a triangle (max of half-plane distances; exact enough
/// for anti-aliased icon coverage).
fn sd_triangle(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    fn edge(px: f32, py: f32, a: (f32, f32), b: (f32, f32), inside: (f32, f32)) -> f32 {
        let ex = b.0 - a.0;
        let ey = b.1 - a.1;
        let len = (ex * ex + ey * ey).sqrt().max(1e-6);
        let wx = px - a.0;
        let wy = py - a.1;
        let sign = if ex * (inside.1 - a.1) - ey * (inside.0 - a.0) > 0.0 {
            -1.0
        } else {
            1.0
        };
        sign * (ex * wy - ey * wx) / len
    }
    edge(px, py, a, b, c)
        .max(edge(px, py, b, c, a))
        .max(edge(px, py, c, a, b))
}

/// Signed distance for a vector icon in normalized `[-1, 1]` space
/// (negative inside the painted shape).
fn icon_distance(kind: u32, p: (f32, f32)) -> f32 {
    let (x, y) = p;
    let k = |name: DrawKind| kind == name.as_u32();
    if k(DrawKind::IconPlay) {
        return sd_triangle(x, y, (-0.42, -0.66), (-0.42, 0.66), (0.76, 0.0)) - 0.07;
    }
    if k(DrawKind::IconPause) {
        return sd_round_box(x + 0.34, y, 0.17, 0.66, 0.07).min(sd_round_box(
            x - 0.34,
            y,
            0.17,
            0.66,
            0.07,
        ));
    }
    if k(DrawKind::IconNext) {
        let tri = sd_triangle(x, y, (-0.68, -0.58), (-0.68, 0.58), (0.34, 0.0)) - 0.06;
        let bar = sd_round_box(x - 0.56, y, 0.11, 0.62, 0.05);
        return tri.min(bar);
    }
    if k(DrawKind::IconPrev) {
        let tri = sd_triangle(x, y, (0.68, -0.58), (0.68, 0.58), (-0.34, 0.0)) - 0.06;
        let bar = sd_round_box(x + 0.56, y, 0.11, 0.62, 0.05);
        return tri.min(bar);
    }
    if k(DrawKind::IconHeart) || k(DrawKind::IconHeartFilled) {
        // Exact continuous analytic heart SDF (zero internal overlap artifacts).
        let px = x.abs() * 0.86;
        let py = (0.76 - y) * 0.86;
        let filled = if py + px > 1.0 {
            ((px - 0.25).hypot(py - 0.75) - core::f32::consts::SQRT_2 * 0.25) / 0.86
        } else {
            let a = px.hypot(py - 1.0);
            let t = 0.5 * (px + py).max(0.0);
            let b = (px - t).hypot(py - t);
            let d = a.min(b) / 0.86;
            if px - py < 0.0 {
                -d
            } else {
                d
            }
        };
        return if k(DrawKind::IconHeartFilled) {
            filled
        } else {
            filled.abs() - 0.085
        };
    }
    if k(DrawKind::IconHome) {
        // Spotify-style rounded pentagon house with clean doorway cutout.
        let s = 0.085;
        let roof_l = sd_capsule(x, y, 0.0, -0.78, -0.74, -0.18, s);
        let roof_r = sd_capsule(x, y, 0.0, -0.78, 0.74, -0.18, s);
        let wall_l = sd_capsule(x, y, -0.74, -0.18, -0.74, 0.74, s);
        let wall_r = sd_capsule(x, y, 0.74, -0.18, 0.74, 0.74, s);
        let bot_l = sd_capsule(x, y, -0.74, 0.74, -0.24, 0.74, s);
        let bot_r = sd_capsule(x, y, 0.24, 0.74, 0.74, 0.74, s);
        let door_l = sd_capsule(x, y, -0.24, 0.74, -0.24, 0.22, s);
        let door_r = sd_capsule(x, y, 0.24, 0.74, 0.24, 0.22, s);
        let door_t = sd_capsule(x, y, -0.24, 0.22, 0.24, 0.22, s);
        return roof_l
            .min(roof_r)
            .min(wall_l)
            .min(wall_r)
            .min(bot_l)
            .min(bot_r)
            .min(door_l)
            .min(door_r)
            .min(door_t);
    }
    if k(DrawKind::IconSearch) {
        // Crisp Spotify magnifying glass: top-left lens, bottom-right handle.
        let ring = sd_circle(x, y, -0.15, -0.15, 0.50).abs() - 0.085;
        let handle = sd_capsule(x, y, 0.23, 0.23, 0.76, 0.76, 0.095);
        return ring.min(handle);
    }
    if k(DrawKind::IconLibrary) {
        // Spotify's iconic 2 upright spines + 1 tilted leaning spine on the right.
        let s1 = sd_capsule(x, y, -0.62, -0.68, -0.62, 0.68, 0.09);
        let s2 = sd_capsule(x, y, -0.20, -0.68, -0.20, 0.68, 0.09);
        let s3 = sd_capsule(x, y, 0.16, -0.62, 0.68, 0.66, 0.09);
        return s1.min(s2).min(s3);
    }
    if k(DrawKind::IconSettings) {
        // Minimal Spotify-style 6-tooth hollow gear.
        let ring = sd_circle(x, y, 0.0, 0.0, 0.44).abs() - 0.13;
        let mut d = ring;
        let mut i = 0;
        while i < 6 {
            let a = (i as f32) * (core::f32::consts::PI / 3.0);
            let (ca, sa) = (a.cos(), a.sin());
            d = d.min(sd_capsule(
                x,
                y,
                ca * 0.48,
                sa * 0.48,
                ca * 0.72,
                sa * 0.72,
                0.11,
            ));
            i += 1;
        }
        return d;
    }
    if k(DrawKind::IconBack) {
        return sd_capsule(x, y, 0.22, -0.66, -0.44, 0.0, 0.095)
            .min(sd_capsule(x, y, -0.44, 0.0, 0.22, 0.66, 0.095));
    }
    if k(DrawKind::IconShuffle) {
        // Sleek crossing X-path shuffle arrows with open chevrons.
        let s = 0.075;
        let p1 = sd_capsule(x, y, -0.78, -0.44, -0.34, -0.44, s)
            .min(sd_capsule(x, y, -0.34, -0.44, 0.26, 0.44, s))
            .min(sd_capsule(x, y, 0.26, 0.44, 0.68, 0.44, s));
        let p2 = sd_capsule(x, y, -0.78, 0.44, -0.34, 0.44, s)
            .min(sd_capsule(x, y, -0.34, 0.44, 0.26, -0.44, s))
            .min(sd_capsule(x, y, 0.26, -0.44, 0.68, -0.44, s));
        let h1 = sd_capsule(x, y, 0.46, -0.68, 0.74, -0.44, s)
            .min(sd_capsule(x, y, 0.46, -0.20, 0.74, -0.44, s));
        let h2 = sd_capsule(x, y, 0.46, 0.20, 0.74, 0.44, s)
            .min(sd_capsule(x, y, 0.46, 0.68, 0.74, 0.44, s));
        return p1.min(p2).min(h1).min(h2);
    }
    if k(DrawKind::IconRepeat) {
        // Clean two-part Spotify repeat loop with opposing chevrons.
        let s = 0.075;
        let top = sd_capsule(x, y, -0.68, -0.08, -0.68, -0.32, s)
            .min(sd_capsule(x, y, -0.68, -0.32, -0.48, -0.50, s))
            .min(sd_capsule(x, y, -0.48, -0.50, 0.64, -0.50, s))
            .min(sd_capsule(x, y, 0.42, -0.72, 0.68, -0.50, s))
            .min(sd_capsule(x, y, 0.42, -0.28, 0.68, -0.50, s));
        let bot = sd_capsule(x, y, 0.68, 0.08, 0.68, 0.32, s)
            .min(sd_capsule(x, y, 0.68, 0.32, 0.48, 0.50, s))
            .min(sd_capsule(x, y, 0.48, 0.50, -0.64, 0.50, s))
            .min(sd_capsule(x, y, -0.42, 0.28, -0.68, 0.50, s))
            .min(sd_capsule(x, y, -0.42, 0.72, -0.68, 0.50, s));
        return top.min(bot);
    }
    if k(DrawKind::IconCheck) {
        return sd_capsule(x, y, -0.64, 0.06, -0.16, 0.54, 0.11)
            .min(sd_capsule(x, y, -0.16, 0.54, 0.68, -0.48, 0.11));
    }
    // Unknown icon kind: draw nothing.
    1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_list::DrawCmd;

    fn px(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        img.pixel(x, y).unwrap()
    }

    #[test]
    fn solid_rect_fills_exact_bounds() {
        let mut dl = DrawList::new(32, 32);
        dl.clear_color = 0xFF00_0000;
        dl.push(DrawCmd::solid_rect(5.0, 5.0, 10.0, 10.0, 0.0, 0xFFFF_0000));
        let r = SoftwareRenderer::new(32, 32);
        let img = r.render(&dl);
        assert_eq!((img.width, img.height), (32, 32));
        assert_eq!(px(&img, 5, 5), [255, 0, 0, 255]);
        assert_eq!(px(&img, 14, 14), [255, 0, 0, 255]);
        assert_eq!(px(&img, 4, 10), [0, 0, 0, 255]);
        assert_eq!(px(&img, 15, 10), [0, 0, 0, 255]);
    }

    #[test]
    fn rounded_rect_clips_corners() {
        let mut dl = DrawList::new(20, 20);
        dl.clear_color = 0xFF00_0000;
        dl.push(DrawCmd::solid_rect(0.0, 0.0, 20.0, 20.0, 10.0, 0xFF00_FF00));
        let img = SoftwareRenderer::new(20, 20).render(&dl);
        // Corner falls outside the circle radius.
        assert_eq!(px(&img, 0, 0), [0, 0, 0, 255]);
        // Center is filled.
        assert_eq!(px(&img, 10, 10), [0, 255, 0, 255]);
        // Edge midpoints are filled.
        assert_eq!(px(&img, 10, 1), [0, 255, 0, 255]);
        assert_eq!(px(&img, 1, 10), [0, 255, 0, 255]);
    }

    #[test]
    fn gradient_interpolates_vertically() {
        let mut dl = DrawList::new(8, 16);
        dl.push(DrawCmd::gradient_rect(
            0.0,
            0.0,
            8.0,
            16.0,
            0.0,
            0xFF00_0000,
            0xFFFF_FFFF,
        ));
        let img = SoftwareRenderer::new(8, 16).render(&dl);
        let top = px(&img, 4, 0)[0];
        let mid = px(&img, 4, 8)[0];
        let bottom = px(&img, 4, 15)[0];
        assert!(top < mid, "top {top} mid {mid}");
        assert!(mid < bottom, "mid {mid} bottom {bottom}");
        assert!(top < 16, "top row should be nearly black, got {top}");
        assert!(bottom >= 240);
    }

    #[test]
    fn scissor_clip_limits_drawing() {
        let mut dl = DrawList::new(32, 32);
        let clip = dl.push_clip(crate::draw_list::ClipRect::new(0.0, 0.0, 10.0, 10.0));
        dl.push(DrawCmd::solid_rect(0.0, 0.0, 32.0, 32.0, 0.0, 0xFFFF_0000).with_clip(clip));
        let img = SoftwareRenderer::new(32, 32).render(&dl);
        assert_eq!(px(&img, 5, 5), [255, 0, 0, 255]);
        assert_eq!(px(&img, 12, 5), [0, 0, 0, 255]);
        assert_eq!(px(&img, 5, 12), [0, 0, 0, 255]);
    }

    #[test]
    fn circle_is_round() {
        let mut dl = DrawList::new(32, 32);
        dl.push(DrawCmd::circle(8.0, 8.0, 16.0, 0xFF00_00FF));
        let img = SoftwareRenderer::new(32, 32).render(&dl);
        assert_eq!(px(&img, 16, 16), [0, 0, 255, 255]);
        assert_eq!(px(&img, 8, 8), [0, 0, 0, 255]);
        assert_eq!(px(&img, 9, 9), [0, 0, 0, 255]);
    }

    #[test]
    fn textured_rect_samples_uv_region() {
        let mut tex = RgbaImage::new(4, 4);
        for (i, chunk) in tex.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            // Left half red, right half blue.
            let x = i % 4;
            if x < 2 {
                chunk.copy_from_slice(&[255, 0, 0, 255]);
            } else {
                chunk.copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let mut renderer = SoftwareRenderer::new(16, 16);
        renderer.upload_texture(7, &tex);
        let mut dl = DrawList::new(16, 16);
        dl.push(DrawCmd::textured_rect(
            0.0,
            0.0,
            16.0,
            16.0,
            0.0,
            7,
            (0.0, 0.0, 1.0, 1.0),
            0xFFFF_FFFF,
        ));
        let img = renderer.render(&dl);
        assert_eq!(px(&img, 2, 8), [255, 0, 0, 255]);
        assert_eq!(px(&img, 13, 8), [0, 0, 255, 255]);
    }

    #[test]
    fn glyph_blits_atlas_alpha() {
        let mut renderer = SoftwareRenderer::new(64, 32);
        renderer.upload_texture(crate::font::ATLAS_TEXTURE_ID, crate::font::atlas_image());
        let mut dl = DrawList::new(64, 32);
        crate::font::push_text(&mut dl, 2.0, 2.0, "A", 2.0, 0xFFFF_FFFF, 0.0);
        let img = renderer.render(&dl);
        let lit = img
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && p[0] > 0)
            .count();
        assert!(lit > 0, "glyph should light pixels");
        // Above the glyph cell nothing is drawn.
        assert_eq!(px(&img, 10, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn every_icon_kind_rasterizes_some_coverage() {
        let kinds = [
            DrawKind::IconPlay,
            DrawKind::IconPause,
            DrawKind::IconNext,
            DrawKind::IconPrev,
            DrawKind::IconHeart,
            DrawKind::IconHeartFilled,
            DrawKind::IconHome,
            DrawKind::IconSearch,
            DrawKind::IconLibrary,
            DrawKind::IconSettings,
            DrawKind::IconBack,
            DrawKind::IconShuffle,
            DrawKind::IconRepeat,
            DrawKind::IconCheck,
        ];
        for kind in kinds {
            let mut dl = DrawList::new(48, 48);
            dl.push(DrawCmd::icon(kind, 0.0, 0.0, 48.0, 48.0, 0xFFFF_FFFF));
            let img = SoftwareRenderer::new(48, 48).render(&dl);
            let lit = img
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] > 0)
                .count();
            assert!(lit > 10, "icon {kind:?} drew only {lit} pixels");
            assert!(lit < 48 * 48, "icon {kind:?} filled the whole rect");
        }
    }

    #[test]
    fn alpha_blending_composites_translucent_rects() {
        let mut dl = DrawList::new(4, 4);
        dl.clear_color = 0xFF00_0000;
        dl.push(DrawCmd::solid_rect(0.0, 0.0, 4.0, 4.0, 0.0, 0xFFFF_FFFF));
        dl.push(DrawCmd::solid_rect(0.0, 0.0, 4.0, 4.0, 0.0, 0x80FF_0000));
        let img = SoftwareRenderer::new(4, 4).render(&dl);
        let p = px(&img, 1, 1);
        assert_eq!(p[3], 255);
        assert!(p[0] > 120 && p[1] < 140, "blended pixel {p:?}");
    }

    #[test]
    fn missing_texture_is_skipped_without_panic() {
        let mut dl = DrawList::new(8, 8);
        dl.push(DrawCmd::textured_rect(
            0.0,
            0.0,
            8.0,
            8.0,
            0.0,
            42,
            (0.0, 0.0, 1.0, 1.0),
            0xFFFF_FFFF,
        ));
        let img = SoftwareRenderer::new(8, 8).render(&dl);
        assert!(img.pixels.as_chunks::<4>().0.iter().all(|p| p[0] == 0));
    }
}
