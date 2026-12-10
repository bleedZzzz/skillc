//! End-to-end newline-delimited JSON-RPC framing test: drive the proxy's
//! serve loop over an in-memory duplex pipe — initialize → tools/list →
//! tools/call → oversized frame rejection — with no real subprocesses.

#![forbid(unsafe_code)]

mod common;

use common::MockUpstream;
use serde_json::{json, Value};
use skillc_proxy::{Proxy, ProxyConfig};
use skillc_store::SkillStore;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf};

async fn send(writer: &mut (impl AsyncWrite + Unpin), request: &Value) {
    writer
        .write_all(serde_json::to_string(request).unwrap().as_bytes())
        .await
        .unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
}

type ClientReader = BufReader<ReadHalf<tokio::io::DuplexStream>>;

async fn read_response(reader: &mut ClientReader) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read response");
    serde_json::from_str(line.trim()).expect("valid JSON response")
}

#[tokio::test]
async fn stdio_framing_loop_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SkillStore::open(dir.path().join("skills.redb")).expect("store opens"));
    let echo = MockUpstream::new("echo-mcp")
        .tool("echo", json!({ "type": "object" }))
        .script("echo", vec![json!({ "echoed": "hello" })]);
    let mut upstreams = HashMap::new();
    upstreams.insert(
        "echo-mcp".to_owned(),
        Arc::new(echo) as Arc<dyn skillc_proxy::UpstreamServer>,
    );
    // 512-byte frame cap so the oversized-frame case needs no huge buffer.
    let proxy = Arc::new(
        Proxy::new(
            store,
            upstreams,
            ProxyConfig {
                max_frame_bytes: 512,
                ..ProxyConfig::default()
            },
        )
        .expect("proxy accepts non-reserved upstream names"),
    );

    let (proxy_side, client_side) = tokio::io::duplex(64 * 1024);
    let (proxy_reader, proxy_writer) = tokio::io::split(proxy_side);
    let server = tokio::spawn(async move {
        if let Err(error) = skillc_proxy::serve(
            Arc::clone(&proxy),
            BufReader::new(proxy_reader),
            proxy_writer,
        )
        .await
        {
            eprintln!("serve ended with error: {error}");
        }
    });

    let (client_read, mut client_write) = tokio::io::split(client_side);
    let mut reader = BufReader::new(client_read);

    // initialize
    send(
        &mut client_write,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test" } }
        }),
    )
    .await;
    let response = read_response(&mut reader).await;
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["serverInfo"]["name"], "skillc-proxy");

    // The initialized notification produces no response frame; the next
    // frame must be the tools/list response.
    send(
        &mut client_write,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    send(
        &mut client_write,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let response = read_response(&mut reader).await;
    assert_eq!(response["id"], 2);
    let tools = response["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "echo-mcp__echo"));

    // tools/call round-trips the exact upstream output
    send(
        &mut client_write,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "echo-mcp__echo", "arguments": { "text": "hello" } }
        }),
    )
    .await;
    let response = read_response(&mut reader).await;
    assert_eq!(response["id"], 3);
    assert_eq!(
        response["result"]["structuredContent"],
        json!({ "echoed": "hello" })
    );

    // ping keeps working, proving the loop survives the next step
    send(
        &mut client_write,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
    )
    .await;
    let response = read_response(&mut reader).await;
    assert_eq!(response["id"], 4);

    // oversized frame: 100 bytes under a 64-byte cap is rejected, drained,
    // and the loop keeps serving
    client_write
        .write_all(b"x".repeat(600).as_slice())
        .await
        .unwrap();
    client_write.write_all(b"\n").await.unwrap();
    client_write.flush().await.unwrap();
    let response = read_response(&mut reader).await;
    assert_eq!(response["error"]["code"], -32600, "got: {response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("frame"),
        "got: {response}"
    );

    send(
        &mut client_write,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }),
    )
    .await;
    let response = read_response(&mut reader).await;
    assert_eq!(response["id"], 5);

    // EOF (dropping both client halves) ends the serve loop cleanly.
    drop(reader);
    drop(client_write);
    server.await.expect("serve task");
}
