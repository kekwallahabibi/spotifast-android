//! EGL 1.4 + single-pass GLES 3.0 batched-quad renderer for
//! [`spotifast_ui::draw_list::DrawList`]s.
//!
//! One shader program renders every [`DrawKind`](spotifast_ui::draw_list::DrawKind)
//! variant (0..=18): SDF rounded rectangles with anti-aliasing, vertical
//! gradients, textured album art, bilinear-filtered glyph-atlas quads,
//! circles, and the same vector SDF icons as the software renderer in
//! `spotifast-ui` (identical distance constants). Commands are batched
//! into one dynamic vertex buffer; contiguous runs sharing a texture and
//! clip rectangle are flushed with a single `glDrawArrays` under
//! `glScissor` (Y-flipped: GL's origin is bottom-left, the draw list's is
//! top-left).
//!
//! The pure helpers (vertex packing, shader sources, scissor math, color
//! unpacking) compile and are tested on the Linux host; the GL/EGL calls
//! themselves are `#[cfg(target_os = "android")]`.

use std::collections::HashMap;

#[cfg(target_os = "android")]
use spotifast_codec::image::RgbaImage;
#[cfg(target_os = "android")]
use spotifast_ui::draw_list::DrawList;
use spotifast_ui::draw_list::{ClipRect, DrawCmd};
use spotifast_ui::font::ATLAS_TEXTURE_ID;

use crate::ffi::*;

/// Texture id reserved for the glyph atlas (bilinearly filtered).
pub const GLYPH_TEXTURE_ID: u32 = ATLAS_TEXTURE_ID;

/// `EGL_CONTEXT_LOST` (EGL 1.4): the context was reset (e.g. the driver
/// reclaimed it); every GL object is invalid and must be rebuilt.
pub const EGL_CONTEXT_LOST: EglInt = 0x300E;

/// Outcome of one [`EglGlesRenderer::render_frame`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// The frame was drawn and the buffers swapped.
    Drawn,
    /// Nothing was drawn (no bound surface or zero-size viewport); the caller
    /// keeps any forced frame pending.
    Skipped,
    /// EGL could not make the surface current or swap: the caller must tear
    /// the renderer down and rebuild it.
    ContextLost,
}

/// GLES 3.0 vertex shader (`#version 300 es`).
///
/// Position/size/corner attributes carry each quad's logical-pixel rect
/// (top-left origin, y down); the vertex shader flips Y into GL NDC space
/// while `vLocal` stays in draw-list space so the fragment SDF math
/// matches the software renderer exactly.
pub const VERTEX_SHADER_SRC: &str = "\
#version 300 es
in vec2 aPos;
in vec2 aSize;
in vec2 aCorner;
in vec4 aColor0;
in vec4 aColor1;
in vec4 aUv;
in float aRadius;
in float aKind;
uniform vec2 uViewport;
out vec2 vLocal;
out vec2 vSize;
out vec4 vColor0;
out vec4 vColor1;
out vec2 vUv;
out float vRadius;
out float vKind;
out float vIconScale;
void main() {
  vLocal = aCorner * aSize;
  vSize = aSize;
  vColor0 = aColor0;
  vColor1 = aColor1;
  vUv = aUv.xy + aCorner * aUv.zw;
  vRadius = aRadius;
  vKind = aKind;
  vIconScale = min(aSize.x, aSize.y) * 0.5;
  vec2 ndc = vec2(aPos.x / uViewport.x * 2.0 - 1.0,
                  1.0 - aPos.y / uViewport.y * 2.0);
  gl_Position = vec4(ndc, 0.0, 1.0);
}
";

