use anyhow::{anyhow, Result};
use std::env;
use std::path::Path;
use std::process::Command;

pub struct ExternalEditor;

impl ExternalEditor {
    pub fn get_editor_command() -> String {
        env::var("EDITOR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| env::var("VISUAL").ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| {
                if Command::new("nano").arg("--version").output().is_ok() {
                    "nano".to_string()
                } else if Command::new("vim").arg("--version").output().is_ok() {
                    "vim".to_string()
                } else {
                    "vi".to_string()
                }
            })
    }

    pub fn edit_file(
        path: &Path,
        workspace: &Path,
        sandbox_mode: crate::security::SandboxMode,
    ) -> Result<()> {
        let safe_path = crate::security::WorkspaceSandbox::sanitize_path_with_mode(
            path,
            workspace,
            sandbox_mode,
            true,
        )
        .map_err(|e| anyhow!("Security Sandbox Error: {}", e))?;

        if !safe_path.exists() {
            if let Some(parent) = safe_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&safe_path, "")?;
        }

        let editor_str = Self::get_editor_command();
        let parts: Vec<&str> = editor_str.split_whitespace().collect();
        let (bin, args) = parts
            .split_first()
            .ok_or_else(|| anyhow!("Empty editor command"))?;

        let status = Command::new(bin)
            .args(args)
            .arg("--")
            .arg(&safe_path)
            .status()
            .map_err(|e| anyhow!("Failed to spawn editor '{}': {}", editor_str, e))?;

        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("Editor '{}' exited with error status", editor_str))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_editor_fallback() {
        let editor = ExternalEditor::get_editor_command();
        assert!(!editor.is_empty());
    }

    #[test]
    fn test_edit_file_blocks_workspace_escape() {
        let temp = tempfile::tempdir().unwrap();
        let res = ExternalEditor::edit_file(
            Path::new("../../etc/passwd"),
            temp.path(),
            crate::security::SandboxMode::Workspace,
        );
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("Security Sandbox Error"));
    }
}
