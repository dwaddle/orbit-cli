use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    Strict,
    #[default]
    Workspace,
    User,
    Off,
}

impl std::str::FromStr for SandboxMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().trim() {
            "strict" => Ok(Self::Strict),
            "workspace" | "repo" => Ok(Self::Workspace),
            "user" | "home" => Ok(Self::User),
            "off" | "none" | "disabled" => Ok(Self::Off),
            _ => Err(()),
        }
    }
}

impl SandboxMode {
    pub fn parse_mode(s: &str) -> Option<Self> {
        s.parse().ok()
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Workspace => "workspace",
            Self::User => "user",
            Self::Off => "off",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Strict => "Strict: Reads and writes locked strictly to workspace directory",
            Self::Workspace => {
                "Workspace: Reads open globally, writes locked to workspace directory"
            }
            Self::User => "User: Reads and writes allowed anywhere within user home ($HOME)",
            Self::Off => {
                "Off: Unrestricted filesystem access (runs with user's full OS permissions)"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPolicy {
    Auto,
    Ask,
    Deny,
}

impl std::str::FromStr for ToolPolicy {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().trim() {
            "auto" | "allow" => Ok(Self::Auto),
            "ask" | "prompt" => Ok(Self::Ask),
            "deny" | "block" => Ok(Self::Deny),
            _ => Err(()),
        }
    }
}

impl ToolPolicy {
    pub fn parse_policy(s: &str) -> Option<Self> {
        s.parse().ok()
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolPermissions {
    policies: HashMap<String, ToolPolicy>,
    default_policy: ToolPolicy,
}

impl Default for ToolPermissions {
    fn default() -> Self {
        let mut policies = HashMap::new();
        policies.insert("view_file".to_string(), ToolPolicy::Auto);
        policies.insert("write_file".to_string(), ToolPolicy::Ask);
        policies.insert("run_command".to_string(), ToolPolicy::Ask);
        policies.insert("invoke_subagent".to_string(), ToolPolicy::Auto);
        policies.insert("code_outline".to_string(), ToolPolicy::Auto);
        policies.insert("code_grep".to_string(), ToolPolicy::Auto);
        policies.insert("code_map".to_string(), ToolPolicy::Auto);
        policies.insert("lsp_query".to_string(), ToolPolicy::Auto);
        policies.insert("store_insight".to_string(), ToolPolicy::Auto);
        policies.insert("adversarial_review".to_string(), ToolPolicy::Auto);
        policies.insert("tdd_cycle".to_string(), ToolPolicy::Ask);
        policies.insert("apply_patch".to_string(), ToolPolicy::Ask);
        policies.insert("worktree_sandbox".to_string(), ToolPolicy::Ask);
        policies.insert("run_dag".to_string(), ToolPolicy::Ask);
        Self {
            policies,
            default_policy: ToolPolicy::Ask,
        }
    }
}

impl ToolPermissions {
    pub fn new(default_policy: ToolPolicy) -> Self {
        Self {
            policies: HashMap::new(),
            default_policy,
        }
    }

    pub fn set_policy(&mut self, tool: &str, policy: ToolPolicy) {
        self.policies.insert(tool.to_string(), policy);
    }

    pub fn check_permission(&self, tool: &str) -> ToolPolicy {
        self.policies
            .get(tool)
            .copied()
            .unwrap_or(self.default_policy)
    }

    pub fn list_policies(&self) -> Vec<(&str, ToolPolicy)> {
        let mut list: Vec<(&str, ToolPolicy)> = self
            .policies
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        list.sort_by_key(|(k, _)| *k);
        list
    }
}

pub fn prompt_tool_approval(tool_name: &str) -> std::io::Result<bool> {
    use colored::*;
    use std::io::{self, Write};

    print!(
        "⚠️  Tool Permission Prompt: Allow execution of '{}'? [y/N]: ",
        tool_name.bold().yellow()
    );
    io::stdout().flush()?;
    let mut resp = String::new();
    io::stdin().read_line(&mut resp)?;
    let ans = resp.trim().to_lowercase();
    Ok(ans == "y" || ans == "yes")
}

pub struct WorkspaceSandbox;

impl WorkspaceSandbox {
    /// Legacy 2-argument helper for backward compatibility. Enforces strict boundary check.
    pub fn sanitize_path(target: &Path, workspace_root: &Path) -> Result<PathBuf, String> {
        Self::sanitize_path_with_mode(target, workspace_root, SandboxMode::Strict, true)
    }

    /// Evaluates `target` against `workspace_root` under the specified `SandboxMode` and access type (`is_write`).
    pub fn sanitize_path_with_mode(
        target: &Path,
        workspace_root: &Path,
        mode: SandboxMode,
        is_write: bool,
    ) -> Result<PathBuf, String> {
        Self::sanitize_path_with_mode_depth(target, workspace_root, mode, is_write, 0)
    }

    fn sanitize_path_with_mode_depth(
        target: &Path,
        workspace_root: &Path,
        mode: SandboxMode,
        is_write: bool,
        depth: u8,
    ) -> Result<PathBuf, String> {
        if depth > 8 {
            return Err(format!(
                "Access denied: symlink depth limit exceeded for '{}'",
                target.display()
            ));
        }

        // Mode: Off -> completely unrestricted filesystem access
        if mode == SandboxMode::Off {
            let root = workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf());
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                root.join(target)
            };
            return Ok(resolved);
        }

        // Mode: Workspace with read access -> allow global read access across the filesystem
        if mode == SandboxMode::Workspace && !is_write {
            let root = workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf());
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                root.join(target)
            };
            if resolved.exists() {
                let canonical = resolved.canonicalize().map_err(|e| e.to_string())?;
                return Ok(canonical);
            }
            return Ok(resolved);
        }

        // Determine effective root boundary
        let (boundary_root, boundary_name) = match mode {
            SandboxMode::User => {
                let home = dirs::home_dir().ok_or_else(|| {
                    "Access denied: cannot determine user home directory for User sandbox mode."
                        .to_string()
                })?;
                (home, "user home boundary")
            }
            _ => (workspace_root.to_path_buf(), "workspace boundary"),
        };

        let root = boundary_root
            .canonicalize()
            .map_err(|e| format!("Failed to canonicalize {}: {}", boundary_name, e))?;

        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            let ws_root = workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf());
            ws_root.join(target)
        };

        // Walk forward component-by-component so trailing '/' or '/.' cannot bypass
        // symlink_metadata() via POSIX lstat dereferencing, and catch both existing and
        // dangling symlinks at any prefix.
        let comps: Vec<std::path::Component<'_>> = resolved.components().collect();
        let mut current = PathBuf::new();
        for (idx, comp) in comps.iter().enumerate() {
            match comp {
                std::path::Component::Prefix(p) => current.push(p.as_os_str()),
                std::path::Component::RootDir => current.push(std::path::MAIN_SEPARATOR_STR),
                std::path::Component::CurDir => continue,
                std::path::Component::ParentDir => {
                    if !current.pop() {
                        return Err(format!(
                            "Access denied: path '{}' escapes {} '{}'",
                            target.display(),
                            boundary_name,
                            boundary_root.display()
                        ));
                    }
                }
                std::path::Component::Normal(name) => {
                    current.push(name);
                    if let Ok(meta) = std::fs::symlink_metadata(&current) {
                        if meta.file_type().is_symlink() {
                            let link_target = std::fs::read_link(&current).map_err(|e| {
                                format!(
                                    "Access denied: cannot read symlink '{}': {}",
                                    current.display(),
                                    e
                                )
                            })?;
                            let mut next_target = if link_target.is_absolute() {
                                link_target
                            } else {
                                current.parent().unwrap_or(&root).join(link_target)
                            };
                            for rem in &comps[idx + 1..] {
                                match rem {
                                    std::path::Component::CurDir => {}
                                    other => next_target.push(other.as_os_str()),
                                }
                            }
                            return Self::sanitize_path_with_mode_depth(
                                &next_target,
                                workspace_root,
                                mode,
                                is_write,
                                depth + 1,
                            );
                        }
                    }
                }
            }
        }

        if current.exists() {
            let canonical = current.canonicalize().map_err(|e| e.to_string())?;
            if canonical.starts_with(&root) {
                return Ok(canonical);
            } else {
                return Err(format!(
                    "Access denied: path '{}' escapes {} '{}'",
                    target.display(),
                    boundary_name,
                    boundary_root.display()
                ));
            }
        }

        if current.starts_with(&root) {
            Ok(current)
        } else {
            Err(format!(
                "Access denied: path '{}' escapes {} '{}'",
                target.display(),
                boundary_name,
                boundary_root.display()
            ))
        }
    }

    /// Best-effort heuristic command safety linter for Strict sandbox mode.
    ///
    /// NOTE: This is an accidental mistake prevention heuristic / linter designed
    /// to catch common escape sequences, credential targets, and directory traversal.
    /// It is NOT a cryptographic, seccomp, or container-level security boundary against
    /// adversarial code execution.
    pub fn validate_command(cmd: &str, mode: SandboxMode) -> Result<(), String> {
        if mode != SandboxMode::Strict {
            return Ok(());
        }
        let lower = cmd.trim().to_lowercase();
        // 1. Guard against any relative traversal sequence
        if lower.contains("..") {
            return Err(
                "Strict sandbox prohibits relative directory traversal ('..').".to_string(),
            );
        }

        // Normalize shell separators so `;cd /etc`, `&&cd /etc`, `(cd /etc)`, or `"$HOME"/.ssh`
        // cannot hide behind glued punctuation or inline quotes.
        let normalized: String = lower
            .chars()
            .map(|c| match c {
                ';' | '&' | '|' | '(' | ')' | '`' | '<' | '>' => ' ',
                _ => c,
            })
            .collect();
        let raw_tokens: Vec<String> = normalized
            .split_whitespace()
            .map(|t| t.replace(['\'', '"', '\\'], ""))
            .filter(|t| !t.is_empty())
            .collect();

        // 2. Guard against cd/pushd navigation outside workspace (skipping flags like -P, -L, --)
        for (i, token) in raw_tokens.iter().enumerate() {
            if token == "cd" || token == "pushd" {
                for target in raw_tokens.iter().skip(i + 1) {
                    if target == "--" || target.starts_with('-') {
                        continue;
                    }
                    if target.starts_with('/')
                        || target.starts_with('~')
                        || target.starts_with("$home")
                        || target.starts_with("${home}")
                        || target.starts_with("$pwd")
                        || target.starts_with("${pwd}")
                    {
                        return Err(format!(
                            "Strict sandbox prohibits directory navigation outside workspace via '{} {}'.",
                            token, target
                        ));
                    }
                    break;
                }
            }
        }

        // 3. Guard against sensitive system paths and credential targets (dynamically expanded with user home)
        let mut sensitive: Vec<String> = vec![
            "/etc".to_string(),
            "/var".to_string(),
            "/root".to_string(),
            "/proc".to_string(),
            "/sys".to_string(),
            "/dev".to_string(),
            "~/.ssh".to_string(),
            "~/.gnupg".to_string(),
            "~/.aws".to_string(),
            "~/.config/openrouter".to_string(),
            "~/.netrc".to_string(),
            "~/.git-credentials".to_string(),
            "$home/.ssh".to_string(),
            "$home/.aws".to_string(),
            "$home/.gnupg".to_string(),
            "$home/.config/openrouter".to_string(),
            "$home/.netrc".to_string(),
            "$home/.git-credentials".to_string(),
            "${home}/.ssh".to_string(),
            "${home}/.aws".to_string(),
            "${home}/.gnupg".to_string(),
            "${home}/.config/openrouter".to_string(),
            "${home}/.netrc".to_string(),
            "${home}/.git-credentials".to_string(),
        ];
        if let Some(home) = dirs::home_dir() {
            let home_lower = home.to_string_lossy().to_lowercase();
            for rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".config/openrouter",
                ".netrc",
                ".git-credentials",
            ] {
                sensitive.push(format!("{}/{}", home_lower, rel));
            }
        }

        for token in &raw_tokens {
            for target in &sensitive {
                if token.starts_with(target)
                    || token.contains(&format!("{}/", target))
                    || token == target.as_str()
                {
                    return Err(format!(
                        "Strict sandbox prohibits targeting sensitive location '{}'.",
                        target
                    ));
                }
            }
        }

        Ok(())
    }
}

