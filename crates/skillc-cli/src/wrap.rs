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
    // Any `skillc…` name (any case) or any name containing `__` collides
    // with the `server__tool` split or the virtual `skillc__*` namespace.
    // Same rule `Proxy::new` enforces; checked here for an early, clear error.
    if name.to_ascii_lowercase().starts_with("skillc") || name.contains("__") {
        return Err(format!(
            "reserved upstream server name '{name}': names starting with 'skillc' (any case) or containing \"__\" would collide with the server__tool and skillc__* tool namespaces"
        ));
    }
    let command: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    if command.is_empty() {
        return Err(format!("invalid --server spec '{spec}': empty command"));
    }
    Ok(ServerSpec {
        name: name.to_owned(),
        command,
    })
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
    let config = ProxyConfig {
        idle_after: idle_ms.map(Duration::from_millis),
        ..ProxyConfig::default()
    };
    let proxy = Arc::new(
        Proxy::new(Arc::new(store), upstreams, config).map_err(|error| error.to_string())?,
    );
    eprintln!(
        "skillc wrap: proxying {} upstream server(s); promoted skills persist in {}",
        servers.len(),
        db.display()
    );
    eprintln!("skillc wrap: serving MCP JSON-RPC on stdin/stdout (Ctrl+C to stop)");
    serve_stdio(proxy)
        .await
        .map_err(|error| format!("stdio serve failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L-6 regression: names that would collide with the `server__tool` or
    /// `skillc__*` namespaces are rejected, case-insensitively; clean names
    /// parse.
    #[test]
    fn reserved_or_ambiguous_server_names_are_rejected() {
        for spec in [
            "SKILLC:foo",
            "skillc:foo",
            "SkillC:foo",
            "skillc__x:foo",
            "we__ird:foo",
        ] {
            let error = parse_server_spec(spec).expect_err("must be rejected");
            assert!(error.contains("reserved"), "{spec}: {error}");
        }
        let ok = parse_server_spec("github:foo bar baz").expect("clean name parses");
        assert_eq!(ok.name.as_str(), "github");
        assert_eq!(ok.command, vec!["foo", "bar", "baz"]);
    }
}
