//! Spotifast developer tasks: workspace verification, APK packaging,
//! foundation-crate benchmarks and UI screenshot rendering.
//!
//! Run through the workspace alias, e.g. `cargo xtask verify`, or directly
//! with `cargo run --release -p xtask -- <command>`.

#![forbid(unsafe_code)]

mod bench;
mod build_apk;
mod purity;
mod screenshots;
mod verify;
mod zip_writer;

// `xtask` links every workspace crate so developer tasks can reach them.
// The stubs are referenced here until their real APIs are wired in (see the
// TODO hooks in `bench` and the `screenshots` placeholder).
use spotifast_net as _;
use spotifast_spotify as _;
use spotifast_ui as _;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Root of the checked-out repository (the workspace that contains `xtask`).
pub fn repo_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.to_path_buf())
}

fn usage() -> &'static str {
    "\
Spotifast xtask
usage: cargo xtask <command> [options]

commands:
  verify                     fmt, clippy, tests, purity audits, Android cross-check
  build-apk [--arm64-only]    build, align and sign the debug APK
  bench                      benchmark the foundation crates
  screenshots                render UI screenshots (placeholder until spotifast-ui lands)"
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next() else {
        eprintln!("{}", usage());
        return ExitCode::FAILURE;
    };
    let rest: Vec<String> = args.collect();

    let result = match command.as_str() {
        "verify" => verify::run(),
        "build-apk" => build_apk::run(&rest),
        "bench" => bench::run(),
        "screenshots" => screenshots::run(),
        "help" | "-h" | "--help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown xtask command `{other}`\n\n{}", usage())),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}
