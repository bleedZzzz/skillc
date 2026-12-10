//! Bidirectional MCP JSON-RPC stdio proxy for `skillc`.
//!
//! The proxy sits between an MCP client and one or more real upstream MCP
//! servers. It forwards `tools/call` frames transparently (returning the
//! exact upstream result) while passively recording every step into trace
//! sessions. When a session commits, the completed [`skillc_miner::Trace`]
//! is fed through the miner → verifier → store pipeline; once the hot-path
//! threshold is reached the trajectory is compiled, verified and promoted,
//! and `notifications/tools/list_changed` is emitted.
//!
//! Promoted skills then appear in `tools/list` as virtual tools named
//! `skillc__<short-hash>`. Calling one executes the compiled Wasm inside
//! [`skillc_runtime`]'s sandbox (capability allowlist taken strictly from
//! the persisted skill record, BLAKE3 integrity verified fail-closed on
//! every load) on a blocking thread, bridging the sandbox's synchronous
//! [`skillc_runtime::ToolExecutor`] back to the async upstreams.
//!
//! Wire safety: newline-delimited JSON-RPC 2.0 frames are read with a hard
//! byte cap so an oversized line can never exhaust memory.

#![forbid(unsafe_code)]

mod proxy;
mod rpc;
mod upstream;

pub use proxy::{Proxy, ProxyConfig, ProxyError, SkillExecution};
pub use rpc::{read_frame, serve, serve_stdio, write_frame, FrameReader, DEFAULT_MAX_FRAME_BYTES};
pub use upstream::{
    StdioUpstream, UpstreamError, UpstreamFuture, UpstreamServer, UpstreamTool,
};
