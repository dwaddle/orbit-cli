use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct PatchBlock {
    pub search: String,
    pub replace: String,
}

#[derive(Debug, Clone)]
pub struct PatchResult {
    pub path: String,
    pub blocks_applied: usize,
    pub original_len: usize,
    pub new_len: usize,
}

/// Parses Aider-style `<<<<<<< SEARCH ... ======= ... >>>>>>> REPLACE` blocks.
pub fn parse_patch_blocks(raw: &str) -> Result<(Option<String>, Vec<PatchBlock>)> {
    let mut target_path = None;
    let mut blocks = Vec::new();

    let mut current_search = String::new();
    let mut current_replace = String::new();
    let mut in_search = false;
    let mut in_replace = false;

    for line in raw.lines() {
        let trimmed = line.trim();

        if !in_search && !in_replace {
            if let Some(p) = trimmed.strip_prefix("path:") {
                target_path = Some(p.trim().to_string());
                continue;
            } else if let Some(p) = trimmed.strip_prefix("file:") {
                target_path = Some(p.trim().to_string());
                continue;
            } else if trimmed.starts_with("--- ") && !trimmed.starts_with("--- SEARCH") {
                target_path = Some(trimmed.trim_start_matches("--- ").trim().to_string());
                continue;
            }
        }

        if trimmed == "<<<<<<< SEARCH" || trimmed == "<<<<<<<" {
            in_search = true;
            in_replace = false;
            current_search.clear();
            current_replace.clear();
            continue;
        }

        if trimmed == "=======" && in_search {
            in_search = false;
            in_replace = true;
            continue;
        }

        if (trimmed == ">>>>>>> REPLACE" || trimmed == ">>>>>>>") && in_replace {
            in_replace = false;
            // Trim trailing newline added during accumulation if any
            let s = current_search
                .strip_suffix('\n')
                .unwrap_or(&current_search)
                .to_string();
            let r = current_replace
                .strip_suffix('\n')
                .unwrap_or(&current_replace)
                .to_string();
            blocks.push(PatchBlock {
                search: s,
                replace: r,
            });
            current_search.clear();
            current_replace.clear();
            continue;
        }

        if in_search {
            current_search.push_str(line);
            current_search.push('\n');
        } else if in_replace {
            current_replace.push_str(line);
            current_replace.push('\n');
        }
    }

    if in_search || in_replace {
        return Err(anyhow!("Unclosed SEARCH/REPLACE block in patch payload"));
    }

    Ok((target_path, blocks))
}

/// Applies a list of `PatchBlock`s to the given file content.
pub fn apply_patch_blocks_to_content(original: &str, blocks: &[PatchBlock]) -> Result<String> {
    if blocks.is_empty() {
        return Err(anyhow!("No valid SEARCH/REPLACE blocks found in patch"));
    }

    let mut content = original.to_string();

    for (idx, block) in blocks.iter().enumerate() {
        if block.search.is_empty() {
            return Err(anyhow!(
                "Patch block #{} has an empty SEARCH block. Refusing to apply.",
                idx + 1
            ));
        }

        // 1. Direct exact match
        if let Some(pos) = content.find(&block.search) {
            // Check for uniqueness
            let next_pos = content[pos + block.search.len()..].find(&block.search);
            if next_pos.is_some() {
                return Err(anyhow!(
                    "SEARCH block #{} matches multiple locations in the file. Please provide more surrounding context lines to disambiguate:\n```\n{}\n```",
                    idx + 1,
                    block.search
                ));
            }

            content = format!(
                "{}{}{}",
                &content[..pos],
                block.replace,
                &content[pos + block.search.len()..]
            );
            continue;
        }

        // 2. Trailing whitespace normalized match strictly at line boundaries
        let line_ending = if content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let had_trailing_newline = content.ends_with('\n');
        let content_body = content
            .strip_suffix("\r\n")
            .or_else(|| content.strip_suffix('\n'))
            .unwrap_or(&content);
        let orig_lines: Vec<&str> = content_body
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let search_lines: Vec<&str> = block
            .search
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).trim_end())
            .collect();
        let norm_orig_lines: Vec<&str> = orig_lines.iter().map(|l| l.trim_end()).collect();

        if !search_lines.is_empty() && search_lines.len() <= norm_orig_lines.len() {
            let matches: Vec<usize> = norm_orig_lines
                .windows(search_lines.len())
                .enumerate()
                .filter_map(|(i, win)| {
                    if win == search_lines.as_slice() {
                        Some(i)
                    } else {
                        None
                    }
                })
                .collect();

            if matches.len() > 1 {
                return Err(anyhow!(
                    "SEARCH block #{} matches multiple locations in the file (fuzzy match). Provide more surrounding context lines to disambiguate.",
                    idx + 1
                ));
            }

            if let Some(&start_line) = matches.first() {
                let end_line = start_line + search_lines.len();
                let mut rebuilt = Vec::with_capacity(orig_lines.len());
                for l in &orig_lines[..start_line] {
                    rebuilt.push((*l).to_string());
                }
                if !block.replace.is_empty() {
                    for l in block.replace.split('\n') {
                        rebuilt.push(l.strip_suffix('\r').unwrap_or(l).to_string());
                    }
                }
                for l in &orig_lines[end_line..] {
                    rebuilt.push((*l).to_string());
                }
                content = rebuilt.join(line_ending);
                if had_trailing_newline && !rebuilt.is_empty() {
                    content.push_str(line_ending);
                }
                continue;
            }
        }

        return Err(anyhow!(
            "SEARCH block #{} could not be found in target file. Exact text searched:\n```\n{}\n```\nPlease verify line numbers and surrounding code.",
            idx + 1,
            block.search
        ));
    }

    Ok(content)
}

