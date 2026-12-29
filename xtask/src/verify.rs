//! `cargo xtask verify`: the full workspace quality gate.
//!
//! Runs formatting, clippy and the test suite, audits the dependency graph and
//! source tree for purity, then cross-checks the Android build.

use crate::purity;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// NDK pinned by the project contract.
const NDK_VERSION: &str = "28.2.13676358";
/// API level baked into the NDK clang wrapper names.
const CLANG_API: &str = "26";

pub fn run() -> Result<(), String> {
    let root = crate::repo_root();

    step("cargo fmt --check");
    cargo(&root, &["fmt", "--check"])?;

    step("cargo clippy --workspace --all-targets -- -D warnings");
    cargo(
        &root,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;

    step("cargo test --workspace");
    cargo(&root, &["test", "--workspace"])?;

    step("dependency purity audit");
    let violations = purity::audit_repository(&root)?;
    if !violations.is_empty() {
        print!("{}", purity::render_violations(&violations));
        return Err(format!("{} purity violation(s) found", violations.len()));
    }
    println!("  zero third-party crates, zero Kotlin/Gradle, allowlisted Java bridge only");

    step("Android cross-compilation");
    android_cross_check(&root)?;

    println!("\nverify: all checks passed");
    Ok(())
}

fn step(title: &str) {
    println!("\n==> {title}");
}

fn cargo(root: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .status()
        .map_err(|error| format!("failed to run cargo: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("cargo {} failed ({status})", args.join(" ")))
    }
}

fn android_cross_check(root: &Path) -> Result<(), String> {
    let sdk = android_sdk();
    let ndk_bin = sdk
        .join("ndk")
        .join(NDK_VERSION)
        .join("toolchains/llvm/prebuilt/linux-x86_64/bin");

    let targets = ["aarch64-linux-android", "x86_64-linux-android"];
    for (index, triple) in targets.iter().enumerate() {
        if !target_installed(triple) {
            if index == 0 {
                return Err(format!(
                    "required Android target {triple} is not installed (run `rustup target add {triple}`)"
                ));
            }
            println!("  skipping {triple}: target not installed");
            continue;
        }
        let linker = ndk_bin.join(format!("{triple}{CLANG_API}-clang"));
        if !linker.exists() {
            return Err(format!(
                "missing NDK linker {} (install NDK {NDK_VERSION})",
                linker.display()
            ));
        }
        let env_key = format!(
            "CARGO_TARGET_{}_LINKER",
            triple.to_uppercase().replace('-', "_")
        );
        println!("  cargo check --target {triple} -p spotifast-android");
        let status = Command::new("cargo")
            .args(["check", "--target", triple, "-p", "spotifast-android"])
            .env(&env_key, &linker)
            .current_dir(root)
            .status()
            .map_err(|error| format!("failed to run cargo: {error}"))?;
        if !status.success() {
            return Err(format!(
                "Android cross-check for {triple} failed ({status})"
            ));
        }
    }
    Ok(())
}

/// Android SDK location: `ANDROID_HOME`, `ANDROID_SDK_ROOT`, then the default.
pub fn android_sdk() -> PathBuf {
    env::var_os("ANDROID_HOME")
        .or_else(|| env::var_os("ANDROID_SDK_ROOT"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/booderso/Android/Sdk"))
}

fn target_installed(triple: &str) -> bool {
    let Ok(output) = Command::new("rustc").args(["--print", "sysroot"]).output() else {
        return false;
    };
    let sysroot = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Path::new(&sysroot)
        .join("lib/rustlib")
        .join(triple)
        .exists()
}
