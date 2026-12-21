//! `cargo xtask screenshots`: render real UI screenshots to PNG via the
//! software renderer (`spotifast_ui::sw_render::SoftwareRenderer`) and our
//! own PNG encoder (`spotifast_codec::image::encode_png`).
//!
//! The app boots logged out, so the shots show the honest empty states plus
//! one non-zero-inset frame proving the system-bar/cutout layout.

use spotifast_codec::image::encode_png;
use spotifast_ui::app::{Insets, Screen, SpotifastApp};
use spotifast_ui::draw_list::{DrawKind, DrawList};
use spotifast_ui::sw_render::SoftwareRenderer;
use std::fs;
use std::time::Instant;

const WIDTH: u32 = 540;
const HEIGHT: u32 = 1200;
const DPI_SCALE: f32 = 1.35;

/// Pixel 9a-like high-density viewport so atlas sharpness, header snugness,
/// and empty-state balance are visible headlessly.
const HIDPI_WIDTH: u32 = 1080;
const HIDPI_HEIGHT: u32 = 2424;
const HIDPI_DPI: f32 = 2.625;
const HIDPI_INSETS: Insets = Insets {
    left: 0.0,
    top: 57.5,
    right: 0.0,
    bottom: 24.0,
};

/// Glyph quads (all text, including the header title and tab labels) must stay
/// inside the content area left over after the system-bar/cutout insets.
///
/// Insets arrive in dp, the draw list is already scaled to physical pixels by
/// the dpi transform, so the bounds are converted to physical pixels first.
fn assert_text_within_content(
    draw_list: &DrawList,
    width: u32,
    height: u32,
    dpi: f32,
    insets: Insets,
) -> Result<(), String> {
    let (min_x, max_x) = (insets.left * dpi, width as f32 - insets.right * dpi);
    let (min_y, max_y) = (insets.top * dpi, height as f32 - insets.bottom * dpi);
    for cmd in &draw_list.cmds {
        if cmd.kind != DrawKind::GlyphRect.as_u32() {
            continue;
        }
        let (x1, y1) = (cmd.x + cmd.w, cmd.y + cmd.h);
        if cmd.x < min_x - 0.5 || x1 > max_x + 0.5 || cmd.y < min_y - 0.5 || y1 > max_y + 0.5 {
            return Err(format!(
                "glyph rect ({}, {})..({x1}, {y1}) escapes content area \
                 ({min_x}, {min_y})..({max_x}, {max_y})",
                cmd.x, cmd.y
            ));
        }
    }
    Ok(())
}

struct Case {
    filename: &'static str,
    screen: Screen,
    label: &'static str,
    width: u32,
    height: u32,
    dpi: f32,
    insets: Insets,
}

pub fn run() -> Result<(), String> {
    let out_dir = crate::repo_root().join("target").join("screenshots");
    // Remove the previous set: renamed/deleted cases would otherwise leave
    // stale PNGs beside the current ones.
    let _ = fs::remove_dir_all(&out_dir);
    fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;

    let cache_dir = crate::repo_root()
        .join("target")
        .join(format!("screenshots-cache-{}", std::process::id()));
    let _ = fs::remove_dir_all(&cache_dir);

    let boot_start = Instant::now();
    let mut app = SpotifastApp::new(cache_dir.clone());
    let cold_ms = boot_start.elapsed().as_secs_f64() * 1_000.0;
    app.resize(WIDTH, HEIGHT, DPI_SCALE);

    let mut renderer = SoftwareRenderer::new(WIDTH, HEIGHT);

    let cases = [
        Case {
            filename: "01-home.png",
            screen: Screen::Home,
            label: "Home (logged out, empty state)",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets::default(),
        },
        Case {
            filename: "02-library.png",
            screen: Screen::Library,
            label: "Library (logged out, empty state)",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets::default(),
        },
        Case {
            filename: "03-search.png",
            screen: Screen::Search,
            label: "Search (logged out, empty state)",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets::default(),
        },
        Case {
            filename: "04-now-playing.png",
            screen: Screen::NowPlaying,
            label: "Now Playing (nothing playing)",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets::default(),
        },
        Case {
            filename: "05-settings.png",
            screen: Screen::Settings,
            label: "Settings & Perf HUD",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets::default(),
        },
        Case {
            filename: "06-home-insets.png",
            screen: Screen::Home,
            label: "Home with status/gesture/cutout insets",
            width: WIDTH,
            height: HEIGHT,
            dpi: DPI_SCALE,
            insets: Insets {
                left: 16.0,
                top: 24.0,
                right: 16.0,
                bottom: 32.0,
            },
        },
        Case {
            filename: "07-home-hidpi.png",
            screen: Screen::Home,
            label: "Home 1080x2424 @ 2.625x (Pixel-like)",
            width: HIDPI_WIDTH,
            height: HIDPI_HEIGHT,
            dpi: HIDPI_DPI,
            insets: HIDPI_INSETS,
        },
        Case {
            filename: "08-now-playing-hidpi.png",
            screen: Screen::NowPlaying,
            label: "Now Playing 1080x2424 @ 2.625x",
            width: HIDPI_WIDTH,
            height: HIDPI_HEIGHT,
            dpi: HIDPI_DPI,
            insets: HIDPI_INSETS,
        },
        Case {
            filename: "09-home-landscape.png",
            screen: Screen::Home,
            label: "Home landscape with cutout inset",
            width: 1200,
            height: 540,
            dpi: DPI_SCALE,
            insets: Insets {
                left: 48.0,
                top: 24.0,
                right: 24.0,
                bottom: 20.0,
            },
        },
    ];

    println!("SpotifastApp cold start: {cold_ms:.2} ms");

    for case in &cases {
        app.resize(case.width, case.height, case.dpi);
        renderer.resize(case.width, case.height);
        app.set_insets(case.insets);
        app.set_screen(case.screen.clone());
        let build_start = Instant::now();
        let (draw_list, _) = app.tick_and_build_frame(1.0 / 60.0);
        let build_us = build_start.elapsed().as_secs_f64() * 1_000_000.0;
        let cmd_count = draw_list.cmds.len();
        for (id, tex) in app.take_pending_texture_uploads() {
            renderer.upload_texture(id, &tex);
        }
        // Rebuild borrow cleanly after uploading any newly created textures.
        let (draw_list, _) = app.tick_and_build_frame(0.0);
        assert_text_within_content(draw_list, case.width, case.height, case.dpi, case.insets)
            .map_err(|e| format!("{}: {e}", case.filename))?;
        let render_start = Instant::now();
        let img = renderer.render(draw_list);
        let render_ms = render_start.elapsed().as_secs_f64() * 1_000.0;
        let png = encode_png(&img);
        let path = out_dir.join(case.filename);
        fs::write(&path, &png).map_err(|e| format!("write {}: {e}", path.display()))?;
        println!(
            "  {:<25} {:<38} {}x{} @{:.3}x | {cmd_count:>4} cmds | build {build_us:>6.1} us | sw-render {render_ms:>5.1} ms | {} B",
            case.filename,
            case.label,
            case.width,
            case.height,
            case.dpi,
            png.len()
        );
    }
    app.set_insets(Insets::default());

    let _ = fs::remove_dir_all(&cache_dir);
    println!(
        "Wrote {} PNG screenshots to {}",
        cases.len(),
        out_dir.display()
    );
    Ok(())
}
