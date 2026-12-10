//! A tiny deterministic MCP server for `StdioUpstream`'s end-to-end
//! integration test (`tests/stdio_upstream_e2e.rs`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout: `initialize`,
//! `tools/list`, and `tools/call` for a single `echo` tool that returns its
//! arguments verbatim. Pure std + serde_json, no async runtime, no I/O
//! beyond the two standard streams, so the test is deterministic on Windows
//! and Linux alike.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn send(message: Value) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    writeln!(lock, "{message}").expect("write stdout");
    lock.flush().expect("flush stdout");
}

fn result(id: &Value, result: Value) {
    send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn error(id: &Value, code: i64, message: String) {
    send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
}

fn main() {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { return };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
            continue; // notifications (e.g. `notifications/initialized`) get no reply
        };
        match message.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => result(
                id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mcp-test-server", "version": "0.1.0" },
                }),
            ),
            "tools/list" => result(
                id,
                json!({ "tools": [{
                    "name": "echo",
                    "description": "echoes its arguments back",
                    "inputSchema": { "type": "object" },
                }]}),
            ),
            "tools/call" => {
                let name = message["params"]["name"].as_str().unwrap_or("");
                if name == "echo" {
                    result(id, json!({ "echo": message["params"]["arguments"] }));
                } else {
                    error(id, -32601, format!("unknown tool: {name}"));
                }
            }
            other => error(id, -32601, format!("method not found: {other}")),
        }
    }
}
