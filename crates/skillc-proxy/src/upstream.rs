//! Pluggable upstream MCP servers: the mockable [`UpstreamServer`] trait and
//! the real stdio transport [`StdioUpstream`].

#![forbid(unsafe_code)]

use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::oneshot;

/// A boxed async future, so the trait stays object-safe without an
/// `async_trait` dependency.
pub type UpstreamFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One tool advertised by an upstream server.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamTool {
    pub name: String,
    pub description: Option<String>,
    /// JSON Schema for the tool's arguments.
    pub input_schema: Value,
}

/// Why an upstream call failed.
#[derive(Debug, Clone, PartialEq)]
pub enum UpstreamError {
    /// The upstream answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    /// The transport broke (I/O failure, closed pipe).
    Transport(String),
    /// No response arrived within the request timeout.
    Timeout,
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc { code, message } => write!(f, "upstream rpc error {code}: {message}"),
            Self::Transport(detail) => write!(f, "upstream transport failed: {detail}"),
            Self::Timeout => write!(f, "upstream response timed out"),
        }
    }
}

impl std::error::Error for UpstreamError {}

/// One upstream MCP server the proxy routes `tools/call` frames to.
///
/// Implemented by [`StdioUpstream`] for real child processes; tests plug in
/// in-memory mocks so the whole proxy loop runs deterministically.
pub trait UpstreamServer: Send + Sync + 'static {
    /// The tools this upstream advertises (used for `tools/list` merging).
    fn list_tools(&self) -> UpstreamFuture<'_, Result<Vec<UpstreamTool>, UpstreamError>>;

    /// Invoke one tool and return its raw JSON result. The tool name is
    /// owned so implementors can move it into a boxed future without
    /// lifetime gymnastics.
    fn call_tool(
        &self,
        tool: String,
        arguments: Value,
    ) -> UpstreamFuture<'_, Result<Value, UpstreamError>>;
}

/// Hard cap on one upstream response frame: a compromised or buggy child
/// must not be able to exhaust proxy memory through its stdout.
pub const MAX_UPSTREAM_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Waiting callers of one in-flight upstream request, keyed by request id.
type PendingMap =
    Arc<std::sync::Mutex<HashMap<i64, oneshot::Sender<Result<Value, UpstreamError>>>>>;

/// A real upstream MCP server running as a child process, spoken to over its
/// stdin/stdout with newline-delimited JSON-RPC 2.0.
///
/// Responses are routed to waiting callers by request id; notifications and
/// server-initiated requests from the child are ignored (the proxy never
/// issues sampling or root requests).
pub struct StdioUpstream {
    stdin: tokio::sync::Mutex<ChildStdin>,
    pending: PendingMap,
    next_id: AtomicI64,
    request_timeout: Duration,
    /// Kept alive (and killed on drop) for as long as this handle exists.
    _child: KillOnDrop,
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // Nothing can be done with a failed kill inside Drop.
        let _ = self.0.start_kill();
    }
}

impl StdioUpstream {
    /// Spawn `command` (with stdin and stdout piped by the caller), perform
    /// the MCP `initialize` handshake, and return the handle.
    ///
    /// # Errors
    ///
    /// Propagates spawn or handshake I/O failures.
    pub async fn spawn(
        command: &mut tokio::process::Command,
        request_timeout: Duration,
    ) -> io::Result<Self> {
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::piped());
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("child stdin was not piped"))?;
        let stdout: ChildStdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child stdout was not piped"))?;

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(read_loop(
            BufReader::new(stdout),
            Arc::clone(&pending),
            MAX_UPSTREAM_FRAME_BYTES,
        ));

        let upstream = Self {
            stdin: tokio::sync::Mutex::new(stdin),
            pending,
            next_id: AtomicI64::new(0),
            request_timeout,
            _child: KillOnDrop(child),
        };
        upstream
            .request("initialize", mcp_initialize_params())
            .await
            .map_err(io_error)?;
        upstream
            .notify("notifications/initialized")
            .await
            .map_err(io_error)?;
        Ok(upstream)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, UpstreamError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending map").insert(id, tx);
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });
        let send_result = self.write_frame(frame).await;
        if let Err(error) = send_result {
            self.pending.lock().expect("pending map").remove(&id);
            return Err(UpstreamError::Transport(error.to_string()));
        }
        match tokio::time::timeout(self.request_timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(UpstreamError::Transport("response channel closed".into())),
            Err(_) => {
                self.pending.lock().expect("pending map").remove(&id);
                Err(UpstreamError::Timeout)
            }
        }
    }

    async fn notify(&self, method: &str) -> Result<(), UpstreamError> {
        let frame = serde_json::json!({ "jsonrpc": "2.0", "method": method });
        self.write_frame(frame)
            .await
            .map_err(|error| UpstreamError::Transport(error.to_string()))
    }

    async fn write_frame(&self, frame: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&frame)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        line.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&line).await?;
        stdin.flush().await
    }
}

