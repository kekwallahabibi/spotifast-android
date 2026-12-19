//! Platform-agnostic GPU draw primitives shared by the Android GLES 3.0
//! renderer and the Linux software RGBA renderer.
//!
//! Colors are packed `0xAARRGGBB` (alpha in the high byte, then red, green,
//! blue). Texture coordinates (`uv_x`, `uv_y`, `uv_w`, `uv_h`) are normalized
//! to the texture's `[0, 1]` range, with `(0, 0)` at the top-left corner.

/// Kind of primitive encoded in a [`DrawCmd`].
///
/// The numeric value is stored in [`DrawCmd::kind`] so renderers can match on
/// a plain `u32` (important for the C-style GLES renderer).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DrawKind {
    SolidRect = 0,
    GradientRect = 1,
    TexturedRect = 2,
    GlyphRect = 3,
    Circle = 4,
    IconPlay = 5,
    IconPause = 6,
    IconNext = 7,
    IconPrev = 8,
    IconHeart = 9,
    IconHeartFilled = 10,
    IconHome = 11,
    IconSearch = 12,
    IconLibrary = 13,
    IconSettings = 14,
    IconBack = 15,
    IconShuffle = 16,
    IconRepeat = 17,
    IconCheck = 18,
}

impl DrawKind {
    /// Numeric discriminant stored in [`DrawCmd::kind`].
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// One batched draw command: an axis-aligned quad plus its paint parameters.
///
/// * `x, y, w, h` - destination rectangle in logical pixels.
/// * `radius` - corner radius for rounded-rectangle kinds (0 = sharp corners).
/// * `color0` - primary ARGB color (fill / tint / icon color).
/// * `color1` - secondary ARGB color (gradient bottom / circle rim).
/// * `uv_*` - normalized source rectangle for textured and glyph kinds.
/// * `texture_id` - texture registry slot (0 = none, 1 = glyph atlas).
/// * `kind` - one of [`DrawKind`]'s discriminants.
/// * `clip_idx` - index into [`DrawList::clips`]; out-of-range means no clip.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct DrawCmd {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    pub color0: u32,
    pub color1: u32,
    pub uv_x: f32,
    pub uv_y: f32,
    pub uv_w: f32,
    pub uv_h: f32,
    pub texture_id: u32,
    pub kind: u32,
    pub clip_idx: u32,
}

impl DrawCmd {
    /// Filled (optionally rounded) rectangle.
    pub fn solid_rect(x: f32, y: f32, w: f32, h: f32, radius: f32, color: u32) -> Self {
        Self {
            x,
            y,
            w,
            h,
            radius,
            color0: color,
            color1: color,
            kind: DrawKind::SolidRect.as_u32(),
            ..Self::default()
        }
    }

    /// Vertical gradient rectangle from `color0` (top) to `color1` (bottom).
    pub fn gradient_rect(
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color0: u32,
        color1: u32,
    ) -> Self {
        Self {
            radius,
            color0,
            color1,
            kind: DrawKind::GradientRect.as_u32(),
            ..Self::solid_rect(x, y, w, h, radius, color0)
        }
    }

    /// Texture-mapped quad, optionally rounded and tinted by `color0`.
    #[allow(clippy::too_many_arguments)]
    pub fn textured_rect(
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        texture_id: u32,
        uv: (f32, f32, f32, f32),
        tint: u32,
    ) -> Self {
        Self {
            x,
            y,
            w,
            h,
            radius,
            color0: tint,
            color1: tint,
            uv_x: uv.0,
            uv_y: uv.1,
            uv_w: uv.2,
            uv_h: uv.3,
            texture_id,
            kind: DrawKind::TexturedRect.as_u32(),
            clip_idx: 0,
        }
    }

    /// Single glyph blitted from the glyph atlas (nearest-neighbor sampled).
    #[allow(clippy::too_many_arguments)]
    pub fn glyph(
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        texture_id: u32,
        uv: (f32, f32, f32, f32),
        color: u32,
    ) -> Self {
        Self {
            x,
            y,
            w,
            h,
            radius: 0.0,
            color0: color,
            color1: color,
            uv_x: uv.0,
            uv_y: uv.1,
            uv_w: uv.2,
            uv_h: uv.3,
            texture_id,
            kind: DrawKind::GlyphRect.as_u32(),
            clip_idx: 0,
        }
    }

