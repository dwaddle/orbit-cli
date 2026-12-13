use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Candidate filenames for project rules, in order of priority.
const RULE_CANDIDATES: &[&str] = &[
    ".orbitrules",
    "AGENTS.md",
    ".agents/AGENTS.md",
    ".orbit/rules.md",
];

/// Maximum size of a project rules file loaded into the system prompt (32 KiB).
const MAX_RULE_FILE_BYTES: u64 = 32 * 1024;

/// Returns true only if `candidate_path` (and any relative subdirectory component under `base_dir`)
/// is a regular non-symlink file within `base_dir`.
fn is_safe_regular_rule_file(base_dir: &Path, rel_candidate: &str) -> Option<PathBuf> {
    let mut cur = base_dir.to_path_buf();
    let parts: Vec<&str> = rel_candidate.split('/').collect();
    for (idx, part) in parts.iter().enumerate() {
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let is_last = idx + 1 == parts.len();
        if is_last {
            if !meta.file_type().is_file() {
                return None;
            }
        } else if !meta.file_type().is_dir() {
            return None;
        }
    }
    Some(cur)
}

fn read_bounded_rule_file(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    // Read up to MAX_RULE_FILE_BYTES + 4 bytes so we can detect truncation and avoid
    // slicing mid-UTF-8 codepoint via `truncate_utf8`.
    file.take(MAX_RULE_FILE_BYTES + 4)
        .read_to_end(&mut buf)
        .ok()?;
    let truncated = buf.len() as u64 > MAX_RULE_FILE_BYTES;
    let raw = String::from_utf8_lossy(&buf);
    let safe_slice = if truncated {
        crate::security::truncate_utf8(&raw, MAX_RULE_FILE_BYTES as usize)
    } else {
        raw.as_ref()
    };
    let trimmed = safe_slice.trim();
    if trimmed.is_empty() {
        None
    } else if truncated {
        Some(format!(
            "{}\n... (truncated at {} bytes)",
            trimmed, MAX_RULE_FILE_BYTES
        ))
    } else {
        Some(trimmed.to_string())
    }
}

/// Returns true only if `dir/.git` is a non-symlink directory or a valid gitdir pointer file.
fn is_valid_git_marker(dir: &Path) -> bool {
    let git_path = dir.join(".git");
    let Ok(meta) = fs::symlink_metadata(&git_path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    if meta.file_type().is_dir() {
        return true;
    }
    if meta.file_type().is_file() {
        if let Ok(file) = File::open(&git_path) {
            let mut buf = Vec::new();
            if file.take(64).read_to_end(&mut buf).is_ok() {
                return String::from_utf8_lossy(&buf)
                    .trim_start()
                    .starts_with("gitdir:");
            }
        }
    }
    false
}

/// Result of searching for project-level rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRules {
    pub path: PathBuf,
    pub content: String,
}

