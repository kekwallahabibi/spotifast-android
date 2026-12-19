//! `cargo xtask screenshots`: render real UI screenshots to PNG.
//!
//! Placeholder until `spotifast-ui` lands its `app` and `sw_render` modules.
//! Once available this will boot `SpotifastApp` with the software renderer at
//! 1080x2400 (and 540x1200), then write `target/screenshots/01-home.png`,
//! `02-library-10k.png`, `03-search.png`, `04-now-playing.png` and
//! `05-settings.png` using `spotifast_codec::image::encode_png`.

pub fn run() -> Result<(), String> {
    println!("screenshots: not wired up yet - spotifast-ui is still a stub in this workspace.");
    println!("Once spotifast-ui exposes SpotifastApp + SoftwareRenderer this command will write");
    println!("target/screenshots/01-home.png .. 05-settings.png (1080x2400 and 540x1200).");
    Ok(())
}
