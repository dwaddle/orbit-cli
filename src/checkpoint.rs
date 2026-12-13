use crate::security::SafeLock;
use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: usize,
    pub path: PathBuf,
    pub previous_bytes: Option<Vec<u8>>,
    pub existed_before: bool,
    pub action: String,
    pub timestamp: SystemTime,
}

#[derive(Debug, Clone)]
pub struct RollbackResult {
    pub id: usize,
    pub path: PathBuf,
    pub restored_bytes: usize,
    pub was_deleted: bool,
    pub action: String,
}

#[derive(Clone, Default)]
pub struct CheckpointManager {
    history: Arc<Mutex<Vec<Snapshot>>>,
    next_id: Arc<AtomicUsize>,
}

const MAX_CHECKPOINTS: usize = 50;
const MAX_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;

impl CheckpointManager {
    pub fn new() -> Self {
        Self {
            history: Arc::new(Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicUsize::new(1)),
        }
    }

    /// Records a snapshot of `path` before modification, returning an error if an existing
    /// file cannot be read or exceeds `MAX_SNAPSHOT_BYTES`.
    pub fn try_record_before_modify(&self, path: &Path, action: &str) -> Result<usize> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let existed_before = meta.is_some();
        let previous_bytes = if let Some(ref m) = meta {
            if m.file_type().is_symlink() {
                return Err(anyhow!(
                    "Refusing to snapshot symlink '{}' for checkpoint rollback",
                    path.display()
                ));
            }
            if !m.file_type().is_file() {
                return Err(anyhow!(
                    "Refusing to snapshot non-regular file '{}' for checkpoint rollback",
                    path.display()
                ));
            }
            if m.len() > MAX_SNAPSHOT_BYTES {
                return Err(anyhow!(
                    "File '{}' ({} bytes) exceeds checkpoint limit ({} bytes)",
                    path.display(),
                    m.len(),
                    MAX_SNAPSHOT_BYTES
                ));
            }
            Some(fs::read(path)?)
        } else {
            None
        };

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.history.lock_safe();
        if guard.len() >= MAX_CHECKPOINTS {
            let overflow = guard.len() + 1 - MAX_CHECKPOINTS;
            guard.drain(0..overflow);
        }
        guard.push(Snapshot {
            id,
            path: path.to_path_buf(),
            previous_bytes,
            existed_before,
            action: action.to_string(),
            timestamp: SystemTime::now(),
        });

