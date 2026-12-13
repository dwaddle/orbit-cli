use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct CompileResult {
    pub success: bool,
    pub command: String,
    pub scope_key: String,
    pub duration_ms: u128,
    pub output: String,
    pub error_lines: Vec<String>,
}

/// Computes a scoped key for batch verification tracking so workspace-wide passes (`cargo`, `go`,
/// `bun`, `npx tsc`) clear only failures from the exact same project root and runner, while
/// per-file checks (`py_compile`, `bash -n`) are scoped to their individual file path.
pub fn build_verify_scope_key(
    root_dir: &Path,
    program: &str,
    args: &[String],
    file_path: Option<&Path>,
) -> String {
    let prog_name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let is_workspace_wide = matches!(prog_name, "cargo" | "go" | "bun")
        || (prog_name == "npx" && args.iter().any(|a| a == "tsc"));
    if is_workspace_wide {
        format!("workspace:{}:{}", root_dir.display(), program)
    } else {
        let target = file_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| root_dir.display().to_string());
        format!("file:{}", target)
    }
}

/// Finds the project root directory starting from `start_dir` and walking upward,
/// bounded so it never escapes `boundary_dir` (if provided).
pub fn find_project_root_within(
    start_dir: &Path,
    boundary_dir: Option<&Path>,
) -> Option<(PathBuf, String, Vec<String>)> {
    let mut current = if start_dir.is_file() {
        let p = start_dir.parent()?;
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    } else if start_dir.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        start_dir.to_path_buf()
    };
    // Walk up to the deepest existing ancestor so canonicalization works on not-yet-created paths
    while !current.exists() {
        if !current.pop() {
            return None;
        }
    }
    let stop_at = boundary_dir.map(|b| b.canonicalize().unwrap_or_else(|_| b.to_path_buf()));

    loop {
        if current.join("Cargo.toml").exists() {
            return Some((
                current,
                "cargo".to_string(),
                vec!["check".to_string(), "--message-format=short".to_string()],
            ));
        }
        if current.join("tsconfig.json").exists() {
            let bun_bin = if Path::new("/usr/bin/bun").exists() {
                Some("bun".to_string())
            } else {
                dirs::home_dir()
                    .map(|h| h.join(".bun/bin/bun"))
                    .filter(|p| p.exists())
                    .map(|p| p.to_string_lossy().to_string())
            };
            let runner = if let Some(bun) = bun_bin {
                (
                    bun,
                    vec!["x".to_string(), "tsc".to_string(), "--noEmit".to_string()],
                )
            } else {
                (
                    "npx".to_string(),
                    vec![
                        "--no-install".to_string(),
                        "tsc".to_string(),
                        "--noEmit".to_string(),
                    ],
                )
            };
            return Some((current, runner.0, runner.1));
        }
        if current.join("pyproject.toml").exists() || current.join("setup.py").exists() {
            return Some((
                current,
                "python3".to_string(),
                vec!["-m".to_string(), "py_compile".to_string()],
            ));
        }
        if current.join("go.mod").exists() {
            return Some((
                current,
                "go".to_string(),
                vec!["vet".to_string(), "./...".to_string()],
            ));
        }

        if let Some(ref stop) = stop_at {
            let cur_canon = current.canonicalize().unwrap_or_else(|_| current.clone());
            if &cur_canon == stop || !cur_canon.starts_with(stop) {
                break;
            }
        }

        if !current.pop() {
            break;
        }
    }

    None
}

/// Finds the project root directory starting from `start_dir` and walking upward.
pub fn find_project_root(start_dir: &Path) -> Option<(PathBuf, String, Vec<String>)> {
    find_project_root_within(start_dir, None)
}

/// Detects the fastest compile/type-check command for the workspace.
pub fn detect_compile_command(workspace_dir: &Path) -> Option<(PathBuf, String, Vec<String>)> {
    find_project_root(workspace_dir)
}

