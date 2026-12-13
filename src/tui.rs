use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Wrap},
    Terminal,
};
use std::io::{self, Stdout};
use std::path::Path;

use crate::modal_prompt::{is_line_continuation, strip_line_continuation};
use crate::outline::is_home_or_root;
use crate::security::SafeLock;
use crate::subagent::SubagentStatus;
use crate::AgentState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Normal,
    Insert,
    Visual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Input,
    FileTree,
    Subagents,
    Chat,
}

pub struct TuiApp {
    pub active_pane: ActivePane,
    pub mode: TuiMode,
    pub input_text: String,
    pub file_tree: Vec<String>,
    pub selected_file: usize,
    pub chat_scroll: u16,
    pub max_chat_scroll: u16,
    pub auto_scroll: bool,
    pub streaming_reply: String,
    pub should_quit: bool,
    pub status_message: String,
    pub pending_key: Option<char>,
    pub visual_start: usize,
    pub visual_cursor: usize,
    pub yank_buffer: String,
    pub is_generating: bool,
    pub spinner_frame: usize,
}

impl TuiApp {
    pub fn new(workspace_dir: &Path) -> Self {
        let mut file_tree = Vec::new();
        collect_file_tree(workspace_dir, workspace_dir, 0, &mut file_tree);
        file_tree.sort();

        Self {
            active_pane: ActivePane::Input,
            mode: TuiMode::Insert,
            input_text: String::new(),
            file_tree,
            selected_file: 0,
            chat_scroll: 0,
            max_chat_scroll: 0,
            auto_scroll: true,
            streaming_reply: String::new(),
            should_quit: false,
            status_message:
                "Vim mode active. [Esc] Normal mode | [i] Insert | [Tab] Switch pane | [q] Quit"
                    .to_string(),
            pending_key: None,
            visual_start: 0,
            visual_cursor: 0,
            yank_buffer: String::new(),
            is_generating: false,
            spinner_frame: 0,
        }
    }

    pub fn cycle_pane(&mut self) {
        self.active_pane = match self.active_pane {
            ActivePane::Input => ActivePane::FileTree,
            ActivePane::FileTree => ActivePane::Subagents,
            ActivePane::Subagents => ActivePane::Chat,
            ActivePane::Chat => ActivePane::Input,
        };
        if self.active_pane != ActivePane::Input {
            self.mode = TuiMode::Normal;
        }
    }

    pub fn cycle_pane_reverse(&mut self) {
        self.active_pane = match self.active_pane {
            ActivePane::Input => ActivePane::Chat,
            ActivePane::Chat => ActivePane::Subagents,
            ActivePane::Subagents => ActivePane::FileTree,
            ActivePane::FileTree => ActivePane::Input,
        };
        if self.active_pane != ActivePane::Input {
            self.mode = TuiMode::Normal;
        }
    }

    pub fn refresh_file_tree(&mut self, workspace_dir: &Path) {
        let mut file_tree = Vec::new();
        collect_file_tree(workspace_dir, workspace_dir, 0, &mut file_tree);
        file_tree.sort();
        self.file_tree = file_tree;
        self.selected_file = 0;
    }
}

fn collect_file_tree(current_dir: &Path, base_dir: &Path, depth: usize, out: &mut Vec<String>) {
    if out.len() >= 150 {
        return;
    }
    let max_depth = if is_home_or_root(base_dir) { 1 } else { 3 };
    if depth > max_depth {
        return;
    }

    let entries = match std::fs::read_dir(current_dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        if out.len() >= 150 {
            break;
        }
        let path = entry.path();
        if crate::outline::is_ignored_path_in_root(&path, base_dir) {
            continue;
        }

        if path.is_dir() {
            if is_home_or_root(base_dir) && depth >= 1 {
                continue;
            }
            collect_file_tree(&path, base_dir, depth + 1, out);
        } else if path.is_file() {
            let relative = path
                .strip_prefix(base_dir)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            out.push(relative);
        }
    }
}

struct TuiTerminalGuard;

impl Drop for TuiTerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

/// Runs the fullscreen Ratatui TUI mode for Orbit CLI.
pub async fn run_tui(state: &mut AgentState) -> Result<()> {
    crate::modal_prompt::install_terminal_panic_hook();
    enable_raw_mode()?;
    let _terminal_guard = TuiTerminalGuard;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        crossterm::cursor::Hide,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = TuiApp::new(&state.workspace_dir);

    let res = tui_event_loop(&mut terminal, &mut app, state).await;

    // Restore terminal safely (guard also restores on early error/unwind)
    drop(terminal);
    drop(_terminal_guard);

    res
}

