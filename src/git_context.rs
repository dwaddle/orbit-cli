use anyhow::{anyhow, Result};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Creates a hardened git command with sensitive env vars scrubbed and target directory set.
/// Does NOT override `safe.directory` so git's ownership trust check remains intact.
fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    crate::security::scrub_sensitive_env(&mut cmd);
    cmd
}

/// Checks if a directory is inside a git work tree.
pub fn is_git_repo(dir: &Path) -> bool {
    let mut cmd = git_cmd(dir);
    cmd.arg("rev-parse").arg("--is-inside-work-tree");
    match crate::security::run_command_bounded(cmd, GIT_TIMEOUT, 4096) {
        Ok(out) => out.success && String::from_utf8_lossy(&out.stdout).trim() == "true",
        Err(_) => false,
    }
}

/// Retrieves git commit history.
/// If `search_query` is provided, performs a pickaxe search (`-S`) to find commits that introduced or removed the string.
pub fn get_git_log(
    dir: &Path,
    path: Option<&str>,
    search_query: Option<&str>,
    limit: usize,
) -> Result<String> {
    let bounded_limit = limit.clamp(1, 200);
    let mut cmd = git_cmd(dir);
    cmd.arg("log");
    cmd.arg("--no-ext-diff");
    cmd.arg("--no-textconv");
    cmd.arg(format!("-n{}", bounded_limit));
    cmd.arg("--pretty=format:%h | %an | %ad | %s");
    cmd.arg("--date=short");

    if let Some(query) = search_query {
        let trimmed = query.trim();
        if !trimmed.is_empty() {
            cmd.arg(format!("-S{}", trimmed));
        }
    }

    if let Some(file_path) = path {
        let trimmed = file_path.trim();
        if !trimmed.is_empty() {
            cmd.arg("--").arg(trimmed);
        }
    }

    let output = crate::security::run_command_bounded(cmd, GIT_TIMEOUT, GIT_MAX_OUTPUT_BYTES)?;
    if output.timed_out {
        return Err(anyhow!(
            "git log timed out after {}s",
            GIT_TIMEOUT.as_secs()
        ));
    }
    if !output.success {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("git log failed: {}", err.trim()));
    }

    let mut stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.stdout_truncated {
        stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
        stdout.push_str("\n... (git log output truncated at 1 MiB)");
    }
    if stdout.trim().is_empty() {
        Ok("No matching commits found.".to_string())
    } else {
        Ok(stdout)
    }
}

/// Retrieves git blame information for a file, optionally bounded to a line range.
pub fn get_git_blame(
    dir: &Path,
    file_path: &str,
    line_range: Option<(usize, usize)>,
) -> Result<String> {
    let mut cmd = git_cmd(dir);
    cmd.arg("blame");
    cmd.arg("--date=short");

    if let Some((start, end)) = line_range {
        cmd.arg(format!("-L{},{}", start, end));
    }

    cmd.arg("--").arg(file_path);

    let output = crate::security::run_command_bounded(cmd, GIT_TIMEOUT, GIT_MAX_OUTPUT_BYTES)?;
    if output.timed_out {
        return Err(anyhow!(
            "git blame timed out after {}s",
            GIT_TIMEOUT.as_secs()
        ));
    }
    if !output.success {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("git blame failed: {}", err.trim()));
    }

    let mut stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.stdout_truncated {
        stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
        stdout.push_str("\n... (git blame output truncated at 1 MiB)");
    }
    Ok(stdout)
}

/// Retrieves git diff (unstaged by default, or staged if `cached == true`).
pub fn get_git_diff(dir: &Path, file_path: Option<&str>, cached: bool) -> Result<String> {
    let mut cmd = git_cmd(dir);
    cmd.arg("diff");
    cmd.arg("--no-ext-diff");
    cmd.arg("--no-textconv");

    if cached {
        cmd.arg("--cached");
    }

    if let Some(path) = file_path {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            cmd.arg("--").arg(trimmed);
        }
    }

    let output = crate::security::run_command_bounded(cmd, GIT_TIMEOUT, GIT_MAX_OUTPUT_BYTES)?;
    if output.timed_out {
        return Err(anyhow!(
            "git diff timed out after {}s",
            GIT_TIMEOUT.as_secs()
        ));
    }
    if !output.success {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("git diff failed: {}", err.trim()));
    }

    let mut stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.stdout_truncated {
        stdout = stdout.trim_end_matches('\u{FFFD}').to_string();
        stdout.push_str("\n... (git diff output truncated at 1 MiB)");
    }
    if stdout.trim().is_empty() {
        Ok("No differences detected.".to_string())
    } else {
        Ok(stdout)
    }
}