/// GLES 3.0 fragment shader: one branch per `DrawKind` (0..=18).
pub const FRAGMENT_SHADER_SRC: &str = "\
#version 300 es
precision mediump float;
uniform sampler2D uTex;
in vec2 vLocal;
in vec2 vSize;
in vec4 vColor0;
in vec4 vColor1;
in vec2 vUv;
in float vRadius;
in float vKind;
in float vIconScale;
out vec4 fragColor;
float sdRoundBox(vec2 p, vec2 b, float r) {
  float rr = clamp(r, 0.0, min(b.x, b.y));
  vec2 q = abs(p) - b + rr;
  return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - rr;
}
float sdCircle(vec2 p, vec2 c, float r) {
  return length(p - c) - r;
}
float sdCapsule(vec2 p, vec2 a, vec2 b, float r) {
  vec2 pa = p - a;
  vec2 ba = b - a;
  float h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.000001), 0.0, 1.0);
  return length(pa - ba * h) - r;
}
float edgeDist(vec2 p, vec2 a, vec2 b, vec2 inside) {
  vec2 e = b - a;
  float len = max(length(e), 0.000001);
  vec2 w = p - a;
  float s = (e.x * (inside.y - a.y) - e.y * (inside.x - a.x) > 0.0) ? -1.0 : 1.0;
  return s * (e.x * w.y - e.y * w.x) / len;
}
float sdTriangle(vec2 p, vec2 a, vec2 b, vec2 c) {
  return max(edgeDist(p, a, b, c), max(edgeDist(p, b, c, a), edgeDist(p, c, a, b)));
}
float iconDistance(int k, vec2 p) {
  if (k == 5) {
    return sdTriangle(p, vec2(-0.42, -0.66), vec2(-0.42, 0.66), vec2(0.76, 0.0)) - 0.07;
  }
  if (k == 6) {
    return min(sdRoundBox(p + vec2(0.34, 0.0), vec2(0.17, 0.66), 0.07),
               sdRoundBox(p - vec2(0.34, 0.0), vec2(0.17, 0.66), 0.07));
  }
  if (k == 7) {
    float tri = sdTriangle(p, vec2(-0.68, -0.58), vec2(-0.68, 0.58), vec2(0.34, 0.0)) - 0.06;
    float bar = sdRoundBox(p - vec2(0.56, 0.0), vec2(0.11, 0.62), 0.05);
    return min(tri, bar);
  }
  if (k == 8) {
    float tri = sdTriangle(p, vec2(0.68, -0.58), vec2(0.68, 0.58), vec2(-0.34, 0.0)) - 0.06;
    float bar = sdRoundBox(p + vec2(0.56, 0.0), vec2(0.11, 0.62), 0.05);
    return min(tri, bar);
  }
  if (k == 9 || k == 10) {
    float px = abs(p.x) * 0.86;
    float py = (0.76 - p.y) * 0.86;
    float filled;
    if (py + px > 1.0) {
      filled = (length(vec2(px - 0.25, py - 0.75)) - 0.35355339) / 0.86;
    } else {
      float a = length(vec2(px, py - 1.0));
      float t = 0.5 * max(px + py, 0.0);
      float b = length(vec2(px - t, py - t));
      float d = min(a, b) / 0.86;
      filled = (px - py < 0.0) ? -d : d;
    }
    return (k == 10) ? filled : (abs(filled) - 0.085);
  }
  if (k == 11) {
    float s = 0.085;
    float d = sdCapsule(p, vec2(0.0, -0.78), vec2(-0.74, -0.18), s);
    d = min(d, sdCapsule(p, vec2(0.0, -0.78), vec2(0.74, -0.18), s));
    d = min(d, sdCapsule(p, vec2(-0.74, -0.18), vec2(-0.74, 0.74), s));
    d = min(d, sdCapsule(p, vec2(0.74, -0.18), vec2(0.74, 0.74), s));
    d = min(d, sdCapsule(p, vec2(-0.74, 0.74), vec2(-0.24, 0.74), s));
    d = min(d, sdCapsule(p, vec2(0.24, 0.74), vec2(0.74, 0.74), s));
    d = min(d, sdCapsule(p, vec2(-0.24, 0.74), vec2(-0.24, 0.22), s));
    d = min(d, sdCapsule(p, vec2(0.24, 0.74), vec2(0.24, 0.22), s));
    d = min(d, sdCapsule(p, vec2(-0.24, 0.22), vec2(0.24, 0.22), s));
    return d;
  }
  if (k == 12) {
    float ring = abs(sdCircle(p, vec2(-0.15, -0.15), 0.50)) - 0.085;
    float handle = sdCapsule(p, vec2(0.23, 0.23), vec2(0.76, 0.76), 0.095);
    return min(ring, handle);
  }
  if (k == 13) {
    float s1 = sdCapsule(p, vec2(-0.62, -0.68), vec2(-0.62, 0.68), 0.09);
    float s2 = sdCapsule(p, vec2(-0.20, -0.68), vec2(-0.20, 0.68), 0.09);
    float s3 = sdCapsule(p, vec2(0.16, -0.62), vec2(0.68, 0.66), 0.09);
    return min(s1, min(s2, s3));
  }
  if (k == 14) {
    float d = abs(sdCircle(p, vec2(0.0, 0.0), 0.44)) - 0.13;
    d = min(d, sdCapsule(p, vec2(0.48, 0.0), vec2(0.72, 0.0), 0.11));
    d = min(d, sdCapsule(p, vec2(-0.48, 0.0), vec2(-0.72, 0.0), 0.11));
    d = min(d, sdCapsule(p, vec2(0.24, 0.4157), vec2(0.36, 0.6235), 0.11));
    d = min(d, sdCapsule(p, vec2(-0.24, 0.4157), vec2(-0.36, 0.6235), 0.11));
    d = min(d, sdCapsule(p, vec2(0.24, -0.4157), vec2(0.36, -0.6235), 0.11));
    d = min(d, sdCapsule(p, vec2(-0.24, -0.4157), vec2(-0.36, -0.6235), 0.11));
    return d;
  }
  if (k == 15) {
    return min(sdCapsule(p, vec2(0.22, -0.66), vec2(-0.44, 0.0), 0.095),
               sdCapsule(p, vec2(-0.44, 0.0), vec2(0.22, 0.66), 0.095));
  }
  if (k == 16) {
    float s = 0.075;
    float p1 = min(sdCapsule(p, vec2(-0.78, -0.44), vec2(-0.34, -0.44), s),
                   min(sdCapsule(p, vec2(-0.34, -0.44), vec2(0.26, 0.44), s),
                       sdCapsule(p, vec2(0.26, 0.44), vec2(0.68, 0.44), s)));
    float p2 = min(sdCapsule(p, vec2(-0.78, 0.44), vec2(-0.34, 0.44), s),
                   min(sdCapsule(p, vec2(-0.34, 0.44), vec2(0.26, -0.44), s),
                       sdCapsule(p, vec2(0.26, -0.44), vec2(0.68, -0.44), s)));
    float h1 = min(sdCapsule(p, vec2(0.46, -0.68), vec2(0.74, -0.44), s),
                   sdCapsule(p, vec2(0.46, -0.20), vec2(0.74, -0.44), s));
    float h2 = min(sdCapsule(p, vec2(0.46, 0.20), vec2(0.74, 0.44), s),
                   sdCapsule(p, vec2(0.46, 0.68), vec2(0.74, 0.44), s));
    return min(min(p1, p2), min(h1, h2));
  }
  if (k == 17) {
    float s = 0.075;
    float top = min(sdCapsule(p, vec2(-0.68, -0.08), vec2(-0.68, -0.32), s),
                    min(sdCapsule(p, vec2(-0.68, -0.32), vec2(-0.48, -0.50), s),
                        min(sdCapsule(p, vec2(-0.48, -0.50), vec2(0.64, -0.50), s),
                            min(sdCapsule(p, vec2(0.42, -0.72), vec2(0.68, -0.50), s),
                                sdCapsule(p, vec2(0.42, -0.28), vec2(0.68, -0.50), s)))));
    float bot = min(sdCapsule(p, vec2(0.68, 0.08), vec2(0.68, 0.32), s),
                    min(sdCapsule(p, vec2(0.68, 0.32), vec2(0.48, 0.50), s),
                        min(sdCapsule(p, vec2(0.48, 0.50), vec2(-0.64, 0.50), s),
                            min(sdCapsule(p, vec2(-0.42, 0.28), vec2(-0.68, 0.50), s),
                                sdCapsule(p, vec2(-0.42, 0.72), vec2(-0.68, 0.50), s)))));
    return min(top, bot);
  }
  if (k == 18) {
    return min(sdCapsule(p, vec2(-0.64, 0.06), vec2(-0.16, 0.54), 0.11),
               sdCapsule(p, vec2(-0.16, 0.54), vec2(0.68, -0.48), 0.11));
  }
  return 1.0;
}
void main() {
  int kind = int(vKind + 0.5);
  vec2 center = vLocal - vSize * 0.5;
  float cov = 1.0;
  vec4 col = vColor0;
  if (kind == 0 || kind == 1) {
    float d = sdRoundBox(center, vSize * 0.5, vRadius);
    cov = clamp(0.5 - d, 0.0, 1.0);
    if (kind == 1) {
      float t = (vSize.y > 0.0) ? clamp(vLocal.y / vSize.y, 0.0, 1.0) : 0.0;
      col = mix(vColor0, vColor1, t);
    }
  } else if (kind == 2) {
    float d = sdRoundBox(center, vSize * 0.5, vRadius);
    cov = clamp(0.5 - d, 0.0, 1.0);
    col = texture(uTex, vUv) * vColor0;
  } else if (kind == 3) {
    vec4 tx = texture(uTex, vUv);
    col = vec4(vColor0.rgb, tx.a * vColor0.a);
    cov = 1.0;
  } else if (kind == 4) {
    float r = min(vSize.x, vSize.y) * 0.5;
    float dist = length(center);
    cov = clamp(0.5 - (dist - r), 0.0, 1.0);
    float t = clamp(dist / max(r, 1.0), 0.0, 1.0);
    col = mix(vColor0, vColor1, t);
  } else if (kind >= 5 && kind <= 18) {
    float s = vIconScale;
    vec2 p = (s > 0.0) ? (center / s) : vec2(0.0);
    float d = iconDistance(kind, p);
    cov = clamp(0.5 - d * s, 0.0, 1.0);
    col = vColor0;
  } else {
    discard;
  }
  float a = col.a * cov;
  if (a <= 0.001) {
    discard;
  }
  fragColor = vec4(col.rgb, a);
}
";

