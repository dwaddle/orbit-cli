use anyhow::{anyhow, Result};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const BISECT_SHORT_TIMEOUT: Duration = Duration::from_secs(30);
const BISECT_RUN_TIMEOUT: Duration = Duration::from_secs(300);
const BISECT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

pub struct GitBisect;

impl GitBisect {
    fn validate_revision(rev: &str) -> Result<&str> {
        let trimmed = rev.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return Err(anyhow!(
                "Invalid git revision '{}': must be non-empty and cannot start with '-'",
                rev
            ));
        }
        Ok(trimmed)
    }

    pub fn start(workspace: &Path, bad: Option<&str>, good: Option<&str>) -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.arg("bisect").arg("start").current_dir(workspace);
        crate::security::scrub_sensitive_env(&mut cmd);
        if let Some(bad_rev) = bad {
            cmd.arg(Self::validate_revision(bad_rev)?);
        }
        if let Some(good_rev) = good {
            cmd.arg(Self::validate_revision(good_rev)?);
        }
        let out = crate::security::run_command_bounded(cmd, BISECT_SHORT_TIMEOUT, 64 * 1024)?;
        if out.timed_out {
            return Err(anyhow!("git bisect start timed out"));
        }
        if out.success {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(anyhow!(
                "git bisect start failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    pub fn run_automated(
        workspace: &Path,
        test_command: &str,
        sandbox_mode: crate::security::SandboxMode,
    ) -> Result<String> {
        let trimmed = test_command.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Bisect test command cannot be empty"));
        }
        crate::security::WorkspaceSandbox::validate_command(trimmed, sandbox_mode)
            .map_err(|e| anyhow!("Security Sandbox Error: {}", e))?;

        // Invoke `git bisect run sh -c <test_command>` directly without outer shell interpolation
        let mut cmd = Command::new("git");
        cmd.args(["bisect", "run", "sh", "-c", trimmed])
            .current_dir(workspace);
        crate::security::scrub_sensitive_env(&mut cmd);
        let out =
            crate::security::run_command_bounded(cmd, BISECT_RUN_TIMEOUT, BISECT_MAX_OUTPUT_BYTES)?;

        if out.timed_out {
            return Err(anyhow!(
                "git bisect run timed out after {}s",
                BISECT_RUN_TIMEOUT.as_secs()
            ));
        }

        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if out.success || stdout.contains("is the first bad commit") {
            Ok(stdout.trim().to_string())
        } else {
            Err(anyhow!("git bisect run failed: {}\n{}", stdout, stderr))
        }
    }

    pub fn reset(workspace: &Path) -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.args(["bisect", "reset"]).current_dir(workspace);
        crate::security::scrub_sensitive_env(&mut cmd);
        let out = crate::security::run_command_bounded(cmd, BISECT_SHORT_TIMEOUT, 64 * 1024)?;
        if out.timed_out {
            return Err(anyhow!("git bisect reset timed out"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_git_bisect_reset_on_non_bisecting_repo() {
        let temp = tempdir().unwrap();
        let ws = temp.path();

        Command::new("git")
            .arg("init")
            .current_dir(ws)
            .output()
            .unwrap();
        // Resetting when not bisecting returns clean status or empty
        let res = GitBisect::reset(ws);
        assert!(res.is_ok());
    }

    #[test]
    fn test_git_bisect_rejects_flag_injection_and_sandbox_escape() {
        let temp = tempdir().unwrap();
        Command::new("git")
            .arg("init")
            .current_dir(temp.path())
            .output()
            .unwrap();
        let bad_err = GitBisect::start(temp.path(), Some("--no-checkout"), None).unwrap_err();
        assert!(bad_err.to_string().contains("Invalid git revision"));
        let good_err =
            GitBisect::start(temp.path(), Some("HEAD"), Some("--term-good")).unwrap_err();
        assert!(good_err.to_string().contains("Invalid git revision"));
        let sandbox_err = GitBisect::run_automated(
            temp.path(),
            "cat ~/.ssh/id_rsa",
            crate::security::SandboxMode::Strict,
        )
        .unwrap_err();
        assert!(sandbox_err.to_string().contains("Security Sandbox Error"));
    }
}
