//! `cargo xtask screenshots`: render real UI screenshots to PNG via the
//! software renderer (`spotifast_ui::sw_render::SoftwareRenderer`) and our
//! own PNG encoder (`spotifast_codec::image::encode_png`).

use spotifast_codec::image::encode_png;
use spotifast_ui::app::{InputEvent, Screen, SpotifastApp};
use spotifast_ui::sw_render::SoftwareRenderer;
use std::fs;
use std::time::Instant;

const WIDTH: u32 = 540;
const HEIGHT: u32 = 1200;
const DPI_SCALE: f32 = 1.35;

pub fn run() -> Result<(), String> {
    let out_dir = crate::repo_root().join("target").join("screenshots");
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

    let cases: [(&str, Screen, &str); 5] = [
        ("01-home.png", Screen::Home, "Home feed"),
        (
            "02-library-10k.png",
            Screen::Library,
            "10,000-track virtualized library",
        ),
        ("03-search.png", Screen::Search, "Search & instant filter"),
        ("04-now-playing.png", Screen::NowPlaying, "Now Playing view"),
        ("05-settings.png", Screen::Settings, "Settings & Perf HUD"),
    ];

    // Seed search text before capturing so the Search shot shows live filtering.
    // Start a demo track so mini-player and Now Playing look lively.
    app.set_screen(Screen::Library);
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    // Tap the first visible row in the library to activate playback.
    let _ = app.handle_input(InputEvent::PointerDown {
        x: 200.0,
        y: 300.0,
        time_ms: 10,
    });
    let _ = app.handle_input(InputEvent::PointerUp {
        x: 200.0,
        y: 300.0,
        time_ms: 40,
    });
    let _ = app.tick_and_build_frame(0.15);

    println!(
        "SpotifastApp cold start: {cold_ms:.2} ms (rendering {WIDTH}x{HEIGHT} @ {DPI_SCALE}x)"
    );

    for (filename, screen, label) in cases {
        app.set_screen(screen.clone());
        if matches!(&screen, Screen::Search) {
            for ch in ['n', 'i', 'g', 'h', 't'] {
                let _ = app.handle_input(InputEvent::TextInput(ch));
            }
        }
        let build_start = Instant::now();
        let (draw_list, _) = app.tick_and_build_frame(1.0 / 60.0);
        let build_us = build_start.elapsed().as_secs_f64() * 1_000_000.0;
        let cmd_count = draw_list.cmds.len();
        for (id, tex) in app.take_pending_texture_uploads() {
            renderer.upload_texture(id, &tex);
        }
        // Rebuild borrow cleanly after uploading any newly created textures.
        let (draw_list, _) = app.tick_and_build_frame(0.0);
        let render_start = Instant::now();
        let img = renderer.render(draw_list);
        let render_ms = render_start.elapsed().as_secs_f64() * 1_000.0;
        let png = encode_png(&img);
        let path = out_dir.join(filename);
        fs::write(&path, &png).map_err(|e| format!("write {}: {e}", path.display()))?;
        println!(
            "  {filename:<20} {label:<34} {cmd_count:>4} cmds | build {build_us:>6.1} us | sw-render {render_ms:>5.1} ms | {} B",
            png.len()
        );
    }

    let _ = fs::remove_dir_all(&cache_dir);
    println!("Wrote 5 PNG screenshots to {}", out_dir.display());
    Ok(())
}