fn io_error(error: UpstreamError) -> io::Error {
    io::Error::other(error.to_string())
}

fn mcp_initialize_params() -> Value {
    serde_json::json!({
        "protocolVersion": "2025-06-18",
        "capabilities": { "roots": { "listChanged": false } },
        "clientInfo": { "name": "skillc-proxy", "version": "0.1.0" },
    })
}

/// Read the child's stdout forever, routing responses to pending callers.
///
/// Every line is read through the bounded frame reader: an oversized line is
/// drained and **terminates the loop fail-closed** — the child has already
/// violated the memory cap, so no further output is trusted; pending callers
/// resolve through their request timeouts instead of being handed unbounded
/// data.
async fn read_loop<R>(mut reader: R, pending: PendingMap, max_frame_bytes: usize)
where
    R: tokio::io::AsyncBufRead + Unpin + Send,
{
    loop {
        let line = match crate::rpc::read_frame(&mut reader, max_frame_bytes).await {
            Ok(Some(line)) => line,
            // EOF, I/O failure, or an oversized frame: stop serving output.
            Ok(None) | Err(_) => return,
        };
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        // Only responses carry an id; notifications are ignored.
        let Some(id) = message.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(sender) = pending.lock().expect("pending map").remove(&id) else {
            continue;
        };
        let reply = match message.get("error") {
            Some(error) => Err(UpstreamError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown upstream error")
                    .to_owned(),
            }),
            None => match message.get("result") {
                Some(result) => Ok(result.clone()),
                None => Err(UpstreamError::Transport("response without result".into())),
            },
        };
        let _ = sender.send(reply);
    }
}

impl UpstreamServer for StdioUpstream {
    fn list_tools(&self) -> UpstreamFuture<'_, Result<Vec<UpstreamTool>, UpstreamError>> {
        Box::pin(async move {
            let response = self.request("tools/list", serde_json::json!({})).await?;
            let tools = response
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(tools
                .into_iter()
                .filter_map(|tool| {
                    Some(UpstreamTool {
                        name: tool.get("name")?.as_str()?.to_owned(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        input_schema: tool.get("inputSchema").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect())
        })
    }

    fn call_tool(
        &self,
        tool: String,
        arguments: Value,
    ) -> UpstreamFuture<'_, Result<Value, UpstreamError>> {
        Box::pin(async move {
            self.request(
                "tools/call",
                serde_json::json!({ "name": tool, "arguments": arguments }),
            )
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H-1 regression: the read loop must cap child stdout line size. An
    /// oversized line terminates the loop fail-closed — the response that
    /// follows it is never routed, and the caller is left to its timeout.
    /// With the old unbounded `read_line`, the trailing response *was*
    /// routed after silently buffering the oversized line.
    #[tokio::test]
    async fn oversized_upstream_line_terminates_the_read_loop_fail_closed() {
        let (tx, mut rx) = oneshot::channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::from([(1i64, tx)])));
        // 64-byte oversized line (cap 32), then a valid response for id 1.
        let mut data = vec![b'x'; 64];
        data.push(b'\n');
        data.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n");

        read_loop(data.as_slice(), Arc::clone(&pending), 32).await;

        assert!(
            pending.lock().expect("pending map").contains_key(&1),
            "the response after the oversized frame must never be routed"
        );
        assert!(
            rx.try_recv().is_err(),
            "no value may reach the waiting caller: {rx:?}"
        );
    }

    /// Well-formed responses within the cap are routed to their callers.
    #[tokio::test]
    async fn in_bounds_responses_are_routed() {
        let (tx, rx) = oneshot::channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::from([(7i64, tx)])));
        let data: &[u8] =
            b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"row\":9001}}\nignore-me-no-id\n";

        read_loop(data, Arc::clone(&pending), MAX_UPSTREAM_FRAME_BYTES).await;

        let reply = rx.await.expect("caller notified").expect("rpc result");
        assert_eq!(reply, serde_json::json!({ "row": 9001 }));
        assert!(
            !pending.lock().expect("pending map").contains_key(&7),
            "the routed entry must be removed from the pending map"
        );
    }

    /// A garbage (non-JSON) line is skipped; the loop keeps serving.
    #[tokio::test]
    async fn garbage_lines_are_skipped() {
        let (tx, rx) = oneshot::channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::from([(1i64, tx)])));
        let data: &[u8] = b"not json\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":42}\n";

        read_loop(data, Arc::clone(&pending), MAX_UPSTREAM_FRAME_BYTES).await;

        assert_eq!(
            rx.await.expect("caller notified").expect("rpc result"),
            serde_json::json!(42)
        );
    }
}