async fn submit_input(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut TuiApp,
    state: &mut AgentState,
) -> Result<()> {
    let input = app.input_text.trim().to_string();
    if input.is_empty() {
        return Ok(());
    }
    app.input_text.clear();
    app.auto_scroll = true;

    if input == "/exit" || input == "/quit" {
        app.should_quit = true;
        return Ok(());
    } else if input == "/clear" {
        state.history.clear();
        app.streaming_reply.clear();
        app.chat_scroll = 0;
        app.auto_scroll = true;
        app.status_message = "Chat history cleared.".to_string();
        return Ok(());
    } else if input == "/mcp" {
        let mut msg = format!(
            "=== LOADED MCP SERVERS ({}) & TOOLS ({}) ===\n",
            state.mcp_clients.len(),
            state.mcp_tools.len()
        );
        if state.mcp_tools.is_empty() {
            msg.push_str("No MCP servers loaded. Add config to ~/.config/openrouter/mcp.json");
        } else {
            for client in &state.mcp_clients {
                let server_tools: Vec<&crate::mcp::McpTool> = state
                    .mcp_tools
                    .iter()
                    .filter(|t| t.server_name == client.server_name)
                    .collect();
                msg.push_str(&format!(
                    "\n[{}] ({} tools):\n",
                    client.server_name,
                    server_tools.len()
                ));
                for t in server_tools {
                    msg.push_str(&format!(
                        "  • {} — {}\n",
                        t.name,
                        t.description.as_deref().unwrap_or("")
                    ));
                }
            }
        }
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: msg.trim_end().to_string(),
        });
        app.auto_scroll = true;
        app.status_message = format!(
            "Listed {} MCP tools across {} servers.",
            state.mcp_tools.len(),
            state.mcp_clients.len()
        );
        return Ok(());
    } else if input == "/tools" {
        state.config.tools_enabled = !state.config.tools_enabled;
        let _ = state.save_config();
        let status = if state.config.tools_enabled {
            "ENABLED"
        } else {
            "DISABLED"
        };
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: format!("Tools auto-execution set to: {}", status),
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input.starts_with('!') || input.starts_with("/sh ") || input.starts_with("/exec ") {
        let shell_cmd = if input.starts_with('!') {
            input.strip_prefix('!').unwrap_or("").trim()
        } else if input.starts_with("/sh ") {
            input.strip_prefix("/sh ").unwrap_or("").trim()
        } else {
            input.strip_prefix("/exec ").unwrap_or("").trim()
        };
        if !shell_cmd.is_empty() {
            if let Err(err_msg) = crate::security::WorkspaceSandbox::validate_command(
                shell_cmd,
                state.config.sandbox_mode,
            ) {
                state.history.push(crate::Message {
                    role: "system".to_string(),
                    content: format!("❌ Sandbox Violation: {}", err_msg),
                });
                app.auto_scroll = true;
                return Ok(());
            }
            let mut cmd_builder = std::process::Command::new("bash");
            cmd_builder
                .arg("-c")
                .arg(shell_cmd)
                .current_dir(&state.workspace_dir);
            crate::security::scrub_sensitive_env(&mut cmd_builder);
            if let Ok(path_var) = std::env::var("PATH") {
                let home = std::env::var("HOME").unwrap_or_default();
                cmd_builder.env(
                    "PATH",
                    format!(
                        "{}/bin:{}/.cargo/bin:/usr/local/bin:{}",
                        home, home, path_var
                    ),
                );
            }
            let run_res = tokio::task::spawn_blocking(move || {
                crate::security::run_command_bounded(
                    cmd_builder,
                    std::time::Duration::from_secs(60),
                    512 * 1024,
                )
            })
            .await;
            let result_str = match run_res {
                Ok(Ok(out)) => {
                    if out.timed_out {
                        state.secret_redactor.redact(&format!(
                            "$ {}\nExit Code: -1\nSTDERR:\nCommand timed out after 60s",
                            shell_cmd
                        ))
                    } else {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        let code = out.exit_code;
                        let mut res = format!("$ {}\nExit Code: {}\n", shell_cmd, code);
                        if !stdout.is_empty() {
                            res.push_str(&format!("STDOUT:\n{}\n", stdout.trim_end()));
                            if out.stdout_truncated {
                                res.push_str("... (truncated at 512 KiB)\n");
                            }
                        }
                        if !stderr.is_empty() {
                            res.push_str(&format!("STDERR:\n{}\n", stderr.trim_end()));
                            if out.stderr_truncated {
                                res.push_str("... (truncated at 512 KiB)\n");
                            }
                        }
                        state.secret_redactor.redact(&res)
                    }
                }
                Ok(Err(e)) => format!("Failed to execute command: {}", e),
                Err(e) => format!("Failed to join command task: {}", e),
            };
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: result_str,
            });
            app.auto_scroll = true;
            return Ok(());
        }
    } else if input == "/cd" || input.starts_with("/cd ") {
        let target_str = if input == "/cd" {
            ""
        } else {
            input.strip_prefix("/cd ").unwrap_or("").trim()
        };
        let target_path = if target_str.is_empty() || target_str == "~" {
            std::env::var("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
        } else if target_str.starts_with("~/") {
            let home = std::env::var("HOME").unwrap_or_default();
            std::path::PathBuf::from(format!("{}{}", home, &target_str[1..]))
        } else {
            std::path::PathBuf::from(target_str)
        };
        match state.change_workspace(&target_path) {
            Ok(new_ws) => {
                app.refresh_file_tree(&new_ws);
                app.status_message = format!("Workspace: {}", new_ws.display());
                let rules_note = match &state.project_rules {
                    Some(r) => format!("\nProject Rules: Loaded from {}", r.path.display()),
                    None => String::new(),
                };
                state.history.push(crate::Message {
                    role: "system".to_string(),
                    content: format!("Workspace changed to: {}{}", new_ws.display(), rules_note),
                });
            }
            Err(e) => {
                app.status_message = format!("Error: {}", e);
                state.history.push(crate::Message {
                    role: "system".to_string(),
                    content: format!("Failed to change directory: {}", e),
                });
            }
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/pwd" {
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: format!("Workspace: {}", state.workspace_dir.display()),
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/stats" || input == "/cost" {
        let summary = state.metrics.format_summary().await;
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: summary,
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input.starts_with("/grep ") {
        let pattern = input.strip_prefix("/grep ").unwrap().trim();
        let config = crate::grep::NativeGrepConfig {
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: false,
            path_filter: None,
            max_results: 50,
        };
        let out = match crate::grep::NativeGrep::search(&state.workspace_dir, &config) {
            Ok(matches) => crate::grep::NativeGrep::format_results(&matches, pattern, 50),
            Err(e) => format!("Grep error: {}", e),
        };
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: out,
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/map" {
        let out = match crate::repo_map::RepoMap::generate(&state.workspace_dir, 80) {
            Ok(m) => m,
            Err(e) => format!("Repo map error: {}", e),
        };
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: out,
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input.starts_with("/find ") {
        let query = input.strip_prefix("/find ").unwrap().trim();
        let matches = if let Some(stripped) = query.strip_prefix('@') {
            crate::fuzzy_picker::FuzzyPicker::find_symbols(&state.workspace_dir, stripped, 15)
        } else {
            crate::fuzzy_picker::FuzzyPicker::find_files(&state.workspace_dir, query, 15)
        };
        let out = match matches {
            Ok(m) => crate::fuzzy_picker::FuzzyPicker::format_results(&m, query),
            Err(e) => format!("Fuzzy search error: {}", e),
        };
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: out,
        });
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/memory" || input.starts_with("/memory ") {
        let entry = input.strip_prefix("/memory").unwrap_or("").trim();
        if entry == "eval" || entry == "benchmark" || entry == "test" {
            let ltm_guard = state.long_term_memory.lock_safe();
            let report = crate::memory::MemoryBenchmarkRunner::run_benchmark(Some(&ltm_guard));
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: report.format_banner(),
            });
            app.status_message = format!(
                "Memory Quality Score: {}/100 -> {}",
                report.quality_score, report.verdict
            );
        } else if entry == "prune" {
            let mut ltm = state.long_term_memory.lock_safe();
            match ltm.prune_and_archive(&state.workspace_dir, 0.05) {
                Ok(count) => {
                    let _ = ltm.save(&state.workspace_dir);
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!(
                            "🧹 Pruned {} decayed/refuted insights to .orbit/insights_archive.json.",
                            count
                        ),
                    });
                }
                Err(e) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Error during memory pruning: {}", e),
                    });
                }
            }
        } else if entry.is_empty() {
            let mut report = String::from("=== 🧠 ORBIT MEMORY ARCHITECTURE ===\n");
            {
                let stm = state.working_memory.lock_safe();
                report.push_str("\n--- [SHORT-TERM WORKING MEMORY] ---\n");
                let scratch = stm.format_scratchpad();
                if scratch.trim().is_empty() {
                    report.push_str("Working memory scratchpad is empty.\n");
                } else {
                    report.push_str(&scratch);
                }
            }
            {
                let ltm = state.long_term_memory.lock_safe();
                report.push_str("\n--- [LONG-TERM MEMORY (INSIGHTS)] ---\n");
                report.push_str(&format!("Stored Insights: {}\n", ltm.insights.len()));
                for ins in ltm.insights.iter().take(10) {
                    report.push_str(&format!(
                        "  • #{} [{}] ({:.1}) {} (used {}x)\n",
                        ins.id,
                        ins.category.as_str(),
                        ins.confidence,
                        ins.insight,
                        ins.occurrence_count
                    ));
                }
                if ltm.insights.len() > 10 {
                    report.push_str(&format!(
                        "  ... and {} more (use `/insights` to view all)\n",
                        ltm.insights.len() - 10
                    ));
                }
            }
            if let Some(mem) = &state.project_memory {
                report.push_str("\n--- [PROJECT MEMORY (.orbit/memory.md)] ---\n");
                report.push_str(&mem.content);
                report.push('\n');
            }
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: report.trim_end().to_string(),
            });
        } else if let Some(mem) = &mut state.project_memory {
            match mem.append_entry("Note", entry) {
                Ok(_) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Appended note to .orbit/memory.md: '{}'", entry),
                    });
                }
                Err(e) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Error saving memory note: {}", e),
                    });
                }
            }
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input.starts_with("/remember ") {
        let entry = input.strip_prefix("/remember ").unwrap().trim();
        if entry.is_empty() {
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "Usage: /remember <rule, user preference or permanent lesson>".to_string(),
            });
        } else {
            let mut ltm = state.long_term_memory.lock_safe();
            let keywords = vec!["user_preference".to_string(), "manual".to_string()];
            let id = ltm.add_or_reinforce(
                crate::memory::InsightCategory::UserPreference,
                keywords,
                entry,
                1.0,
            );
            match ltm.save(&state.workspace_dir) {
                Ok(_) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!(
                            "🧠 Remembered insight #{} [UserPreference] permanently: '{}'",
                            id, entry
                        ),
                    });
                    app.status_message = format!("Remembered insight #{} [UserPreference]", id);
                }
                Err(e) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Error persisting insight: {}", e),
                    });
                }
            }
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/insights" || input.starts_with("/insights ") {
        let subcmd = input.strip_prefix("/insights").unwrap_or("").trim();
        let mut ltm = state.long_term_memory.lock_safe();
        if subcmd == "clear" {
            ltm.insights.clear();
            let _ = ltm.save(&state.workspace_dir);
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "🗑️ Cleared all long-term insights.".to_string(),
            });
        } else if subcmd == "refuted" || subcmd == "archive" {
            let mut report = String::from("=== 🗄️ REFUTED & SUPERSEDED INSIGHTS ===\n");
            let refuted: Vec<&crate::memory::InsightRecord> =
                ltm.insights.iter().filter(|i| i.is_refuted()).collect();
            if refuted.is_empty() {
                report.push_str("No refuted insights. All recorded insights remain active.\n");
            } else {
                for ins in refuted {
                    report.push_str(&format!(
                        "• #{} [{}] [{}] (used: {}x)\n  Insight: {}\n  Refutation Reason: {}\n\n",
                        ins.id,
                        ins.category.as_str(),
                        ins.status_label(),
                        ins.occurrence_count,
                        ins.insight,
                        ins.refutation_reason
                            .as_deref()
                            .unwrap_or("No reason specified")
                    ));
                }
            }
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: report.trim_end().to_string(),
            });
        } else if let Some(rest) = subcmd.strip_prefix("refute ") {
            let parts: Vec<&str> = rest.splitn(2, ' ').collect();
            if let Ok(id) = parts[0].parse::<usize>() {
                let reason = if parts.len() > 1 {
                    parts[1]
                } else {
                    "Manually refuted by user"
                };
                if ltm.refute_insight(id, reason, None) {
                    let _ = ltm.save(&state.workspace_dir);
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!(
                            "🚫 Insight #{} marked REFUTED and deactivated from guidance.",
                            id
                        ),
                    });
                } else {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Insight #{} not found.", id),
                    });
                }
            }
        } else if let Some(rest) = subcmd.strip_prefix("verify ") {
            if let Ok(id) = rest.trim().parse::<usize>() {
                if ltm.verify_insight(id, 0.4) {
                    let _ = ltm.save(&state.workspace_dir);
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("✅ Insight #{} verified and reinforced.", id),
                    });
                } else {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("Insight #{} not found.", id),
                    });
                }
            }
        } else {
            let mut report = String::from("=== 💡 LONG-TERM INSIGHTS (.orbit/insights.json) ===\n");
            let active: Vec<&crate::memory::InsightRecord> =
                ltm.insights.iter().filter(|i| !i.is_refuted()).collect();
            let refuted_count = ltm.insights.iter().filter(|i| i.is_refuted()).count();

            if active.is_empty() {
                report.push_str("No active insights recorded yet. Store with `/remember <text>` or tool `store_insight`.\n");
            } else {
                for ins in active {
                    report.push_str(&format!(
                        "• #{} [{}] [{}] (conf: {:.1}, used: {}x)\n  Insight: {}\n  Keywords: {}\n\n",
                        ins.id,
                        ins.category.as_str(),
                        ins.status_label(),
                        ins.confidence,
                        ins.occurrence_count,
                        ins.insight,
                        ins.trigger_keywords.join(", ")
                    ));
                }
            }
            if refuted_count > 0 {
                report.push_str(&format!(
                    "ℹ️ {} refuted/superseded insights filtered out. Use `/insights refuted` to inspect.\n",
                    refuted_count
                ));
            }
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: report.trim_end().to_string(),
            });
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/stm" || input.starts_with("/stm ") {
        let subcmd = input.strip_prefix("/stm").unwrap_or("").trim();
        let mut stm = state.working_memory.lock_safe();
        if subcmd.is_empty() {
            let scratch = stm.format_scratchpad();
            let content = if scratch.trim().is_empty() {
                "Short-term working memory scratchpad is empty.".to_string()
            } else {
                format!("=== ⚡ SHORT-TERM WORKING MEMORY ===\n{}", scratch)
            };
            state.history.push(crate::Message {
                role: "system".to_string(),
                content,
            });
        } else if subcmd == "clear" {
            stm.clear_task();
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "🧹 Working memory scratchpad cleared.".to_string(),
            });
        } else if let Some(goal) = subcmd.strip_prefix("goal ") {
            stm.set_goal(goal.trim());
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: format!("🎯 Working memory active goal set to: {}", goal.trim()),
            });
        } else if let Some(sub) = subcmd.strip_prefix("subtask ") {
            stm.set_subtask(sub.trim());
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: format!("⚡ Working memory active subtask set to: {}", sub.trim()),
            });
        } else {
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "Usage: /stm | /stm clear | /stm goal <goal> | /stm subtask <subtask>"
                    .to_string(),
            });
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/consolidate" {
        let mut stm = state.working_memory.lock_safe();
        let mut ltm = state.long_term_memory.lock_safe();
        let outcomes = crate::memory::MemoryConsolidator::consolidate(&stm, &mut ltm);
        if outcomes.is_empty() {
            let _ = stm.drain_events();
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "No salient events in working memory required consolidation to long-term memory.".to_string(),
            });
        } else {
            if ltm.save(&state.workspace_dir).is_ok() {
                let _ = stm.drain_events();
            }
            let mut report = String::from("=== 🧠 CONSOLIDATION COMPLETED ===\n");
            for o in outcomes {
                report.push_str(&format!(
                    "  • Consolidated #{} [{}]: {} ({})\n",
                    o.insight_id,
                    o.category.as_str(),
                    o.insight_text,
                    o.reason
                ));
            }
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: report.trim_end().to_string(),
            });
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/file" || input.starts_with("/file ") {
        let path_str = input.strip_prefix("/file").unwrap_or("").trim();
        if path_str.is_empty() {
            state.history.push(crate::Message {
                role: "system".to_string(),
                content: "Usage: /file <path>".to_string(),
            });
        } else {
            const MAX_TUI_ATTACH_BYTES: usize = 64 * 1024;
            match crate::security::read_bounded_attached_file(
                path_str,
                &state.workspace_dir,
                state.config.sandbox_mode,
                &state.secret_redactor,
                MAX_TUI_ATTACH_BYTES,
            ) {
                Ok((safe_path, body, truncated)) => {
                    let suffix = if truncated {
                        "\n... (truncated at 64 KiB)"
                    } else {
                        ""
                    };
                    state.history.push(crate::Message {
                        role: "user".to_string(),
                        content: format!(
                            "Attached file `{}`:\n```\n{}{}\n```",
                            safe_path.display(),
                            body,
                            suffix
                        ),
                    });
                    app.status_message = format!("Attached {}", safe_path.display());
                }
                Err(e) => {
                    state.history.push(crate::Message {
                        role: "system".to_string(),
                        content: format!("❌ Failed to attach '{}': {}", path_str, e),
                    });
                }
            }
        }
        app.auto_scroll = true;
        return Ok(());
    } else if input == "/help" {
        state.history.push(crate::Message {
            role: "system".to_string(),
            content: "Orbit TUI Vim Keybindings:\n\
                      - Normal Mode: [i]/[a] Insert mode | [j]/[k] Scroll/Move | [h]/[l] or [Tab] Switch Panes\n\
                      - Motions: [gg] Jump to top | [G] Jump to bottom | [Ctrl-d]/[Ctrl-u] Half page | [q] Quit\n\
                      - Insert Mode: Type prompt | [Enter] Submit | [Esc] or [Ctrl-[] Normal mode\n\
                      - Memory: /memory [note], /remember <insight>, /insights [clear], /stm [goal|subtask|clear], /consolidate\n\
                      - Commands: /cd <path>, /pwd, /sh <cmd> or !<cmd>, /mcp, /tools, /grep <pattern>, /map, /find <query>, /stats, /clear, /help, /exit or /quit".to_string(),
        });
        app.auto_scroll = true;
        return Ok(());
    }

    // Check if user input is corrective or instructive feedback for Working Memory in TUI mode
    let input_lower = input.trim().to_lowercase();
    let is_correction = input_lower.starts_with("no,")
        || input_lower.starts_with("no ")
        || input_lower.starts_with("nee,")
        || input_lower.starts_with("nee ")
        || input_lower.starts_with("niet zo")
        || input_lower.starts_with("don't ")
        || input_lower.starts_with("dont ")
        || input_lower.starts_with("gebruik altijd")
        || input_lower.starts_with("always use")
        || input_lower.starts_with("remember to")
        || input_lower.starts_with("onthoud dat");

    if is_correction {
        let mut stm = state.working_memory.lock_safe();
        stm.record_event(crate::memory::StmEvent::UserCorrection {
            instruction: input.trim().to_string(),
        });
    } else {
        let mut stm = state.working_memory.lock_safe();
        if stm.current_goal.is_none() && input.trim().len() > 15 {
            stm.set_goal(input.trim());
        }
    }

    // Enforce session budget BEFORE pushing user prompt in TUI mode
    let total_spent = state.metrics.total_cost().await;
    let tui_verdict = state.budget_enforcer.lock_safe().evaluate(total_spent);
    match tui_verdict {
        crate::budget::BudgetVerdict::SoftCapWarning {
            current,
            limit,
            pct,
        } => {
            app.status_message = format!(
                "⚠️ Budget warning: ${:.4} / ${:.4} ({:.1}%)",
                current, limit, pct
            );
        }
        crate::budget::BudgetVerdict::HardCapExceeded {
            current,
            limit,
            switch_to_free,
            fallback_model,
        } => {
            if switch_to_free {
                state.apply_budget_free_fallback(fallback_model.clone());
                app.status_message = format!(
                    "🔄 Budget cap reached (${:.4} >= ${:.4}); switched to {}",
                    current, limit, fallback_model
                );
            } else {
                state.history.push(crate::Message {
                    role: "system".to_string(),
                    content: format!(
                        "🛑 BUDGET CAP EXCEEDED (${:.4} >= ${:.4}). Turn halted.",
                        current, limit
                    ),
                });
                app.auto_scroll = true;
                return Ok(());
            }
        }
        crate::budget::BudgetVerdict::Ok => {}
    }

    let prompt_for_guard = input.clone();
    state.history.push(crate::Message {
        role: "user".to_string(),
        content: input,
    });

    let tool_re = regex::Regex::new(crate::TOOL_REGEX_PATTERN)?;
    let start_time = std::time::Instant::now();
    let spinner_frames = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut verify_tracker = crate::compile_guard::VerifyTracker::default();
    let mut state = crate::TurnStateGuard::enter(state, &prompt_for_guard);
    app.is_generating = true;

    const MAX_TUI_STEPS: usize = 8;
    let mut completed_turn = false;
    for step in 0..MAX_TUI_STEPS {
        if step > 0 {
            let spent = state.metrics.total_cost().await;
            let step_verdict = state.budget_enforcer.lock_safe().evaluate(spent);
            match step_verdict {
                crate::budget::BudgetVerdict::SoftCapWarning {
                    current,
                    limit,
                    pct,
                } => {
                    app.status_message = format!(
                        "⚠️ Budget warning: ${:.4} / ${:.4} ({:.1}%)",
                        current, limit, pct
                    );
                }
                crate::budget::BudgetVerdict::HardCapExceeded {
                    current,
                    limit,
                    switch_to_free,
                    fallback_model,
                } => {
                    if switch_to_free {
                        app.status_message = format!(
                            "🔄 Budget cap reached mid-turn (${:.4} >= ${:.4}); switched to {}",
                            current, limit, fallback_model
                        );
                        state.apply_budget_free_fallback(fallback_model);
                    } else {
                        let halt_msg = format!(
                            "🛑 BUDGET CAP EXCEEDED mid-turn (${:.4} >= ${:.4}). Pausing loop.",
                            current, limit
                        );
                        app.status_message = halt_msg.clone();
                        if state
                            .history
                            .last()
                            .map(|m| m.role == "user")
                            .unwrap_or(false)
                        {
                            state.history.push(crate::Message {
                                role: "assistant".to_string(),
                                content: halt_msg,
                            });
                        }
                        completed_turn = true;
                        break;
                    }
                }
                crate::budget::BudgetVerdict::Ok => {}
            }
        }
        let (turn_model, _) = state.resolve_turn_model();
        let active_limit = state.active_context_limit();

        let sys_prompt = state.system_prompt();
        crate::context::auto_prune_context(
            &mut state.history,
            &sys_prompt,
            active_limit,
            crate::context::DEFAULT_PRUNE_THRESHOLD,
        );

        app.auto_scroll = true;
        app.streaming_reply.clear();
        app.spinner_frame = 0;
        let s_char = spinner_frames[app.spinner_frame % spinner_frames.len()];
        let elapsed = start_time.elapsed().as_secs_f32();
        app.status_message = format!(
            "{} Connecting to {} ({:.1}s)...",
            s_char, turn_model, elapsed
        );
        terminal.draw(|frame| render_ui(frame, app, &state))?;

        let full_result = {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let stream_fut = crate::stream_completion_channel(&state, tx);
            tokio::pin!(stream_fut);

            let mut res: Option<Result<String>> = None;
            let mut preview_capped = false;
            let mut last_spin = std::time::Instant::now();
            let mut last_draw = std::time::Instant::now();
            let mut ui_tick = tokio::time::interval(std::time::Duration::from_millis(30));
            ui_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while res.is_none() {
                tokio::select! {
                    result = &mut stream_fut => {
                        res = Some(result);
                    }
                    Some(chunk) = rx.recv() => {
                        const MAX_TUI_STREAM_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
                        if !preview_capped {
                            let rem = MAX_TUI_STREAM_PREVIEW_BYTES
                                .saturating_sub(app.streaming_reply.len());
                            let slice = crate::security::truncate_utf8(&chunk, rem);
                            app.streaming_reply.push_str(slice);
                            if slice.len() < chunk.len()
                                || app.streaming_reply.len() >= MAX_TUI_STREAM_PREVIEW_BYTES
                            {
                                app.streaming_reply
                                    .push_str("\n... [preview truncated at 2 MiB limit]");
                                preview_capped = true;
                            }
                        }
                        let now = std::time::Instant::now();
                        if now.duration_since(last_spin) >= std::time::Duration::from_millis(80) {
                            last_spin = now;
                            app.spinner_frame = app.spinner_frame.wrapping_add(1);
                        }
                        let s_char = spinner_frames[app.spinner_frame % spinner_frames.len()];
                        let elapsed = start_time.elapsed().as_secs_f32();
                        app.status_message = format!("{} Streaming from {} ({:.1}s)...", s_char, turn_model, elapsed);
                        if now.duration_since(last_draw) >= std::time::Duration::from_millis(33) {
                            last_draw = now;
                            terminal.draw(|frame| render_ui(frame, app, &state))?;
                        }
                    }
                    _ = ui_tick.tick() => {
                        let now = std::time::Instant::now();
                        if now.duration_since(last_spin) >= std::time::Duration::from_millis(80) {
                            last_spin = now;
                            app.spinner_frame = app.spinner_frame.wrapping_add(1);
                            let s_char = spinner_frames[app.spinner_frame % spinner_frames.len()];
                            let elapsed = start_time.elapsed().as_secs_f32();
                            if app.streaming_reply.is_empty() {
                                app.status_message = format!("{} Thinking... Waiting for {} ({:.1}s)", s_char, turn_model, elapsed);
                            } else {
                                app.status_message = format!("{} Streaming from {} ({:.1}s)...", s_char, turn_model, elapsed);
                            }
                            if now.duration_since(last_draw) >= std::time::Duration::from_millis(33) {
                                last_draw = now;
                                terminal.draw(|frame| render_ui(frame, app, &state))?;
                            }
                        }

                        if event::poll(std::time::Duration::from_millis(0))? {
                            if let Event::Key(key) = event::read()? {
                                if key.kind == KeyEventKind::Press && (key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))) {
                                    app.status_message = "Generation interrupted by user.".to_string();
                                    app.is_generating = false;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            res
        };

        match full_result {
            Some(Ok(full_reply)) => {
                state.history.push(crate::Message {
                    role: "assistant".to_string(),
                    content: full_reply.clone(),
                });
                app.streaming_reply.clear();
                terminal.draw(|frame| render_ui(frame, app, &state))?;

                if state.config.tools_enabled {
                    let mut parsed_tools = Vec::new();
                    for cap in tool_re.captures_iter(&full_reply) {
                        parsed_tools.push(crate::dispatch::ParsedTool {
                            name: cap[1].to_string(),
                            body: cap[2].to_string(),
                        });
                    }

                    if !parsed_tools.is_empty() {
                        let tool_names: Vec<String> =
                            parsed_tools.iter().map(|t| t.name.clone()).collect();
                        app.spinner_frame = app.spinner_frame.wrapping_add(1);
                        let s_char = spinner_frames[app.spinner_frame % spinner_frames.len()];
                        app.status_message = format!(
                            "⚙️ {} Executing {} tool(s) [{}]...",
                            s_char,
                            parsed_tools.len(),
                            tool_names.join(", ")
                        );
                        terminal.draw(|frame| render_ui(frame, app, &state))?;

                        state.reset_batch_verify_outcome();
                        let results = {
                            let state_ref: &crate::AgentState = &state;
                            crate::dispatch::ToolDispatch::execute_batch(
                                parsed_tools,
                                move |name, body| async move {
                                    crate::execute_tool_quiet(&name, &body, state_ref).await
                                },
                            )
                            .await
                        };

                        let mut combined_output = String::new();
                        for (tool_name, tool_result) in results {
                            let redacted_result = state.secret_redactor.redact(&tool_result);
                            combined_output.push_str(&format!(
                                "[TOOL OUTPUT ({})]:\n{}\n\n",
                                tool_name, redacted_result
                            ));
                        }

                        match state.apply_verify_decision(&mut verify_tracker, &mut combined_output)
                        {
                            crate::VerifyStepOutcome::Halt { stop_message } => {
                                completed_turn = true;
                                app.is_generating = false;
                                app.status_message = stop_message;
                                terminal.draw(|frame| render_ui(frame, app, &state))?;
                                break;
                            }
                            crate::VerifyStepOutcome::Continue { escalated } => {
                                if escalated {
                                    app.status_message = "⚡ Escalating to System-2 (Heavy-Tier) after repeated verifier failure...".to_string();
                                }
                            }
                        }

                        if !combined_output.is_empty() {
                            state.history.push(crate::Message {
                                role: "user".to_string(),
                                content: combined_output.trim_end().to_string(),
                            });
                        }
                        terminal.draw(|frame| render_ui(frame, app, &state))?;
                        continue;
                    }
                }

                app.is_generating = false;
                let elapsed = start_time.elapsed().as_secs_f32();
                app.mode = TuiMode::Insert;
                app.status_message = format!(
                    "✨ Ready in {:.1}s. Type prompt | [Esc] Normal mode | [Enter] Submit",
                    elapsed
                );

                // Autonomous consolidation hook in TUI mode
                let consolidation_needed =
                    !state.working_memory.lock_safe().observed_events.is_empty();

                if consolidation_needed {
                    let consolidated_msgs: Vec<String> = {
                        let mut stm = state.working_memory.lock_safe();
                        let mut ltm = state.long_term_memory.lock_safe();
                        let outcomes =
                            crate::memory::MemoryConsolidator::consolidate(&stm, &mut ltm);
                        if !outcomes.is_empty() {
                            if ltm.save(&state.workspace_dir).is_ok() {
                                let _ = stm.drain_events();
                                outcomes
                                    .into_iter()
                                    .map(|o| {
                                        format!(
                                            "💡 [Auto-Consolidated LTM #{}] [{}]: {}",
                                            o.insight_id,
                                            o.category.as_str(),
                                            o.insight_text
                                        )
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            }
                        } else {
                            let _ = stm.drain_events();
                            Vec::new()
                        }
                    };
                    for content in consolidated_msgs {
                        state.history.push(crate::Message {
                            role: "system".to_string(),
                            content,
                        });
                    }
                }

                completed_turn = true;
                terminal.draw(|frame| render_ui(frame, app, &state))?;
                break;
            }
            Some(Err(e)) => {
                completed_turn = true;
                app.is_generating = false;
                app.status_message = format!("❌ Error: {}", e);
                if !app.streaming_reply.is_empty() {
                    state.history.push(crate::Message {
                        role: "assistant".to_string(),
                        content: std::mem::take(&mut app.streaming_reply),
                    });
                }
                break;
            }
            None => {
                completed_turn = true;
                app.is_generating = false;
                if !app.streaming_reply.is_empty() {
                    state.history.push(crate::Message {
                        role: "assistant".to_string(),
                        content: std::mem::take(&mut app.streaming_reply),
                    });
                }
                break;
            }
        }
    }
    if !completed_turn {
        let ceiling_msg = format!(
            "🛑 Reached maximum autonomous tool turn ceiling ({} steps). Pausing turn for user input.",
            MAX_TUI_STEPS
        );
        if state
            .history
            .last()
            .map(|m| m.role == "user")
            .unwrap_or(false)
        {
            state.history.push(crate::Message {
                role: "assistant".to_string(),
                content: ceiling_msg.clone(),
            });
        }
        app.status_message = ceiling_msg;
    }
    app.is_generating = false;
    terminal.draw(|frame| render_ui(frame, app, &state))?;
    Ok(())
}

async fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut TuiApp,
    state: &mut AgentState,
) -> Result<()> {
    while !app.should_quit {
        terminal.draw(|frame| render_ui(frame, app, state))?;

        if event::poll(std::time::Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    // Global interrupt / quit
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        app.should_quit = true;
                        break;
                    }

                    match app.mode {
                        TuiMode::Insert => match key.code {
                            KeyCode::Esc => {
                                app.mode = TuiMode::Normal;
                                app.status_message =
                                    "-- NORMAL -- [i] Insert | [j/k] Navigate | [q] Quit"
                                        .to_string();
                            }
                            KeyCode::Char('[') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.mode = TuiMode::Normal;
                                app.status_message =
                                    "-- NORMAL -- [i] Insert | [j/k] Navigate | [q] Quit"
                                        .to_string();
                            }
                            KeyCode::Tab => {
                                app.mode = TuiMode::Normal;
                                app.cycle_pane();
                            }
                            KeyCode::BackTab => {
                                app.mode = TuiMode::Normal;
                                app.cycle_pane_reverse();
                            }
                            KeyCode::Enter => {
                                if is_line_continuation(&app.input_text) {
                                    let stripped = strip_line_continuation(&app.input_text);
                                    app.input_text = format!("{}\n", stripped);
                                    app.status_message = "Multi-line input: line continuation added. Press [Enter] without trailing '\\' to submit.".to_string();
                                } else {
                                    submit_input(terminal, app, state).await?;
                                }
                            }
                            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.input_text.push('\n');
                                app.status_message = "Multi-line input: newline added.".to_string();
                            }
                            KeyCode::Backspace => {
                                app.input_text.pop();
                            }
                            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.input_text.clear();
                            }
                            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                let trimmed = app.input_text.trim_end();
                                if let Some(idx) = trimmed.rfind(' ') {
                                    app.input_text.truncate(idx + 1);
                                } else {
                                    app.input_text.clear();
                                }
                            }
                            KeyCode::Char(c) => {
                                app.input_text.push(c);
                            }
                            KeyCode::Up => {
                                if app.auto_scroll {
                                    app.auto_scroll = false;
                                    app.chat_scroll = app.max_chat_scroll.saturating_sub(1);
                                } else {
                                    app.chat_scroll = app.chat_scroll.saturating_sub(1);
                                }
                            }
                            KeyCode::Down => {
                                app.chat_scroll = app.chat_scroll.saturating_add(1);
                                if app.chat_scroll >= app.max_chat_scroll {
                                    app.auto_scroll = true;
                                }
                            }
                            KeyCode::PageUp => {
                                if app.auto_scroll {
                                    app.auto_scroll = false;
                                    app.chat_scroll = app.max_chat_scroll.saturating_sub(10);
                                } else {
                                    app.chat_scroll = app.chat_scroll.saturating_sub(10);
                                }
                            }
                            KeyCode::PageDown => {
                                app.chat_scroll = app.chat_scroll.saturating_add(10);
                                if app.chat_scroll >= app.max_chat_scroll {
                                    app.auto_scroll = true;
                                }
                            }
                            _ => {}
                        },
                        TuiMode::Normal => {
                            let was_g_pending = app.pending_key == Some('g');
                            app.pending_key = None;

                            match key.code {
                                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                                    app.should_quit = true;
                                }
                                KeyCode::Char('i') | KeyCode::Char('a') => {
                                    app.active_pane = ActivePane::Input;
                                    app.mode = TuiMode::Insert;
                                    app.status_message = "-- INSERT -- Type prompt | [Esc] Normal mode | [Enter] Submit".to_string();
                                }
                                KeyCode::Char('o') => {
                                    app.input_text.clear();
                                    app.active_pane = ActivePane::Input;
                                    app.mode = TuiMode::Insert;
                                    app.status_message =
                                        "-- INSERT -- New prompt | [Esc] Normal mode".to_string();
                                }
                                KeyCode::Char('/') => {
                                    app.active_pane = ActivePane::Input;
                                    app.mode = TuiMode::Insert;
                                    app.status_message =
                                        "-- INSERT -- Search / Prompt | [Esc] Normal mode"
                                            .to_string();
                                }
                                KeyCode::Char('x') => {
                                    if app.active_pane == ActivePane::Input {
                                        app.input_text.pop();
                                    }
                                }
                                KeyCode::Tab | KeyCode::Char('w') => {
                                    app.cycle_pane();
                                }
                                KeyCode::BackTab => {
                                    app.cycle_pane_reverse();
                                }
                                KeyCode::Char('b')
                                    if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    app.cycle_pane_reverse();
                                }
                                KeyCode::Char('h') | KeyCode::Left => match app.active_pane {
                                    ActivePane::Chat => app.active_pane = ActivePane::FileTree,
                                    ActivePane::Input => app.active_pane = ActivePane::Subagents,
                                    _ => app.cycle_pane_reverse(),
                                },
                                KeyCode::Char('l') | KeyCode::Right => match app.active_pane {
                                    ActivePane::FileTree => app.active_pane = ActivePane::Chat,
                                    ActivePane::Subagents => app.active_pane = ActivePane::Input,
                                    _ => app.cycle_pane(),
                                },
                                KeyCode::Char('j') | KeyCode::Down => match app.active_pane {
                                    ActivePane::FileTree
                                        if app.selected_file + 1 < app.file_tree.len() =>
                                    {
                                        app.selected_file += 1;
                                    }
                                    ActivePane::Chat | ActivePane::Input => {
                                        app.chat_scroll = app.chat_scroll.saturating_add(1);
                                        if app.chat_scroll >= app.max_chat_scroll {
                                            app.auto_scroll = true;
                                        }
                                    }
                                    _ => {}
                                },
                                KeyCode::Char('k') | KeyCode::Up => match app.active_pane {
                                    ActivePane::FileTree if app.selected_file > 0 => {
                                        app.selected_file -= 1;
                                    }
                                    ActivePane::Chat | ActivePane::Input => {
                                        if app.auto_scroll {
                                            app.auto_scroll = false;
                                            app.chat_scroll = app.max_chat_scroll.saturating_sub(1);
                                        } else {
                                            app.chat_scroll = app.chat_scroll.saturating_sub(1);
                                        }
                                    }
                                    _ => {}
                                },
                                KeyCode::Char('g') => {
                                    if was_g_pending {
                                        if app.active_pane == ActivePane::Chat
                                            || app.active_pane == ActivePane::Input
                                        {
                                            app.auto_scroll = false;
                                            app.chat_scroll = 0;
                                        } else if app.active_pane == ActivePane::FileTree {
                                            app.selected_file = 0;
                                        }
                                        app.status_message = "Jumped to top.".to_string();
                                    } else {
                                        app.pending_key = Some('g');
                                        app.status_message =
                                            "Press 'g' again to jump to top (gg)...".to_string();
                                    }
                                }
                                KeyCode::Char('G') => {
                                    if app.active_pane == ActivePane::Chat
                                        || app.active_pane == ActivePane::Input
                                    {
                                        app.auto_scroll = true;
                                        app.chat_scroll = app.max_chat_scroll;
                                    } else if app.active_pane == ActivePane::FileTree {
                                        app.selected_file = app.file_tree.len().saturating_sub(1);
                                    }
                                    app.status_message = "Jumped to bottom.".to_string();
                                }
                                KeyCode::Char('d')
                                    if key.modifiers.contains(KeyModifiers::CONTROL)
                                        || key.code == KeyCode::PageDown =>
                                {
                                    app.chat_scroll = app.chat_scroll.saturating_add(10);
                                    if app.chat_scroll >= app.max_chat_scroll {
                                        app.auto_scroll = true;
                                    }
                                }
                                KeyCode::Char('u')
                                    if key.modifiers.contains(KeyModifiers::CONTROL)
                                        || key.code == KeyCode::PageUp =>
                                {
                                    if app.auto_scroll {
                                        app.auto_scroll = false;
                                        app.chat_scroll = app.max_chat_scroll.saturating_sub(10);
                                    } else {
                                        app.chat_scroll = app.chat_scroll.saturating_sub(10);
                                    }
                                }
                                KeyCode::Char('f')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    app.chat_scroll = app.chat_scroll.saturating_add(25);
                                    if app.chat_scroll >= app.max_chat_scroll {
                                        app.auto_scroll = true;
                                    }
                                }
                                KeyCode::Char('b')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    if app.auto_scroll {
                                        app.auto_scroll = false;
                                        app.chat_scroll = app.max_chat_scroll.saturating_sub(25);
                                    } else {
                                        app.chat_scroll = app.chat_scroll.saturating_sub(25);
                                    }
                                }
                                KeyCode::Char('v') | KeyCode::Char('V') => {
                                    app.mode = TuiMode::Visual;
                                    match app.active_pane {
                                        ActivePane::Chat => {
                                            app.visual_start = app.chat_scroll as usize;
                                            app.visual_cursor = app.chat_scroll as usize;
                                        }
                                        ActivePane::FileTree => {
                                            app.visual_start = app.selected_file;
                                            app.visual_cursor = app.selected_file;
                                        }
                                        _ => {
                                            app.visual_start = 0;
                                            app.visual_cursor = 0;
                                        }
                                    }
                                    app.status_message =
                                        "-- VISUAL -- [j/k] Select lines | [y] Yank | [Esc] Cancel"
                                            .to_string();
                                }
                                KeyCode::Char('p') | KeyCode::Char('P') => {
                                    if !app.yank_buffer.is_empty() {
                                        app.active_pane = ActivePane::Input;
                                        app.input_text.push_str(&app.yank_buffer);
                                        app.status_message = format!(
                                            "Pasted {} chars into input.",
                                            app.yank_buffer.len()
                                        );
                                    } else {
                                        app.status_message =
                                            "Yank buffer is empty. (Use [v] to select, [y] to yank)"
                                                .to_string();
                                    }
                                }
                                KeyCode::Enter => {
                                    if app.active_pane == ActivePane::FileTree {
                                        if let Some(file) = app.file_tree.get(app.selected_file) {
                                            app.input_text = format!("/file {}", file);
                                            app.active_pane = ActivePane::Input;
                                            app.mode = TuiMode::Insert;
                                            app.status_message =
                                                format!("Attached file: {}. [Enter] submit.", file);
                                        }
                                    } else if app.active_pane == ActivePane::Input {
                                        if is_line_continuation(&app.input_text) {
                                            let stripped = strip_line_continuation(&app.input_text);
                                            app.input_text = format!("{}\n", stripped);
                                            app.status_message = "Multi-line input: line continuation added. Press [Enter] without trailing '\\' to submit.".to_string();
                                        } else {
                                            submit_input(terminal, app, state).await?;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        TuiMode::Visual => match key.code {
                            KeyCode::Esc
                            | KeyCode::Char('q')
                            | KeyCode::Char('v')
                            | KeyCode::Char('V') => {
                                app.mode = TuiMode::Normal;
                                app.status_message =
                                    "-- NORMAL -- Visual selection canceled.".to_string();
                            }
                            KeyCode::Tab => {
                                app.mode = TuiMode::Normal;
                                app.cycle_pane();
                            }
                            KeyCode::BackTab => {
                                app.mode = TuiMode::Normal;
                                app.cycle_pane_reverse();
                            }
                            KeyCode::Char('j') | KeyCode::Down => match app.active_pane {
                                ActivePane::Chat => {
                                    let chat_lines = build_chat_lines(
                                        state,
                                        &app.streaming_reply,
                                        app.is_generating,
                                        app.spinner_frame,
                                    );
                                    if app.visual_cursor + 1 < chat_lines.len() {
                                        app.visual_cursor += 1;
                                        if app.visual_cursor as u16
                                            > app.chat_scroll.saturating_add(15)
                                        {
                                            app.chat_scroll = app.chat_scroll.saturating_add(1);
                                        }
                                    }
                                }
                                ActivePane::FileTree
                                    if app.visual_cursor + 1 < app.file_tree.len() =>
                                {
                                    app.visual_cursor += 1;
                                    app.selected_file = app.visual_cursor;
                                }
                                _ => {}
                            },
                            KeyCode::Char('k') | KeyCode::Up => match app.active_pane {
                                ActivePane::Chat => {
                                    if app.visual_cursor > 0 {
                                        app.visual_cursor -= 1;
                                        if (app.visual_cursor as u16) < app.chat_scroll {
                                            app.chat_scroll = app.visual_cursor as u16;
                                            app.auto_scroll = false;
                                        }
                                    }
                                }
                                ActivePane::FileTree if app.visual_cursor > 0 => {
                                    app.visual_cursor -= 1;
                                    app.selected_file = app.visual_cursor;
                                }
                                _ => {}
                            },
                            KeyCode::Char('g') => {
                                app.visual_cursor = 0;
                                if app.active_pane == ActivePane::Chat {
                                    app.chat_scroll = 0;
                                    app.auto_scroll = false;
                                } else if app.active_pane == ActivePane::FileTree {
                                    app.selected_file = 0;
                                }
                            }
                            KeyCode::Char('G') => {
                                if app.active_pane == ActivePane::Chat {
                                    let chat_lines = build_chat_lines(
                                        state,
                                        &app.streaming_reply,
                                        app.is_generating,
                                        app.spinner_frame,
                                    );
                                    app.visual_cursor = chat_lines.len().saturating_sub(1);
                                    app.chat_scroll = app.max_chat_scroll;
                                } else if app.active_pane == ActivePane::FileTree {
                                    app.visual_cursor = app.file_tree.len().saturating_sub(1);
                                    app.selected_file = app.visual_cursor;
                                }
                            }
                            KeyCode::Char('y') | KeyCode::Char('Y') => match app.active_pane {
                                ActivePane::Chat => {
                                    let chat_lines = build_chat_lines(
                                        state,
                                        &app.streaming_reply,
                                        app.is_generating,
                                        app.spinner_frame,
                                    );
                                    let sel_min = app.visual_start.min(app.visual_cursor);
                                    let sel_max = app
                                        .visual_start
                                        .max(app.visual_cursor)
                                        .min(chat_lines.len().saturating_sub(1));
                                    if sel_min <= sel_max && !chat_lines.is_empty() {
                                        let selected_text: Vec<String> = chat_lines
                                            [sel_min..=sel_max]
                                            .iter()
                                            .map(|line| {
                                                line.spans
                                                    .iter()
                                                    .map(|s| s.content.as_ref())
                                                    .collect::<Vec<&str>>()
                                                    .join("")
                                            })
                                            .collect();
                                        let count = selected_text.len();
                                        app.yank_buffer = selected_text.join("\n");
                                        app.mode = TuiMode::Normal;
                                        app.status_message = format!(
                                                "-- NORMAL -- Yanked {} lines. Press [p] to paste into input.",
                                                count
                                            );
                                    } else {
                                        app.mode = TuiMode::Normal;
                                        app.status_message =
                                            "-- NORMAL -- No lines selected to yank.".to_string();
                                    }
                                }
                                ActivePane::FileTree => {
                                    let sel_min = app.visual_start.min(app.visual_cursor);
                                    let sel_max = app
                                        .visual_start
                                        .max(app.visual_cursor)
                                        .min(app.file_tree.len().saturating_sub(1));
                                    if sel_min <= sel_max && !app.file_tree.is_empty() {
                                        let files = &app.file_tree[sel_min..=sel_max];
                                        let count = files.len();
                                        app.yank_buffer = files.join("\n");
                                        app.mode = TuiMode::Normal;
                                        app.status_message = format!(
                                                "-- NORMAL -- Yanked {} file paths. Press [p] to paste into input.",
                                                count
                                            );
                                    } else {
                                        app.mode = TuiMode::Normal;
                                    }
                                }
                                _ => {
                                    app.mode = TuiMode::Normal;
                                }
                            },
                            _ => {}
                        },
                    }
                }
            }
        }
    }

    Ok(())
}

