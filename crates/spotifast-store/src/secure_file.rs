//! Atomic, permission-restricted file writes for secrets and settings.
//!
//! Everything written here is private to the app user: files are created with
//! mode `0o600` on Unix, written to a unique sibling temp file with
//! `create_new(true)` and only then renamed over the target, so a crash can
//! never leave a half-written credential or a world-readable one.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::model::AppSettings;
use crate::StoreError;

/// File name of the persisted settings inside the data directory.
const SETTINGS_FILE: &str = "settings.bin";

/// Writes `data` to `path` atomically with private (`0o600`) permissions.
///
/// Parent directories are created when missing. The temp file is removed when
/// anything fails, so a failed write leaves the previous contents untouched.
pub fn write_atomic_private(path: &Path, data: &[u8]) -> Result<(), StoreError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    let temp_path = unique_sibling(path)?;
    let result = write_and_rename(&temp_path, path, data);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn write_and_rename(temp_path: &Path, path: &Path, data: &[u8]) -> Result<(), StoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temp_path)?;
    #[cfg(unix)]
    {
        // The process umask can only clear bits from `mode`, so enforce the
        // exact private mode instead of trusting the ambient umask.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp_path, path)?;
    #[cfg(unix)]
    {
        // The rename is only durable once the directory entry is synced.
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn unique_sibling(path: &Path) -> Result<PathBuf, StoreError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| StoreError::io(format!("path has no file name: {}", path.display())))?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        ".{}.{}.{seq}.tmp",
        name.to_string_lossy(),
        std::process::id()
    );
    Ok(match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    })
}

/// Reads `path`, returning `Ok(None)` when it does not exist.
pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Removes `path` if it exists.
pub fn remove_if_exists(path: &Path) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Atomically claims and reads `path`, returning `Ok(None)` when it is absent.
///
/// The file is first renamed to a unique sibling temp name. `rename` is atomic,
/// so of any number of concurrent claimers exactly one can win, and a loser
/// sees `NotFound` instead of the winner's contents. Claiming before reading
/// also means a later [`write_atomic_private`] to `path` can never be unlinked
/// by an older claimer: it only ever removes its own claimed temp file.
pub fn take_atomic(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    take_atomic_with(path, |claimed| fs::remove_file(claimed))
}

/// [`take_atomic`] with an injectable removal step, so the failure path can be
/// tested deterministically.
fn take_atomic_with(
    path: &Path,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<Option<Vec<u8>>, StoreError> {
    let claimed = unique_sibling(path)?;
    match fs::rename(path, &claimed) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    // Read and remove the claimed file even when the read fails: a one-shot
    // credential must never survive a failed attempt.
    let bytes = fs::read(&claimed);
    let removed = remove(&claimed);
    match removed {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            // Never leave a one-shot credential at an untracked temp path.
            // Renaming it back could clobber a newer challenge, so wipe the
            // secret and report where the empty file is.
            let wiped = fs::write(&claimed, b"").is_ok();
            return Err(StoreError::io(format!(
                "could not remove claimed credential {} (wiped: {wiped}): {error}",
                claimed.display()
            )));
        }
    }
    Ok(Some(bytes?))
}

/// Persists [`AppSettings`] as `<data_dir>/settings.bin`.
pub struct SettingsStore;

impl SettingsStore {
    /// Loads the settings.
    ///
    /// A missing or corrupt file falls back to defaults (a bad file must never
    /// brick the app), but a real I/O failure (permissions, transient disk
    /// error) is returned so the caller can surface it instead of silently
    /// resetting the user's client id.
    pub fn load(data_dir: &Path) -> Result<AppSettings, StoreError> {
        let bytes = match read_optional(&data_dir.join(SETTINGS_FILE))? {
            Some(bytes) => bytes,
            None => return Ok(AppSettings::default()),
        };
        Ok(AppSettings::from_bytes(&bytes).unwrap_or_default())
    }

    /// Writes the settings atomically with private permissions.
    pub fn save(data_dir: &Path, settings: &AppSettings) -> Result<(), StoreError> {
        write_atomic_private(&data_dir.join(SETTINGS_FILE), &settings.to_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn writes_are_private_and_atomic() {
        let dir = TempDir::new("secure-write");
        let path = dir.path().join("nested").join("secret.bin");
        write_atomic_private(&path, b"first").expect("write");
        assert_eq!(
            read_optional(&path).unwrap().as_deref(),
            Some(&b"first"[..])
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "secrets must be owner-only");
        }

        // Overwriting keeps the private mode and replaces the contents.
        write_atomic_private(&path, b"second").expect("overwrite");
        assert_eq!(
            read_optional(&path).unwrap().as_deref(),
            Some(&b"second"[..])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // No temp files are left behind.
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[test]
    fn read_and_remove_are_optional() {
        let dir = TempDir::new("secure-optional");
        let path = dir.path().join("missing.bin");
        assert_eq!(read_optional(&path).unwrap(), None);
        remove_if_exists(&path).expect("missing file is fine");

        write_atomic_private(&path, b"x").unwrap();
        remove_if_exists(&path).expect("existing file is removed");
        assert_eq!(read_optional(&path).unwrap(), None);
    }

    #[test]
    fn take_atomic_claims_the_file_exactly_once() {
        let dir = TempDir::new("secure-take");
        let path = dir.path().join("pending.bin");
        assert_eq!(
            take_atomic(&path).unwrap(),
            None,
            "missing file is not an error"
        );

        write_atomic_private(&path, b"secret").unwrap();
        assert_eq!(take_atomic(&path).unwrap().as_deref(), Some(&b"secret"[..]));
        assert_eq!(take_atomic(&path).unwrap(), None, "already claimed");

        // Concurrent claimers: the atomic rename lets exactly one win.
        write_atomic_private(&path, b"raced").unwrap();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || take_atomic(&path).unwrap())
            })
            .collect();
        let winners = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(Option::is_some)
            .count();
        assert_eq!(winners, 1, "exactly one claimer may read the secret");

        // Neither the secret nor any claimed temp file is left behind.
        assert_eq!(take_atomic(&path).unwrap(), None);
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[test]
    fn take_atomic_wipes_the_claim_when_removal_fails() {
        let dir = TempDir::new("secure-take-fail");
        let path = dir.path().join("pending.bin");
        write_atomic_private(&path, b"secret").unwrap();

        let err = take_atomic_with(&path, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        })
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("could not remove claimed credential"));

        // The credential was claimed (so `path` is gone) and the leftover
        // temp file carries no secret.
        assert!(!path.exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert_eq!(leftovers.len(), 1);
        assert_eq!(fs::read(leftovers[0].path()).unwrap(), b"");
    }

    #[test]
    fn settings_roundtrip_across_reload() {
        let dir = TempDir::new("settings-store");
        assert_eq!(
            SettingsStore::load(dir.path()).unwrap(),
            AppSettings::default()
        );

        let settings = AppSettings {
            client_id: "client-123".into(),
            demo_mode: false,
            show_perf_hud: true,
            disk_cache_mb: 512,
        };
        SettingsStore::save(dir.path(), &settings).unwrap();
        assert_eq!(SettingsStore::load(dir.path()).unwrap(), settings);

        // Corrupt files fall back to defaults instead of failing the app.
        fs::write(dir.path().join(SETTINGS_FILE), b"not a settings message").unwrap();
        assert_eq!(
            SettingsStore::load(dir.path()).unwrap(),
            AppSettings::default()
        );
    }
}
