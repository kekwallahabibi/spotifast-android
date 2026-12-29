//! Zero-dependency and source-hygiene audits used by `cargo xtask verify`.
//!
//! Every package in `Cargo.lock` must be a workspace member, every dependency
//! in a `Cargo.toml` must be a workspace-internal `spotifast-*` crate, and no
//! Kotlin, Gradle, or non-allowlisted Java sources may exist. Plain `.java`
//! files are allowed only under `crates/spotifast-android/java/` (`AGENTS.md`
//! Rules 6–7).

use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// File extensions that must never appear in the repository.
pub const FORBIDDEN_EXTENSIONS: &[&str] = &["kt", "kts", "gradle"];

/// Only repository-relative directory allowed to hold thin `.java` bridges.
pub const ALLOWED_JAVA_DIR: &str = "crates/spotifast-android/java";

/// Directories that hold build output or VCS metadata and are skipped.
const SKIPPED_DIRS: &[&str] = &["target", ".git"];

/// Returns every `Cargo.lock` package that is not a workspace member.
pub fn audit_lockfile(lock_text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let mut current: Option<(Option<String>, Option<String>)> = None;

    for line in lock_text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            finish_lock_package(current.take(), &mut violations);
            current = Some((None, None));
        } else if let Some(package) = current.as_mut() {
            if let Some(value) = line.strip_prefix("name = ") {
                package.0 = Some(value.trim_matches('"').to_string());
            } else if let Some(value) = line.strip_prefix("source = ") {
                package.1 = Some(value.trim_matches('"').to_string());
            }
        }
    }
    finish_lock_package(current, &mut violations);
    violations
}

fn finish_lock_package(
    package: Option<(Option<String>, Option<String>)>,
    violations: &mut Vec<String>,
) {
    let Some((Some(name), source)) = package else {
        return;
    };
    match source {
        Some(source) => violations.push(format!(
            "Cargo.lock: package `{name}` comes from external source `{source}`"
        )),
        None if !is_workspace_package(&name) => violations.push(format!(
            "Cargo.lock: package `{name}` is not a workspace member"
        )),
        None => {}
    }
}

fn is_workspace_package(name: &str) -> bool {
    name == "xtask" || name.starts_with("spotifast-")
}

/// Dependency table found in a manifest while scanning.
enum DependencySection {
    /// `[dependencies]`: the following `key = value` lines are dependencies.
    Table,
    /// `[dependencies.foo]`: the block belongs to dependency `foo`.
    Entry(String),
}

fn classify_section(section: &str) -> Option<DependencySection> {
    let parts: Vec<&str> = section.split('.').collect();
    let index = parts
        .iter()
        .position(|part| *part == "dependencies" || part.ends_with("-dependencies"))?;
    match parts.get(index + 1) {
        Some(name) => Some(DependencySection::Entry((*name).to_string())),
        None => Some(DependencySection::Table),
    }
}

/// Checks one `Cargo.toml` for third-party dependency declarations.
pub fn audit_manifest(label: &str, manifest: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let mut section: Option<DependencySection> = None;

    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = &trimmed[1..trimmed.len() - 1];
            section = classify_section(name);
            if let Some(DependencySection::Entry(dependency)) = &section {
                check_dependency(label, dependency, "", &mut violations);
            }
            continue;
        }
        match &section {
            Some(DependencySection::Table) => {
                let Some((key, value)) = trimmed.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                if key.is_empty() || key.starts_with('#') {
                    continue;
                }
                check_dependency(label, key, value, &mut violations);
            }
            Some(DependencySection::Entry(dependency)) => {
                let key = trimmed.split('=').next().unwrap_or("").trim();
                if matches!(key, "version" | "git" | "registry") {
                    violations.push(format!(
                        "{label}: dependency `{dependency}` is pinned to an external source via `{key}`"
                    ));
                }
            }
            None => {}
        }
    }
    violations
}