        Ok(id)
    }

    /// Records a snapshot of `path` before modification.
    pub fn record_before_modify(&self, path: &Path, action: &str) -> usize {
        match self.try_record_before_modify(path, action) {
            Ok(id) => id,
            Err(e) => {
                eprintln!(
                    "⚠️  Checkpoint capture failed for '{}': {}",
                    path.display(),
                    e
                );
                0
            }
        }
    }

    /// Rolls back the most recent snapshot. Pops atomically before disk I/O (preventing
    /// ABA/concurrent pop races) and restores the snapshot onto the stack if disk I/O fails.
    pub fn rollback_last(&self) -> Result<RollbackResult> {
        let snapshot = {
            let mut guard = self.history.lock_safe();
            guard
                .pop()
                .ok_or_else(|| anyhow!("No checkpoints available to undo"))?
        };

        let io_result: Result<RollbackResult> = if snapshot.existed_before {
            if let Some(ref bytes) = snapshot.previous_bytes {
                (|| {
                    crate::security::atomic_write_bytes(&snapshot.path, bytes, None)?;
                    Ok(RollbackResult {
                        id: snapshot.id,
                        path: snapshot.path.clone(),
                        restored_bytes: bytes.len(),
                        was_deleted: false,
                        action: snapshot.action.clone(),
                    })
                })()
            } else {
                // Corrupt/uncapturable snapshot: already popped so it cannot wedge the stack
                return Err(anyhow!(
                    "Cannot restore checkpoint #{}: original file existed but could not be captured",
                    snapshot.id
                ));
            }
        } else {
            (|| {
                let was_deleted = match fs::symlink_metadata(&snapshot.path) {
                    Ok(m) if !m.file_type().is_symlink() => {
                        fs::remove_file(&snapshot.path)?;
                        true
                    }
                    _ => false,
                };
                Ok(RollbackResult {
                    id: snapshot.id,
                    path: snapshot.path.clone(),
                    restored_bytes: 0,
                    was_deleted,
                    action: snapshot.action.clone(),
                })
            })()
        };

        match io_result {
            Ok(res) => Ok(res),
            Err(e) => {
                // Disk I/O failed (e.g. ENOSPC/EROFS): restore snapshot onto stack
                self.history.lock_safe().push(snapshot);
                Err(e)
            }
        }
    }

    /// Lists recent checkpoints.
    pub fn list_checkpoints(&self) -> Vec<Snapshot> {
        let guard = self.history.lock_safe();
        guard.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checkpoint_and_rollback_existing_file() {
        let tmp = std::env::temp_dir().join(format!("orbit_chk_test_{}", std::process::id()));
        fs::write(&tmp, "initial content").unwrap();

        let mgr = CheckpointManager::new();
        let id = mgr.record_before_modify(&tmp, "write_file");
        assert_eq!(id, 1);

        // Modify file
        fs::write(&tmp, "modified content").unwrap();
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "modified content");

        // Rollback
        let res = mgr.rollback_last().unwrap();
        assert_eq!(res.id, 1);
        assert!(!res.was_deleted);
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "initial content");

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_checkpoint_and_rollback_new_file() {
        let tmp = std::env::temp_dir().join(format!("orbit_new_file_{}", std::process::id()));
        if tmp.exists() {
            let _ = fs::remove_file(&tmp);
        }

        let mgr = CheckpointManager::new();
        // Record before creating file
        mgr.record_before_modify(&tmp, "write_file");

        // Create file
        fs::write(&tmp, "brand new file").unwrap();
        assert!(tmp.exists());

        // Rollback should delete it
        let res = mgr.rollback_last().unwrap();
        assert!(res.was_deleted);
        assert!(!tmp.exists());
    }

    #[test]
    fn test_empty_rollback_errors() {
        let mgr = CheckpointManager::new();
        assert!(mgr.rollback_last().is_err());
    }

    #[test]
    fn test_checkpoint_and_rollback_binary_file() {
        let tmp = std::env::temp_dir().join(format!("orbit_bin_chk_{}", std::process::id()));
        let binary_payload: Vec<u8> = vec![0x00, 0xFF, 0xFE, 0xAA, 0xBB, 0xCC, 0x80, 0x90];
        fs::write(&tmp, &binary_payload).unwrap();

        let mgr = CheckpointManager::new();
        mgr.record_before_modify(&tmp, "write_file");

        // Overwrite binary file
        fs::write(&tmp, b"corrupted bytes").unwrap();
        assert_eq!(fs::read(&tmp).unwrap(), b"corrupted bytes");

        // Rollback restores original non-UTF8 binary bytes without deleting
        let res = mgr.rollback_last().unwrap();
        assert_eq!(res.restored_bytes, binary_payload.len());
        assert!(!res.was_deleted);
        assert_eq!(fs::read(&tmp).unwrap(), binary_payload);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_checkpoint_monotonic_ids_prevent_aba_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "v1").unwrap();

        let mgr = CheckpointManager::new();
        let id1 = mgr.record_before_modify(&file, "write_file");
        let id2 = mgr.record_before_modify(&file, "write_file");
        assert!(id2 > id1);

        let _ = mgr.rollback_last().unwrap();
        let id3 = mgr.record_before_modify(&file, "write_file");
        assert!(id3 > id2, "IDs must be strictly monotonic even after pop");
    }

    #[cfg(unix)]
    #[test]
    fn test_checkpoint_rejects_symlink_and_caps_history() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("sym.txt");
        fs::write(&target, "real").unwrap();
        symlink(&target, &link).unwrap();

        let mgr = CheckpointManager::new();
        let err = mgr
            .try_record_before_modify(&link, "write_file")
            .unwrap_err();
        assert!(err.to_string().contains("symlink"));

        // History must cap at MAX_CHECKPOINTS
        for _ in 0..(MAX_CHECKPOINTS + 5) {
            mgr.try_record_before_modify(&target, "write_file").unwrap();
        }
        assert_eq!(mgr.list_checkpoints().len(), MAX_CHECKPOINTS);
    }
}