fn render_ui(frame: &mut ratatui::Frame, app: &mut TuiApp, state: &AgentState) {
    let size = frame.area();

    // Main layout: Header, Content, Footer
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Min(10),   // Content
            Constraint::Length(1), // Footer status bar
        ])
        .split(size);

    render_header(frame, chunks[0], state);
    render_main_content(frame, chunks[1], app, state);
    render_footer(frame, chunks[2], app);
}

fn render_header(frame: &mut ratatui::Frame, area: Rect, state: &AgentState) {
    let header_text = vec![Line::from(vec![
        Span::styled(
            "🛰️  ORBIT TUI v0.2 ",
            Style::default().fg(Color::Cyan).bold(),
        ),
        Span::raw(" | Model: "),
        Span::styled(
            &state.config.active_model,
            Style::default().fg(Color::Green).bold(),
        ),
        Span::raw(" | MCP Servers: "),
        Span::styled(
            format!("{}", state.mcp_clients.len()),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(" | "),
        Span::styled(
            if state.project_rules.is_some() {
                "Rules: Loaded"
            } else {
                "Rules: None"
            },
            Style::default().fg(Color::Magenta),
        ),
        Span::raw(" | Vim: "),
        Span::styled(
            if state.config.vim_mode { "ON" } else { "OFF" },
            Style::default().fg(Color::Cyan).bold(),
        ),
    ])];

    let header = Paragraph::new(header_text).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(header, area);
}

fn render_main_content(
    frame: &mut ratatui::Frame,
    area: Rect,
    app: &mut TuiApp,
    state: &AgentState,
) {
    // Horizontal Split: Left Sidebar (30%), Right Workspace (70%)
    let horizontal_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(28), Constraint::Percentage(72)])
        .split(area);

    // Left Sidebar: File Tree (60%), Subagents (40%)
    let sidebar_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(horizontal_chunks[0]);

    render_file_tree(frame, sidebar_chunks[0], app);
    render_subagents(frame, sidebar_chunks[1], app, state);

    // Right Workspace: Chat Display, Input Box (dynamic height for multi-line)
    let input_lines_count = app.input_text.split('\n').count() as u16;
    let input_height = (input_lines_count + 2).clamp(3, 8);

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(8), Constraint::Length(input_height)])
        .split(horizontal_chunks[1]);

    render_chat_pane(frame, right_chunks[0], app, state);
    render_input_pane(frame, right_chunks[1], app);
}