fn check_dependency(label: &str, name: &str, value: &str, violations: &mut Vec<String>) {
    if !name.starts_with("spotifast-") {
        violations.push(format!("{label}: third-party dependency `{name}`"));
    } else if value.contains("git =") || value.contains("registry =") || value.contains("version =")
    {
        violations.push(format!(
            "{label}: dependency `{name}` is pinned to an external source"
        ));
    }
}

/// True for paths ending in a forbidden extension (`.kt`, `.kts`, `.gradle`)
/// or a `.java` file outside [`ALLOWED_JAVA_DIR`].
pub fn is_forbidden_source(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    if FORBIDDEN_EXTENSIONS
        .iter()
        .any(|forbidden| extension.eq_ignore_ascii_case(forbidden))
    {
        return true;
    }
    extension.eq_ignore_ascii_case("java") && !is_allowed_java_path(path)
}

fn is_allowed_java_path(path: &Path) -> bool {
    !path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        && path.starts_with(ALLOWED_JAVA_DIR)
}

/// Flags forbidden source files (`.kt`, `.kts`, `.gradle`, and `.java` outside
/// [`ALLOWED_JAVA_DIR`]).
pub fn audit_source_files(files: &[PathBuf]) -> Vec<String> {
    files
        .iter()
        .filter(|path| is_forbidden_source(path))
        .map(|path| format!("forbidden source file: {}", path.display()))
        .collect()
}

