//! `skillc list`, `skillc inspect`, and `skillc revoke` against a temp redb
//! store, including prefix resolution and its error paths.

#![forbid(unsafe_code)]

use skillc_cli::{inspect_skill, list_skills, open_store, resolve_hash, revoke_skill};
use skillc_ir::{Block, Function, IrOp, JsonType, ValueId};
use skillc_miner::{ToolCall, Trace};
use skillc_store::SkillStore;
use skillc_verify::VerifiedSkill;
use std::collections::BTreeSet;

/// A minimal valid `.wasm` module (magic + version).
fn minimal_wasm() -> Vec<u8> {
    b"\0asm\x01\0\0\0".to_vec()
}

/// A one-param passthrough function, so `inspect` has IR ops to summarize.
fn passthrough() -> Function {
    Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::Param {
                    index: 0,
                    schema: JsonType::String,
                },
                IrOp::Return { value: ValueId(0) },
            ],
        }],
    }
}

fn sample_trace(run: &str) -> Trace {
    Trace {
        trigger: serde_json::json!({ "title": format!("Fix login {run}") }),
        steps: vec![ToolCall {
            server: "github-mcp".into(),
            tool: "create_issue".into(),
            arguments: serde_json::json!({ "title": format!("Fix login {run}") }),
            output: serde_json::json!({ "issue_id": 401 }),
            success: true,
        }],
    }
}

/// Promote one skill into `store` with a trace and one hit; returns its hash.
fn promote(store: &SkillStore, name: Option<&str>, suffix: &str) -> String {
    let wasm = minimal_wasm();
    let mut allowed_tools = BTreeSet::new();
    allowed_tools.insert(("github-mcp".to_owned(), "create_issue".to_owned()));
    let skill = VerifiedSkill {
        structural_hash: blake3::hash(format!("chain-{suffix}").as_bytes()),
        wasm_hash: blake3::hash(&wasm),
        wasm_bytes: wasm,
        function: passthrough(),
        allowed_tools,
        verified_runs: 3,
        max_fuel_used: 42,
    };
    store.promote_skill(&skill, name).expect("promotes");
    let hash = skill.structural_hash.to_hex().to_string();
    store
        .append_trace(&hash, &sample_trace(suffix))
        .expect("trace appended");
    store.record_execution(&hash, false).expect("hit recorded");
    hash
}

fn store() -> (tempfile::TempDir, SkillStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_store(&dir.path().join("skills.redb")).expect("store opens");
    (dir, store)
}

#[test]
fn list_renders_the_promoted_skills_table() {
    let (_dir, store) = store();
    assert_eq!(list_skills(&store).unwrap(), "no promoted skills");
    let hash = promote(&store, Some("triage"), "a");
    let table = list_skills(&store).unwrap();
    assert!(table.contains("HASH"), "header: {table}");
    assert!(table.contains(&hash[..12]), "short hash: {table}");
    assert!(table.contains("triage"), "name: {table}");
    assert!(table.contains("github-mcp/create_issue"), "tools: {table}");
    assert!(table.contains("1 skill(s) promoted"), "footer: {table}");
}

#[test]
fn inspect_reports_metadata_hash_size_allowlist_and_ops() {
    let (_dir, store) = store();
    let hash = promote(&store, Some("triage"), "a");
    for query in [hash.clone(), hash[..8].to_owned()] {
        let report = inspect_skill(&store, &query).unwrap();
        assert!(report.contains("skill "), "title: {report}");
        assert!(report.contains("triage"), "name: {report}");
        assert!(report.contains(&hash), "structural hash: {report}");
        assert!(report.contains("(blake3)"), "wasm hash: {report}");
        assert!(
            report.contains("wasm size       : 8 bytes"),
            "wasm size: {report}"
        );
        assert!(
            report.contains("github-mcp/create_issue"),
            "allowlist: {report}"
        );
        assert!(
            report.contains("1 param, 1 return"),
            "IR ops summary: {report}"
        );
        assert!(
            report.contains("verified runs   : 3"),
            "verified runs: {report}"
        );
        assert!(report.contains("1 hits, 0 deopts"), "telemetry: {report}");
        assert!(
            report.contains("traces recorded : 1"),
            "trace count: {report}"
        );
    }
}

#[test]
fn inspect_rejects_ambiguous_and_missing_prefixes() {
    let (_dir, store) = store();
    promote(&store, None, "a");
    promote(&store, None, "b");
    // The empty prefix matches everything: ambiguous.
    let error = inspect_skill(&store, "").unwrap_err();
    assert!(error.contains("ambiguous prefix"), "got: {error}");
    assert!(error.contains("matches 2 skills"), "got: {error}");
    let error = inspect_skill(&store, "f0f0f0f0").unwrap_err();
    assert!(
        error.contains("no promoted skill matches 'f0f0f0f0'"),
        "got: {error}"
    );
}

#[test]
fn revoke_removes_the_skill_and_frees_its_prefix() {
    let (_dir, store) = store();
    let hash = promote(&store, Some("triage"), "a");
    let message = revoke_skill(&store, &hash[..8]).unwrap();
    assert!(message.contains(&hash[..12]), "got: {message}");
    assert!(message.contains("triage"), "got: {message}");
    assert_eq!(list_skills(&store).unwrap(), "no promoted skills");
    // The prefix no longer resolves, and a second revoke fails.
    assert!(resolve_hash(&store, &hash[..8]).is_err());
    assert!(revoke_skill(&store, &hash).is_err());
    // The trace audit log is purged together with the skill (M-1).
    assert!(inspect_skill(&store, &hash).is_err());
    assert!(store.list_traces(&hash, 10).unwrap().is_empty());
}
