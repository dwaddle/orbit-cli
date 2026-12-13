use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct McpConfig {
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct McpTool {
    pub server_name: String,
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
}

struct McpRpcState {
    stdin: tokio::process::ChildStdin,
    reader: BufReader<tokio::process::ChildStdout>,
    next_id: u64,
    line_buf: Vec<u8>,
}

pub struct McpClient {
    pub server_name: String,
    #[allow(dead_code)]
    child: Child,
    rpc: Arc<Mutex<McpRpcState>>,
}

impl McpClient {
    pub async fn spawn(server_name: &str, config: &McpServerConfig) -> Result<Self> {
        let mut cmd = Command::new(&config.command);
        cmd.args(&config.args);
        cmd.env_clear();
        for key in &["PATH", "HOME", "USER", "LANG", "SHELL", "TERM"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        cmd.kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn MCP server '{}'", server_name))?;
        let stdin = child
            .stdin
            .take()
            .context("Failed to open stdin for MCP server")?;
        let stdout = child
            .stdout
            .take()
            .context("Failed to open stdout for MCP server")?;
        let rpc = Arc::new(Mutex::new(McpRpcState {
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
            line_buf: Vec::new(),
        }));

        let client = Self {
            server_name: server_name.to_string(),
            child,
            rpc,
        };

        client.initialize().await?;
        Ok(client)
    }

    async fn send_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        // Hold a single RPC mutex across write + response read so concurrent callers
        // cannot steal each other's responses and partial lines stay in `state.line_buf`.
        let mut state = self.rpc.lock().await;
        let id = state.next_id;
        state.next_id += 1;

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        let line = format!("{}\n", serde_json::to_string(&req)?);
        state.stdin.write_all(line.as_bytes()).await?;
        state.stdin.flush().await?;

        const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow::anyhow!(
                    "MCP Timeout waiting for response to '{}' (id={}) on server '{}'",
                    method,
                    id,
                    self.server_name
                ));
            }
            let max_rem = (MAX_MCP_LINE_BYTES + 1).saturating_sub(state.line_buf.len());
            let McpRpcState {
                reader, line_buf, ..
            } = &mut *state;
            let n = tokio::time::timeout(
                remaining,
                reader.take(max_rem as u64).read_until(b'\n', line_buf),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "MCP Timeout waiting for response to '{}' (id={}) on server '{}'",
                    method,
                    id,
                    self.server_name
                )
            })??;
            if n == 0 {
                return Err(anyhow::anyhow!(
                    "MCP server '{}' closed stdout before responding to '{}' (id={})",
                    self.server_name,
                    method,
                    id
                ));
            }
            if line_buf.len() > MAX_MCP_LINE_BYTES {
                line_buf.clear();
                return Err(anyhow::anyhow!(
                    "MCP server '{}' response line exceeded {} byte limit",
                    self.server_name,
                    MAX_MCP_LINE_BYTES
                ));
            }
            if !line_buf.ends_with(b"\n") {
                continue;
            }
            let raw_buf = std::mem::take(line_buf);
            let resp_line = String::from_utf8_lossy(&raw_buf);
            let trimmed = resp_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => continue, // Skip non-JSON log noise on stdout
            };
            // Surface protocol-level JSON-RPC errors where id is null
            if resp.get("id").is_some_and(|v| v.is_null()) {
                if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                    return Err(anyhow::anyhow!("MCP Protocol Error: {}", err));
                }
            }
            // Skip server notifications, server-to-client requests, or responses for other request IDs
            if resp.get("method").is_some() || resp.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                return Err(anyhow::anyhow!("MCP Error: {}", err));
            }
            return Ok(resp.get("result").cloned().unwrap_or(json!(null)));
        }
    }

    pub async fn initialize(&self) -> Result<()> {
        let params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "orbit-cli",
                "version": "0.1.0"
            }
        });
        self.send_request("initialize", params).await?;
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let line = format!("{}\n", serde_json::to_string(&notif)?);
        let mut state = self.rpc.lock().await;
        state.stdin.write_all(line.as_bytes()).await?;
        state.stdin.flush().await?;
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<McpTool>> {
        let res = self.send_request("tools/list", json!({})).await?;
        let tools_arr = res
            .get("tools")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        let mut tools = Vec::new();
        for t in tools_arr {
            let name = t["name"].as_str().unwrap_or("").to_string();
            let description = t["description"].as_str().map(|s| s.to_string());
            let input_schema = t.get("inputSchema").cloned().unwrap_or(json!({}));
            tools.push(McpTool {
                server_name: self.server_name.clone(),
                name,
                description,
                input_schema,
            });
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: serde_json::Value) -> Result<String> {
        let params = json!({
            "name": name,
            "arguments": arguments
        });
        let res = self.send_request("tools/call", params).await?;
        let is_error = res
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text_out = if let Some(content) = res.get("content").and_then(|c| c.as_array()) {
            let parts: Vec<String> = content
                .iter()
                .map(|item| {
                    if let Some(t) = item["text"].as_str() {
                        t.to_string()
                    } else {
                        item.to_string()
                    }
                })
                .collect();
            parts.join("\n")
        } else {
            serde_json::to_string_pretty(&res)?
        };
        if is_error {
            return Err(anyhow::anyhow!(
                "MCP tool '{}' returned error: {}",
                name,
                text_out
            ));
        }
        Ok(text_out)
    }
}

pub fn load_mcp_config() -> Option<McpConfig> {
    let config_dir = dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?
        .join("openrouter");
    let mcp_path = config_dir.join("mcp.json");
    if mcp_path.exists() {
        match std::fs::read_to_string(&mcp_path) {
            Ok(data) => match serde_json::from_str(&data) {
                Ok(cfg) => return Some(cfg),
                Err(e) => {
                    eprintln!(
                        "⚠️  Failed to parse MCP config {}: {}",
                        mcp_path.display(),
                        e
                    );
                }
            },
            Err(e) => {
                eprintln!(
                    "⚠️  Failed to read MCP config {}: {}",
                    mcp_path.display(),
                    e
                );
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mcp_skips_notifications_and_accepts_error_null() {
        let cfg = McpServerConfig {
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                concat!(
                    "read line; ",
                    "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"method\":\"notifications/log\",\"params\":{}}'; ",
                    "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":null,\"result\":{\"protocolVersion\":\"2024-11-05\"}}'; ",
                    "read notif; ",
                    "read call_line; ",
                    "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"wrong\":true}}'; ",
                    "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok-from-mcp\"}]}}'"
                )
                .to_string(),
            ],
            env: HashMap::new(),
        };
        let client = McpClient::spawn("mock-mcp", &cfg).await.unwrap();
        let out = client.call_tool("ping", json!({})).await.unwrap();
        assert_eq!(out, "ok-from-mcp");
    }
}