/// Applies a surgical patch to a file on disk.
pub fn apply_patch_to_file(path_str: &str, raw_patch: &str) -> Result<PatchResult> {
    apply_patch_to_file_in_workspace(path_str, raw_patch, None)
}

/// Applies a surgical patch to a file on disk, enforcing sandbox boundaries if workspace is specified.
pub fn apply_patch_to_file_in_workspace(
    path_str: &str,
    raw_patch: &str,
    workspace: Option<&Path>,
) -> Result<PatchResult> {
    apply_patch_to_file_with_mode(path_str, raw_patch, workspace, None)
}

/// Applies a surgical patch to a file on disk with a specific SandboxMode.
pub fn apply_patch_to_file_with_mode(
    path_str: &str,
    raw_patch: &str,
    workspace: Option<&Path>,
    mode: Option<crate::security::SandboxMode>,
) -> Result<PatchResult> {
    let (embedded_path, blocks) = parse_patch_blocks(raw_patch)?;
    let raw_target = if !path_str.trim().is_empty() {
        path_str.trim()
    } else if let Some(ref ep) = embedded_path {
        ep.as_str()
    } else {
        return Err(anyhow!("No target file path specified for apply_patch"));
    };

    let p = if let Some(ws) = workspace {
        let sandbox_mode = mode.unwrap_or(crate::security::SandboxMode::Workspace);
        crate::security::WorkspaceSandbox::sanitize_path_with_mode(
            Path::new(raw_target),
            ws,
            sandbox_mode,
            true,
        )
        .map_err(|e| anyhow!("{}", e))?
    } else {
        PathBuf::from(raw_target)
    };

    if !p.exists() {
        return Err(anyhow!("File does not exist: {}", p.display()));
    }

    let original = fs::read_to_string(&p)?;
    let updated = apply_patch_blocks_to_content(&original, &blocks)?;

    crate::security::atomic_write_bytes(&p, updated.as_bytes(), None)?;

    Ok(PatchResult {
        path: p.display().to_string(),
        blocks_applied: blocks.len(),
        original_len: original.len(),
        new_len: updated.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_single_patch_block() {
        let raw = r#"path: src/main.rs
<<<<<<< SEARCH
let x = 1;
=======
let x = 42;
>>>>>>> REPLACE"#;

        let (path, blocks) = parse_patch_blocks(raw).unwrap();
        assert_eq!(path.as_deref(), Some("src/main.rs"));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].search, "let x = 1;");
        assert_eq!(blocks[0].replace, "let x = 42;");
    }

    #[test]
    fn test_apply_single_patch_block() {
        let original = "fn test() {\n    let x = 1;\n    println!(\"{}\", x);\n}";
        let blocks = vec![PatchBlock {
            search: "let x = 1;".to_string(),
            replace: "let x = 999;".to_string(),
        }];

        let patched = apply_patch_blocks_to_content(original, &blocks).unwrap();
        assert_eq!(
            patched,
            "fn test() {\n    let x = 999;\n    println!(\"{}\", x);\n}"
        );
    }

    #[test]
    fn test_apply_multiple_patch_blocks() {
        let original = "line 1\nline 2\nline 3\nline 4";
        let blocks = vec![
            PatchBlock {
                search: "line 1".to_string(),
                replace: "LINE ONE".to_string(),
            },
            PatchBlock {
                search: "line 3".to_string(),
                replace: "LINE THREE".to_string(),
            },
        ];

        let patched = apply_patch_blocks_to_content(original, &blocks).unwrap();
        assert_eq!(patched, "LINE ONE\nline 2\nLINE THREE\nline 4");
    }

    #[test]
    fn test_ambiguous_search_block_rejected() {
        let original = "foo bar\nother\nfoo bar\n";
        let blocks = vec![PatchBlock {
            search: "foo bar".to_string(),
            replace: "replaced".to_string(),
        }];

        let res = apply_patch_blocks_to_content(original, &blocks);
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("matches multiple locations"));
    }

    #[test]
    fn test_missing_search_block_error() {
        let original = "alpha beta gamma";
        let blocks = vec![PatchBlock {
            search: "delta".to_string(),
            replace: "omega".to_string(),
        }];

        let res = apply_patch_blocks_to_content(original, &blocks);
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("could not be found"));
    }

    #[test]
    fn test_fuzzy_match_rejects_midline_corruption() {
        let original = "let a = 1;  \nlet b = 2;\nlet c = 3;\n";
        let blocks = vec![PatchBlock {
            search: "a = 1;\nlet b = 2;".to_string(),
            replace: "REPLACED".to_string(),
        }];

        let res = apply_patch_blocks_to_content(original, &blocks);
        assert!(
            res.is_err(),
            "Mid-line fuzzy match must be rejected instead of corrupting adjacent lines"
        );
    }

    #[test]
    fn test_fuzzy_match_preserves_crlf_line_endings() {
        let original = "let a = 1;  \r\nlet b = 2;\r\nlet c = 3;\r\n";
        let blocks = vec![PatchBlock {
            search: "let a = 1;\nlet b = 2;".to_string(),
            replace: "let a = 10;\nlet b = 20;".to_string(),
        }];

        let patched = apply_patch_blocks_to_content(original, &blocks).unwrap();
        assert_eq!(patched, "let a = 10;\r\nlet b = 20;\r\nlet c = 3;\r\n");
    }

    #[test]
    fn test_six_equals_inside_search_block_is_not_treated_as_divider() {
        let payload = "<<<<<<< SEARCH\nTitle\n======\nOld body\n=======\nTitle\n======\nNew body\n>>>>>>> REPLACE\n";
        let (_, blocks) = parse_patch_blocks(payload).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].search, "Title\n======\nOld body");
        assert_eq!(blocks[0].replace, "Title\n======\nNew body");
    }
}