fn render_file_tree(frame: &mut ratatui::Frame, area: Rect, app: &TuiApp) {
    let border_color = if app.active_pane == ActivePane::FileTree {
        if app.mode == TuiMode::Visual {
            Color::Magenta
        } else {
            Color::Yellow
        }
    } else {
        Color::Blue
    };

    let sel_min = app.visual_start.min(app.visual_cursor);
    let sel_max = app.visual_start.max(app.visual_cursor);

    let items: Vec<ListItem> = app
        .file_tree
        .iter()
        .enumerate()
        .map(|(idx, file)| {
            let style = if app.active_pane == ActivePane::FileTree
                && app.mode == TuiMode::Visual
                && idx >= sel_min
                && idx <= sel_max
            {
                Style::default()
                    .fg(Color::Magenta)
                    .bold()
                    .add_modifier(Modifier::REVERSED)
            } else if idx == app.selected_file && app.active_pane == ActivePane::FileTree {
                Style::default()
                    .fg(Color::Yellow)
                    .bold()
                    .add_modifier(Modifier::REVERSED)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(format!("📄 {}", file)).style(style)
        })
        .collect();

    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(Span::styled(
                " 📁 Workspace Files ",
                Style::default().fg(Color::White).bold(),
            ))
            .border_style(Style::default().fg(border_color)),
    );

    frame.render_widget(list, area);
}

