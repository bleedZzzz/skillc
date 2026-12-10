//! End-to-end stdio integration test: spawn the real `mcp-test-server`
//! child process (a pure-Rust MCP JSON-RPC binary), connect
//! [`StdioUpstream`] to it over stdin/stdout, and verify MCP tool discovery
//! and execution — first against the upstream handle directly, then through
//! the full proxy's `server__tool` namespace.

#![forbid(unsafe_code)]

use skillc_proxy::{Proxy, ProxyConfig, StdioUpstream, UpstreamServer};
use skillc_store::SkillStore;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn stdio_upstream_discovers_and_executes_child_tools_end_to_end() {
    // 1. Spawn the child and run the MCP `initialize` handshake over pipes.
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp_test_server"));
    let upstream = StdioUpstream::spawn(&mut command, Duration::from_secs(30))
        .await
        .expect("child MCP server spawns and handshakes");

    // 2. Tool discovery: the proxy's view of the child's real `tools/list`.
    let tools = upstream.list_tools().await.expect("tools/list round-trip");
    assert_eq!(tools.len(), 1, "the child advertises exactly one tool");
    assert_eq!(tools[0].name, "echo");
    assert_eq!(
        tools[0].description.as_deref(),
        Some("echoes its arguments back")
    );

    // 3. Tool execution: one real `tools/call` round-trip over the pipes.
    let result = upstream
        .call_tool("echo".into(), serde_json::json!({ "note": "ping" }))
        .await
        .expect("tools/call round-trip");
    assert_eq!(result, serde_json::json!({ "echo": { "note": "ping" } }));

    // 4. The same child behind the full proxy: discovery merges into the
    //    `server__tool` namespace, and calls are wiretapped and forwarded.
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SkillStore::open(dir.path().join("skills.redb")).expect("store"));
    let mut upstreams: HashMap<String, Arc<dyn UpstreamServer>> = HashMap::new();
    upstreams.insert("child".to_owned(), Arc::new(upstream));
    let proxy = Proxy::new(store, upstreams, ProxyConfig::default()).expect("proxy");

    let listed = proxy.tools_list().await.expect("proxy tools/list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["name"], serde_json::json!("child__echo"));
    assert_eq!(
        listed[0]["inputSchema"],
        serde_json::json!({ "type": "object" })
    );

    let proxied = proxy
        .call_tool("child__echo", serde_json::json!({ "note": "pong" }))
        .await
        .expect("proxy tools/call");
    assert_eq!(proxied, serde_json::json!({ "echo": { "note": "pong" } }));
}
