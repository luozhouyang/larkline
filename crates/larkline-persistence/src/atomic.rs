//! Crash-safe file writes.
//!
//! Every state file (config, sessions, keystore) is written by creating a
//! sibling temp file, fsyncing it, then renaming it over the destination.
//! On Unix the temp file is created with the final mode so secret-bearing
//! bytes never exist at a looser permission.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{CoreError, Result};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically replace `path` with `bytes`, using `mode` (e.g. 0o600).
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| CoreError::Message(format!("path has no parent: {}", path.display())))?;
    fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state".to_string());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));

    let write_result = (|| -> Result<()> {
        {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            #[cfg(not(unix))]
            let _ = mode;

            let mut file = opts.open(&tmp).map_err(|e| CoreError::io(&tmp, e))?;
            file.write_all(bytes).map_err(|e| CoreError::io(&tmp, e))?;
            file.sync_all().map_err(|e| CoreError::io(&tmp, e))?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
                .map_err(|e| CoreError::io(&tmp, e))?;
        }

        replace(&tmp, path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    // Fsync the directory so the rename itself survives a power loss. This is
    // best effort: some filesystems refuse to open a directory for fsync.
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn replace(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_err) if cfg!(windows) && to.exists() => {
            // Windows cannot atomically replace an existing file. Removing the
            // destination first trades atomicity for correctness; the caller
            // holds the config lock, so a concurrent reader is not expected.
            fs::remove_file(to).map_err(|e| CoreError::io(to, e))?;
            fs::rename(from, to).map_err(|e| CoreError::io(to, e))
        }
        Err(err) => Err(CoreError::io(to, err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"one", 0o600).unwrap();
        write_atomic(&path, b"two", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn applies_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        write_atomic(&path, b"x", 0o600).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn concurrent_write_atomic_never_collides_or_leaves_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for worker in 0..8usize {
            let path = path.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for iter in 0..20usize {
                    let body = format!("{{\"worker\":{worker},\"iter\":{iter}}}");
                    write_atomic(&path, body.as_bytes(), 0o600)
                        .expect("concurrent write_atomic must not collide");
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let final_content = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&final_content).expect("final file must be valid JSON");
        assert!(parsed.get("worker").is_some());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    }
}
