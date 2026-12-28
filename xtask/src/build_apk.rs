//! `cargo xtask build-apk`: build, package, align and sign the debug APK.
//!
//! Pipeline: cross-compile `libspotifast.so` for `arm64-v8a` (and `x86_64`),
//! compile the thin Java bridge under `crates/spotifast-android/java/` with
//! `javac` and dex it with `d8`, link the manifest against `android.jar` with
//! `aapt2`, inject `classes.dex` and the libraries uncompressed with the
//! pure-Rust [`crate::zip_writer`], page-align with `zipalign -P 16`, and
//! sign/verify with `apksigner`.

use crate::verify::android_sdk;
use crate::zip_writer;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// NDK pinned by the project contract.
const NDK_VERSION: &str = "28.2.13676358";
/// Android SDK build-tools used for aapt2/zipalign/apksigner.
const BUILD_TOOLS_VERSION: &str = "35.0.0";
/// Android platform jar linked against.
const PLATFORM: &str = "android-35";
/// Minimum API level supported by the native activity.
const MIN_SDK: &str = "26";
/// Target API level.
const TARGET_SDK: &str = "35";

const PACKAGE: &str = "spotifast-android";
/// Thin Java bridge sources (AGENTS.md Rule 7); the only `.java` allowed.
const JAVA_BRIDGE_DIR: &str = "crates/spotifast-android/java";
const DEX_NAME: &str = "classes.dex";
const LIB_NAME: &str = "libspotifast.so";
const ARM64_TRIPLE: &str = "aarch64-linux-android";
const X86_64_TRIPLE: &str = "x86_64-linux-android";

struct Toolchain {
    ndk_bin: PathBuf,
    build_tools: PathBuf,
    android_jar: PathBuf,
}

impl Toolchain {
    fn discover() -> Result<Self, String> {
        let sdk = android_sdk();
        let ndk_bin = sdk
            .join("ndk")
            .join(NDK_VERSION)
            .join("toolchains/llvm/prebuilt/linux-x86_64/bin");
        let build_tools = sdk.join("build-tools").join(BUILD_TOOLS_VERSION);
        let android_jar = sdk.join("platforms").join(PLATFORM).join("android.jar");
        for path in [&ndk_bin, &build_tools, &android_jar] {
            if !path.exists() {
                return Err(format!(
                    "missing Android SDK component: {} (set ANDROID_HOME)",
                    path.display()
                ));
            }
        }
        Ok(Self {
            ndk_bin,
            build_tools,
            android_jar,
        })
    }

    fn linker(&self, triple: &str) -> PathBuf {
        self.ndk_bin.join(format!("{triple}{MIN_SDK}-clang"))
    }