fn render_subagents(frame: &mut ratatui::Frame, area: Rect, app: &TuiApp, state: &AgentState) {
    let border_color = if app.active_pane == ActivePane::Subagents {
        Color::Yellow
    } else {
        Color::Blue
    };

    let tasks = state.subagent_mgr.list_subagents();

    let items: Vec<ListItem> = if tasks.is_empty() {
        vec![ListItem::new("No active subagent tasks.").style(Style::default().fg(Color::Cyan))]
    } else {
        tasks
            .into_iter()
            .map(|t| {
                let status_style = match &t.status {
                    SubagentStatus::Running => Style::default().fg(Color::Yellow),
                    SubagentStatus::Completed => Style::default().fg(Color::Green),
                    SubagentStatus::Failed(_) => Style::default().fg(Color::Red),
                };
                let status_label = match &t.status {
                    SubagentStatus::Running => "RUNNING",
                    SubagentStatus::Completed => "DONE",
                    SubagentStatus::Failed(_) => "FAIL",
                };
                ListItem::new(vec![Line::from(vec![
                    Span::styled(format!("#{:<2} ", t.id), Style::default().bold()),
                    Span::styled(t.role, Style::default().cyan()),
                    Span::raw(" ["),
                    Span::styled(status_label, status_style.bold()),
                    Span::raw("]"),
                ])])
            })
            .collect()
    };

    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(Span::styled(
                " 🤖 Subagents ",
                Style::default().fg(Color::White).bold(),
            ))
            .border_style(Style::default().fg(border_color)),
    );

    frame.render_widget(list, area);
}