    /// Filled circle inscribed in the given bounding box.
    pub fn circle(x: f32, y: f32, diameter: f32, color: u32) -> Self {
        Self {
            x,
            y,
            w: diameter,
            h: diameter,
            radius: diameter * 0.5,
            color0: color,
            color1: color,
            kind: DrawKind::Circle.as_u32(),
            ..Self::default()
        }
    }

    /// Vector SDF icon drawn inside the given rectangle.
    pub fn icon(kind: DrawKind, x: f32, y: f32, w: f32, h: f32, color: u32) -> Self {
        Self {
            x,
            y,
            w,
            h,
            radius: 0.0,
            color0: color,
            color1: color,
            kind: kind.as_u32(),
            ..Self::default()
        }
    }

    /// Overrides the scissor clip index.
    pub fn with_clip(mut self, clip_idx: u32) -> Self {
        self.clip_idx = clip_idx;
        self
    }
}

/// Axis-aligned scissor rectangle in logical pixels.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct ClipRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl ClipRect {
    /// Creates a clip rectangle.
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: w.max(0.0),
            h: h.max(0.0),
        }
    }

    /// Clip covering an entire `width` x `height` viewport.
    pub fn full(width: u32, height: u32) -> Self {
        Self::new(0.0, 0.0, width as f32, height as f32)
    }

    /// Right edge.
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    /// Bottom edge.
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// True when the point lies inside (or on the edge of) the clip.
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    /// Intersection of two clips (empty clips collapse to zero area).
    pub fn intersect(&self, other: &ClipRect) -> ClipRect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        ClipRect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }
}

/// A frame's worth of draw commands plus its scissor table and clear color.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawList {
    pub cmds: Vec<DrawCmd>,
    pub clips: Vec<ClipRect>,
    pub width: u32,
    pub height: u32,
    pub clear_color: u32,
}

impl DrawList {
    /// Creates an empty list with a full-viewport clip at index 0.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            cmds: Vec::new(),
            clips: vec![ClipRect::full(width, height)],
            width,
            height,
            clear_color: 0xFF00_0000,
        }
    }

    /// Clears commands and clips (keeping the full-viewport clip at index 0).
    pub fn reset(&mut self, width: u32, height: u32) {
        self.cmds.clear();
        self.clips.clear();
        self.clips.push(ClipRect::full(width, height));
        self.width = width;
        self.height = height;
    }

    /// Appends a scissor rectangle and returns its index.
    ///
    /// Clips are append-only within a frame: entries are never removed, so
    /// commands that already reference an index stay valid.
    pub fn push_clip(&mut self, rect: ClipRect) -> u32 {
        self.clips.push(rect);
        (self.clips.len() - 1) as u32
    }

    /// Index of the most recently pushed clip (0 = full viewport at minimum).
    pub fn current_clip_idx(&self) -> u32 {
        self.clips.len().saturating_sub(1) as u32
    }

    /// Returns the clip for `idx`, falling back to the full viewport.
    pub fn clip_for(&self, idx: u32) -> ClipRect {
        self.clips
            .get(idx as usize)
            .copied()
            .unwrap_or_else(|| ClipRect::full(self.width, self.height))
    }

    /// Appends a command.
    pub fn push(&mut self, cmd: DrawCmd) {
        self.cmds.push(cmd);
    }

    /// Number of queued commands.
    pub fn len(&self) -> usize {
        self.cmds.len()
    }

    /// True when no command has been queued.
    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }
}

impl Default for DrawList {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn draw_cmd_is_repr_c_and_compact() {
        // 14 scalar fields x 4 bytes.
        assert_eq!(size_of::<DrawCmd>(), 56);
        assert_eq!(size_of::<ClipRect>(), 16);
        // Field order is part of the ABI shared with the GLES renderer.
        let cmd = DrawCmd {
            x: 1.0,
            y: 2.0,
            w: 3.0,
            h: 4.0,
            radius: 5.0,
            color0: 6,
            color1: 7,
            uv_x: 8.0,
            uv_y: 9.0,
            uv_w: 10.0,
            uv_h: 11.0,
            texture_id: 12,
            kind: 13,
            clip_idx: 14,
        };
        assert_eq!(cmd.x, 1.0);
        assert_eq!(cmd.clip_idx, 14);
    }