/// Normalizes a path lexically (resolving relative paths against CWD and stripping trailing
/// slashes / `.` components) WITHOUT following symlinks so POSIX `lstat` cannot dereference
/// a trailing `/` on a directory symlink.
fn normalize_path_no_follow(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

impl ProjectRules {
    /// Search for project rules starting from `start_dir`.
    ///
    /// To prevent upward traversal into untrusted shared directories (e.g. `/tmp`),
    /// upward traversal only continues if `start_dir` is inside a real git repository and
    /// stops strictly at that repository's root (`.git`). For non-git directories,
    /// only `start_dir` itself is inspected. Symlinks (on rule files, `.git` markers, or
    /// directories escaping the repo root) are never followed, and files are bounded to
    /// `MAX_RULE_FILE_BYTES`.
    pub fn discover(start_dir: &Path) -> Option<Self> {
        let mut current = normalize_path_no_follow(start_dir);
        let Ok(start_meta) = fs::symlink_metadata(&current) else {
            return None;
        };
        if start_meta.file_type().is_symlink() {
            return None;
        }
        if start_meta.file_type().is_file() {
            if let Some(parent) = current.parent() {
                current = parent.to_path_buf();
            }
        } else if !start_meta.file_type().is_dir() {
            return None;
        }

        // Determine if we are inside a real git repo; if so, bound upward search to that git root.
        let git_root = Self::find_git_root(&current);
        let canonical_git_root = git_root.as_deref().and_then(|r| fs::canonicalize(r).ok());
        let stop_dir = git_root.as_deref().unwrap_or(&current).to_path_buf();

        loop {
            let dir_is_symlink = fs::symlink_metadata(&current)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true);
            let within_repo = match (&canonical_git_root, fs::canonicalize(&current).ok()) {
                (Some(root_c), Some(cur_c)) => cur_c.starts_with(root_c),
                (None, Some(_)) => true,
                _ => false,
            };

            if !dir_is_symlink && within_repo {
                for candidate in RULE_CANDIDATES {
                    if let Some(candidate_path) = is_safe_regular_rule_file(&current, candidate) {
                        if let Some(content) = read_bounded_rule_file(&candidate_path) {
                            return Some(Self {
                                path: candidate_path,
                                content,
                            });
                        }
                    }
                }
            }

            if current == stop_dir {
                break;
            }

            match current.parent() {
                Some(parent) if parent != current => {
                    current = parent.to_path_buf();
                }
                _ => break,
            }
        }

        None
    }

    fn find_git_root(start_dir: &Path) -> Option<PathBuf> {
        let mut cur = start_dir.to_path_buf();
        loop {
            if is_valid_git_marker(&cur) {
                return Some(cur);
            }
            match cur.parent() {
                Some(parent) if parent != cur => cur = parent.to_path_buf(),
                _ => return None,
            }
        }
    }

    /// Formats the loaded rules into a prompt section for system prompt injection.
    pub fn format_for_prompt(&self) -> String {
        format!(
            "\n## PROJECT-SPECIFIC RULES & CONSTRAINTS (Loaded from `{}`):\n{}\n",
            self.path.display(),
            self.content
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn test_discover_orbitrules_in_current_dir() {
        let temp_dir = std::env::temp_dir().join("orbit_test_rules_1");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let rules_file = temp_dir.join(".orbitrules");
        let mut f = File::create(&rules_file).unwrap();
        writeln!(f, "# Test Project Rules\n- Enforce strict typing.").unwrap();

        let discovered = ProjectRules::discover(&temp_dir);
        assert!(discovered.is_some());
        let rules = discovered.unwrap();
        assert_eq!(rules.path, rules_file);
        assert!(rules.content.contains("Enforce strict typing"));
        assert!(rules.format_for_prompt().contains("PROJECT-SPECIFIC RULES"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_discover_agents_md_fallback() {
        let temp_dir = std::env::temp_dir().join("orbit_test_rules_2");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let agents_file = temp_dir.join("AGENTS.md");
        let mut f = File::create(&agents_file).unwrap();
        writeln!(f, "# Agent instructions for repo").unwrap();

        let discovered = ProjectRules::discover(&temp_dir);
        assert!(discovered.is_some());
        assert_eq!(discovered.unwrap().path, agents_file);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_discover_parent_dir_lookup_within_git_repo() {
        let parent = std::env::temp_dir().join("orbit_test_parent_rules");
        let child = parent.join("sub_dir").join("deep");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&child).unwrap();
        // Mark parent as git root so upward lookup is bounded to the repo
        fs::create_dir_all(parent.join(".git")).unwrap();

        let rules_file = parent.join(".orbitrules");
        fs::write(&rules_file, "Root rules").unwrap();

        let discovered = ProjectRules::discover(&child);
        assert!(discovered.is_some());
        assert_eq!(discovered.unwrap().path, rules_file);

        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn test_discover_does_not_traverse_upward_without_git() {
        let parent = std::env::temp_dir().join("orbit_test_no_git_parent");
        let child = parent.join("untrusted_sub");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join("AGENTS.md"), "Injected parent rule").unwrap();

        assert!(ProjectRules::discover(&child).is_none());

        let _ = fs::remove_dir_all(&parent);
    }

    #[cfg(unix)]
    #[test]
    fn test_discover_rejects_symlink_rules_file() {
        use std::os::unix::fs::symlink;
        let temp_dir = std::env::temp_dir().join("orbit_test_rules_symlink");
        let secret_file = std::env::temp_dir().join("orbit_test_secret_target.txt");
        let _ = fs::remove_dir_all(&temp_dir);
        let _ = fs::remove_file(&secret_file);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(&secret_file, "sk-or-v1-supersecret").unwrap();
        symlink(&secret_file, temp_dir.join(".orbitrules")).unwrap();

        assert!(ProjectRules::discover(&temp_dir).is_none());

        let _ = fs::remove_dir_all(&temp_dir);
        let _ = fs::remove_file(&secret_file);
    }

    #[test]
    fn test_discover_rejects_spoofed_dot_git_file_and_truncates_utf8_cleanly() {
        // Spoofed empty `.git` file in parent must NOT enable upward traversal
        let parent = std::env::temp_dir().join("orbit_test_spoofed_git");
        let child = parent.join("sub");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join(".git"), "").unwrap();
        fs::write(parent.join("AGENTS.md"), "Injected").unwrap();
        assert!(ProjectRules::discover(&child).is_none());

        // > 32 KiB file with multi-byte UTF-8 straddling boundary must not emit U+FFFD
        let payload = format!("{}{}", "a".repeat(32 * 1024 - 1), "🦀🦀🦀");
        fs::write(child.join(".orbitrules"), payload).unwrap();
        let rules = ProjectRules::discover(&child).unwrap();
        assert!(!rules.content.contains('\u{FFFD}'));
        assert!(rules.content.contains("truncated at 32768 bytes"));

        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn test_discover_none_when_empty() {
        let temp_dir = std::env::temp_dir().join("orbit_test_rules_empty");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let discovered = ProjectRules::discover(&temp_dir);
        assert!(discovered.is_none());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_discover_rejects_trailing_slash_dir_symlink() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join("orbit_test_trailing_slash_symlink");
        let target = base.join("real_evil");
        let link = base.join("evil_link");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("AGENTS.md"), "Injected via dir symlink").unwrap();
        symlink(&target, &link).unwrap();

        let with_slash = PathBuf::from(format!("{}/", link.display()));
        let with_dot = PathBuf::from(format!("{}/.", link.display()));
        assert!(ProjectRules::discover(&link).is_none());
        assert!(ProjectRules::discover(&with_slash).is_none());
        assert!(ProjectRules::discover(&with_dot).is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_discover_nonexistent_start_dir_does_not_climb_to_parent() {
        let parent = std::env::temp_dir().join("orbit_test_nonexistent_start");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("AGENTS.md"), "Parent rule").unwrap();

        assert!(ProjectRules::discover(&parent.join("does_not_exist")).is_none());

        let _ = fs::remove_dir_all(&parent);
    }
}