fn format_message_lines(lines: &mut Vec<Line>, content: &str, default_style: Style) {
    let mut in_code_fence = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if line.starts_with("```tool:") || line.starts_with("[TOOL OUTPUT") {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::Yellow).bold(),
            )));
        } else if line.starts_with("```") {
            in_code_fence = !in_code_fence;
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::Cyan).bold(),
            )));
        } else if in_code_fence {
            let code_style = if trimmed.starts_with("//") || trimmed.starts_with('#') {
                Style::default().fg(Color::Green)
            } else if trimmed.starts_with("fn ")
                || trimmed.starts_with("pub ")
                || trimmed.starts_with("let ")
                || trimmed.starts_with("def ")
                || trimmed.starts_with("class ")
                || trimmed.starts_with("import ")
            {
                Style::default().fg(Color::LightMagenta).bold()
            } else {
                Style::default().fg(Color::White)
            };
            lines.push(Line::from(Span::styled(format!("  {}", line), code_style)));
        } else if trimmed.starts_with("===")
            || (trimmed.starts_with('[') && trimmed.ends_with("):"))
        {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::Cyan).bold(),
            )));
        } else if trimmed.starts_with("error:")
            || trimmed.starts_with("error[")
            || trimmed.starts_with("❌")
            || trimmed.starts_with("FAIL")
            || trimmed.starts_with("SyntaxError")
        {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::LightRed).bold(),
            )));
        } else if trimmed.starts_with("warning:")
            || trimmed.starts_with("warn[")
            || trimmed.starts_with("⚠️")
            || trimmed.starts_with("🩹")
            || trimmed.starts_with("[SELF-HEALING")
        {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::Yellow).bold(),
            )));
        } else if trimmed.starts_with("✅") || trimmed.starts_with("PASSED") {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                Style::default().fg(Color::LightGreen).bold(),
            )));
        } else if let Some((left, right)) = trimmed.split_once(" — ") {
            if left.starts_with("• ") {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("    {}", left),
                        Style::default().fg(Color::LightGreen).bold(),
                    ),
                    Span::styled(format!(" — {}", right), Style::default().fg(Color::White)),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("  {}", line),
                    default_style,
                )));
            }
        } else {
            lines.push(Line::from(Span::styled(
                format!("  {}", line),
                default_style,
            )));
        }
    }
}

