//! CLI argument parsing tests for `skillc wrap --server` specs.

#![forbid(unsafe_code)]

use skillc_cli::wrap::parse_server_spec;

#[test]
fn parses_name_command_and_args() {
    let spec = parse_server_spec("github:npx -y @modelcontextprotocol/server-github").unwrap();
    assert_eq!(spec.name, "github");
    assert_eq!(
        spec.command,
        vec!["npx", "-y", "@modelcontextprotocol/server-github"]
    );
}

#[test]
fn parses_a_bare_command_without_args() {
    let spec = parse_server_spec("files:deno task mcp").unwrap();
    assert_eq!(spec.name, "files");
    assert_eq!(spec.command, vec!["deno", "task", "mcp"]);
}

#[test]
fn rejects_malformed_specs() {
    assert!(parse_server_spec("github").is_err(), "missing colon");
    assert!(parse_server_spec(":node server.js").is_err(), "empty name");
    assert!(
        parse_server_spec("  :node server.js").is_err(),
        "blank name"
    );
    assert!(parse_server_spec("github:   ").is_err(), "empty command");
}

#[test]
fn rejects_reserved_server_names() {
    let error = parse_server_spec("skillc:node server.js").unwrap_err();
    assert!(error.contains("reserved"), "got: {error}");
    assert!(
        parse_server_spec("skillc__x:node server.js").is_err(),
        "prefix collision"
    );
    // Non-colliding names are accepted.
    assert!(parse_server_spec("askillc:node server.js").is_ok());
}
