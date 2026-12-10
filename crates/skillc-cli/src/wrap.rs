//! `skillc wrap`: run the wiretap proxy in front of real upstream MCP
//! servers, promoting hot trajectories into compiled skills as they repeat.

#![forbid(unsafe_code)]

use crate::open_store;
use skillc_proxy::{serve_stdio, Proxy, ProxyConfig, StdioUpstream, UpstreamServer};
use skillc_store::SkillStore;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Handshake timeout for each spawned upstream server.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(30);

/// One parsed `--server name:command [args...]` flag.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    pub name: String,
    /// The program to spawn followed by its arguments (whitespace-split).
    pub command: Vec<String>,
}

/// Parse one `--server` spec: `name:command [args...]`, whitespace-split.
///
/// # Errors
///
/// A message describing the malformed spec, or a reserved server name.
pub fn parse_server_spec(spec: &str) -> Result<ServerSpec, String> {
    let (name, rest) = spec.split_once(':').ok_or_else(|| {
        format!("invalid --server spec '{spec}': expected 'name:command [args...]'")
    })?;
    let name = name.trim();
    if name.is_empty() {
        return Err(format!("invalid --server spec '{spec}': empty server name"));
    }
    if name == "skillc" || name.starts_with("skillc__") {
        return Err(format!(
            "reserved upstream server name '{name}': its tools would collide with virtual skillc__* tools"
        ));
    }
    let command: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    if command.is_empty() {
        return Err(format!("invalid --server spec '{spec}': empty command"));
    }
    Ok(ServerSpec { name: name.to_owned(), command })
}

/// Spawn every upstream, build the proxy over `db`, and serve MCP JSON-RPC
/// on stdin/stdout until EOF.
///
/// Human-readable status goes to stderr: stdout is the MCP wire.
///
/// # Errors
///
/// Spec, spawn, store, or proxy construction failures, as strings.
pub async fn run(servers: &[ServerSpec], db: &Path, idle_ms: Option<u64>) -> Result<(), String> {
    let store: SkillStore = open_store(db)?;
    let mut upstreams: HashMap<String, Arc<dyn UpstreamServer>> = HashMap::new();
    for spec in servers {
        let mut command = tokio::process::Command::new(&spec.command[0]);
        command.args(&spec.command[1..]);
        let upstream = StdioUpstream::spawn(&mut command, UPSTREAM_TIMEOUT)
            .await
            .map_err(|error| format!("cannot spawn upstream {}: {error}", spec.name))?;
        upstreams.insert(spec.name.clone(), Arc::new(upstream));
    }
    let config =
        ProxyConfig { idle_after: idle_ms.map(Duration::from_millis), ..ProxyConfig::default() };
    let proxy = Arc::new(
        Proxy::new(Arc::new(store), upstreams, config).map_err(|error| error.to_string())?,
    );
    eprintln!(
        "skillc wrap: proxying {} upstream server(s); promoted skills persist in {}",
        servers.len(),
        db.display()
    );
    eprintln!("skillc wrap: serving MCP JSON-RPC on stdin/stdout (Ctrl+C to stop)");
    serve_stdio(proxy).await.map_err(|error| format!("stdio serve failed: {error}"))
}