/// Executes the detected compile check command and extracts compiler diagnostics.
pub fn run_compile_check(workspace_dir: &Path, file_path: Option<&Path>) -> CompileResult {
    let ws_abs = workspace_dir.canonicalize().unwrap_or_else(|_| {
        if workspace_dir.is_relative() {
            std::env::current_dir()
                .map(|c| c.join(workspace_dir))
                .unwrap_or_else(|_| workspace_dir.to_path_buf())
        } else {
            workspace_dir.to_path_buf()
        }
    });
    let abs_fp_buf = file_path.map(|fp| {
        if fp.is_relative() {
            ws_abs.join(fp)
        } else {
            fp.to_path_buf()
        }
    });
    let target = if let Some(fp) = abs_fp_buf.as_deref() {
        let fp_parent = fp
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&ws_abs);
        // Known non-code document formats skip compile checks
        if let Some(ext) = fp.extension().and_then(|s| s.to_str()) {
            match ext.to_ascii_lowercase().as_str() {
                "md" | "org" | "txt" | "log" | "csv" | "json" | "toml" | "yaml" | "yml" | "xml"
                | "html" | "css" => {
                    return CompileResult {
                        success: true,
                        command: "none".to_string(),
                        scope_key: String::new(),
                        duration_ms: 0,
                        output: format!("Skipped compile check for document file ({})", ext),
                        error_lines: Vec::new(),
                    };
                }
                "py" => {
                    let root = find_project_root_within(fp, Some(&ws_abs))
                        .map(|(r, _, _)| r)
                        .unwrap_or_else(|| fp_parent.to_path_buf());
                    Some((
                        root,
                        "python3".to_string(),
                        vec![
                            "-m".to_string(),
                            "py_compile".to_string(),
                            "--".to_string(),
                            fp.to_string_lossy().to_string(),
                        ],
                    ))
                }
                "sh" | "bash" => Some((
                    fp_parent.to_path_buf(),
                    "bash".to_string(),
                    vec![
                        "-n".to_string(),
                        "--".to_string(),
                        fp.to_string_lossy().to_string(),
                    ],
                )),
                _ => find_project_root_within(fp, Some(&ws_abs))
                    .or_else(|| find_project_root_within(&ws_abs, Some(&ws_abs)))
                    .filter(|(_, prog, args)| {
                        !(prog == "python3" && args.as_slice() == ["-m", "py_compile"])
                    }),
            }
        } else {
            find_project_root_within(fp, Some(&ws_abs))
                .or_else(|| find_project_root_within(&ws_abs, Some(&ws_abs)))
                .filter(|(_, prog, args)| {
                    !(prog == "python3" && args.as_slice() == ["-m", "py_compile"])
                })
        }
    } else {
        find_project_root_within(&ws_abs, Some(&ws_abs)).filter(|(_, prog, args)| {
            !(prog == "python3" && args.as_slice() == ["-m", "py_compile"])
        })
    };

    let (root_dir, program, args) = match target {
        Some(t) => t,
        None => {
            return CompileResult {
                success: true,
                command: "none".to_string(),
                scope_key: String::new(),
                duration_ms: 0,
                output: "No build system (Cargo.toml, tsconfig.json, pyproject.toml, go.mod) detected. Compile check skipped.".to_string(),
                error_lines: Vec::new(),
            };
        }
    };

    let full_cmd = format!("{} {}", program, args.join(" "));
    let normalized_scope_fp = abs_fp_buf
        .as_deref()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
    let scope_key =
        build_verify_scope_key(&root_dir, &program, &args, normalized_scope_fp.as_deref());
    let start = Instant::now();

    let mut cmd = Command::new(&program);
    cmd.args(&args).current_dir(&root_dir);
    crate::security::scrub_sensitive_env(&mut cmd);
    let output =
        crate::security::run_command_bounded(cmd, std::time::Duration::from_secs(60), 512 * 1024);

    let duration_ms = start.elapsed().as_millis();

    match output {
        Ok(out) => {
            if out.timed_out {
                return CompileResult {
                    success: false,
                    command: full_cmd,
                    scope_key,
                    duration_ms,
                    output: "Compile guard timed out after 60s".to_string(),
                    error_lines: vec!["Compile guard timed out after 60s".to_string()],
                };
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let success = out.success;
            let mut error_lines = Vec::new();

            for line in combined.lines() {
                let l = line.trim();
                if l.contains("error:")
                    || l.contains("error[E")
                    || l.contains("SyntaxError")
                    || l.contains("FAIL")
                {
                    error_lines.push(l.to_string());
                }
            }

            CompileResult {
                success,
                command: full_cmd,
                scope_key,
                duration_ms,
                output: combined.trim().to_string(),
                error_lines,
            }
        }
        Err(e) => CompileResult {
            success: false,
            command: full_cmd,
            scope_key,
            duration_ms,
            output: format!("Failed to launch compile runner '{}': {}", program, e),
            error_lines: vec![format!("Failed to execute: {}", e)],
        },
    }
}

