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

/// Glyph quads (all text, including the header title and tab labels) must stay
/// inside the content area left over after the system-bar/cutout insets.
///
/// Insets arrive in dp, the draw list is already scaled to physical pixels by
/// the dpi transform, so the bounds are converted to physical pixels first.
fn assert_text_within_content(draw_list: &DrawList, insets: Insets) -> Result<(), String> {
    let (min_x, max_x) = (
        insets.left * DPI_SCALE,
        WIDTH as f32 - insets.right * DPI_SCALE,
    );
    let (min_y, max_y) = (
        insets.top * DPI_SCALE,
        HEIGHT as f32 - insets.bottom * DPI_SCALE,
    );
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
            insets: Insets::default(),
        },
        Case {
            filename: "02-library.png",
            screen: Screen::Library,
            label: "Library (logged out, empty state)",
            insets: Insets::default(),
        },
        Case {
            filename: "03-search.png",
            screen: Screen::Search,
            label: "Search (logged out, empty state)",
            insets: Insets::default(),
        },
        Case {
            filename: "04-now-playing.png",
            screen: Screen::NowPlaying,
            label: "Now Playing (nothing playing)",
            insets: Insets::default(),
        },
        Case {
            filename: "05-settings.png",
            screen: Screen::Settings,
            label: "Settings & Perf HUD",
            insets: Insets::default(),
        },
        Case {
            filename: "06-home-insets.png",
            screen: Screen::Home,
            label: "Home with status/gesture/cutout insets",
            insets: Insets {
                left: 16.0,
                top: 24.0,
                right: 16.0,
                bottom: 32.0,
            },
        },
    ];

    println!(
        "SpotifastApp cold start: {cold_ms:.2} ms (rendering {WIDTH}x{HEIGHT} @ {DPI_SCALE}x)"
    );

    for case in cases {
        app.set_insets(case.insets);
        app.set_screen(case.screen);
        let build_start = Instant::now();
        let (draw_list, _) = app.tick_and_build_frame(1.0 / 60.0);
        let build_us = build_start.elapsed().as_secs_f64() * 1_000_000.0;
        let cmd_count = draw_list.cmds.len();
        for (id, tex) in app.take_pending_texture_uploads() {
            renderer.upload_texture(id, &tex);
        }
        // Rebuild borrow cleanly after uploading any newly created textures.
        let (draw_list, _) = app.tick_and_build_frame(0.0);
        assert_text_within_content(draw_list, case.insets)
            .map_err(|e| format!("{}: {e}", case.filename))?;
        let render_start = Instant::now();
        let img = renderer.render(draw_list);
        let render_ms = render_start.elapsed().as_secs_f64() * 1_000.0;
        let png = encode_png(&img);
        let path = out_dir.join(case.filename);
        fs::write(&path, &png).map_err(|e| format!("write {}: {e}", path.display()))?;
        println!(
            "  {:<20} {:<34} {cmd_count:>4} cmds | build {build_us:>6.1} us | sw-render {render_ms:>5.1} ms | {} B",
            case.filename,
            case.label,
            png.len()
        );
    }
    app.set_insets(Insets::default());

    let _ = fs::remove_dir_all(&cache_dir);
    println!("Wrote 6 PNG screenshots to {}", out_dir.display());
    Ok(())
}