/// Extension trait to eliminate mutex poisoning panics across all concurrent agent subsystems.
pub trait SafeLock<T> {
    fn lock_safe(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> SafeLock<T> for std::sync::Mutex<T> {
    fn lock_safe(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Safely truncates a UTF-8 string to at most `max_bytes` bytes without panicking
/// on multi-byte character boundaries.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sensitive environment variables scrubbed from spawned child processes (shell/MCP/LSP).
pub const SENSITIVE_ENV_VARS: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
];

pub fn scrub_sensitive_env(cmd: &mut std::process::Command) {
    for var in SENSITIVE_ENV_VARS {
        cmd.env_remove(var);
    }
}

/// Atomically writes `bytes` to `path` via a unique temp file in the same directory
/// (`create_new(true)` + `write_all` + `sync_all` + `fs::rename`), preventing partial
/// writes or `O_TRUNC` corruption under `ENOSPC` / `EROFS` / concurrent writers.
pub fn atomic_write_bytes(
    path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }

    let file_stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("orbit");
    // Keep prefix short so tmp filename stays well under NAME_MAX (255 bytes)
    let prefix = truncate_utf8(file_stem, 64);
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(
        ".{}.{}.{}.{}.tmp",
        prefix,
        std::process::id(),
        seq,
        nanos
    ));

    struct TmpGuard(Option<PathBuf>);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let mut guard = TmpGuard(Some(tmp_path.clone()));

    #[cfg(unix)]
    let effective_mode = unix_mode.or_else(|| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| !m.file_type().is_symlink())
            .map(|m| m.permissions().mode() & 0o7777)
    });

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(mode) = effective_mode {
            opts.mode(mode);
        }
    }
    #[cfg(not(unix))]
    let _ = unix_mode;

    let mut file = opts.open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    if let Some(mode) = effective_mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode))?;
    }

    std::fs::rename(&tmp_path, path)?;
    guard.0 = None;
    Ok(())
}