    fn tool(&self, name: &str) -> PathBuf {
        self.build_tools.join(name)
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut arm64_only = false;
    for arg in args {
        match arg.as_str() {
            "--arm64-only" => arm64_only = true,
            other => return Err(format!("unknown build-apk option `{other}`")),
        }
    }

    let root = crate::repo_root();
    let tools = Toolchain::discover()?;
    let apk_dir = root.join("target/apk");
    fs::create_dir_all(&apk_dir)
        .map_err(|error| format!("create {}: {error}", apk_dir.display()))?;

    // 1. Cross-compile the native libraries.
    let arm64_so = build_android_lib(&root, &tools, ARM64_TRIPLE)?;
    let x86_64_so = if arm64_only {
        None
    } else {
        Some(build_android_lib(&root, &tools, X86_64_TRIPLE)?)
    };

    // 1b. Compile and dex the Java bridge. Fails loudly when the sources,
    //     javac or d8 are missing: an APK without classes.dex would ship a
    //     NativeBridge the Rust host cannot instantiate.
    let dex_path = build_java_bridge(&root, &tools, &apk_dir)?;

    // 2. Compile android/res, then link the manifest (and android.jar
    //    resources) into a bare APK. `-R` takes a compiled resource unit, not
    //    a raw directory, so the resource dir is compiled to a zip first.
    let compiled_res = apk_dir.join("res.zip");
    run_command(
        Command::new(tools.tool("aapt2"))
            .current_dir(&root)
            .arg("compile")
            .arg("--dir")
            .arg(root.join("android/res"))
            .arg("-o")
            .arg(&compiled_res),
    )?;
    let unsigned = apk_dir.join("unsigned-raw.apk");
    run_command(
        Command::new(tools.tool("aapt2"))
            .current_dir(&root)
            .arg("link")
            .arg("-I")
            .arg(&tools.android_jar)
            .arg("--manifest")
            .arg(root.join("android/AndroidManifest.xml"))
            .arg("--min-sdk-version")
            .arg(MIN_SDK)
            .arg("--target-sdk-version")
            .arg(TARGET_SDK)
            .arg("-R")
            .arg(&compiled_res)
            .arg("-o")
            .arg(&unsigned),
    )?;

    // 3. Inject classes.dex and the shared objects uncompressed with the
    //    pure-Rust writer.
    let dex_bytes =
        fs::read(&dex_path).map_err(|error| format!("read {}: {error}", dex_path.display()))?;
    let arm64_bytes =
        fs::read(&arm64_so).map_err(|error| format!("read {}: {error}", arm64_so.display()))?;
    let x86_64_bytes = match &x86_64_so {
        Some(path) => {
            Some(fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?)
        }
        None => None,
    };
    let mut entries: Vec<(&str, &[u8])> = vec![
        (DEX_NAME, &dex_bytes),
        ("lib/arm64-v8a/libspotifast.so", &arm64_bytes),
    ];
    if let Some(bytes) = &x86_64_bytes {
        entries.push(("lib/x86_64/libspotifast.so", bytes));
    }
    let raw =
        fs::read(&unsigned).map_err(|error| format!("read {}: {error}", unsigned.display()))?;
    let injected = zip_writer::inject_stored_files(&raw, &entries)
        .map_err(|error| format!("inject dex and native libraries: {error}"))?;
    let injected_path = apk_dir.join("unsigned-injected.apk");
    fs::write(&injected_path, &injected)
        .map_err(|error| format!("write {}: {error}", injected_path.display()))?;
    let names = zip_writer::list_entries(&injected)
        .map_err(|error| format!("list injected APK: {error}"))?;
    println!("==> packaged entries: {}", names.join(", "));

    // 4. Page-align for 16 KiB devices (Android 15+).
    let aligned = apk_dir.join("aligned.apk");
    run_command(
        Command::new(tools.tool("zipalign"))
            .arg("-f")
            .arg("-P")
            .arg("16")
            .arg("4")
            .arg(&injected_path)
            .arg(&aligned),
    )?;

    // 5. Create the debug keystore once.
    let keystore = apk_dir.join("debug.keystore");
    if !keystore.exists() {
        run_command(
            Command::new("keytool")
                .arg("-genkeypair")
                .arg("-keystore")
                .arg(&keystore)
                .arg("-storepass")
                .arg("android")
                .arg("-keypass")
                .arg("android")
                .arg("-alias")
                .arg("debug")
                .arg("-keyalg")
                .arg("RSA")
                .arg("-keysize")
                .arg("2048")
                .arg("-validity")
                .arg("10000")
                .arg("-dname")
                .arg("CN=Spotifast"),
        )?;
    }

    // 6. Sign (APK signature scheme v2/v3 for minSdk 26+).
    let signed = apk_dir.join("spotifast-debug.apk");
    run_command(
        Command::new(tools.tool("apksigner"))
            .arg("sign")
            .arg("--ks")
            .arg(&keystore)
            .arg("--ks-pass")
            .arg("pass:android")
            .arg("--ks-key-alias")
            .arg("debug")
            .arg("--key-pass")
            .arg("pass:android")
            .arg("--out")
            .arg(&signed)
            .arg(&aligned),
    )?;

    // 7. Verify signature and alignment.
    let report = capture_output(
        Command::new(tools.tool("apksigner"))
            .arg("verify")
            .arg("--verbose")
            .arg(&signed),
    )?;
    print!("{report}");
    run_command(
        Command::new(tools.tool("zipalign"))
            .arg("-c")
            .arg("-P")
            .arg("16")
            .arg("4")
            .arg(&signed),
    )?;

    let size = fs::metadata(&signed).map(|meta| meta.len()).unwrap_or(0);
    println!("==> APK ready: {} ({size} bytes)", signed.display());
    Ok(())
}

/// `javac` discovery: `$JAVAC`, then `/usr/bin/javac`, then `PATH`.
fn javac_path() -> PathBuf {
    if let Some(value) = env::var_os("JAVAC").filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    let system = PathBuf::from("/usr/bin/javac");
    if system.exists() {
        return system;
    }
    PathBuf::from("javac")
}

/// Compiles `crates/spotifast-android/java/**/*.java` against `android.jar`
/// and dexes the result to `target/apk/classes.dex`.
fn build_java_bridge(root: &Path, tools: &Toolchain, apk_dir: &Path) -> Result<PathBuf, String> {
    let java_dir = root.join(JAVA_BRIDGE_DIR);
    if !java_dir.is_dir() {
        return Err(format!(
            "missing Java bridge directory {} (thin .java bridge is required)",
            java_dir.display()
        ));
    }
    let mut sources = Vec::new();
    collect_source_files(&java_dir, "java", &mut sources)?;
    if sources.is_empty() {
        return Err(format!(
            "no .java files under {} (Java bridge missing; refusing to build an APK without classes.dex)",
            java_dir.display()
        ));
    }

    // Start from a clean class dir so a deleted bridge source cannot leave
    // stale .class files behind for d8 to pick up.
    let classes_dir = apk_dir.join("java-classes");
    if classes_dir.exists() {
        fs::remove_dir_all(&classes_dir)
            .map_err(|error| format!("remove {}: {error}", classes_dir.display()))?;
    }
    fs::create_dir_all(&classes_dir)
        .map_err(|error| format!("create {}: {error}", classes_dir.display()))?;
    run_command(
        Command::new(javac_path())
            .arg("--release")
            .arg("8")
            .arg("-cp")
            .arg(&tools.android_jar)
            .arg("-d")
            .arg(&classes_dir)
            .args(&sources),
    )?;

    let mut classes = Vec::new();
    collect_source_files(&classes_dir, "class", &mut classes)?;
    if classes.is_empty() {
        return Err(format!(
            "javac produced no .class files under {}",
            classes_dir.display()
        ));
    }

    let d8 = tools.tool("d8");
    if !d8.exists() {
        return Err(format!(
            "missing d8 {} (install Android SDK build-tools {BUILD_TOOLS_VERSION})",
            d8.display()
        ));
    }
    // d8 35.0.0 rejects a bare `.dex` file as --output ("must be a .zip/.jar
    // or an existing directory"), so dex into the apk dir and read
    // classes.dex back out of it.
    let dex_path = apk_dir.join(DEX_NAME);
    for stale in [DEX_NAME, "classes2.dex"] {
        let stale_path = apk_dir.join(stale);
        if stale_path.exists() {
            fs::remove_file(&stale_path)
                .map_err(|error| format!("remove {}: {error}", stale_path.display()))?;
        }
    }
    run_command(
        Command::new(&d8)
            .arg("--lib")
            .arg(&tools.android_jar)
            .arg("--min-api")
            .arg(MIN_SDK)
            .arg("--output")
            .arg(apk_dir)
            .args(&classes),
    )?;
    if !dex_path.exists() {
        return Err(format!("d8 did not produce {}", dex_path.display()));
    }
    if apk_dir.join("classes2.dex").exists() {
        return Err(
            "d8 produced multiple dex files; the Java bridge must stay a single classes.dex"
                .to_string(),
        );
    }
    Ok(dex_path)
}

/// Recursively collects files under `dir` whose extension matches, sorted.
fn collect_source_files(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("read directory {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read directory {}: {error}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("stat {}: {error}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink not allowed under {}", path.display()));
        }
        if meta.is_dir() {
            collect_source_files(&path, extension, out)?;
        } else if path.extension().is_some_and(|ext| ext == extension) {
            out.push(path);
        }
    }
    out.sort();
    Ok(())
}

fn build_android_lib(root: &Path, tools: &Toolchain, triple: &str) -> Result<PathBuf, String> {
    let linker = tools.linker(triple);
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
    run_command(
        Command::new("cargo")
            .current_dir(root)
            .args(["build", "--release", "--target", triple, "-p", PACKAGE])
            .env(&env_key, &linker),
    )?;
    let library = root
        .join("target")
        .join(triple)
        .join("release")
        .join(LIB_NAME);
    if !library.exists() {
        return Err(format!("cargo did not produce {}", library.display()));
    }
    Ok(library)
}

fn run_command(command: &mut Command) -> Result<(), String> {
    let rendered = format!("{command:?}");
    println!("==> {rendered}");
    let status = command
        .status()
        .map_err(|error| format!("failed to spawn {rendered}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{rendered} exited with {status}"))
    }
}

fn capture_output(command: &mut Command) -> Result<String, String> {
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .map_err(|error| format!("failed to spawn {rendered}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{rendered} exited with {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
