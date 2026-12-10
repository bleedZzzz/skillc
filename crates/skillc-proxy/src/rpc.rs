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

/// Read one newline-terminated frame with a fresh one-shot reader.
///
/// Convenience wrapper over [`FrameReader`]; see that type for why `serve`
/// uses the stateful form instead.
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
    FrameReader::new().next_frame(reader, max_frame_bytes).await
}

/// A cancellation-safe newline-frame reader.
///
/// `serve` polls frame reads inside a `tokio::select!` together with the
/// notification channel, so an in-flight read can be dropped at any await
/// point when a notification arrives. This type keeps the partial-frame
/// state (`buf`, `oversized`) in `self` rather than in the future, so bytes
/// already consumed from the reader survive the cancellation and the next
/// frame is parsed correctly instead of the stream desyncing.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    oversized: bool,
}

impl FrameReader {
    /// An empty reader positioned before the first frame.
    pub fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self) {
        // Capacity is retained (bounded by `max_frame_bytes`) for reuse.
        self.buf.clear();
        self.oversized = false;
    }

    /// Read one newline-terminated frame, resuming any partial frame this
    /// reader already consumed. Semantics match [`read_frame`].
    ///
    /// # Errors
    ///
    /// Propagates I/O errors; [`FrameTooLarge`] for oversized frames.
    pub async fn next_frame(
        &mut self,
        reader: &mut (impl AsyncBufRead + Unpin),
        max_frame_bytes: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                let oversized = self.oversized;
                let partial = !self.buf.is_empty();
                self.reset();
                if oversized {
                    return Err(FrameTooLarge.into());
                }
                return if partial {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unterminated frame",
                    ))
                } else {
                    Ok(None)
                };
            }
            if let Some(newline) = available.iter().position(|&b| b == b'\n') {
                if !self.oversized {
                    self.buf.extend_from_slice(&available[..newline]);
                }
                reader.consume(newline + 1);
                if self.oversized || self.buf.len() > max_frame_bytes {
                    self.reset();
                    return Err(FrameTooLarge.into());
                }
                self.oversized = false;
                return Ok(Some(std::mem::take(&mut self.buf)));
            }
            let chunk = available.len();
            if !self.oversized {
                self.buf.extend_from_slice(available);
                if self.buf.len() > max_frame_bytes {
                    self.oversized = true;
                    self.buf.clear();
                }
            }
            reader.consume(chunk);
        }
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
    // One reader for the whole session: its partial-frame state must survive
    // the `select!` cancellation when a notification arrives mid-frame.
    let mut frames = FrameReader::new();
    loop {
        tokio::select! {
            frame = frames.next_frame(&mut reader, max_frame_bytes) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::sync::oneshot;

    /// A chunked `AsyncBufRead`: each `fill_buf` hands out exactly one queued
    /// chunk; an empty queue pends, simulating a slow peer mid-frame.
    struct Chunked {
        queue: VecDeque<Vec<u8>>,
        current: Vec<u8>,
        pos: usize,
    }

    impl Chunked {
        fn new(chunks: Vec<&[u8]>) -> Self {
            Self {
                queue: chunks.into_iter().map(<[u8]>::to_vec).collect(),
                current: Vec::new(),
                pos: 0,
            }
        }
    }

    impl tokio::io::AsyncRead for Chunked {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if this.pos >= this.current.len() {
                match this.queue.pop_front() {
                    Some(chunk) => {
                        this.current = chunk;
                        this.pos = 0;
                    }
                    None => return Poll::Pending,
                }
            }
            let chunk = &this.current[this.pos..];
            let amount = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..amount]);
            this.pos += amount;
            Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncBufRead for Chunked {
        fn poll_fill_buf(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
            let this = self.get_mut();
            if this.pos >= this.current.len() {
                match this.queue.pop_front() {
                    Some(chunk) => {
                        this.current = chunk;
                        this.pos = 0;
                    }
                    None => return Poll::Pending,
                }
            }
            Poll::Ready(Ok(&this.current[this.pos..]))
        }

        fn consume(self: Pin<&mut Self>, amount: usize) {
            self.get_mut().pos += amount;
        }
    }

    /// L-1 regression: a frame whose chunks straddle a `select!` cancellation
    /// must be reassembled from the reader's retained state, not desynced.
    /// With the old future-local buffer, the second call returned only the
    /// post-cancellation chunk ("EFGH").
    #[tokio::test]
    async fn partial_frame_survives_select_cancellation() {
        let mut frames = FrameReader::new();
        let mut reader = Chunked::new(vec![b"ABCD"]);
        let (tx, mut rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            tx.send(()).expect("oneshot send");
        });

        // Poll the read together with a notification that becomes ready
        // mid-frame: the read branch is cancelled after it consumed "ABCD".
        tokio::select! {
            biased;
            frame = frames.next_frame(&mut reader, 1024) => {
                panic!("the cancelled read must not complete first: {frame:?}");
            }
            _ = &mut rx => {}
        }

        // The peer completes the frame; the retained "ABCD" prefix must be
        // part of it.
        reader.queue.push_back(b"EFGH\n".to_vec());
        let frame = frames
            .next_frame(&mut reader, 1024)
            .await
            .expect("frame completes")
            .expect("a frame is available");
        assert_eq!(
            frame, b"ABCDEFGH",
            "consumed prefix must survive cancellation"
        );
    }

    /// The one-shot `read_frame` still drains and rejects oversized frames.
    #[tokio::test]
    async fn read_frame_still_rejects_oversized_frames() {
        let mut line = vec![b'x'; 64];
        line.push(b'\n');
        line.extend_from_slice(b"after\n");
        let mut reader = Chunked::new(vec![&line]);
        let error = read_frame(&mut reader, 32).await.expect_err("oversized");
        assert!(error.get_ref().is_some_and(|e| e.is::<FrameTooLarge>()));
        // The stream stays positioned after the drained line.
        let next = read_frame(&mut reader, 32)
            .await
            .expect("read again")
            .expect("frame");
        assert_eq!(next, b"after");
    }
}