/// Recursively collects files under `root`, skipping build output and `.git`.
pub fn collect_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|error| format!("read_dir {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read_dir {}: {error}", dir.display()))?;
            let file_type = entry
                .file_type()
                .map_err(|error| format!("file type {}: {error}", entry.path().display()))?;
            if file_type.is_dir() {
                let name = entry.file_name();
                if SKIPPED_DIRS.iter().any(|skip| name == *skip) {
                    continue;
                }
                pending.push(entry.path());
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Runs every purity audit against a checked-out repository.
pub fn audit_repository(root: &Path) -> Result<Vec<String>, String> {
    let mut violations = Vec::new();

    let lock_path = root.join("Cargo.lock");
    let lock = fs::read_to_string(&lock_path)
        .map_err(|error| format!("read {}: {error}", lock_path.display()))?;
    violations.extend(audit_lockfile(&lock));

    let files = collect_files(root)?;
    for file in &files {
        if file.file_name().is_some_and(|name| name == "Cargo.toml") {
            let manifest = fs::read_to_string(file)
                .map_err(|error| format!("read {}: {error}", file.display()))?;
            let label = file.strip_prefix(root).unwrap_or(file);
            violations.extend(audit_manifest(&label.display().to_string(), &manifest));
        }
    }
    let relative_files: Vec<PathBuf> = files
        .iter()
        .map(|file| file.strip_prefix(root).unwrap_or(file).to_path_buf())
        .collect();
    violations.extend(audit_source_files(&relative_files));

    // Keep the report deterministic and free of duplicate findings.
    violations.sort();
    violations.dedup();
    Ok(violations)
}

/// Renders violations as an indented multi-line report.
pub fn render_violations(violations: &[String]) -> String {
    let mut report = String::new();
    for violation in violations {
        let _ = writeln!(report, "  - {violation}");
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN_LOCKFILE: &str = r#"# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "spotifast-crypto"
version = "0.1.0"

[[package]]
name = "xtask"
version = "0.1.0"
dependencies = [
 "spotifast-crypto",
]
"#;

    const CLEAN_MANIFEST: &str = r#"[package]
name = "spotifast-store"
version = "0.1.0"

[dependencies]
spotifast-crypto = { path = "../spotifast-crypto" }
spotifast-codec = { path = "../spotifast-codec" }

[dev-dependencies]
spotifast-audio = { path = "../spotifast-audio" }
"#;

    #[test]
    fn clean_lockfile_passes() {
        assert!(audit_lockfile(CLEAN_LOCKFILE).is_empty());
    }

    #[test]
    fn registry_package_in_lockfile_is_flagged() {
        let lockfile = r#"[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let violations = audit_lockfile(lockfile);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("serde"));
        assert!(violations[0].contains("registry+"));
    }

    #[test]
    fn git_package_in_lockfile_is_flagged() {
        let lockfile = r#"[[package]]
name = "spotifast-net"
version = "0.1.0"
source = "git+https://example.com/spotifast-net"
"#;
        assert!(audit_lockfile(lockfile)
            .iter()
            .any(|violation| violation.contains("git+")));
    }

    #[test]
    fn unknown_lockfile_package_is_flagged() {
        let lockfile = r#"[[package]]
name = "mystery"
version = "0.1.0"
"#;
        assert!(audit_lockfile(lockfile)
            .iter()
            .any(|violation| violation.contains("not a workspace member")));
    }

    #[test]
    fn clean_manifest_passes() {
        assert!(audit_manifest("Cargo.toml", CLEAN_MANIFEST).is_empty());
    }

    #[test]
    fn third_party_manifest_dependency_is_flagged() {
        let manifest = "[dependencies]\nserde = \"1\"\n";
        let violations = audit_manifest("Cargo.toml", manifest);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("serde"));
    }

    #[test]
    fn target_specific_dependency_is_flagged() {
        let manifest = "[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n";
        let violations = audit_manifest("Cargo.toml", manifest);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("libc"));
    }

    #[test]
    fn inline_dependency_table_is_flagged() {
        let manifest = "[dependencies.serde]\nversion = \"1\"\n";
        let violations = audit_manifest("Cargo.toml", manifest);
        assert!(violations
            .iter()
            .any(|violation| violation.contains("serde")));
        assert!(violations
            .iter()
            .any(|violation| violation.contains("version")));
    }

    #[test]
    fn spotifast_dependency_with_external_source_is_flagged() {
        let manifest =
            "[dependencies]\nspotifast-crypto = { version = \"1\", path = \"../crates/spotifast-crypto\" }\n";
        let violations = audit_manifest("Cargo.toml", manifest);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("external source"));
    }

    #[test]
    fn forbidden_extensions_are_detected() {
        let files = vec![
            PathBuf::from("app/MainActivity.java"),
            PathBuf::from("crates/spotifast-android/java/TextBridge.java"),
            PathBuf::from("crates/spotifast-android/java/../Escape.java"),
            PathBuf::from("crates/spotifast-android/java/Bridge.kt"),
            PathBuf::from("app/MainActivity.kt"),
            PathBuf::from("build.gradle.kts"),
            PathBuf::from("settings.gradle"),
            PathBuf::from("xtask/src/main.rs"),
            PathBuf::from("android/AndroidManifest.xml"),
        ];
        let violations = audit_source_files(&files);
        assert_eq!(violations.len(), 6);
        for expected in [
            "MainActivity.java",
            "Escape.java",
            "Bridge.kt",
            "MainActivity.kt",
            "build.gradle.kts",
            "settings.gradle",
        ] {
            assert!(violations
                .iter()
                .any(|violation| violation.contains(expected)));
        }
        assert!(!violations
            .iter()
            .any(|violation| violation.contains("TextBridge.java")));
    }

    #[test]
    fn forbidden_extension_check_is_case_insensitive() {
        assert!(is_forbidden_source(Path::new("Build.Gradle")));
        assert!(is_forbidden_source(Path::new("Outside.JAVA")));
        assert!(!is_forbidden_source(Path::new(
            "crates/spotifast-android/java/Bridge.java"
        )));
        assert!(!is_forbidden_source(Path::new("README.md")));
        assert!(!is_forbidden_source(Path::new("libspotifast.so")));
    }

    #[test]
    fn render_violations_lists_each_finding() {
        let rendered = render_violations(&["one".to_string(), "two".to_string()]);
        assert_eq!(rendered, "  - one\n  - two\n");
    }
}
