use anyhow::{anyhow, Result};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const GH_TIMEOUT: Duration = Duration::from_secs(30);
const GH_MAX_OUTPUT_BYTES: usize = 512 * 1024;

pub struct GhCli;

impl GhCli {
    pub fn is_available() -> bool {
        let mut cmd = Command::new("gh");
        cmd.arg("--version");
        crate::security::run_command_bounded(cmd, Duration::from_secs(5), 4096)
            .map(|o| o.success)
            .unwrap_or(false)
    }

    pub fn list_issues(workspace: &Path, limit: usize) -> Result<String> {
        if !Self::is_available() {
            return Err(anyhow!(
                "GitHub CLI ('gh') is not installed or accessible in PATH"
            ));
        }
        let bounded_limit = limit.clamp(1, 200);
        let mut cmd = Command::new("gh");
        cmd.args(["issue", "list", "--limit", &bounded_limit.to_string()])
            .current_dir(workspace);
        let output = crate::security::run_command_bounded(cmd, GH_TIMEOUT, GH_MAX_OUTPUT_BYTES)?;

        if output.timed_out {
            return Err(anyhow!(
                "gh issue list timed out after {}s",
                GH_TIMEOUT.as_secs()
            ));
        }
        if output.success {
            let mut stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if output.stdout_truncated {
                stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
                stdout.push_str("\n... (truncated at 512 KiB)");
            }
            Ok(stdout)
        } else {
            Err(anyhow!(
                "Failed to list issues: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    pub fn list_prs(workspace: &Path, limit: usize) -> Result<String> {
        if !Self::is_available() {
            return Err(anyhow!(
                "GitHub CLI ('gh') is not installed or accessible in PATH"
            ));
        }
        let bounded_limit = limit.clamp(1, 200);
        let mut cmd = Command::new("gh");
        cmd.args(["pr", "list", "--limit", &bounded_limit.to_string()])
            .current_dir(workspace);
        let output = crate::security::run_command_bounded(cmd, GH_TIMEOUT, GH_MAX_OUTPUT_BYTES)?;

        if output.timed_out {
            return Err(anyhow!(
                "gh pr list timed out after {}s",
                GH_TIMEOUT.as_secs()
            ));
        }
        if output.success {
            let mut stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if output.stdout_truncated {
                stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
                stdout.push_str("\n... (truncated at 512 KiB)");
            }
            Ok(stdout)
        } else {
            Err(anyhow!(
                "Failed to list PRs: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn validate_pr_ref(pr_number: &str) -> Result<&str> {
        let trimmed = pr_number.trim();
        let is_digits = !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit());
        let is_pr_url =
            trimmed.starts_with("https://github.com/") && !trimmed.chars().any(char::is_whitespace);
        if !is_digits && !is_pr_url {
            return Err(anyhow!(
                "Invalid PR reference '{}': expected a numeric PR ID or GitHub PR URL",
                pr_number
            ));
        }
        Ok(trimmed)
    }

    pub fn view_pr(workspace: &Path, pr_number: &str) -> Result<String> {
        let validated = Self::validate_pr_ref(pr_number)?;
        if !Self::is_available() {
            return Err(anyhow!(
                "GitHub CLI ('gh') is not installed or accessible in PATH"
            ));
        }
        let mut cmd = Command::new("gh");
        cmd.args(["pr", "view", "--", validated])
            .current_dir(workspace);
        let output = crate::security::run_command_bounded(cmd, GH_TIMEOUT, GH_MAX_OUTPUT_BYTES)?;

        if output.timed_out {
            return Err(anyhow!(
                "gh pr view timed out after {}s",
                GH_TIMEOUT.as_secs()
            ));
        }
        if output.success {
            let mut stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if output.stdout_truncated {
                stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
                stdout.push_str("\n... (truncated at 512 KiB)");
            }
            Ok(stdout)
        } else {
            Err(anyhow!(
                "Failed to view PR #{}: {}",
                validated,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gh_availability_check() {
        let expected = std::process::Command::new("gh")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let avail = GhCli::is_available();
        assert_eq!(avail, expected);
    }

    #[test]
    fn test_view_pr_rejects_flag_injection() {
        let temp = tempfile::tempdir().unwrap();
        let err1 = GhCli::view_pr(temp.path(), "--web").unwrap_err();
        assert!(err1.to_string().contains("Invalid PR reference"));
        let err2 = GhCli::view_pr(temp.path(), "-R attacker/repo").unwrap_err();
        assert!(err2.to_string().contains("Invalid PR reference"));
    }
}