/// Returns `(vertex_src, fragment_src)` for the requested ES version.
///
/// ES 3.0 returns the `#version 300 es` sources verbatim. The ES 2.0
/// fallback mechanically lowers them to `#version 100` (`in`→`attribute` /
/// `varying`, `out vec4 fragColor`→`gl_FragColor`, sampling call renamed),
/// keeping the SDF math identical.
pub fn shader_sources(es3: bool) -> (String, String) {
    if es3 {
        (
            VERTEX_SHADER_SRC.to_string(),
            FRAGMENT_SHADER_SRC.to_string(),
        )
    } else {
        let vertex = VERTEX_SHADER_SRC
            .replace("#version 300 es", "#version 100")
            .replace("in vec2", "attribute vec2")
            .replace("in vec4", "attribute vec4")
            .replace("in float", "attribute float")
            .replace("out vec2", "varying vec2")
            .replace("out vec4", "varying vec4")
            .replace("out float", "varying float");
        let fragment = FRAGMENT_SHADER_SRC
            .replace("#version 300 es", "#version 100")
            .replace("in vec2", "varying vec2")
            .replace("in vec4", "varying vec4")
            .replace("in float", "varying float")
            .replace("out vec4 fragColor;", "")
            .replace("fragColor =", "gl_FragColor =")
            .replace("texture(", "texture2D(");
        (vertex, fragment)
    }
}

/// Unpacks a `0xAARRGGBB` draw-list color into normalized RGBA floats.
pub fn unpack_argb(color: u32) -> [f32; 4] {
    [
        ((color >> 16) & 0xFF) as f32 / 255.0,
        ((color >> 8) & 0xFF) as f32 / 255.0,
        (color & 0xFF) as f32 / 255.0,
        ((color >> 24) & 0xFF) as f32 / 255.0,
    ]
}

/// GL texture filter for a registry id.
///
/// Every texture is sampled bilinearly: the glyph atlas is baked with
/// anti-aliased coverage, so smooth filtering is what keeps it sharp at any
/// UI scale (nearest-neighbour would re-introduce jaggies), and album art is
/// scaled down from 96 px anyway. The id parameter is kept so individual
/// textures can override the default later.
pub fn texture_filter_for_id(_texture_id: u32) -> GlUint {
    GL_LINEAR
}

/// Converts a draw-list clip (top-left origin, y down) into a
/// `glScissor` rectangle (bottom-left origin, y up):
/// `gl_y = viewport_height - (clip.y + clip.h)`.
pub fn gl_scissor_rect(clip: &ClipRect, viewport_height: u32) -> (GlInt, GlInt, GlInt, GlInt) {
    let vh = viewport_height as f32;
    let x = clip.x.max(0.0).floor();
    let w = clip.w.max(0.0).ceil();
    let h = clip.h.max(0.0).ceil();
    let gl_y = (vh - (clip.y + clip.h)).max(0.0).floor();
    (x as GlInt, gl_y as GlInt, w as GlInt, h as GlInt)
}