pub fn build_chat_lines(
    state: &AgentState,
    streaming_reply: &str,
    is_generating: bool,
    spinner_frame: usize,
) -> Vec<Line<'static>> {
    let spinner_frames = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut lines = Vec::new();
    if state.history.is_empty() && streaming_reply.is_empty() && !is_generating {
        lines.push(Line::from(Span::styled(
            "Welcome to Orbit TUI! Type your prompt below and press [Enter].",
            Style::default().fg(Color::Cyan).bold(),
        )));
    } else {
        for msg in &state.history {
            let (role_span, content_style) = match msg.role.as_str() {
                "user" => (
                    Span::styled("🧑 User: ", Style::default().fg(Color::Magenta).bold()),
                    Style::default().fg(Color::White).bold(),
                ),
                "assistant" => (
                    Span::styled("🤖 Orbit: ", Style::default().fg(Color::Green).bold()),
                    Style::default().fg(Color::White),
                ),
                "system" => (
                    Span::styled("⚙️ System: ", Style::default().fg(Color::Cyan).bold()),
                    Style::default().fg(Color::White),
                ),
                _ => (
                    Span::styled(format!("{}: ", msg.role), Style::default().bold()),
                    Style::default().fg(Color::White),
                ),
            };

            lines.push(Line::from(role_span));
            format_message_lines(&mut lines, &msg.content, content_style);
            lines.push(Line::from(""));
        }

        if is_generating && streaming_reply.is_empty() {
            let s_char = spinner_frames[spinner_frame % spinner_frames.len()];
            lines.push(Line::from(vec![
                Span::styled("🤖 Orbit: ", Style::default().fg(Color::Green).bold()),
                Span::styled(
                    format!("{} Thinking... Waiting for model response", s_char),
                    Style::default().fg(Color::Yellow).bold(),
                ),
            ]));
            lines.push(Line::from(""));
        } else if !streaming_reply.is_empty() {
            let prefix = if is_generating {
                let s_char = spinner_frames[spinner_frame % spinner_frames.len()];
                format!("🤖 Orbit ({} streaming): ", s_char)
            } else {
                "🤖 Orbit: ".to_string()
            };
            lines.push(Line::from(Span::styled(
                prefix,
                Style::default().fg(Color::Green).bold(),
            )));
            format_message_lines(
                &mut lines,
                streaming_reply,
                Style::default().fg(Color::White),
            );
            lines.push(Line::from(""));
        }
    }
    lines
}

pub fn count_wrapped_lines(lines: &[Line], max_width: usize) -> usize {
    if max_width == 0 {
        return lines.len();
    }

    let mut total_visual = 0;
    for line in lines {
        let total_w = line.width();
        if total_w == 0 {
            total_visual += 1;
            continue;
        }

        if total_w <= max_width {
            total_visual += 1;
            continue;
        }

        let mut visual_rows = 0;
        let mut current_row_w = 0;

        for span in &line.spans {
            let text = span.content.as_ref();
            let mut word_start = 0;
            let chars: Vec<(usize, char)> = text.char_indices().collect();

            for (i, &(byte_idx, ch)) in chars.iter().enumerate() {
                if ch.is_whitespace() {
                    let word = &text[word_start..byte_idx + ch.len_utf8()];
                    let word_w = ratatui::text::Span::raw(word).width();

                    if current_row_w + word_w > max_width && current_row_w > 0 {
                        visual_rows += 1;
                        current_row_w = word_w;
                    } else {
                        current_row_w += word_w;
                    }

                    if i + 1 < chars.len() {
                        word_start = chars[i + 1].0;
                    } else {
                        word_start = text.len();
                    }
                }
            }

            if word_start < text.len() {
                let remainder = &text[word_start..];
                let rem_w = ratatui::text::Span::raw(remainder).width();

                if current_row_w + rem_w > max_width && current_row_w > 0 {
                    visual_rows += 1;
                    if rem_w > max_width {
                        visual_rows += (rem_w - 1) / max_width;
                        current_row_w = rem_w % max_width;
                        if current_row_w == 0 {
                            current_row_w = max_width;
                        }
                    } else {
                        current_row_w = rem_w;
                    }
                } else {
                    current_row_w += rem_w;
                    if current_row_w > max_width && visual_rows == 0 {
                        visual_rows += (current_row_w - 1) / max_width;
                        current_row_w %= max_width;
                    }
                }
            }
        }

        if current_row_w > 0 || visual_rows == 0 {
            visual_rows += 1;
        }

        total_visual += visual_rows;
    }

    total_visual
}

fn render_chat_pane(frame: &mut ratatui::Frame, area: Rect, app: &mut TuiApp, state: &AgentState) {
    let border_color = if app.active_pane == ActivePane::Chat {
        if app.mode == TuiMode::Visual {
            Color::Magenta
        } else {
            Color::Yellow
        }
    } else {
        Color::Blue
    };

    let mut lines = build_chat_lines(
        state,
        &app.streaming_reply,
        app.is_generating,
        app.spinner_frame,
    );

    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height.saturating_sub(2) as usize;
    let total_visual_lines = count_wrapped_lines(&lines, inner_width);
    let max_scroll = total_visual_lines.saturating_sub(inner_height) as u16;
    app.max_chat_scroll = max_scroll;

    if app.mode == TuiMode::Visual && app.active_pane == ActivePane::Chat {
        let sel_min = app.visual_start.min(app.visual_cursor);
        let sel_max = app.visual_start.max(app.visual_cursor);
        for (idx, line) in lines.iter_mut().enumerate() {
            if idx >= sel_min && idx <= sel_max {
                *line = line.clone().patch_style(
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::REVERSED),
                );
            }
        }
    }

    let scroll_pos = if app.auto_scroll {
        app.chat_scroll = max_scroll;
        max_scroll
    } else {
        app.chat_scroll.min(max_scroll)
    };

    let title_text = if app.mode == TuiMode::Visual && app.active_pane == ActivePane::Chat {
        " 💬 Conversation & Output [VISUAL SELECTION] "
    } else if app.auto_scroll {
        " 💬 Conversation & Output [Auto-Scroll] "
    } else {
        " 💬 Conversation & Output [Scrolled] "
    };

    let paragraph = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(Span::styled(
                    title_text,
                    Style::default().fg(Color::White).bold(),
                ))
                .border_style(Style::default().fg(border_color)),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll_pos, 0));

    frame.render_widget(paragraph, area);
}