    #[test]
    fn constructors_set_kind_and_colors() {
        let rect = DrawCmd::solid_rect(1.0, 2.0, 30.0, 40.0, 8.0, 0xFF11_2233);
        assert_eq!(rect.kind, DrawKind::SolidRect.as_u32());
        assert_eq!(rect.color0, 0xFF11_2233);
        assert_eq!(rect.radius, 8.0);

        let grad = DrawCmd::gradient_rect(0.0, 0.0, 10.0, 20.0, 0.0, 0xFF00_0000, 0xFFFF_FFFF);
        assert_eq!(grad.kind, DrawKind::GradientRect.as_u32());
        assert_eq!(grad.color1, 0xFFFF_FFFF);

        let tex = DrawCmd::textured_rect(
            0.0,
            0.0,
            64.0,
            64.0,
            4.0,
            2,
            (0.0, 0.0, 1.0, 1.0),
            0xFFFF_FFFF,
        );
        assert_eq!(tex.kind, DrawKind::TexturedRect.as_u32());
        assert_eq!(tex.texture_id, 2);
        assert_eq!(tex.uv_w, 1.0);

        let glyph = DrawCmd::glyph(5.0, 6.0, 8.0, 16.0, 1, (0.1, 0.2, 0.3, 0.4), 0xFFFF_FFFF);
        assert_eq!(glyph.kind, DrawKind::GlyphRect.as_u32());
        assert_eq!(glyph.uv_h, 0.4);

        let circle = DrawCmd::circle(10.0, 10.0, 8.0, 0xFFAA_BBCC);
        assert_eq!(circle.kind, DrawKind::Circle.as_u32());
        assert_eq!(circle.w, 8.0);
        assert_eq!(circle.h, 8.0);

        let icon = DrawCmd::icon(DrawKind::IconHeart, 0.0, 0.0, 24.0, 24.0, 0xFFFF_0000);
        assert_eq!(icon.kind, DrawKind::IconHeart.as_u32());
    }

    #[test]
    fn clip_intersection_and_contains() {
        let a = ClipRect::new(0.0, 0.0, 100.0, 50.0);
        let b = ClipRect::new(20.0, 10.0, 100.0, 100.0);
        let i = a.intersect(&b);
        assert_eq!(i, ClipRect::new(20.0, 10.0, 80.0, 40.0));
        assert!(i.contains(20.0, 10.0));
        assert!(i.contains(99.0, 49.0));
        assert!(!i.contains(19.0, 10.0));

        let disjoint = a.intersect(&ClipRect::new(500.0, 500.0, 10.0, 10.0));
        assert_eq!(disjoint.w, 0.0);
        assert_eq!(disjoint.h, 0.0);
    }

    #[test]
    fn clip_stack_is_append_only_and_indices_stay_valid() {
        let mut dl = DrawList::new(320, 240);
        assert_eq!(dl.current_clip_idx(), 0);
        let idx_a = dl.push_clip(ClipRect::new(0.0, 10.0, 100.0, 100.0));
        let idx_b = dl.push_clip(ClipRect::new(10.0, 20.0, 50.0, 50.0));
        assert_eq!((idx_a, idx_b), (1, 2));
        assert_eq!(dl.current_clip_idx(), 2);
        assert_eq!(dl.clip_for(idx_a).h, 100.0);
        // Out-of-range falls back to the viewport.
        assert_eq!(dl.clip_for(99), ClipRect::full(320, 240));
    }

    #[test]
    fn reset_clears_commands_and_restores_full_clip() {
        let mut dl = DrawList::new(100, 100);
        dl.push_clip(ClipRect::new(1.0, 2.0, 3.0, 4.0));
        dl.push(DrawCmd::solid_rect(0.0, 0.0, 10.0, 10.0, 0.0, 0xFFFF_FFFF));
        assert_eq!(dl.len(), 1);
        assert!(!dl.is_empty());
        dl.reset(200, 150);
        assert!(dl.is_empty());
        assert_eq!(dl.clips.len(), 1);
        assert_eq!(dl.clips[0], ClipRect::full(200, 150));
        assert_eq!((dl.width, dl.height), (200, 150));
    }

    #[test]
    fn all_draw_kinds_have_unique_discriminants() {
        let kinds = [
            DrawKind::SolidRect,
            DrawKind::GradientRect,
            DrawKind::TexturedRect,
            DrawKind::GlyphRect,
            DrawKind::Circle,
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
        for (i, kind) in kinds.iter().enumerate() {
            assert_eq!(kind.as_u32(), i as u32);
        }
    }
}