/// Interleaved GPU vertex (20 `f32`s = 80 bytes), matching the shader's
/// attribute order `aPos, aSize, aCorner, aColor0, aColor1, aUv, aRadius,
/// aKind` at byte offsets 0, 8, 16, 24, 40, 56, 72, 76.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuVertex {
    /// Logical-pixel position of this corner (top-left origin).
    pub pos: [f32; 2],
    /// Quad width/height in logical pixels.
    pub size: [f32; 2],
    /// This corner: components in {0, 1}.
    pub corner: [f32; 2],
    /// Primary ARGB color unpacked to RGBA floats.
    pub color0: [f32; 4],
    /// Secondary ARGB color unpacked to RGBA floats.
    pub color1: [f32; 4],
    /// `(uv_x, uv_y, uv_w, uv_h)` from the command.
    pub uv: [f32; 4],
    /// Corner radius in logical pixels.
    pub radius: f32,
    /// `DrawKind` discriminant as a float (exact for 0..=18).
    pub kind: f32,
}

/// Appends the six vertices (two triangles) of `cmd`'s quad to `out`.
pub fn build_quad_vertices(cmd: &DrawCmd, out: &mut Vec<GpuVertex>) {
    let color0 = unpack_argb(cmd.color0);
    let color1 = unpack_argb(cmd.color1);
    let uv = [cmd.uv_x, cmd.uv_y, cmd.uv_w, cmd.uv_h];
    const CORNERS: [(f32, f32); 6] = [
        (0.0, 0.0),
        (1.0, 0.0),
        (1.0, 1.0),
        (0.0, 0.0),
        (1.0, 1.0),
        (0.0, 1.0),
    ];
    for corner in CORNERS {
        out.push(GpuVertex {
            pos: [cmd.x + corner.0 * cmd.w, cmd.y + corner.1 * cmd.h],
            size: [cmd.w, cmd.h],
            corner: [corner.0, corner.1],
            color0,
            color1,
            uv,
            radius: cmd.radius,
            kind: cmd.kind as f32,
        });
    }
}

// ---------------------------------------------------------------------------
// Android-only EGL/GLES implementation
// ---------------------------------------------------------------------------

/// EGL/GLES3 renderer bound to one `ANativeWindow` on one thread.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct EglGlesRenderer {
    display: EglDisplay,
    /// Config the context and every window surface are created from.
    config: EglConfig,
    surface: EglSurface,
    context: EglContext,
    program: GlUint,
    vao: GlUint,
    vbo: GlUint,
    uniform_viewport: GlInt,
    uniform_tex: GlInt,
    textures: HashMap<u32, GlUint>,
    scratch: Vec<GpuVertex>,
    es3: bool,
}