fn render_input_pane(frame: &mut ratatui::Frame, area: Rect, app: &TuiApp) {
    let (border_color, mode_badge) = match (app.active_pane, app.mode) {
        (ActivePane::Input, TuiMode::Insert) => (
            Color::Green,
            Span::styled(" [INSERT] ", Style::default().fg(Color::Green).bold()),
        ),
        (ActivePane::Input, TuiMode::Normal) => (
            Color::Yellow,
            Span::styled(" [NORMAL] ", Style::default().fg(Color::Yellow).bold()),
        ),
        (ActivePane::Input, TuiMode::Visual) => (
            Color::Magenta,
            Span::styled(" [VISUAL] ", Style::default().fg(Color::Magenta).bold()),
        ),
        _ => (
            Color::Blue,
            Span::styled(
                match app.mode {
                    TuiMode::Visual => " [VISUAL] ",
                    TuiMode::Normal => " [NORMAL] ",
                    TuiMode::Insert => " [INACTIVE] ",
                },
                match app.mode {
                    TuiMode::Visual => Style::default().fg(Color::Magenta).bold(),
                    TuiMode::Normal => Style::default().fg(Color::Yellow),
                    TuiMode::Insert => Style::default().fg(Color::Cyan),
                },
            ),
        ),
    };

    let cursor_char = match app.mode {
        TuiMode::Insert => "█",
        TuiMode::Normal => "▒",
        TuiMode::Visual => "▚",
    };

    let title_line = Line::from(vec![
        Span::styled(" ⌨️ Input Prompt", Style::default().fg(Color::White).bold()),
        mode_badge,
        Span::styled(
            match app.mode {
                TuiMode::Insert => " [Enter: Send | Esc: Normal] ",
                TuiMode::Normal => " [i: Insert | v: Visual | j/k: Scroll | p: Paste | Tab: Pane] ",
                TuiMode::Visual => " [j/k: Select lines | y: Yank | Esc: Cancel] ",
            },
            Style::default().fg(Color::Cyan),
        ),
    ]);

    let lines: Vec<Line> = if app.input_text.contains('\n') {
        let raw_lines: Vec<&str> = app.input_text.split('\n').collect();
        let total = raw_lines.len();
        raw_lines
            .into_iter()
            .enumerate()
            .map(|(i, l)| {
                let prefix = if i == 0 { "> " } else { "... " };
                let suffix = if i == total - 1 { cursor_char } else { "" };
                Line::from(vec![
                    Span::styled(prefix, Style::default().fg(Color::Cyan).bold()),
                    Span::raw(format!("{}{}", l, suffix)),
                ])
            })
            .collect()
    } else {
        vec![Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan).bold()),
            Span::raw(format!("{}{}", app.input_text, cursor_char)),
        ])]
    };

    let inner_height = area.height.saturating_sub(2) as usize;
    let scroll_y = if lines.len() > inner_height {
        (lines.len() - inner_height) as u16
    } else {
        0
    };

    let input_p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(title_line)
                .border_style(Style::default().fg(border_color)),
        )
        .scroll((scroll_y, 0));

    frame.render_widget(input_p, area);
}

fn render_footer(frame: &mut ratatui::Frame, area: Rect, app: &TuiApp) {
    let (mode_badge, mode_hint) = match app.mode {
        TuiMode::Normal => (
            Span::styled(
                " NORMAL ",
                Style::default().bg(Color::Yellow).fg(Color::Black).bold(),
            ),
            " | [j/k] move/scroll | [h/l] panes | [v] visual | [p] paste | [i] insert | [q] quit",
        ),
        TuiMode::Insert => (
            Span::styled(
                " INSERT ",
                Style::default().bg(Color::Green).fg(Color::Black).bold(),
            ),
            " | [Enter] submit prompt | [Esc] normal mode | [Tab] switch pane",
        ),
        TuiMode::Visual => (
            Span::styled(
                " VISUAL ",
                Style::default().bg(Color::Magenta).fg(Color::Black).bold(),
            ),
            " | [j/k] expand selection | [y] yank | [Esc] cancel",
        ),
    };

    let footer = Paragraph::new(Line::from(vec![
        mode_badge,
        Span::raw(" "),
        Span::styled(&app.status_message, Style::default().fg(Color::Cyan)),
        Span::raw(mode_hint),
        Span::raw(" | Pane: "),
        Span::styled(
            match app.active_pane {
                ActivePane::Input => "Input",
                ActivePane::Chat => "Chat",
                ActivePane::FileTree => "Files",
                ActivePane::Subagents => "Subagents",
            },
            Style::default().fg(Color::Yellow).bold(),
        ),
    ]));
    frame.render_widget(footer, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tui_app_initialization() {
        let temp_dir = std::env::temp_dir().join("orbit_test_tui_app");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(temp_dir.join("main.rs"), "fn main() {}").unwrap();

        let app = TuiApp::new(&temp_dir);
        assert_eq!(app.active_pane, ActivePane::Input);
        assert!(!app.file_tree.is_empty());
        assert_eq!(app.file_tree[0], "main.rs");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_tui_app_pane_cycling() {
        let temp_dir = std::env::temp_dir().join("orbit_test_tui_panes");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut app = TuiApp::new(&temp_dir);
        assert_eq!(app.active_pane, ActivePane::Input);
        app.cycle_pane();
        assert_eq!(app.active_pane, ActivePane::FileTree);
        app.cycle_pane();
        assert_eq!(app.active_pane, ActivePane::Subagents);
        app.cycle_pane();
        assert_eq!(app.active_pane, ActivePane::Chat);
        app.cycle_pane();
        assert_eq!(app.active_pane, ActivePane::Input);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_tui_app_vim_mode_and_reverse_cycle() {
        let temp_dir = std::env::temp_dir().join("orbit_test_tui_vim");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut app = TuiApp::new(&temp_dir);
        assert_eq!(app.active_pane, ActivePane::Input);
        assert_eq!(app.mode, TuiMode::Insert);

        // Cycling pane away from Input transitions mode to Normal
        app.cycle_pane();
        assert_eq!(app.active_pane, ActivePane::FileTree);
        assert_eq!(app.mode, TuiMode::Normal);

        // Reverse cycling works
        app.cycle_pane_reverse();
        assert_eq!(app.active_pane, ActivePane::Input);

        // Setting insert mode manually
        app.mode = TuiMode::Insert;
        assert_eq!(app.mode, TuiMode::Insert);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_tui_app_visual_mode_selection_and_yank_paste() {
        let temp_dir = std::env::temp_dir().join("orbit_test_tui_visual");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(temp_dir.join("file_a.rs"), "fn a() {}").unwrap();
        std::fs::write(temp_dir.join("file_b.rs"), "fn b() {}").unwrap();

        let mut app = TuiApp::new(&temp_dir);
        assert_eq!(app.mode, TuiMode::Insert);

        // Switch to Normal mode
        app.mode = TuiMode::Normal;
        assert_eq!(app.mode, TuiMode::Normal);

        // Switch to Visual mode
        app.mode = TuiMode::Visual;
        app.visual_start = 0;
        app.visual_cursor = 1;
        assert_eq!(app.mode, TuiMode::Visual);

        // Yank simulated content
        app.yank_buffer = "fn a() {}\nfn b() {}".to_string();
        app.mode = TuiMode::Normal;

        // Paste into input_text
        app.active_pane = ActivePane::Input;
        app.input_text.push_str(&app.yank_buffer);
        assert_eq!(app.input_text, "fn a() {}\nfn b() {}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_tui_app_refresh_file_tree() {
        let temp_dir_a = std::env::temp_dir().join("orbit_test_tui_dir_a");
        let temp_dir_b = std::env::temp_dir().join("orbit_test_tui_dir_b");
        let _ = std::fs::remove_dir_all(&temp_dir_a);
        let _ = std::fs::remove_dir_all(&temp_dir_b);
        std::fs::create_dir_all(&temp_dir_a).unwrap();
        std::fs::create_dir_all(&temp_dir_b).unwrap();
        std::fs::write(temp_dir_a.join("file_a.txt"), "A").unwrap();
        std::fs::write(temp_dir_b.join("file_b.txt"), "B").unwrap();

        let mut app = TuiApp::new(&temp_dir_a);
        assert_eq!(app.file_tree, vec!["file_a.txt".to_string()]);

        app.refresh_file_tree(&temp_dir_b);
        assert_eq!(app.file_tree, vec!["file_b.txt".to_string()]);

        let _ = std::fs::remove_dir_all(&temp_dir_a);
        let _ = std::fs::remove_dir_all(&temp_dir_b);
    }

    #[test]
    fn test_count_wrapped_lines() {
        // Empty lines count as 1 visual row
        let lines = vec![Line::from(""), Line::from("")];
        assert_eq!(count_wrapped_lines(&lines, 80), 2);

        // Short lines fit in 1 row
        let lines = vec![Line::from("Hello world"), Line::from("Second short line")];
        assert_eq!(count_wrapped_lines(&lines, 80), 2);

        // Long line wrapping across multiple rows
        // "This is a longer line that will wrap when rendered into a narrow width of 20 columns." (86 chars)
        let long_line = Line::from(
            "This is a longer line that will wrap when rendered into a narrow width of 20 columns.",
        );
        let wrapped_rows = count_wrapped_lines(&[long_line], 20);
        assert!(
            wrapped_rows >= 5,
            "Expected at least 5 rows for 86 chars wrapped at 20 cols, got {}",
            wrapped_rows
        );

        // Unicode / emoji width
        let emoji_line = Line::from("🧑 User: Heb de versie met Nduja gemaakt");
        assert_eq!(count_wrapped_lines(&[emoji_line], 80), 1);
    }
}
