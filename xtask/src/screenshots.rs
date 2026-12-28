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

    // Capture Settings after tapping the account row with an empty Client ID
    // (focused input + visible instruction row).
    app.resize(WIDTH, HEIGHT, DPI_SCALE);
    renderer.resize(WIDTH, HEIGHT);
    app.set_screen(Screen::Settings);
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    // Account row in logical dp at default insets: HEADER_H (38) + pad (10) + 2 * row (124) = 172..228.
    // InputEvent carries physical px, so scale by DPI_SCALE.
    let tap_x = (WIDTH as f32) * 0.5;
    let tap_y = 200.0 * DPI_SCALE;
    let _ = app.handle_input(spotifast_ui::app::InputEvent::PointerDown {
        x: tap_x,
        y: tap_y,
        time_ms: 0,
    });
    let tap_actions = app.handle_input(spotifast_ui::app::InputEvent::PointerUp {
        x: tap_x,
        y: tap_y,
        time_ms: 50,
    });
    if !tap_actions.iter().any(|action| {
        matches!(
            action,
            spotifast_ui::app::PlatformAction::ShowNativeTextField {
                field: spotifast_ui::app::TextFieldId::ClientId,
                ..
            }
        )
    }) || tap_actions
        .iter()
        .any(|action| matches!(action, spotifast_ui::app::PlatformAction::OpenBrowser(_)))
    {
        // Names only: OpenBrowser carries the authorize URL (state/challenge), R-SEC-4.
        let names: Vec<&str> = tap_actions
            .iter()
            .map(|action| match action {
                spotifast_ui::app::PlatformAction::OpenBrowser(_) => "OpenBrowser",
                spotifast_ui::app::PlatformAction::ShowNativeTextField { .. } => {
                    "ShowNativeTextField"
                }
                spotifast_ui::app::PlatformAction::HideNativeTextField => "HideNativeTextField",
                spotifast_ui::app::PlatformAction::SetNativeTextFieldText { .. } => {
                    "SetNativeTextFieldText"
                }
                spotifast_ui::app::PlatformAction::RequestExit => "RequestExit",
            })
            .collect();
        return Err(format!(
            "10-settings-empty-client-hint.png: unexpected tap actions {names:?}"
        ));
    }
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    for (id, tex) in app.take_pending_texture_uploads() {
        renderer.upload_texture(id, &tex);
    }
    let (hint_list, _) = app.tick_and_build_frame(0.0);
    assert_text_within_content(hint_list, WIDTH, HEIGHT, DPI_SCALE, Insets::default())
        .map_err(|e| format!("10-settings-empty-client-hint.png: {e}"))?;
    let hint_img = renderer.render(hint_list);
    let hint_png = encode_png(&hint_img);
    let hint_path = out_dir.join("10-settings-empty-client-hint.png");
    fs::write(&hint_path, &hint_png).map_err(|e| format!("write {}: {e}", hint_path.display()))?;
    println!(
        "  {:<25} {:<38} {}x{} @{:.3}x | {:>4} cmds | {} B",
        "10-settings-empty-client-hint.png",
        "Settings empty Client ID hint",
        WIDTH,
        HEIGHT,
        DPI_SCALE,
        hint_list.cmds.len(),
        hint_png.len()
    );

    // Capture Search with the soft keyboard inset and a rejected callback:
    // the login error must be visible outside Settings, and every glyph must
    // stay above the keyboard band.
    app.set_screen(Screen::Search);
    app.handle_input(spotifast_ui::app::InputEvent::TextInput('a'));
    app.handle_input(spotifast_ui::app::InputEvent::LoginCallbackRejected);
    app.set_ime_inset(300.0);
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    for (id, tex) in app.take_pending_texture_uploads() {
        renderer.upload_texture(id, &tex);
    }
    let (ime_list, _) = app.tick_and_build_frame(0.0);
    let ime_insets = Insets {
        bottom: 300.0,
        ..Insets::default()
    };
    assert_text_within_content(ime_list, WIDTH, HEIGHT, DPI_SCALE, ime_insets)
        .map_err(|e| format!("11-search-ime-login-error.png: {e}"))?;
    // The comment above claims the login error is visible: assert the notice
    // strip was actually drawn, not only that the glyphs fit.
    if !ime_list.cmds.iter().any(|cmd| cmd.color0 == 0xE624_2424) {
        return Err("11-search-ime-login-error.png: login notice was not drawn".to_string());
    }
    let ime_img = renderer.render(ime_list);
    let ime_png = encode_png(&ime_img);
    let ime_path = out_dir.join("11-search-ime-login-error.png");
    fs::write(&ime_path, &ime_png).map_err(|e| format!("write {}: {e}", ime_path.display()))?;
    println!(
        "  {:<25} {:<38} {}x{} @{:.3}x | {:>4} cmds | {} B",
        "11-search-ime-login-error.png",
        "Search IME shown + login error notice",
        WIDTH,
        HEIGHT,
        DPI_SCALE,
        ime_list.cmds.len(),
        ime_png.len()
    );

    // Search with text (no IME inset): the clear (x) button must be drawn,
    // centred on the field's optical centre.
    app.set_ime_inset(0.0);
    app.handle_input(spotifast_ui::app::InputEvent::TextInput('b'));
    app.handle_input(spotifast_ui::app::InputEvent::TextInput('c'));
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    for (id, tex) in app.take_pending_texture_uploads() {
        renderer.upload_texture(id, &tex);
    }
    let (clear_list, _) = app.tick_and_build_frame(0.0);
    assert_text_within_content(clear_list, WIDTH, HEIGHT, DPI_SCALE, Insets::default())
        .map_err(|e| format!("12-search-clear.png: {e}"))?;
    let clear_circle = clear_list
        .cmds
        .iter()
        .find(|cmd| cmd.kind == DrawKind::Circle.as_u32() && cmd.color0 == 0x33FF_FFFF)
        .ok_or_else(|| "12-search-clear.png: clear button circle was not drawn".to_string())?;
    let clear_centre = (
        clear_circle.x + clear_circle.w * 0.5,
        clear_circle.y + clear_circle.h * 0.5,
    );
    let inside_circle: Vec<_> = clear_list
        .cmds
        .iter()
        .filter(|cmd| {
            if cmd.kind != DrawKind::GlyphRect.as_u32() {
                return false;
            }
            let gx = cmd.x + cmd.w * 0.5;
            let gy = cmd.y + cmd.h * 0.5;
            gx >= clear_circle.x
                && gx <= clear_circle.x + clear_circle.w
                && gy >= clear_circle.y
                && gy <= clear_circle.y + clear_circle.h
        })
        .collect();
    if inside_circle.len() != 1 {
        return Err(format!(
            "12-search-clear.png: expected the x glyph inside the clear circle, found {} glyphs",
            inside_circle.len()
        ));
    }
    let x_centre = (
        inside_circle[0].x + inside_circle[0].w * 0.5,
        inside_circle[0].y + inside_circle[0].h * 0.5,
    );
    let tolerance = 1.6 * DPI_SCALE;
    if (x_centre.0 - clear_centre.0).abs() > tolerance
        || (x_centre.1 - clear_centre.1).abs() > tolerance
    {
        return Err(format!(
            "12-search-clear.png: x glyph centre {x_centre:?} is off circle centre {clear_centre:?}"
        ));
    }
    let clear_img = renderer.render(clear_list);
    let clear_png = encode_png(&clear_img);
    let clear_path = out_dir.join("12-search-clear.png");
    fs::write(&clear_path, &clear_png)
        .map_err(|e| format!("write {}: {e}", clear_path.display()))?;
    println!(
        "  {:<25} {:<38} {}x{} @{:.3}x | {:>4} cmds | {} B",
        "12-search-clear.png",
        "Search with text + clear button",
        WIDTH,
        HEIGHT,
        DPI_SCALE,
        clear_list.cmds.len(),
        clear_png.len()
    );

    // Same field through the native text path: tapping it shows the native
    // field (geometry from the drawn text rect: x=62dp, y=62dp at the
    // default insets), and a whole-text change from the native field lands
    // in the stored query. Caret/selection are the native field's concern.
    let press_x = 70.0 * DPI_SCALE;
    let press_y = 70.0 * DPI_SCALE;
    app.handle_input(spotifast_ui::app::InputEvent::PointerDown {
        x: press_x,
        y: press_y,
        time_ms: 0,
    });
    let tap_actions = app.handle_input(spotifast_ui::app::InputEvent::PointerUp {
        x: press_x,
        y: press_y,
        time_ms: 50,
    });
    if !tap_actions.iter().any(|action| {
        matches!(
            action,
            spotifast_ui::app::PlatformAction::ShowNativeTextField {
                field: spotifast_ui::app::TextFieldId::Search,
                ..
            }
        )
    }) {
        return Err("13-search-native-field.png: tap did not show the search field".to_string());
    }
    match app.native_text_field_geometry() {
        Some((spotifast_ui::app::TextFieldId::Search, x, y, w, h, text_size, _)) => {
            if x != 62.0 || y != 62.0 || w <= 0.0 || h <= 0.0 || text_size <= 0.0 {
                return Err(format!(
                    "13-search-native-field.png: bad geometry x={x} y={y} w={w} h={h} size={text_size}"
                ));
            }
        }
        other => {
            return Err(format!(
                "13-search-native-field.png: expected focused search geometry, got {other:?}"
            ));
        }
    }
    app.handle_input(spotifast_ui::app::InputEvent::NativeTextChanged {
        field: spotifast_ui::app::TextFieldId::Search,
        text: "abc".to_string(),
        revision: 1,
    });
    let _ = app.tick_and_build_frame(1.0 / 60.0);
    for (id, tex) in app.take_pending_texture_uploads() {
        renderer.upload_texture(id, &tex);
    }
    let (sel_list, _) = app.tick_and_build_frame(0.0);
    assert_text_within_content(sel_list, WIDTH, HEIGHT, DPI_SCALE, Insets::default())
        .map_err(|e| format!("13-search-native-field.png: {e}"))?;
    let sel_img = renderer.render(sel_list);
    let sel_png = encode_png(&sel_img);
    let sel_path = out_dir.join("13-search-native-field.png");
    fs::write(&sel_path, &sel_png).map_err(|e| format!("write {}: {e}", sel_path.display()))?;
    println!(
        "  {:<25} {:<38} {}x{} @{:.3}x | {:>4} cmds | {} B",
        "13-search-native-field.png",
        "Search native field shown",
        WIDTH,
        HEIGHT,
        DPI_SCALE,
        sel_list.cmds.len(),
        sel_png.len()
    );

    let _ = fs::remove_dir_all(&cache_dir);
    println!(
        "Wrote {} PNG screenshots to {}",
        cases.len() + 4,
        out_dir.display()
    );
    Ok(())
}