/// Dispatches git commands invoked from the model tool `git_context`.
pub fn execute_git_tool(dir: &Path, body: &str) -> String {
    if !is_git_repo(dir) {
        return format!(
            "Error: Working directory `{}` is not a git repository.",
            dir.display()
        );
    }

    let mut action = "log".to_string();
    let mut path = None;
    let mut query = None;
    let mut range = None;
    let mut limit = 15;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("action:") {
            action = val.trim().to_lowercase();
        } else if let Some(val) = trimmed.strip_prefix("path:") {
            let p = val.trim();
            if !p.is_empty() {
                path = Some(p.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("query:") {
            let q = val.trim();
            if !q.is_empty() {
                query = Some(q.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("range:") {
            let parts: Vec<&str> = val.split(',').map(|s| s.trim()).collect();
            if parts.len() == 2 {
                if let (Ok(s), Ok(e)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
                    range = Some((s, e));
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("limit:") {
            if let Ok(l) = val.trim().parse::<usize>() {
                limit = l;
            }
        }
    }

    if let Some(ref p) = path {
        if let Err(e) = crate::security::WorkspaceSandbox::sanitize_path_with_mode(
            Path::new(p),
            dir,
            crate::security::SandboxMode::Strict,
            false,
        ) {
            return format!("Error: Access denied - {}", e);
        }
    }

    match action.as_str() {
        "log" => match get_git_log(dir, path.as_deref(), query.as_deref(), limit) {
            Ok(res) => format!("### Git Commit History:\n```\n{}\n```", res),
            Err(e) => format!("Git log error: {}", e),
        },
        "search" => match get_git_log(dir, path.as_deref(), query.as_deref(), limit) {
            Ok(res) => format!("### Git Pickaxe (-S) History:\n```\n{}\n```", res),
            Err(e) => format!("Git search error: {}", e),
        },
        "blame" => {
            let file = match path {
                Some(p) => p,
                None => return "Error: `path:` is required for action `blame`.".to_string(),
            };
            match get_git_blame(dir, &file, range) {
                Ok(res) => format!("### Git Blame for `{}`:\n```\n{}\n```", file, res),
                Err(e) => format!("Git blame error: {}", e),
            }
        }
        "diff" => match get_git_diff(dir, path.as_deref(), false) {
            Ok(res) => format!("### Git Diff:\n```diff\n{}\n```", res),
            Err(e) => format!("Git diff error: {}", e),
        },
        _ => format!(
            "Unknown git action `{}`. Supported actions: log, search, blame, diff",
            action
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_is_git_repo_on_current_dir() {
        let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert!(is_git_repo(&repo_dir));
    }

    #[test]
    fn test_git_log_execution() {
        let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let log = get_git_log(&repo_dir, None, None, 5);
        assert!(log.is_ok());
        let content = log.unwrap();
        assert!(!content.is_empty());
    }

    #[test]
    fn test_execute_git_tool_parsing() {
        let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let body = "action: log\nlimit: 3";
        let out = execute_git_tool(&repo_dir, body);
        assert!(out.contains("Git Commit History"));
    }

    #[test]
    fn test_execute_git_tool_blame_missing_path() {
        let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let body = "action: blame";
        let out = execute_git_tool(&repo_dir, body);
        assert!(out.contains("path:"));
    }

    #[test]
    fn test_execute_git_tool_path_traversal_blocked() {
        let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let body = "action: blame\npath: ../../../etc/passwd";
        let out = execute_git_tool(&repo_dir, body);
        assert!(out.contains("Access denied"));
    }
}
