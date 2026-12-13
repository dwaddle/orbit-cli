use anyhow::Result;
use colored::*;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

pub fn format_colored_diff(diff: &str) -> String {
    let mut out = String::new();
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            out.push_str(&format!("{}\n", line.bold().white()));
        } else if line.starts_with('+') {
            out.push_str(&format!("{}\n", line.green()));
        } else if line.starts_with('-') {
            out.push_str(&format!("{}\n", line.red()));
        } else if line.starts_with("@@") {
            out.push_str(&format!("{}\n", line.cyan()));
        } else if line.starts_with("diff --git") || line.starts_with("index ") {
            out.push_str(&format!("{}\n", line.dimmed()));
        } else {
            out.push_str(&format!("{}\n", line));
        }
    }
    out
}

pub fn get_git_diff(repo_root: &Path, file_path: Option<&str>) -> Result<String> {
    let diff = crate::git_context::get_git_diff(repo_root, file_path, false)?;
    if diff == "No differences detected." {
        Ok(String::new())
    } else {
        Ok(diff)
    }
}

pub fn generate_unified_diff(original: &str, modified: &str, file_name: &str) -> String {
    let orig_lines: Vec<&str> = original.lines().collect();
    let mod_lines: Vec<&str> = modified.lines().collect();

    let mut diff = String::new();
    diff.push_str(&format!("--- a/{}\n", file_name));
    diff.push_str(&format!("+++ b/{}\n", file_name));

    // Simple line diff for preview
    let mut i = 0;
    let mut j = 0;

    let mut hunk_header_emitted = false;

    while i < orig_lines.len() || j < mod_lines.len() {
        if i < orig_lines.len() && j < mod_lines.len() && orig_lines[i] == mod_lines[j] {
            // unchanged
            i += 1;
            j += 1;
        } else {
            if !hunk_header_emitted {
                diff.push_str("@@ -1 +1 @@\n");
                hunk_header_emitted = true;
            }
            if i < orig_lines.len() && (j >= mod_lines.len() || orig_lines[i] != mod_lines[j]) {
                diff.push_str(&format!("-{}\n", orig_lines[i]));
                i += 1;
            }
            if j < mod_lines.len()
                && (i > orig_lines.len()
                    || orig_lines.get(i.saturating_sub(1)) != Some(&mod_lines[j]))
            {
                diff.push_str(&format!("+{}\n", mod_lines[j]));
                j += 1;
            }
        }
    }

    if !hunk_header_emitted && original != modified {
        diff.push_str("@@ -1 +1 @@\n");
        for line in mod_lines {
            diff.push_str(&format!("+{}\n", line));
        }
    }

    diff
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffApproval {
    Approved,
    Rejected,
    Edited(String),
}

fn run_editor_on_proposed_content(
    editor_str: &str,
    file_name: &str,
    proposed_content: &str,
) -> Result<DiffApproval> {
    let parts: Vec<&str> = editor_str.split_whitespace().collect();
    let (bin, args) = parts
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("Empty editor command"))?;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!(
        "orbit_diff_edit_{}_{}.tmp",
        std::process::id(),
        nanos
    ));
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    crate::security::atomic_write_bytes(&tmp_path, proposed_content.as_bytes(), Some(0o600))?;
    let _tmp_guard = TempFileGuard(tmp_path.clone());

    println!(
        "Opening proposed content for {} with {}...",
        file_name, editor_str
    );
    let status = Command::new(bin)
        .args(args)
        .arg("--")
        .arg(&tmp_path)
        .status();
    match status {
        Ok(st) if st.success() => std::fs::read_to_string(&tmp_path)
            .map(DiffApproval::Edited)
            .map_err(anyhow::Error::from),
        Ok(_) => {
            println!(
                "{}",
                "❌ Editor exited with error; modification rejected.".yellow()
            );
            Ok(DiffApproval::Rejected)
        }
        Err(e) => Err(anyhow::anyhow!(
            "Failed to spawn editor '{}': {}",
            editor_str,
            e
        )),
    }
}

/// Interactive diff approval prompt that preserves user `$EDITOR` modifications
/// by editing `proposed_content` in a temporary buffer instead of overwriting them.
pub fn prompt_diff_approval_with_content(
    diff: &str,
    file_name: &str,
    proposed_content: &str,
) -> Result<DiffApproval> {
    if diff.trim().is_empty() {
        return Ok(DiffApproval::Approved);
    }

    println!(
        "{}",
        "\n🔍 === ORBIT INTERACTIVE DIFF REVIEW ===".bold().cyan()
    );
    print!("{}", format_colored_diff(diff));
    println!("{}", "=========================================".cyan());
    print!(
        "Apply this change to {}? [y/N/e (edit in $EDITOR)]: ",
        file_name.bold().yellow()
    );
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    let ans = response.trim().to_lowercase();

    if ans == "y" || ans == "yes" {
        Ok(DiffApproval::Approved)
    } else if ans == "e" || ans == "edit" {
        let editor_str = crate::editor::ExternalEditor::get_editor_command();
        run_editor_on_proposed_content(&editor_str, file_name, proposed_content)
    } else {
        println!("{}", "❌ Modification rejected by user.".yellow());
        Ok(DiffApproval::Rejected)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn test_format_colored_diff() {
        let raw = "--- a/test.rs\n+++ b/test.rs\n@@ -1,3 +1,3 @@\n-old line\n+new line\n unchanged";
        let colored = format_colored_diff(raw);
        assert!(colored.contains("old line"));
        assert!(colored.contains("new line"));
    }

    #[test]
    fn test_generate_unified_diff() {
        let orig = "fn main() {\n    println!(\"hello\");\n}\n";
        let modified = "fn main() {\n    println!(\"world\");\n}\n";
        let diff = generate_unified_diff(orig, modified, "src/main.rs");
        assert!(diff.contains("--- a/src/main.rs"));
        assert!(diff.contains("+++ b/src/main.rs"));
        assert!(diff.contains("-    println!(\"hello\");"));
        assert!(diff.contains("+    println!(\"world\");"));
    }

    #[cfg(unix)]
    #[test]
    fn test_diff_approval_editor_preserves_edited_content() {
        let dir = tempfile::tempdir().unwrap();
        let fake_editor = dir.path().join("fake_editor.sh");
        // Ignore `--` and append a user edit to the temp file argument
        std::fs::write(
            &fake_editor,
            "#!/bin/sh\nshift\nprintf 'edited_by_user\\n' > \"$1\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_editor, std::fs::Permissions::from_mode(0o755)).unwrap();

        let res = run_editor_on_proposed_content(
            fake_editor.to_str().unwrap(),
            "demo.rs",
            "proposed_by_llm\n",
        )
        .unwrap();
        assert_eq!(res, DiffApproval::Edited("edited_by_user\n".to_string()));

        // Non-zero editor exit must reject cleanly
        let failing_editor = dir.path().join("fail_editor.sh");
        std::fs::write(&failing_editor, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&failing_editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rejected = run_editor_on_proposed_content(
            failing_editor.to_str().unwrap(),
            "demo.rs",
            "proposed_by_llm\n",
        )
        .unwrap();
        assert_eq!(rejected, DiffApproval::Rejected);
    }
}
