use anyhow::Result;
use colored::*;
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::outline::is_ignored_path;

#[derive(Debug, Clone)]
pub struct WatcherTestResult {
    pub success: bool,
    pub command: String,
    pub duration_ms: u128,
    pub output: String,
}

/// Detects the standard test runner command for the current codebase.
pub fn detect_test_command(workspace_dir: &Path) -> (String, Vec<String>) {
    if workspace_dir.join("Cargo.toml").exists() {
        ("cargo".to_string(), vec!["test".to_string()])
    } else if workspace_dir.join("pyproject.toml").exists()
        || workspace_dir.join("pytest.ini").exists()
        || workspace_dir.join("tests").exists()
    {
        ("pytest".to_string(), vec![])
    } else if workspace_dir.join("package.json").exists() {
        let bun_bin = if Path::new("/usr/bin/bun").exists() {
            Some("bun".to_string())
        } else {
            dirs::home_dir()
                .map(|h| h.join(".bun/bin/bun"))
                .filter(|p| p.exists())
                .map(|p| p.to_string_lossy().to_string())
        };
        if let Some(bun) = bun_bin {
            (bun, vec!["test".to_string()])
        } else {
            ("npm".to_string(), vec!["test".to_string()])
        }
    } else if workspace_dir.join("go.mod").exists() {
        (
            "go".to_string(),
            vec!["test".to_string(), "./...".to_string()],
        )
    } else {
        ("cargo".to_string(), vec!["test".to_string()])
    }
}