/// Result of executing a child process with timeout, null stdin, and bounded output draining.
#[derive(Debug, Clone)]
pub struct BoundedCommandOutput {
    pub exit_code: i32,
    pub success: bool,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

fn spawn_bounded_pipe_drainer<R: std::io::Read + Send + 'static>(
    mut pipe: R,
    max_bytes: usize,
) -> std::sync::mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let remaining = max_bytes.saturating_sub(kept.len());
                    if remaining > 0 {
                        let to_copy = n.min(remaining);
                        kept.extend_from_slice(&chunk[..to_copy]);
                        if n > to_copy {
                            truncated = true;
                        }
                    } else {
                        // Keep draining to EOF so the child never hits SIGPIPE / BrokenPipe
                        truncated = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send((kept, truncated));
    });
    rx
}

fn kill_process_group_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = child.id();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{}", pgid)])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn format_timeout_msg(timeout: std::time::Duration) -> String {
    if timeout.as_secs() >= 1 && timeout.subsec_millis() == 0 {
        format!("Command timed out after {}s", timeout.as_secs())
    } else {
        format!("Command timed out after {}ms", timeout.as_millis())
    }
}

/// Executes `cmd` safely with `Stdio::null()` stdin, process-group timeout termination,
/// and concurrent bounded stdout/stderr draining (no pipe-buffer deadlock, no SIGPIPE,
/// and bounded even if a backgrounded grandchild keeps stdout/stderr open).
pub fn run_command_bounded(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> std::io::Result<BoundedCommandOutput> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let start = std::time::Instant::now();
    let mut child = cmd.spawn()?;

    let stdout_rx = child
        .stdout
        .take()
        .map(|p| spawn_bounded_pipe_drainer(p, max_output_bytes));
    let stderr_rx = child
        .stderr
        .take()
        .map(|p| spawn_bounded_pipe_drainer(p, max_output_bytes));

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                kill_process_group_and_reap(&mut child);
                return Err(e);
            }
        }
        if start.elapsed() >= timeout {
            kill_process_group_and_reap(&mut child);
            return Ok(BoundedCommandOutput {
                exit_code: -1,
                success: false,
                timed_out: true,
                stdout: Vec::new(),
                stderr: format_timeout_msg(timeout).into_bytes(),
                stdout_truncated: false,
                stderr_truncated: false,
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };

    // Wait for pipe drainers within the remaining timeout budget so a backgrounded
    // grandchild holding stdout/stderr open cannot bypass `timeout`.
    let recv_within_budget =
        |rx_opt: Option<std::sync::mpsc::Receiver<(Vec<u8>, bool)>>| -> Option<(Vec<u8>, bool)> {
            let Some(rx) = rx_opt else {
                return Some((Vec::new(), false));
            };
            let rem = timeout.saturating_sub(start.elapsed());
            match rx.recv_timeout(rem) {
                Ok(v) => Some(v),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some((Vec::new(), false)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            }
        };

    let Some((stdout, stdout_truncated)) = recv_within_budget(stdout_rx) else {
        kill_process_group_and_reap(&mut child);
        return Ok(BoundedCommandOutput {
            exit_code: -1,
            success: false,
            timed_out: true,
            stdout: Vec::new(),
            stderr: format_timeout_msg(timeout).into_bytes(),
            stdout_truncated: false,
            stderr_truncated: false,
        });
    };

    let Some((stderr, stderr_truncated)) = recv_within_budget(stderr_rx) else {
        kill_process_group_and_reap(&mut child);
        return Ok(BoundedCommandOutput {
            exit_code: -1,
            success: false,
            timed_out: true,
            stdout: Vec::new(),
            stderr: format_timeout_msg(timeout).into_bytes(),
            stdout_truncated: false,
            stderr_truncated: false,
        });
    };

    Ok(BoundedCommandOutput {
        exit_code: status.code().unwrap_or(-1),
        success: status.success(),
        timed_out: false,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

pub struct SecretRedactor {
    patterns: Vec<Regex>,
}

impl Default for SecretRedactor {
    fn default() -> Self {
        let patterns = vec![
            Regex::new(r"(?i)(Bearer\s+)[a-zA-Z0-9_\-\./+=]{20,}").unwrap(),
            Regex::new(r"(^|[^a-zA-Z0-9])sk-or-v1-[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"(^|[^a-zA-Z0-9])sk-[a-zA-Z0-9_\-]{20,}").unwrap(),
            Regex::new(r"ghp_[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"gho_[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"github_pat_[a-zA-Z0-9_]{22,}").unwrap(),
            Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),
            Regex::new(r"AIza[0-9A-Za-z_\-]{35}").unwrap(),
            Regex::new(r#"(?i)(api[_-]?key\s*[:=]\s*['"]?)[a-zA-Z0-9_\-/+=]{20,}['"]?"#).unwrap(),
            Regex::new(
                r#"(?i)(secret(?:[_-]?access)?[_-]?key\s*[:=]\s*['"]?)[a-zA-Z0-9_\-/+=]{16,}['"]?"#,
            )
            .unwrap(),
            Regex::new(r#"(?i)(token\s*[:=]\s*['"]?)[a-zA-Z0-9_\-/+=]{20,}['"]?"#).unwrap(),
        ];
        Self { patterns }
    }
}

impl SecretRedactor {
    pub fn redact(&self, input: &str) -> String {
        // Fast-path heuristic: avoid regex evaluations if no token indicators exist
        let lower = input.to_ascii_lowercase();
        let might_contain_secret = lower.contains("bearer")
            || lower.contains("sk-")
            || lower.contains("ghp_")
            || lower.contains("gho_")
            || lower.contains("github_pat_")
            || input.contains("AKIA")
            || input.contains("AIza")
            || lower.contains("key")
            || lower.contains("secret")
            || lower.contains("token");

        if !might_contain_secret {
            return input.to_string();
        }

        let mut result = input.to_string();
        for pattern in &self.patterns {
            if pattern.is_match(&result) {
                result = pattern
                    .replace_all(&result, |caps: &regex::Captures| {
                        if let Some(prefix) = caps.get(1) {
                            format!("{}[REDACTED_SECRET]", prefix.as_str())
                        } else {
                            "[REDACTED_SECRET]".to_string()
                        }
                    })
                    .to_string();
            }
        }
        result
    }
}

/// Safely reads a bounded, secret-redacted regular file within the active workspace sandbox.
/// Returns `(canonical_path, redacted_body, was_truncated)`.
pub fn read_bounded_attached_file(
    path_str: &str,
    workspace: &Path,
    mode: SandboxMode,
    redactor: &SecretRedactor,
    max_bytes: usize,
) -> Result<(PathBuf, String, bool), String> {
    use std::io::Read;

    let safe_path =
        WorkspaceSandbox::sanitize_path_with_mode(Path::new(path_str), workspace, mode, false)?;
    // Pre-open check prevents blocking indefinitely on FIFOs/named pipes;
    // post-open fd metadata check prevents concurrent TOCTOU swap.
    let pre_meta = std::fs::metadata(&safe_path)
        .map_err(|e| format!("Failed to inspect '{}': {}", path_str, e))?;
    if !pre_meta.file_type().is_file() {
        return Err(format!("'{}' is not a regular file", path_str));
    }
    let file = std::fs::File::open(&safe_path)
        .map_err(|e| format!("Failed to open '{}': {}", path_str, e))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed to inspect '{}': {}", path_str, e))?;
    if !meta.file_type().is_file() {
        return Err(format!("'{}' is not a regular file", path_str));
    }

    let read_cap = (max_bytes as u64).saturating_add(256);
    let mut buf = Vec::new();
    file.take(read_cap)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read '{}': {}", path_str, e))?;

    let raw = String::from_utf8_lossy(&buf);
    let redacted = redactor.redact(&raw);
    let truncated = redacted.len() > max_bytes || (buf.len() as u64) >= read_cap;
    let body = if redacted.len() > max_bytes {
        truncate_utf8(&redacted, max_bytes).to_string()
    } else {
        redacted
    };
    Ok((safe_path, body, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_tool_permissions_default_and_custom() {
        let mut perms = ToolPermissions::default();
        assert_eq!(perms.check_permission("view_file"), ToolPolicy::Auto);
        assert_eq!(perms.check_permission("write_file"), ToolPolicy::Ask);
        assert_eq!(perms.check_permission("unknown_tool"), ToolPolicy::Ask);

        perms.set_policy("write_file", ToolPolicy::Auto);
        perms.set_policy("run_command", ToolPolicy::Deny);
        assert_eq!(perms.check_permission("write_file"), ToolPolicy::Auto);
        assert_eq!(perms.check_permission("run_command"), ToolPolicy::Deny);
    }

    #[test]
    fn test_workspace_sandbox_boundary() {
        let temp = tempdir().unwrap();
        let ws = temp.path();

        let allowed = ws.join("src/main.rs");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(&allowed, "fn main() {}").unwrap();

        let res = WorkspaceSandbox::sanitize_path(Path::new("src/main.rs"), ws);
        assert!(res.is_ok());

        let escaping = Path::new("../../etc/passwd");
        let err = WorkspaceSandbox::sanitize_path(escaping, ws);
        assert!(err.is_err());
        assert!(err.unwrap_err().contains("escapes workspace boundary"));

        // Non-existent path attempting escape via nested traverse
        let non_existent_escaping = Path::new("../../nonexistent_dir/nested/escape.txt");
        let err2 = WorkspaceSandbox::sanitize_path(non_existent_escaping, ws);
        assert!(err2.is_err());

        // Non-existent nested path inside workspace is permitted
        let valid_new_file = Path::new("sub/dir/new_module.rs");
        let ok_new = WorkspaceSandbox::sanitize_path(valid_new_file, ws);
        assert!(ok_new.is_ok());
    }

    #[test]
    fn test_secret_redactor() {
        let redactor = SecretRedactor::default();

        let text = "My key is sk-1234567890abcdef1234567890 and token: 'ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456'";
        let redacted = redactor.redact(text);
        assert!(!redacted.contains("sk-1234567890"));
        assert!(!redacted.contains("ghp_ABCDEF"));
        assert!(redacted.contains("[REDACTED_SECRET]"));

        let auth_header = "Authorization: Bearer secret_access_token_value_long_enough_12345";
        let redacted_auth = redactor.redact(auth_header);
        assert!(redacted_auth.contains("Bearer [REDACTED_SECRET]"));
    }

    #[test]
    fn test_sandbox_mode_parsing_and_descriptions() {
        assert_eq!(
            "strict".parse::<SandboxMode>().unwrap(),
            SandboxMode::Strict
        );
        assert_eq!(
            "workspace".parse::<SandboxMode>().unwrap(),
            SandboxMode::Workspace
        );
        assert_eq!(
            "repo".parse::<SandboxMode>().unwrap(),
            SandboxMode::Workspace
        );
        assert_eq!("user".parse::<SandboxMode>().unwrap(), SandboxMode::User);
        assert_eq!("home".parse::<SandboxMode>().unwrap(), SandboxMode::User);
        assert_eq!("off".parse::<SandboxMode>().unwrap(), SandboxMode::Off);
        assert_eq!("disabled".parse::<SandboxMode>().unwrap(), SandboxMode::Off);
        assert!("invalid".parse::<SandboxMode>().is_err());

        assert_eq!(SandboxMode::default(), SandboxMode::Workspace);
        assert_eq!(SandboxMode::Strict.as_str(), "strict");
        assert_eq!(SandboxMode::Workspace.as_str(), "workspace");
        assert_eq!(SandboxMode::User.as_str(), "user");
        assert_eq!(SandboxMode::Off.as_str(), "off");
    }

    #[test]
    fn test_sandbox_mode_modes_evaluation() {
        let temp = tempdir().unwrap();
        let ws = temp.path();

        let in_ws_file = ws.join("test.txt");
        std::fs::write(&in_ws_file, "inside").unwrap();

        // 1. Strict Mode
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("test.txt"),
            ws,
            SandboxMode::Strict,
            false
        )
        .is_ok());
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("test.txt"),
            ws,
            SandboxMode::Strict,
            true
        )
        .is_ok());
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("../../etc/passwd"),
            ws,
            SandboxMode::Strict,
            false
        )
        .is_err());
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("../../etc/passwd"),
            ws,
            SandboxMode::Strict,
            true
        )
        .is_err());

        // 2. Workspace Mode (Reads global, Writes locked)
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("test.txt"),
            ws,
            SandboxMode::Workspace,
            false
        )
        .is_ok());
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("test.txt"),
            ws,
            SandboxMode::Workspace,
            true
        )
        .is_ok());
        // Reading external file is allowed in Workspace mode
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("/etc/hosts"),
            ws,
            SandboxMode::Workspace,
            false
        )
        .is_ok());
        // Writing outside workspace is denied in Workspace mode
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("/etc/hosts"),
            ws,
            SandboxMode::Workspace,
            true
        )
        .is_err());

        // 3. User Mode (Inside HOME allowed, outside HOME denied)
        if let Some(home) = dirs::home_dir() {
            let user_file = home.join("some_user_test_path.txt");
            assert!(WorkspaceSandbox::sanitize_path_with_mode(
                &user_file,
                ws,
                SandboxMode::User,
                false
            )
            .is_ok());
            assert!(WorkspaceSandbox::sanitize_path_with_mode(
                Path::new("/etc/passwd"),
                ws,
                SandboxMode::User,
                true
            )
            .is_err());
        }

        // 4. Off Mode (Unrestricted)
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("/etc/hosts"),
            ws,
            SandboxMode::Off,
            false
        )
        .is_ok());
        assert!(WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("/etc/hosts"),
            ws,
            SandboxMode::Off,
            true
        )
        .is_ok());
    }

    #[test]
    fn test_secret_redactor_masks_openrouter_and_hyphenated_sk_keys() {
        let redactor = SecretRedactor::default();
        let input = "OPENROUTER_API_KEY=sk-or-v1-0123456789abcdef0123456789abcdef0123456789abcdef";
        let redacted = redactor.redact(input);
        assert!(
            !redacted.contains("0123456789abcdef"),
            "OpenRouter key leaked: {}",
            redacted
        );
        assert!(redacted.contains("[REDACTED_SECRET]"));

        let standalone = "Key is sk-or-v1-abcdef0123456789abcdef0123456789 done";
        let redacted_standalone = redactor.redact(standalone);
        assert!(!redacted_standalone.contains("abcdef0123456789"));
        assert!(redacted_standalone.contains("[REDACTED_SECRET]"));

        // Benign kebab-case identifiers containing "sk-" must NOT be redacted
        let benign = "See task-notification-manager and disk-cleanup-verification";
        assert_eq!(redactor.redact(benign), benign);
    }

    #[test]
    fn test_truncate_utf8_never_panics_on_multibyte_boundaries() {
        let s = format!("{}⚠️ error", "a".repeat(99));
        let t = truncate_utf8(&s, 100);
        assert_eq!(t, "a".repeat(99));
        assert!(t.len() <= 100);
    }

    #[cfg(unix)]
    #[test]
    fn test_dangling_symlink_write_escape_rejected() {
        let ws_dir = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();
        let outside_target = outside_dir.path().join("escaped.txt");
        let link_path = ws_dir.path().join("dangling_link");
        std::os::unix::fs::symlink(&outside_target, &link_path).unwrap();

        let res = WorkspaceSandbox::sanitize_path_with_mode(
            Path::new("dangling_link"),
            ws_dir.path(),
            SandboxMode::Strict,
            true,
        );
        assert!(res.is_err(), "Dangling symlink escape should be blocked");

        // Trailing slash and '/.' must also be blocked (POSIX lstat bypass prevention)
        assert!(
            WorkspaceSandbox::sanitize_path_with_mode(
                Path::new("dangling_link/"),
                ws_dir.path(),
                SandboxMode::Strict,
                true,
            )
            .is_err(),
            "Trailing-slash dangling symlink escape must be blocked"
        );
        assert!(
            WorkspaceSandbox::sanitize_path_with_mode(
                Path::new("dangling_link/."),
                ws_dir.path(),
                SandboxMode::Strict,
                true,
            )
            .is_err(),
            "Trailing '/.' dangling symlink escape must be blocked"
        );
    }

    #[test]
    fn test_validate_command_blocks_glued_separators_and_openrouter_config() {
        assert!(WorkspaceSandbox::validate_command(";cd /etc", SandboxMode::Strict).is_err());
        assert!(WorkspaceSandbox::validate_command(
            "cat \"$HOME\"/.ssh/id_rsa",
            SandboxMode::Strict
        )
        .is_err());
        assert!(WorkspaceSandbox::validate_command(
            "cat ~/.config/openrouter/config.json",
            SandboxMode::Strict
        )
        .is_err());
    }

    #[test]
    fn test_secret_redactor_covers_aws_secret_gemini_and_jwt() {
        let r = SecretRedactor::default();
        let aws = r.redact("AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        assert!(!aws.contains("wJalrXUtnFEMI"));
        let gemini = r.redact("key=AIzaSyA1234567890abcdefghijklmnopqrstuvw");
        assert!(!gemini.contains("AIzaSy"));
        let bearer = r.redact("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9+abc/def==");
        assert!(!bearer.contains("eyJhbGci"));
    }

    #[test]
    fn test_run_command_bounded_drains_large_output_without_sigpipe_and_enforces_timeout() {
        // Large output (> max_bytes=1024) must still exit 0 (no SIGPIPE false failure)
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "head -c 20000 /dev/zero | tr '\\0' 'a'"]);
        let out = run_command_bounded(cmd, std::time::Duration::from_secs(5), 1024).unwrap();
        assert!(out.success);
        assert!(!out.timed_out);
        assert_eq!(out.stdout.len(), 1024);
        assert!(out.stdout_truncated);

        // Timeout must terminate hanging command cleanly
        let mut hang = std::process::Command::new("sh");
        hang.args(["-c", "sleep 10"]);
        let timed = run_command_bounded(hang, std::time::Duration::from_millis(150), 1024).unwrap();
        assert!(timed.timed_out);
        assert!(!timed.success);
        assert!(String::from_utf8_lossy(&timed.stderr).contains("150ms"));

        // Backgrounded grandchild holding stdout open must still respect timeout
        let mut bg = std::process::Command::new("sh");
        bg.args(["-c", "sleep 10 &"]);
        let bg_out = run_command_bounded(bg, std::time::Duration::from_millis(200), 1024).unwrap();
        assert!(bg_out.timed_out);
        assert!(!bg_out.success);

        // max_output_bytes == 0 must drain cleanly without SIGPIPE or panic
        let mut zero_cap = std::process::Command::new("sh");
        zero_cap.args(["-c", "printf 'hello world'"]);
        let z_out = run_command_bounded(zero_cap, std::time::Duration::from_secs(5), 0).unwrap();
        assert!(z_out.success);
        assert!(z_out.stdout.is_empty());
        assert!(z_out.stdout_truncated);
    }

    #[test]
    fn test_atomic_write_bytes_creates_overwrites_and_cleans_tmp() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested").join("config.json");
        atomic_write_bytes(&target, b"{\"v\":1}", Some(0o600)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}");

        atomic_write_bytes(&target, b"{\"v\":2}", Some(0o600)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":2}");

        // No leftover .tmp files in parent directory
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        // Preserves existing executable (0o755) and private (0o600) permissions when unix_mode is None
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("run.sh");
            std::fs::write(&script, "#!/bin/sh\necho 1\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            atomic_write_bytes(&script, b"#!/bin/sh\necho 2\n", None).unwrap();
            let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);

            atomic_write_bytes(&target, b"{\"v\":3}", None).unwrap();
            let cfg_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(cfg_mode, 0o600);
        }
    }

    #[test]
    fn test_read_bounded_attached_file_sandbox_redaction_and_cap() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let redactor = SecretRedactor::default();

        // Rejects directory (non-regular file)
        let sub = ws.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(
            read_bounded_attached_file("subdir", ws, SandboxMode::Strict, &redactor, 1024).is_err()
        );

        // Rejects path traversal outside workspace
        assert!(read_bounded_attached_file(
            "../../etc/passwd",
            ws,
            SandboxMode::Strict,
            &redactor,
            1024
        )
        .is_err());

        // Redacts secrets and enforces byte cap
        let secret_file = ws.join("notes.txt");
        let payload = format!("token: sk-1234567890abcdef1234567890 {}", "a".repeat(200));
        std::fs::write(&secret_file, payload).unwrap();

        let (_, body, truncated) =
            read_bounded_attached_file("notes.txt", ws, SandboxMode::Strict, &redactor, 64)
                .unwrap();
        assert!(truncated);
        assert!(body.len() <= 64);
        assert!(!body.contains("sk-1234567890"));
        assert!(body.contains("[REDACTED_SECRET]"));
    }
}
