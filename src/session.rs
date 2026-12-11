use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: String,
    pub created_at: String,
    pub model: String,
    pub workspace: String,
    pub messages: Vec<SavedMessage>,
}

pub struct SessionManager;

impl SessionManager {
    pub fn sessions_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".orbit")
            .join("sessions")
    }

    fn validate_session_id(id: &str) -> Result<()> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(anyhow::anyhow!(
                "Invalid session ID '{}': only ASCII alphanumeric, '_' and '-' are allowed.",
                id
            ));
        }
        Ok(())
    }

    pub fn save_session(
        id: &str,
        model: &str,
        workspace: &Path,
        messages: Vec<SavedMessage>,
    ) -> Result<PathBuf> {
        Self::save_session_in_dir(&Self::sessions_dir(), id, model, workspace, messages)
    }

    pub fn save_session_in_dir(
        dir: &Path,
        id: &str,
        model: &str,
        workspace: &Path,
        messages: Vec<SavedMessage>,
    ) -> Result<PathBuf> {
        Self::validate_session_id(id)?;
        fs::create_dir_all(dir)?;

        let created_at = chrono_timestamp();
        let snapshot = SessionSnapshot {
            id: id.to_string(),
            created_at,
            model: model.to_string(),
            workspace: workspace.display().to_string(),
            messages,
        };

        let file_path = dir.join(format!("{}.json", id));
        let json = serde_json::to_string_pretty(&snapshot)?;

        // Atomic write via unique temp file with restrictive 0o600 permissions before writing
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.{}.{}.{}.tmp",
            id,
            std::process::id(),
            seq,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let tmp_path = dir.join(tmp_name);

        struct TmpGuard(Option<PathBuf>);
        impl Drop for TmpGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let mut tmp_guard = TmpGuard(Some(tmp_path.clone()));

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&tmp_path, &json)?;
        }

        fs::rename(&tmp_path, &file_path)?;
        tmp_guard.0 = None;
        Ok(file_path)
    }

    pub fn load_session(id: &str) -> Result<SessionSnapshot> {
        Self::load_session_in_dir(&Self::sessions_dir(), id)
    }

    pub fn load_session_in_dir(dir: &Path, id: &str) -> Result<SessionSnapshot> {
        Self::validate_session_id(id)?;
        let file_path = dir.join(format!("{}.json", id));
        let json = fs::read_to_string(&file_path)?;
        let snapshot: SessionSnapshot = serde_json::from_str(&json)?;
        Ok(snapshot)
    }

    pub fn list_sessions() -> Result<Vec<(String, String, String, usize)>> {
        let dir = Self::sessions_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(snap) = serde_json::from_str::<SessionSnapshot>(&content) {
                        out.push((snap.id, snap.created_at, snap.model, snap.messages.len()));
                    }
                }
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1)); // most recent first
        Ok(out)
    }
}

fn chrono_timestamp() -> String {
    let out = std::process::Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "2026-10-24T08:00:00".to_string());
    if out.is_empty() {
        "2026-10-24T08:00:00".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_session_serialization_and_deserialization() {
        let temp = tempdir().unwrap();
        let file_path = temp.path().join("test_session.json");

        let messages = vec![
            SavedMessage {
                role: "user".to_string(),
                content: "Implement feature X".to_string(),
            },
            SavedMessage {
                role: "assistant".to_string(),
                content: "Feature X implemented successfully.".to_string(),
            },
        ];

        let snapshot = SessionSnapshot {
            id: "sess_123".to_string(),
            created_at: "2026-10-24T08:00:00".to_string(),
            model: "anthropic/claude-3.5-sonnet".to_string(),
            workspace: "/home/user/project".to_string(),
            messages,
        };

        let json = serde_json::to_string(&snapshot).unwrap();
        fs::write(&file_path, &json).unwrap();

        let loaded: SessionSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.id, "sess_123");
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].role, "user");
    }

    #[test]
    fn test_session_manager_blocks_path_traversal_and_roundtrips() {
        let temp = tempdir().unwrap();
        let ws = temp.path();

        assert!(SessionManager::save_session_in_dir(
            temp.path(),
            "../../evil",
            "model",
            ws,
            vec![]
        )
        .is_err());
        assert!(SessionManager::load_session_in_dir(temp.path(), "../secret").is_err());

        let saved_path = SessionManager::save_session_in_dir(
            temp.path(),
            "valid_session-1",
            "test/model",
            ws,
            vec![SavedMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
        )
        .unwrap();
        assert!(saved_path.exists());

        let loaded = SessionManager::load_session_in_dir(temp.path(), "valid_session-1").unwrap();
        assert_eq!(loaded.id, "valid_session-1");
        assert_eq!(loaded.messages.len(), 1);
    }
}