/// Runs the test command once and captures timing and output.
pub fn run_project_tests(workspace_dir: &Path) -> WatcherTestResult {
    let (program, args) = detect_test_command(workspace_dir);
    let full_cmd = format!("{} {}", program, args.join(" "));
    let start = Instant::now();

    let mut cmd = Command::new(&program);
    cmd.args(&args).current_dir(workspace_dir);
    crate::security::scrub_sensitive_env(&mut cmd);
    let output = crate::security::run_command_bounded(cmd, Duration::from_secs(120), 1024 * 1024);

    let duration_ms = start.elapsed().as_millis();

    match output {
        Ok(out) => {
            if out.timed_out {
                return WatcherTestResult {
                    success: false,
                    command: full_cmd,
                    duration_ms,
                    output: "Test runner timed out after 120s".to_string(),
                };
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            WatcherTestResult {
                success: out.success,
                command: full_cmd,
                duration_ms,
                output: combined.trim().to_string(),
            }
        }
        Err(e) => WatcherTestResult {
            success: false,
            command: full_cmd,
            duration_ms,
            output: format!("Failed to launch test runner '{}': {}", program, e),
        },
    }
}

/// Checks whether a modified file event should trigger a test run (relative to `workspace_dir`
/// when provided so workspaces under ancestor directories like `/build/` still trigger).
pub fn is_relevant_source_event_in_root(path: &Path, workspace_dir: &Path) -> bool {
    if crate::outline::is_ignored_path_in_root(path, workspace_dir) {
        return false;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(
        ext,
        "rs" | "py" | "ts" | "js" | "tsx" | "jsx" | "go" | "c" | "cpp" | "toml" | "json"
    )
}

/// Checks whether a modified file event should trigger a test run.
pub fn is_relevant_source_event(path: &Path) -> bool {
    if is_ignored_path(path) {
        return false;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(
        ext,
        "rs" | "py" | "ts" | "js" | "tsx" | "jsx" | "go" | "c" | "cpp" | "toml" | "json"
    )
}

pub struct OrbitWatcher {
    pub workspace_dir: PathBuf,
    pub is_running: Arc<AtomicBool>,
    active_run: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>>,
    last_exited: Arc<tokio::sync::Notify>,
}

impl OrbitWatcher {
    pub fn new(workspace_dir: &Path) -> Self {
        let resolved = workspace_dir
            .canonicalize()
            .unwrap_or_else(|_| workspace_dir.to_path_buf());
        Self {
            workspace_dir: resolved,
            is_running: Arc::new(AtomicBool::new(false)),
            active_run: Arc::new(std::sync::Mutex::new(None)),
            last_exited: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Starts the background watching loop in a separate Tokio task.
    /// Uses a per-run stop token so rapid stop()/start() cycles cannot let an exiting
    /// thread clear the newly started watcher's running state.
    pub fn start_background_loop(&self) -> Result<()> {
        use crate::security::SafeLock;
        let run_flag = {
            let mut guard = self.active_run.lock_safe();
            if let Some(existing) = guard.as_ref() {
                if existing.load(Ordering::SeqCst) {
                    return Ok(());
                }
            }
            let flag = Arc::new(AtomicBool::new(true));
            *guard = Some(Arc::clone(&flag));
            self.is_running.store(true, Ordering::SeqCst);
            flag
        };
        let is_running = Arc::clone(&run_flag);
        let active_run_for_thread = Arc::clone(&self.active_run);
        let outer_flag_for_thread = Arc::clone(&self.is_running);
        let exited_notify = Arc::clone(&self.last_exited);

        let workspace = self.workspace_dir.clone();
        let (tx, mut rx) = mpsc::channel(100);

        struct RunningResetGuard {
            run_flag: Arc<AtomicBool>,
            active_run: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>>,
            outer_flag: Arc<AtomicBool>,
            exited_notify: Arc<tokio::sync::Notify>,
        }
        impl Drop for RunningResetGuard {
            fn drop(&mut self) {
                use crate::security::SafeLock;
                self.run_flag.store(false, Ordering::SeqCst);
                let mut guard = self.active_run.lock_safe();
                if let Some(curr) = guard.as_ref() {
                    if Arc::ptr_eq(curr, &self.run_flag) {
                        *guard = None;
                        self.outer_flag.store(false, Ordering::SeqCst);
                    }
                }
                self.exited_notify.notify_waiters();
            }
        }

        std::thread::spawn(move || {
            let _reset_guard = RunningResetGuard {
                run_flag: Arc::clone(&is_running),
                active_run: active_run_for_thread,
                outer_flag: outer_flag_for_thread,
                exited_notify,
            };
            let (event_tx, event_rx) = std::sync::mpsc::channel();
            let mut watcher = match RecommendedWatcher::new(event_tx, Config::default()) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("Failed to initialize file watcher: {}", e);
                    return;
                }
            };

            if let Err(e) = watcher.watch(&workspace, RecursiveMode::Recursive) {
                eprintln!("Failed to watch directory: {}", e);
                return;
            }

            while is_running.load(Ordering::SeqCst) {
                if let Ok(Ok(event)) = event_rx.recv_timeout(Duration::from_millis(200)) {
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                    ) {
                        let should_trigger = event
                            .paths
                            .iter()
                            .any(|p| is_relevant_source_event_in_root(p, &workspace));
                        if should_trigger {
                            // Non-blocking try_send coalesces wakeups so watcher.stop() never deadlocks
                            let _ = tx.try_send(());
                        }
                    }
                }
            }
        });

        let ws_clone = self.workspace_dir.clone();
        let running_clone = Arc::clone(&run_flag);

        tokio::spawn(async move {
            println!(
                "\n{}",
                "🔭 Orbit File Watcher started. Watching for changes..."
                    .bold()
                    .cyan()
            );

            while running_clone.load(Ordering::SeqCst) {
                match rx.recv().await {
                    Some(()) => {
                        // Debounce rapid bursts: drain any pending notifications in 400ms window
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        while rx.try_recv().is_ok() {}
                        if !running_clone.load(Ordering::SeqCst) {
                            break;
                        }

                        println!(
                            "\n{}",
                            "🔄 Change detected. Running project test suite...".dimmed()
                        );
                        let ws_for_test = ws_clone.clone();
                        let result = match tokio::task::spawn_blocking(move || {
                            run_project_tests(&ws_for_test)
                        })
                        .await
                        {
                            Ok(r) => r,
                            Err(e) => {
                                eprintln!("Watcher test task failed: {}", e);
                                continue;
                            }
                        };

                        if result.success {
                            println!(
                                "{}",
                                format!(
                                    "✅ [PASS] {} (completed in {}ms)",
                                    result.command, result.duration_ms
                                )
                                .bold()
                                .green()
                            );
                        } else {
                            println!(
                                "{}",
                                format!(
                                    "❌ [FAIL] {} (exited with error in {}ms)",
                                    result.command, result.duration_ms
                                )
                                .bold()
                                .red()
                            );
                            // Print last 12 lines of error diagnostics
                            let lines: Vec<&str> = result.output.lines().collect();
                            let start_line = lines.len().saturating_sub(12);
                            for l in &lines[start_line..] {
                                println!("   {}", l.red());
                            }
                        }
                    }
                    None => {
                        // Sender closed (watcher thread exited or failed); stop cleanly instead of spinning
                        running_clone.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    pub fn stop(&self) {
        use crate::security::SafeLock;
        let mut guard = self.active_run.lock_safe();
        if let Some(flag) = guard.take() {
            flag.store(false, Ordering::SeqCst);
        }
        self.is_running.store(false, Ordering::SeqCst);
    }
}

/// Foreground interactive watch mode (for `orbit watch` or `orbit-cli --watch`).
pub async fn run_watch_mode(workspace_dir: &Path) -> Result<()> {
    println!("{}", "=== 🔭 ORBIT BACKGROUND WATCHER ===".bold().cyan());
    println!(
        "Watching directory: {}",
        workspace_dir.display().to_string().yellow()
    );
    let (prog, args) = detect_test_command(workspace_dir);
    println!(
        "Detected test command: {} {}",
        prog.green(),
        args.join(" ").green()
    );
    println!("Press Ctrl+C to stop watching.\n");

    let watcher = OrbitWatcher::new(workspace_dir);
    watcher.start_background_loop()?;

    // Run initial test suite once
    println!("Running initial test suite...");
    let initial_res = run_project_tests(workspace_dir);
    if initial_res.success {
        println!(
            "{}",
            format!(
                "✅ [PASS] Initial tests passed in {}ms",
                initial_res.duration_ms
            )
            .bold()
            .green()
        );
    } else {
        println!(
            "{}",
            format!(
                "❌ [FAIL] Initial tests failed in {}ms",
                initial_res.duration_ms
            )
            .bold()
            .red()
        );
        for line in initial_res.output.lines().take(15) {
            println!("   {}", line.red());
        }
    }

    tokio::signal::ctrl_c().await?;
    println!("\nStopping file watcher...");
    watcher.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_relevant_source_event() {
        assert!(is_relevant_source_event(Path::new("src/main.rs")));
        assert!(is_relevant_source_event(Path::new("app/test.py")));
        assert!(is_relevant_source_event(Path::new("web/index.ts")));
        assert!(!is_relevant_source_event(Path::new("target/debug/app")));
        assert!(!is_relevant_source_event(Path::new(
            "target/debug/build/pkg/out/bindings.rs"
        )));
        // Workspace nested under `/build/my_app` must NOT be ignored
        assert!(is_relevant_source_event_in_root(
            Path::new("/build/my_app/src/main.rs"),
            Path::new("/build/my_app")
        ));
        assert!(!is_relevant_source_event_in_root(
            Path::new("/build/my_app/target/debug/gen.rs"),
            Path::new("/build/my_app")
        ));
        assert!(!is_relevant_source_event(Path::new(".git/index")));
        assert!(!is_relevant_source_event(Path::new("image.png")));
    }

    #[test]
    fn test_detect_test_command_rust() {
        let (cmd, args) = detect_test_command(Path::new("."));
        assert_eq!(cmd, "cargo");
        assert_eq!(args, vec!["test"]);
    }

    #[tokio::test]
    async fn test_watcher_stop_restart_per_run_token_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = OrbitWatcher::new(dir.path());
        watcher.start_background_loop().unwrap();
        assert!(watcher.is_running.load(Ordering::SeqCst));
        let exited = watcher.last_exited.notified();
        tokio::pin!(exited);
        exited.as_mut().enable();
        watcher.stop();
        assert!(!watcher.is_running.load(Ordering::SeqCst));
        // Immediate restart before the stopped OS thread finishes exiting
        watcher.start_background_loop().unwrap();
        // Deterministically wait for the stopped thread's RunningResetGuard::drop to fire
        tokio::time::timeout(Duration::from_secs(2), exited)
            .await
            .expect("Stopped watcher thread should exit deterministically");
        assert!(
            watcher.is_running.load(Ordering::SeqCst),
            "Exiting old watcher thread must not clear newly started watcher state"
        );
        watcher.stop();
    }
}
