use agentorbit_core::{
    default_config_path, detect_git_branch, discover_default_agents, estimate_cost,
    load_config_from, resolve_path, scan_agents_with_config,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, BufRead, Write};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

pub fn run_mcp_server() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_message(&msg),
            Err(err) => Some(json_rpc_error(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            )),
        };

        if let Some(resp) = response {
            serde_json::to_writer(&mut out, &resp)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }

    Ok(())
}

pub fn handle_message(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);

    let Some(method) = method else {
        return id.map(|req_id| json_rpc_error(req_id, -32600, "Invalid Request: missing method"));
    };

    // JSON-RPC notifications (no "id") must never receive a response.
    let req_id = id?;

    match method {
        "initialize" => {
            let client_version = msg
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);

            Some(json_rpc_result(
                req_id,
                json!({
                    "protocolVersion": client_version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "agentorbit",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => Some(json_rpc_result(req_id, json!({}))),
        "tools/list" => Some(json_rpc_result(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let params = msg.get("params").unwrap_or(&Value::Null);
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json_rpc_error(
                    req_id,
                    -32602,
                    "Invalid params: missing tool name",
                ));
            };
            let arguments = params.get("arguments").unwrap_or(&Value::Null);
            let tool_result = call_tool(name, arguments);
            Some(json_rpc_result(req_id, tool_result))
        }
        _ => Some(json_rpc_error(
            req_id,
            -32601,
            format!("Method not found: {method}"),
        )),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "agentorbit_scan",
            "description": "Scan local AI coding agent sessions (Antigravity, Codex, Claude Code, OpenCode, LM Studio Bionic, custom agents) strictly read-only. Returns live status, projects, Git branches, models, checklists, token usage, and estimated cost.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit_per_agent": {
                        "type": "integer",
                        "description": "Maximum sessions to return per agent (1-50, default 8).",
                        "minimum": 1,
                        "maximum": 50
                    },
                    "active_only": {
                        "type": "boolean",
                        "description": "If true, return only currently running or waiting-for-input sessions (default false)."
                    }
                }
            }
        },
        {
            "name": "agentorbit_discovered_agents",
            "description": "List all auto-discovered local AI coding agents and configured custom agents along with their data directories.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "agentorbit_git_branch",
            "description": "Detect the current Git branch for a local project directory (resolving symlinks).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute or ~-prefixed path to the local directory."
                    }
                },
                "required": ["path"]
            }
        }
    ])
}

fn call_tool(name: &str, args: &Value) -> Value {
    match name {
        "agentorbit_scan" => {
            let limit = args
                .get("limit_per_agent")
                .and_then(Value::as_u64)
                .unwrap_or(8)
                .clamp(1, 50) as usize;
            let active_only = args
                .get("active_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let cfg = load_config_from(&default_config_path());
            let (_, mut snapshots) = scan_agents_with_config(&cfg, limit);
            if active_only {
                snapshots.retain(|s| s.state.is_active_or_waiting());
            }

            let sessions: Vec<Value> = snapshots
                .iter()
                .map(|snap| {
                    let mut val = serde_json::to_value(snap).unwrap_or(Value::Null);
                    if let Some(obj) = val.as_object_mut() {
                        if let Some(cost) = estimate_cost(&snap.usage, &snap.model_name) {
                            obj.insert("estimated_cost_usd".to_string(), json!(cost.amount_usd));
                            obj.insert(
                                "estimated_cost_formatted".to_string(),
                                json!(cost.formatted()),
                            );
                        }
                    }
                    val
                })
                .collect();

            let payload = json!({
                "count": sessions.len(),
                "active_only": active_only,
                "sessions": sessions
            });
            tool_json_result(&payload)
        }
        "agentorbit_discovered_agents" => {
            let cfg = load_config_from(&default_config_path());
            let mut discovered = discover_default_agents();
            let mut seen_paths: HashSet<String> = discovered
                .custom_agents
                .iter()
                .map(|c| c.path.clone())
                .collect();
            for user_agent in cfg.custom_agents {
                if !user_agent.path.trim().is_empty() && seen_paths.insert(user_agent.path.clone())
                {
                    discovered.custom_agents.push(user_agent);
                }
            }
            let payload = serde_json::to_value(&discovered).unwrap_or(Value::Null);
            tool_json_result(&payload)
        }
        "agentorbit_git_branch" => {
            let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                return tool_error_result("Missing required argument: 'path'");
            };
            let resolved = resolve_path(raw_path);
            let branch = detect_git_branch(&resolved);
            let payload = json!({
                "path": resolved.to_string_lossy(),
                "branch": branch
            });
            tool_json_result(&payload)
        }
        _ => tool_error_result(&format!("Unknown tool: {name}")),
    }
}

fn tool_json_result(data: &Value) -> Value {
    let text = serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [
            {
                "type": "text",
                "text": text
            }
        ],
        "isError": false
    })
}

fn tool_error_result(message: &str) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message
            }
        ],
        "isError": true
    })
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn initialize_echoes_protocol_version_and_capabilities() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "claude-desktop", "version": "1.0" }
            }
        });
        let resp = handle_message(&req).expect("expected response");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "agentorbit");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn notification_produces_no_response() {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_message(&notif).is_none());
    }

    #[test]
    fn tools_list_exposes_expected_tools() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        });
        let resp = handle_message(&req).expect("expected response");
        let tools = resp["result"]["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"agentorbit_scan"));
        assert!(names.contains(&"agentorbit_discovered_agents"));
        assert!(names.contains(&"agentorbit_git_branch"));
    }

    #[test]
    fn git_branch_tool_reads_synthetic_git_head() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("agentorbit_mcp_git_{nanos}"));
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feat/mcp-test\n").unwrap();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "agentorbit_git_branch",
                "arguments": {
                    "path": dir.to_string_lossy()
                }
            }
        });
        let resp = handle_message(&req).expect("expected response");
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["branch"], "feat/mcp-test");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_tool_returns_is_error_true() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "nonexistent_tool",
                "arguments": {}
            }
        });
        let resp = handle_message(&req).expect("expected response");
        assert_eq!(resp["result"]["isError"], true);
    }
}