#[cfg(target_os = "android")]
impl EglGlesRenderer {
    /// Creates an EGL 1.4 ES 3.0 display/config/window-surface/context
    /// (falling back to ES 2.0 config/context if no ES3 config exists) and
    /// compiles the batched-quad program.
    ///
    /// # Safety
    /// `window` must be a valid `ANativeWindow` owned by the caller for
    /// the lifetime of the returned renderer; must be called on the
    /// thread that will use the renderer (current GL context is per-thread).
    pub unsafe fn new(window: *mut ANativeWindow) -> Result<Self, String> {
        if window.is_null() {
            return Err("EglGlesRenderer::new: null window".to_string());
        }
        let display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
        if display == EGL_NO_DISPLAY {
            return Err(format!("eglGetDisplay failed (0x{:x})", eglGetError()));
        }
        let mut major: EglInt = 0;
        let mut minor: EglInt = 0;
        if eglInitialize(display, &mut major, &mut minor) == EGL_FALSE {
            let err = eglGetError();
            eglTerminate(display);
            return Err(format!("eglInitialize failed (0x{err:x})"));
        }

        // Try ES 3.0 first, then ES 2.0.
        let mut config: EglConfig = std::ptr::null_mut();
        let mut context: EglContext = EGL_NO_CONTEXT;
        let mut es3 = false;
        for (renderable_bit, version) in [(EGL_OPENGL_ES3_BIT, 3), (EGL_OPENGL_ES2_BIT, 2)] {
            let attribs: [EglInt; 14] = [
                EGL_SURFACE_TYPE,
                EGL_WINDOW_BIT,
                EGL_RENDERABLE_TYPE,
                renderable_bit,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                8,
                EGL_NONE,
                EGL_NONE,
            ];
            let mut num: EglInt = 0;
            let mut cfg: EglConfig = std::ptr::null_mut();
            if eglChooseConfig(display, attribs.as_ptr(), &mut cfg, 1, &mut num) == EGL_FALSE
                || num <= 0
                || cfg.is_null()
            {
                continue;
            }
            let ctx_attribs: [EglInt; 3] = [EGL_CONTEXT_CLIENT_VERSION, version, EGL_NONE];
            let ctx = eglCreateContext(display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
            if ctx != EGL_NO_CONTEXT {
                config = cfg;
                context = ctx;
                es3 = version == 3;
                break;
            }
        }
        if context == EGL_NO_CONTEXT || config.is_null() {
            let err = eglGetError();
            eglTerminate(display);
            return Err(format!("no EGL ES config/context (0x{err:x})"));
        }

        let surface = eglCreateWindowSurface(display, config, window, std::ptr::null());
        if surface == EGL_NO_SURFACE {
            let err = eglGetError();
            eglDestroyContext(display, context);
            eglTerminate(display);
            return Err(format!("eglCreateWindowSurface failed (0x{err:x})"));
        }
        if eglMakeCurrent(display, surface, surface, context) == EGL_FALSE {
            let err = eglGetError();
            eglDestroySurface(display, surface);
            eglDestroyContext(display, context);
            eglTerminate(display);
            return Err(format!("eglMakeCurrent failed (0x{err:x})"));
        }
        eglSwapInterval(display, 1);

        let mut renderer = Self {
            display,
            config,
            surface,
            context,
            program: 0,
            vao: 0,
            vbo: 0,
            uniform_viewport: -1,
            uniform_tex: -1,
            textures: HashMap::new(),
            scratch: Vec::new(),
            es3,
        };
        if let Err(e) = renderer.compile_program() {
            renderer.teardown();
            return Err(e);
        }
        Ok(renderer)
    }

    /// Unbinds and destroys the window surface while keeping the EGL
    /// display, context and every GL object (program, VAO, VBO, textures)
    /// alive, so [`Self::recreate_surface`] reuses them instead of forcing a
    /// texture re-upload.
    ///
    /// # Safety
    /// Must be called on the thread that owns this renderer's GL context.
    pub unsafe fn destroy_surface(&mut self) {
        if self.display == EGL_NO_DISPLAY {
            return;
        }
        eglMakeCurrent(self.display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if self.surface != EGL_NO_SURFACE {
            eglDestroySurface(self.display, self.surface);
            self.surface = EGL_NO_SURFACE;
        }
    }

    /// Creates a new window surface for `window` on the kept EGL context and
    /// makes it current.
    ///
    /// # Safety
    /// `window` must be a valid `ANativeWindow` kept alive by the caller;
    /// must be called on the thread that owns this renderer's GL context.
    pub unsafe fn recreate_surface(&mut self, window: *mut ANativeWindow) -> Result<(), String> {
        if self.display == EGL_NO_DISPLAY || self.context == EGL_NO_CONTEXT {
            return Err("recreate_surface: renderer has no EGL context".to_string());
        }
        if window.is_null() {
            return Err("recreate_surface: null window".to_string());
        }
        if self.surface != EGL_NO_SURFACE {
            self.destroy_surface();
        }
        let surface = eglCreateWindowSurface(self.display, self.config, window, std::ptr::null());
        if surface == EGL_NO_SURFACE {
            let err = eglGetError();
            return Err(format!("eglCreateWindowSurface failed (0x{err:x})"));
        }
        self.surface = surface;
        if eglMakeCurrent(self.display, surface, surface, self.context) == EGL_FALSE {
            let err = eglGetError();
            eglDestroySurface(self.display, surface);
            self.surface = EGL_NO_SURFACE;
            return Err(format!("eglMakeCurrent failed (0x{err:x})"));
        }
        eglSwapInterval(self.display, 1);
        Ok(())
    }

    /// True while a window surface is bound and usable for rendering.
    pub fn has_surface(&self) -> bool {
        self.display != EGL_NO_DISPLAY && self.surface != EGL_NO_SURFACE
    }

    /// Compiles/links the program and sets up the VAO/VBO attribute layout.
    unsafe fn compile_program(&mut self) -> Result<(), String> {
        let (vs_src, fs_src) = shader_sources(self.es3);
        let vs = compile_shader(GL_VERTEX_SHADER, &vs_src)?;
        let fs = match compile_shader(GL_FRAGMENT_SHADER, &fs_src) {
            Ok(s) => s,
            Err(e) => {
                glDeleteShader(vs);
                return Err(e);
            }
        };
        let program = glCreateProgram();
        if program == 0 {
            glDeleteShader(vs);
            glDeleteShader(fs);
            return Err("glCreateProgram returned 0".to_string());
        }
        const ATTRIBUTES: [(GlUint, &str); 8] = [
            (0, "aPos"),
            (1, "aSize"),
            (2, "aCorner"),
            (3, "aColor0"),
            (4, "aColor1"),
            (5, "aUv"),
            (6, "aRadius"),
            (7, "aKind"),
        ];
        for (location, name) in ATTRIBUTES {
            let c_name = std::ffi::CString::new(name).unwrap_or_default();
            glBindAttribLocation(program, location, c_name.as_ptr() as *const GlChar);
        }
        glAttachShader(program, vs);
        glAttachShader(program, fs);
        glLinkProgram(program);
        glDeleteShader(vs);
        glDeleteShader(fs);
        let mut status: GlInt = 0;
        glGetProgramiv(program, GL_LINK_STATUS, &mut status);
        if status == 0 {
            let log = program_info_log(program);
            glDeleteProgram(program);
            return Err(format!("program link failed: {log}"));
        }
        self.program = program;
        let vp = std::ffi::CString::new("uViewport").unwrap_or_default();
        let tex = std::ffi::CString::new("uTex").unwrap_or_default();
        self.uniform_viewport = glGetUniformLocation(program, vp.as_ptr() as *const GlChar);
        self.uniform_tex = glGetUniformLocation(program, tex.as_ptr() as *const GlChar);

        glGenVertexArrays(1, &mut self.vao);
        glGenBuffers(1, &mut self.vbo);
        glBindVertexArray(self.vao);
        glBindBuffer(GL_ARRAY_BUFFER, self.vbo);
        let stride = std::mem::size_of::<GpuVertex>() as GlInt;
        let fields: [(GlUint, GlInt, usize); 8] = [
            (0, 2, std::mem::offset_of!(GpuVertex, pos)),
            (1, 2, std::mem::offset_of!(GpuVertex, size)),
            (2, 2, std::mem::offset_of!(GpuVertex, corner)),
            (3, 4, std::mem::offset_of!(GpuVertex, color0)),
            (4, 4, std::mem::offset_of!(GpuVertex, color1)),
            (5, 4, std::mem::offset_of!(GpuVertex, uv)),
            (6, 1, std::mem::offset_of!(GpuVertex, radius)),
            (7, 1, std::mem::offset_of!(GpuVertex, kind)),
        ];
        for (index, components, offset) in fields {
            glEnableVertexAttribArray(index);
            glVertexAttribPointer(
                index,
                components,
                GL_FLOAT,
                GL_FALSE,
                stride,
                offset as GlVoidPtr,
            );
        }
        glBindVertexArray(0);
        Ok(())
    }

    /// Destroys surface/context/program/textures and terminates the
    /// display. Idempotent; safe to call more than once.
    ///
    /// # Safety
    /// Must be called on the thread that owns this renderer's current GL
    /// context (the thread that called [`EglGlesRenderer::new`]).
    pub unsafe fn teardown(&mut self) {
        if self.display == EGL_NO_DISPLAY {
            return;
        }
        // GL deletions need a current context. After `destroy_surface`
        // the context is detached; bind it (surfaceless when no surface is
        // left). EGL 1.4 does not guarantee a surfaceless context, so when
        // the bind fails the deletions are skipped: destroying the context
        // below frees its objects anyway and deleting without a current
        // context is undefined.
        let context_current = if self.context == EGL_NO_CONTEXT {
            false
        } else if self.surface != EGL_NO_SURFACE {
            eglMakeCurrent(self.display, self.surface, self.surface, self.context) == EGL_TRUE
        } else {
            eglMakeCurrent(self.display, EGL_NO_SURFACE, EGL_NO_SURFACE, self.context) == EGL_TRUE
        };
        if context_current {
            let names: Vec<GlUint> = self.textures.values().copied().collect();
            if !names.is_empty() {
                glDeleteTextures(names.len() as GlInt, names.as_ptr());
            }
            if self.vao != 0 {
                glDeleteVertexArrays(1, &self.vao);
            }
            if self.vbo != 0 {
                glDeleteBuffers(1, &self.vbo);
            }
            if self.program != 0 {
                glDeleteProgram(self.program);
            }
        }
        self.textures.clear();
        self.vao = 0;
        self.vbo = 0;
        self.program = 0;
        eglMakeCurrent(self.display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if self.surface != EGL_NO_SURFACE {
            eglDestroySurface(self.display, self.surface);
            self.surface = EGL_NO_SURFACE;
        }
        if self.context != EGL_NO_CONTEXT {
            eglDestroyContext(self.display, self.context);
            self.context = EGL_NO_CONTEXT;
        }
        eglTerminate(self.display);
        self.display = EGL_NO_DISPLAY;
    }

    /// Current surface size via `eglQuerySurface`.
    ///
    /// # Safety
    /// Must be called on the thread that owns this renderer's GL context.
    pub unsafe fn query_size(&self) -> Option<(u32, u32)> {
        if self.display == EGL_NO_DISPLAY || self.surface == EGL_NO_SURFACE {
            return None;
        }
        let mut w: EglInt = 0;
        let mut h: EglInt = 0;
        if eglQuerySurface(self.display, self.surface, EGL_WIDTH, &mut w) == EGL_FALSE
            || eglQuerySurface(self.display, self.surface, EGL_HEIGHT, &mut h) == EGL_FALSE
            || w <= 0
            || h <= 0
        {
            return None;
        }
        Some((w as u32, h as u32))
    }

    /// Uploads (or replaces) one RGBA8 texture by registry id.
    ///
    /// # Safety
    /// Must be called on the thread that owns this renderer's GL context;
    /// `image.pixels` must hold at least `width * height * 4` bytes.
    pub unsafe fn upload_texture(&mut self, id: u32, image: &RgbaImage) {
        if image.width == 0 || image.height == 0 || image.pixels.is_empty() {
            return;
        }
        if let Some(old) = self.textures.remove(&id) {
            glDeleteTextures(1, &old);
        }
        let mut name: GlUint = 0;
        glGenTextures(1, &mut name);
        if name == 0 {
            return;
        }
        glBindTexture(GL_TEXTURE_2D, name);
        glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
        let filter = texture_filter_for_id(id) as GlInt;
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as GlInt);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as GlInt);
        glTexImage2D(
            GL_TEXTURE_2D,
            0,
            GL_RGBA8 as GlInt,
            image.width as GlInt,
            image.height as GlInt,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            image.pixels.as_ptr() as GlVoidPtr,
        );
        self.textures.insert(id, name);
    }

    /// Uploads every pending texture produced by
    /// `SpotifastApp::take_pending_texture_uploads`.
    ///
    /// # Safety
    /// Same requirements as [`EglGlesRenderer::upload_texture`].
    pub unsafe fn upload_textures(&mut self, uploads: &[(u32, RgbaImage)]) {
        for (id, image) in uploads {
            self.upload_texture(*id, image);
        }
    }

    /// Flushes vertices `[run_start, run_end)` with `texture_id` bound and
    /// `clip` applied as the GL scissor rectangle.
    unsafe fn flush_run(
        &mut self,
        run_start: usize,
        run_end: usize,
        texture_id: u32,
        clip: &ClipRect,
        viewport_height: u32,
    ) {
        if run_end <= run_start {
            return;
        }
        let bound = self.textures.get(&texture_id).copied().unwrap_or(0);
        glBindTexture(GL_TEXTURE_2D, bound);
        let (sx, sy, sw, sh) = gl_scissor_rect(clip, viewport_height);
        glScissor(sx, sy, sw, sh);
        let count = run_end - run_start;
        let bytes = count * std::mem::size_of::<GpuVertex>();
        glBufferData(
            GL_ARRAY_BUFFER,
            bytes as GlIntPtr,
            self.scratch[run_start..run_end].as_ptr() as GlVoidPtr,
            GL_STREAM_DRAW,
        );
        glDrawArrays(GL_TRIANGLES, 0, count as GlInt);
    }

    /// Renders one complete [`DrawList`] and swaps buffers.
    ///
    /// Returns [`FrameOutcome::Skipped`] without touching GL when no surface
    /// is bound or the surface reports no valid size (the caller keeps its
    /// forced frame), [`FrameOutcome::Drawn`] after a successful swap, and
    /// [`FrameOutcome::ContextLost`] when EGL cannot make the surface current
    /// or loses the context (the caller must tear down and rebuild).
    ///
    /// # Safety
    /// Must be called on the thread that owns this renderer's GL context
    /// while its window surface is alive.
    pub unsafe fn render_frame(&mut self, dl: &DrawList) -> FrameOutcome {
        if self.display == EGL_NO_DISPLAY || self.program == 0 || self.surface == EGL_NO_SURFACE {
            return FrameOutcome::Skipped;
        }
        if eglMakeCurrent(self.display, self.surface, self.surface, self.context) == EGL_FALSE {
            let err = eglGetError();
            log_error(&format!("eglMakeCurrent failed (0x{err:x})"));
            return FrameOutcome::ContextLost;
        }
        // A surface that reports no valid size (minimized/zero-sized window)
        // must not be drawn with stale draw-list dimensions and swapped: keep
        // the frame pending and retry once the surface has a size.
        let (vw, vh) = match self.query_size() {
            Some(size) => size,
            None => return FrameOutcome::Skipped,
        };
        let clear = unpack_argb(dl.clear_color);
        glViewport(0, 0, vw as GlInt, vh as GlInt);
        glClearColor(clear[0], clear[1], clear[2], clear[3]);
        glClear(GL_COLOR_BUFFER_BIT);
        glEnable(GL_BLEND);
        glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
        glEnable(GL_SCISSOR_TEST);
        glDisable(GL_DEPTH_TEST);
        glDisable(GL_CULL_FACE);
        glUseProgram(self.program);
        glUniform2f(self.uniform_viewport, vw as f32, vh as f32);
        glUniform1i(self.uniform_tex, 0);
        glActiveTexture(GL_TEXTURE0);
        glBindVertexArray(self.vao);
        glBindBuffer(GL_ARRAY_BUFFER, self.vbo);

        self.scratch.clear();
        let mut run_start = 0usize;
        let mut current_texture: Option<u32> = None;
        let mut current_clip: Option<ClipRect> = None;
        for cmd in &dl.cmds {
            if cmd.w <= 0.0 || cmd.h <= 0.0 {
                continue;
            }
            let is_textured = cmd.kind == 2 || cmd.kind == 3;
            if is_textured && !self.textures.contains_key(&cmd.texture_id) {
                // Matches the software renderer: missing texture = skip.
                continue;
            }
            let tex_key = if is_textured { cmd.texture_id } else { 0 };
            let clip = dl.clip_for(cmd.clip_idx);
            let changed = current_texture != Some(tex_key) || current_clip != Some(clip);
            if changed && current_texture.is_some() {
                let tex = current_texture.unwrap_or(0);
                let run_clip = current_clip.unwrap_or_else(|| ClipRect::full(vw, vh));
                let end = self.scratch.len();
                self.flush_run(run_start, end, tex, &run_clip, vh);
            }
            if changed {
                current_texture = Some(tex_key);
                current_clip = Some(clip);
                run_start = self.scratch.len();
            }
            build_quad_vertices(cmd, &mut self.scratch);
        }
        if let (Some(tex), Some(clip)) = (current_texture, current_clip) {
            let end = self.scratch.len();
            self.flush_run(run_start, end, tex, &clip, vh);
        }

        glBindVertexArray(0);
        if eglSwapBuffers(self.display, self.surface) == EGL_FALSE {
            let err = eglGetError();
            if err == EGL_CONTEXT_LOST {
                log_error("eglSwapBuffers failed: EGL_CONTEXT_LOST");
            } else {
                log_error(&format!("eglSwapBuffers failed (0x{err:x})"));
            }
            return FrameOutcome::ContextLost;
        }
        FrameOutcome::Drawn
    }
}

#[cfg(target_os = "android")]
impl Drop for EglGlesRenderer {
    fn drop(&mut self) {
        if self.display != EGL_NO_DISPLAY {
            // SAFETY: teardown only touches handles owned by this renderer.
            unsafe { self.teardown() };
        }
    }
}

/// Logs a message via `__android_log_write` (Android only).
#[cfg(target_os = "android")]
fn log_error(message: &str) {
    let tag = std::ffi::CString::new("spotifast").unwrap_or_default();
    let text = std::ffi::CString::new(message).unwrap_or_default();
    // SAFETY: both CStrings outlive the call.
    unsafe {
        __android_log_write(ANDROID_LOG_ERROR, tag.as_ptr(), text.as_ptr());
    }
}

/// Compiles one shader, returning its handle or the info log.
#[cfg(target_os = "android")]
unsafe fn compile_shader(shader_type: GlUint, source: &str) -> Result<GlUint, String> {
    let shader = glCreateShader(shader_type);
    if shader == 0 {
        return Err("glCreateShader returned 0".to_string());
    }
    let ptr = source.as_ptr() as *const GlChar;
    let len = source.len() as GlInt;
    glShaderSource(shader, 1, &ptr, &len);
    glCompileShader(shader);
    let mut status: GlInt = 0;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &mut status);
    if status == 0 {
        let mut log_len: GlInt = 0;
        glGetShaderiv(shader, GL_INFO_LOG_LENGTH, &mut log_len);
        let mut buf = vec![0u8; log_len.max(1) as usize];
        let mut written: GlInt = 0;
        glGetShaderInfoLog(
            shader,
            buf.len() as GlInt,
            &mut written,
            buf.as_mut_ptr() as *mut GlChar,
        );
        glDeleteShader(shader);
        let text = String::from_utf8_lossy(&buf[..written.max(0) as usize]).to_string();
        return Err(format!("shader compile failed: {text}"));
    }
    Ok(shader)
}

