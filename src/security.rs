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
                let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/home"));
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

        let raw_tokens: Vec<&str> = lower.split_whitespace().collect();

        // 2. Guard against cd/pushd navigation outside workspace (skipping flags like -P, -L, --)
        for (i, raw_token) in raw_tokens.iter().enumerate() {
            let unquoted_token = raw_token.trim_matches(|c| c == '\'' || c == '"');
            if unquoted_token == "cd" || unquoted_token == "pushd" {
                for arg_token in raw_tokens.iter().skip(i + 1) {
                    let target = arg_token.trim_matches(|c| c == '\'' || c == '"');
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
                            unquoted_token, target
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
            "$home/.ssh".to_string(),
            "$home/.aws".to_string(),
            "$home/.gnupg".to_string(),
            "${home}/.ssh".to_string(),
            "${home}/.aws".to_string(),
            "${home}/.gnupg".to_string(),
        ];
        if let Some(home) = dirs::home_dir() {
            let home_lower = home.to_string_lossy().to_lowercase();
            sensitive.push(format!("{}/.ssh", home_lower));
            sensitive.push(format!("{}/.aws", home_lower));
            sensitive.push(format!("{}/.gnupg", home_lower));
        }

        for raw_token in &raw_tokens {
            let token = raw_token.trim_matches(|c| c == '\'' || c == '"');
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

pub struct SecretRedactor {
    patterns: Vec<Regex>,
}

impl Default for SecretRedactor {
    fn default() -> Self {
        let patterns = vec![
            Regex::new(r"(?i)(Bearer\s+)[a-zA-Z0-9_\-\.]{20,}").unwrap(),
            Regex::new(r"(^|[^a-zA-Z0-9])sk-or-v1-[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"(^|[^a-zA-Z0-9])sk-[a-zA-Z0-9_\-]{20,}").unwrap(),
            Regex::new(r"ghp_[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"gho_[a-zA-Z0-9]{20,}").unwrap(),
            Regex::new(r"github_pat_[a-zA-Z0-9_]{22,}").unwrap(),
            Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),
            Regex::new(r#"(?i)(api[_-]?key\s*[:=]\s*['"]?)[a-zA-Z0-9_-]{20,}['"]?"#).unwrap(),
            Regex::new(r#"(?i)(token\s*[:=]\s*['"]?)[a-zA-Z0-9_-]{20,}['"]?"#).unwrap(),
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
            || lower.contains("key")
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
}
