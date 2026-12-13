use anyhow::Result;
use std::fs;
use std::path::{Path, PathBuf};

pub struct PlanGenerator;

impl PlanGenerator {
    pub fn plan_dir(workspace: &Path) -> PathBuf {
        workspace.join(".orbit").join("plans")
    }

    pub fn generate_plan(workspace: &Path, goal: &str) -> Result<(PathBuf, String)> {
        let dir = Self::plan_dir(workspace);
        fs::create_dir_all(&dir)?;

        let timestamp = chrono_timestamp_slug();
        let slug: String = goal
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|s| !s.is_empty())
            .take(6)
            .collect::<Vec<&str>>()
            .join("-");

        let file_name = format!(
            "{}-{}.md",
            timestamp,
            if slug.is_empty() { "task-plan" } else { &slug }
        );
        let path = dir.join(&file_name);

        let content = format!(
            r#"# Execution Plan: {}

- **Generated**: {}
- **Status**: Ready for Review

## 1. Goal & Requirements Spec
- **Target Objective**: {}
- **Success Criteria**: 100% test pass, zero regressions, clean diff

## 2. Architecture & Affected Modules
- Inspect touched files and dependency boundaries
- Verify interface and type compatibility

## 3. Incremental Implementation Phases
### Phase 1: Core Types & Contracts
- Define new structs, errors, and trait implementations

### Phase 2: Logic & Dispatch Integration
- Wire logic into CLI REPL and tool dispatcher
- Apply workspace sandboxing and credential redaction

### Phase 3: Comprehensive Verification
- Execute isolated unit tests with zero-flake verification
- Run formatting and AST pattern audits

## 4. Rollback & Contingency Plan
- Instant checkpoint restore via `/undo` or `git checkout`
"#,
            goal,
            chrono_human_date(),
            goal
        );

        crate::security::atomic_write_bytes(&path, content.as_bytes(), None)?;
        Ok((path, content))
    }
}

fn chrono_timestamp_slug() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let iso = crate::memory::format_utc_from_epoch(secs, true); // YYYY-MM-DDTHH:MM:SSZ
    format!(
        "{}{}{}-{}{}{}",
        &iso[0..4],
        &iso[5..7],
        &iso[8..10],
        &iso[11..13],
        &iso[14..16],
        &iso[17..19]
    )
}

fn chrono_human_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{} UTC", crate::memory::format_utc_from_epoch(secs, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_generate_plan_file() {
        let temp = tempdir().unwrap();
        let ws = temp.path();

        let (path, content) =
            PlanGenerator::generate_plan(ws, "Implement ONNX Vector Search").unwrap();
        assert!(path.exists());
        assert!(content.contains("Execution Plan: Implement ONNX Vector Search"));
        assert!(content.contains("Phase 1: Core Types & Contracts"));
    }
}