pub const MAX_VERIFY_RETRIES: u8 = 3;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BatchVerifyOutcome {
    #[default]
    NotRun,
    Passed,
    Failed,
}

#[derive(Debug, Default)]
pub struct BatchVerifyAccumulator {
    ran: bool,
    failed_scopes: HashSet<String>,
}

impl BatchVerifyAccumulator {
    /// Records a single compile-guard execution keyed by its verification scope.
    /// A pass clears only failures belonging to the exact same scope key (same project root +
    /// workspace runner, or same individual file), preventing cross-language or cross-root masking.
    pub fn record_result(&mut self, scope_key: &str, success: bool) {
        self.ran = true;
        if success {
            self.failed_scopes.remove(scope_key);
        } else {
            self.failed_scopes.insert(scope_key.to_string());
        }
    }

    pub fn reset(&mut self) {
        self.ran = false;
        self.failed_scopes.clear();
    }

    pub fn finalize(&mut self) -> BatchVerifyOutcome {
        let ran = std::mem::replace(&mut self.ran, false);
        let had_failure = !self.failed_scopes.is_empty();
        self.failed_scopes.clear();
        if !ran {
            BatchVerifyOutcome::NotRun
        } else if had_failure {
            BatchVerifyOutcome::Failed
        } else {
            BatchVerifyOutcome::Passed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyDecision {
    NoChange,
    Retry {
        failures: u8,
        max: u8,
        should_escalate: bool,
    },
    Halt {
        max: u8,
    },
}

#[derive(Debug, Default)]
pub struct VerifyTracker {
    consecutive_failures: u8,
}

impl VerifyTracker {
    pub fn record(&mut self, outcome: BatchVerifyOutcome) -> VerifyDecision {
        match outcome {
            BatchVerifyOutcome::Passed => {
                self.consecutive_failures = 0;
                VerifyDecision::NoChange
            }
            BatchVerifyOutcome::NotRun => VerifyDecision::NoChange,
            BatchVerifyOutcome::Failed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= MAX_VERIFY_RETRIES {
                    VerifyDecision::Halt {
                        max: MAX_VERIFY_RETRIES,
                    }
                } else {
                    VerifyDecision::Retry {
                        failures: self.consecutive_failures,
                        max: MAX_VERIFY_RETRIES,
                        should_escalate: self.consecutive_failures >= 2,
                    }
                }
            }
        }
    }
}

pub const COMPILE_GUARD_PASSED_MARKER: &str = "✅ [COMPILE GUARD PASSED]";
pub const COMPILE_GUARD_FAILED_MARKER: &str = "❌ [COMPILE GUARD FAILED]";

pub fn format_compile_banner(res: &CompileResult) -> String {
    if res.command == "none" {
        return "ℹ️ [COMPILE GUARD SKIPPED] No build system detected in workspace".to_string();
    }
    if res.success {
        format!(
            "{} `{}` in {}ms",
            COMPILE_GUARD_PASSED_MARKER, res.command, res.duration_ms
        )
    } else {
        let mut out = format!(
            "{} `{}` ({}ms)\n\n",
            COMPILE_GUARD_FAILED_MARKER, res.command, res.duration_ms
        );
        let preview_lines: Vec<&str> = res.output.lines().take(20).collect();
        out.push_str(&preview_lines.join("\n"));
        if res.output.lines().count() > 20 {
            out.push_str("\n... (truncated compiler diagnostics)");
        }
        out
    }
}

pub struct CompileGuard {
    pub workspace_dir: PathBuf,
}

impl CompileGuard {
    pub fn new(workspace_dir: &Path) -> Self {
        Self {
            workspace_dir: workspace_dir.to_path_buf(),
        }
    }

    pub fn check(&self) -> CompileResult {
        run_compile_check(&self.workspace_dir, None)
    }

    pub fn check_for_path(&self, file_path: &Path) -> CompileResult {
        run_compile_check(&self.workspace_dir, Some(file_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_compile_command_cargo() {
        let res = detect_compile_command(Path::new("."));
        assert!(res.is_some());
        let (_, cmd, args) = res.unwrap();
        assert_eq!(cmd, "cargo");
        assert_eq!(args[0], "check");
    }

    #[test]
    fn test_batch_verify_accumulator_scoped_isolation() {
        // 1. Unused batch -> NotRun
        let mut empty = BatchVerifyAccumulator::default();
        assert_eq!(empty.finalize(), BatchVerifyOutcome::NotRun);

        // 2. Coupled Rust edit in the same workspace: fail then pass on same scope -> Passed
        let mut coupled = BatchVerifyAccumulator::default();
        let cargo_scope = build_verify_scope_key(
            Path::new("/repo"),
            "cargo",
            &["check".to_string()],
            Some(Path::new("/repo/src/lib.rs")),
        );
        coupled.record_result(&cargo_scope, false);
        coupled.record_result(&cargo_scope, true);
        assert_eq!(coupled.finalize(), BatchVerifyOutcome::Passed);

        // 3. Polyglot batch: broken Python file + passing Rust cargo check -> MUST stay Failed
        let mut polyglot = BatchVerifyAccumulator::default();
        let py_scope = build_verify_scope_key(
            Path::new("/repo/scripts"),
            "python3",
            &["-m".to_string(), "py_compile".to_string()],
            Some(Path::new("/repo/scripts/broken.py")),
        );
        polyglot.record_result(&py_scope, false);
        polyglot.record_result(&cargo_scope, true);
        assert_eq!(polyglot.finalize(), BatchVerifyOutcome::Failed);

        // 4. Monorepo cross-root batch: failing backend cargo + passing frontend tsc -> MUST stay Failed
        let mut monorepo = BatchVerifyAccumulator::default();
        let backend_scope = build_verify_scope_key(
            Path::new("/repo/backend"),
            "cargo",
            &["check".to_string()],
            None,
        );
        let frontend_scope = build_verify_scope_key(
            Path::new("/repo/frontend"),
            "npx",
            &[
                "--no-install".to_string(),
                "tsc".to_string(),
                "--noEmit".to_string(),
            ],
            Some(Path::new("/repo/frontend/src/a.ts")),
        );
        assert_eq!(frontend_scope, "workspace:/repo/frontend:npx");
        monorepo.record_result(&backend_scope, false);
        monorepo.record_result(&frontend_scope, true);
        assert_eq!(monorepo.finalize(), BatchVerifyOutcome::Failed);
    }

    #[test]
    fn test_verify_tracker_retry_escalate_halt_and_preserve() {
        let mut tracker = VerifyTracker::default();
        assert_eq!(
            tracker.record(BatchVerifyOutcome::Failed),
            VerifyDecision::Retry {
                failures: 1,
                max: MAX_VERIFY_RETRIES,
                should_escalate: false,
            }
        );
        assert_eq!(
            tracker.record(BatchVerifyOutcome::NotRun),
            VerifyDecision::NoChange
        );
        assert_eq!(
            tracker.record(BatchVerifyOutcome::Failed),
            VerifyDecision::Retry {
                failures: 2,
                max: MAX_VERIFY_RETRIES,
                should_escalate: true,
            }
        );
        assert_eq!(
            tracker.record(BatchVerifyOutcome::Failed),
            VerifyDecision::Halt {
                max: MAX_VERIFY_RETRIES,
            }
        );
        assert_eq!(
            tracker.record(BatchVerifyOutcome::Passed),
            VerifyDecision::NoChange
        );
        assert_eq!(
            tracker.record(BatchVerifyOutcome::Failed),
            VerifyDecision::Retry {
                failures: 1,
                max: MAX_VERIFY_RETRIES,
                should_escalate: false,
            }
        );
    }

    #[test]
    fn test_format_compile_banner_success() {
        let res = CompileResult {
            success: true,
            command: "cargo check".to_string(),
            scope_key: "workspace:.:cargo".to_string(),
            duration_ms: 45,
            output: "".to_string(),
            error_lines: vec![],
        };
        let b = format_compile_banner(&res);
        assert!(b.contains("COMPILE GUARD PASSED"));
    }

    #[test]
    fn test_format_compile_banner_failure() {
        let res = CompileResult {
            success: false,
            command: "cargo check".to_string(),
            scope_key: "workspace:.:cargo".to_string(),
            duration_ms: 120,
            output: "error[E0425]: cannot find value `x` in this scope".to_string(),
            error_lines: vec!["error[E0425]: cannot find value `x` in this scope".to_string()],
        };
        let b = format_compile_banner(&res);
        assert!(b.contains("COMPILE GUARD FAILED"));
        assert!(b.contains("cannot find value `x`"));
    }

    #[test]
    fn test_python_pyproject_compile_guard_includes_target_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname='demo'\n",
        )
        .unwrap();
        let py_file = dir.path().join("main.py");
        std::fs::write(&py_file, "x = 1 + 2\n").unwrap();

        let res = run_compile_check(dir.path(), Some(&py_file));
        assert!(
            res.command.contains("main.py"),
            "Expected py_compile command to include file path, got: {}",
            res.command
        );
        // When python3 is installed, valid syntax must pass instead of exiting 2 on missing arg
        if Command::new("python3").arg("--version").output().is_ok() {
            assert!(
                res.success,
                "Expected py_compile to pass, got: {}",
                res.output
            );
        }

        // Non-.py and extensionless files in a pyproject.toml repo must NOT run bare `python3 -m py_compile`
        let dockerfile = dir.path().join("Dockerfile");
        std::fs::write(&dockerfile, "FROM scratch\n").unwrap();
        let df_res = run_compile_check(dir.path(), Some(&dockerfile));
        assert!(df_res.success);
        assert_eq!(df_res.command, "none");

        let sql_file = dir.path().join("schema.sql");
        std::fs::write(&sql_file, "SELECT 1;\n").unwrap();
        let sql_res = run_compile_check(dir.path(), Some(&sql_file));
        assert!(sql_res.success);
        assert_eq!(sql_res.command, "none");

        // Relative `.py` path must resolve against `workspace_dir` without ENOENT
        let rel_res = run_compile_check(dir.path(), Some(Path::new("main.py")));
        assert!(rel_res.command.contains("main.py"));
        if Command::new("python3").arg("--version").output().is_ok() {
            assert!(rel_res.success);
        }

        // Boundary containment: parent Cargo.toml outside boundary_dir must NOT be picked up
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("Cargo.toml"), "[package]\nname='outer'\n").unwrap();
        let inner = outer.path().join("isolated_ws");
        std::fs::create_dir_all(&inner).unwrap();
        assert!(find_project_root_within(&inner, Some(&inner)).is_none());

        // Relative `.sh` path in a nested subdir must resolve cleanly without doubled subdir ENOENT
        let scripts_dir = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(scripts_dir.join("check.sh"), "#!/bin/sh\necho ok\n").unwrap();
        let sh_res = run_compile_check(dir.path(), Some(Path::new("scripts/check.sh")));
        assert!(
            sh_res.success,
            "Expected bash -n on relative scripts/check.sh to pass, got: {} ({})",
            sh_res.command, sh_res.output
        );
    }
}