/// Returns a program's info log (best effort).
#[cfg(target_os = "android")]
unsafe fn program_info_log(program: GlUint) -> String {
    let mut log_len: GlInt = 0;
    glGetProgramiv(program, GL_INFO_LOG_LENGTH, &mut log_len);
    if log_len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u8; log_len as usize];
    let mut written: GlInt = 0;
    glGetProgramInfoLog(
        program,
        buf.len() as GlInt,
        &mut written,
        buf.as_mut_ptr() as *mut GlChar,
    );
    String::from_utf8_lossy(&buf[..written.max(0) as usize]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spotifast_ui::draw_list::DrawKind;
    use std::mem::{offset_of, size_of};

    #[test]
    fn gpu_vertex_layout_matches_shader_attributes() {
        assert_eq!(size_of::<GpuVertex>(), 80);
        assert_eq!(offset_of!(GpuVertex, pos), 0);
        assert_eq!(offset_of!(GpuVertex, size), 8);
        assert_eq!(offset_of!(GpuVertex, corner), 16);
        assert_eq!(offset_of!(GpuVertex, color0), 24);
        assert_eq!(offset_of!(GpuVertex, color1), 40);
        assert_eq!(offset_of!(GpuVertex, uv), 56);
        assert_eq!(offset_of!(GpuVertex, radius), 72);
        assert_eq!(offset_of!(GpuVertex, kind), 76);
    }

    #[test]
    fn unpack_argb_splits_channels() {
        assert_eq!(
            unpack_argb(0xFF12_3456),
            [
                0x12 as f32 / 255.0,
                0x34 as f32 / 255.0,
                0x56 as f32 / 255.0,
                1.0
            ]
        );
        assert_eq!(unpack_argb(0x0000_0000), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(unpack_argb(0x801D_B954)[3], 0x80 as f32 / 255.0);
    }

    #[test]
    fn scissor_y_is_flipped_for_gl_origin() {
        // Full viewport stays full.
        assert_eq!(
            gl_scissor_rect(&ClipRect::full(1080, 2400), 2400),
            (0, 0, 1080, 2400)
        );
        // A 100px-tall strip at the draw-list top lands at the GL top.
        let top = gl_scissor_rect(&ClipRect::new(10.0, 0.0, 50.0, 100.0), 2400);
        assert_eq!(top, (10, 2300, 50, 100));
        // Same strip at the draw-list bottom lands at GL y=0.
        let bottom = gl_scissor_rect(&ClipRect::new(0.0, 2300.0, 20.0, 100.0), 2400);
        assert_eq!(bottom, (0, 0, 20, 100));
    }

    #[test]
    fn quad_vertices_cover_corners_and_carry_paint() {
        let mut cmd = DrawCmd::icon(DrawKind::IconPlay, 10.0, 20.0, 30.0, 40.0, 0xFFFF_0000);
        cmd.radius = 5.0;
        let mut verts = Vec::new();
        build_quad_vertices(&cmd, &mut verts);
        assert_eq!(verts.len(), 6);
        assert_eq!(verts[0].pos, [10.0, 20.0]);
        assert_eq!(verts[0].corner, [0.0, 0.0]);
        assert_eq!(verts[2].pos, [40.0, 60.0]);
        assert_eq!(verts[2].corner, [1.0, 1.0]);
        assert_eq!(verts[0].size, [30.0, 40.0]);
        assert_eq!(verts[0].color0, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(verts[0].radius, 5.0);
        assert_eq!(verts[0].kind, DrawKind::IconPlay.as_u32() as f32);
    }

    #[test]
    fn shader_covers_every_draw_kind() {
        let (_, frag) = shader_sources(true);
        assert!(frag.starts_with("#version 300 es"));
        for kind in 0..=18 {
            assert!(
                frag.contains(&format!("kind == {kind}")) || frag.contains(&format!("k == {kind}")),
                "fragment shader missing branch for DrawKind {kind}"
            );
        }
        let (vs, _) = shader_sources(true);
        for attr in [
            "aPos", "aSize", "aCorner", "aColor0", "aColor1", "aUv", "aRadius", "aKind",
        ] {
            assert!(vs.contains(attr), "vertex shader missing attribute {attr}");
        }
    }

    #[test]
    fn es2_fallback_lowers_shaders_mechanically() {
        let (vs, fs) = shader_sources(false);
        assert!(vs.starts_with("#version 100"));
        assert!(fs.starts_with("#version 100"));
        assert!(vs.contains("attribute vec2 aPos;"));
        assert!(vs.contains("varying vec2 vLocal;"));
        assert!(fs.contains("varying vec4 vColor0;"));
        assert!(fs.contains("texture2D(uTex, vUv)"));
        assert!(fs.contains("gl_FragColor ="));
        assert!(!fs.contains("fragColor"));
        assert!(!fs.contains("#version 300"));
    }

    #[test]
    fn texture_filters_glyph_atlas_linear() {
        assert_eq!(texture_filter_for_id(ATLAS_TEXTURE_ID), GL_LINEAR);
        assert_eq!(texture_filter_for_id(2), GL_LINEAR);
        assert_eq!(GLYPH_TEXTURE_ID, 1);
    }
}
