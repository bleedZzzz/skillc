//! Newline-delimited JSON-RPC 2.0 framing and the proxy's stdio serve loop.
//!
//! Every frame is one JSON message on a single line. Reads are capped at
//! `max_frame_bytes`: an oversized line is drained (through its newline) and
//! rejected with an error instead of being buffered into memory, so a
//! hostile peer cannot OOM the proxy.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Default per-frame byte cap (1 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// JSON-RPC error codes used by the proxy.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

/// Read one newline-terminated frame.
///
/// Returns `Ok(None)` on a clean EOF with no partial frame. If the line
/// exceeds `max_frame_bytes`, the rest of the line (through its newline) is
/// drained and [`FrameTooLarge`] is returned — the stream stays usable.
///
/// # Errors
///
/// Propagates I/O errors; [`FrameTooLarge`] for oversized frames.
pub async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    max_frame_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if oversized {
                return Err(FrameTooLarge.into());
            }
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unterminated frame"))
            };
        }
        if let Some(newline) = available.iter().position(|&b| b == b'\n') {
            if !oversized {
                buf.extend_from_slice(&available[..newline]);
            }
            reader.consume(newline + 1);
            if oversized || buf.len() > max_frame_bytes {
                return Err(FrameTooLarge.into());
            }
            return Ok(Some(buf));
        }
        let chunk = available.len();
        if !oversized {
            buf.extend_from_slice(available);
            if buf.len() > max_frame_bytes {
                oversized = true;
                buf = Vec::new();
            }
        }
        reader.consume(chunk);
    }
}

/// The frame exceeded the configured byte cap.
#[derive(Debug)]
pub struct FrameTooLarge;

impl std::fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "frame exceeds the maximum frame size")
    }
}

impl std::error::Error for FrameTooLarge {}

impl From<FrameTooLarge> for io::Error {
    fn from(error: FrameTooLarge) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}

/// Write one JSON value as a newline-terminated frame.
///
/// # Errors
///
/// Propagates I/O errors and (unexpected) JSON serialization failures.
pub async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

/// A JSON-RPC success response.
pub fn result(id: Value, result: Value) -> Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// A JSON-RPC error response.
pub fn error_response(id: Value, code: i64, message: impl std::fmt::Display) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.to_string() },
    })
}

/// The server-initiated `tools/list_changed` notification.
pub fn tools_list_changed() -> Value {
    serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
}

/// Serve MCP JSON-RPC over any newline-framed byte transport until EOF.
///
/// Requests are dispatched to the proxy in order; server-initiated
/// notifications (e.g. `tools/list_changed` after a promotion) are written
/// as soon as they are published. Oversized frames are answered with an
/// `invalid request` error and the loop continues.
///
/// # Errors
///
/// Propagates I/O errors from the transport.
pub async fn serve<R, W>(
    proxy: std::sync::Arc<crate::Proxy>,
    mut reader: R,
    mut writer: W,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let max_frame_bytes = proxy.config().max_frame_bytes;
    let mut notifications = proxy.subscribe();
    loop {
        tokio::select! {
            frame = read_frame(&mut reader, max_frame_bytes) => {
                match frame {
                    Ok(Some(bytes)) => {
                        let response = match serde_json::from_slice::<Value>(&bytes) {
                            Ok(message) => proxy.handle_message(&message).await,
                            Err(_) => {
                                Some(error_response(Value::Null, PARSE_ERROR, "parse error"))
                            }
                        };
                        if let Some(response) = response {
                            write_frame(&mut writer, &response).await?;
                        }
                    }
                    // Clean EOF: the peer is done.
                    Ok(None) => return Ok(()),
                    // An oversized frame is answered and drained; the loop
                    // keeps serving.
                    Err(error) if error.get_ref().is_some_and(|e| e.is::<FrameTooLarge>()) => {
                        let response = error_response(Value::Null, INVALID_REQUEST, error);
                        write_frame(&mut writer, &response).await?;
                    }
                    Err(error) => return Err(error),
                }
            }
            notification = notifications.recv() => {
                if let Ok(notification) = notification {
                    write_frame(&mut writer, &notification).await?;
                }
            }
        }
    }
}

/// Serve MCP JSON-RPC over this process's own stdin/stdout — the "wrap an
/// upstream behind me" deployment shape.
///
/// # Errors
///
/// Propagates I/O errors from the transport.
pub async fn serve_stdio(proxy: std::sync::Arc<crate::Proxy>) -> io::Result<()> {
    let input = tokio::io::stdin();
    let output = tokio::io::stdout();
    serve(proxy, tokio::io::BufReader::new(input), output).await
}
