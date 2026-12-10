//! End-to-end test: miner → codegen → wasmparser over the synthesized
//! 3-step GitHub → Postgres → Slack chain.

use crate::compile;
use serde_json::json;
use skillc_miner::{Miner, ToolCall, Trace};

fn chain_run(title: &str, email: &str, issue_id: i64, row_id: i64, ts: &str) -> Trace {
    Trace {
        trigger: json!({ "issue": { "title": title, "author_email": email } }),
        steps: vec![
            ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({ "labels": ["bug"], "title": title }),
                output: json!({ "issue_id": issue_id, "url": format!("https://git.example/x/{issue_id}") }),
                success: true,
            },
            ToolCall {
                server: "postgres-mcp".into(),
                tool: "insert_row".into(),
                arguments: json!({ "author": email, "issue_id": issue_id }),
                output: json!({ "row": row_id }),
                success: true,
            },
            ToolCall {
                server: "slack-mcp".into(),
                tool: "post_message".into(),
                arguments: json!({ "channel": "#deploys", "text": format!("issue {issue_id} filed") }),
                output: json!({ "ok": true, "ts": ts }),
                success: true,
            },
        ],
    }
}

#[test]
fn mined_hot_path_compiles_to_valid_wasm() {
    let mut miner = Miner::default();
    assert_eq!(
        miner
            .observe(&chain_run(
                "Fix login A",
                "alice@acme.com",
                401,
                9001,
                "ts-1"
            ))
            .unwrap(),
        None
    );
    assert_eq!(
        miner
            .observe(&chain_run("Fix login B", "bob@acme.com", 402, 9002, "ts-2"))
            .unwrap(),
        None
    );
    let candidate = miner
        .observe(&chain_run(
            "Fix login C",
            "carol@acme.com",
            403,
            9003,
            "ts-3",
        ))
        .unwrap()
        .expect("third identical run must synthesize");

    // The synthesized IR must be valid on its own and compile to a module
    // that passes wasmparser's static validation.
    let function = &candidate.function;
    assert_eq!(function.blocks.len(), 1);
    assert!(function.blocks[0]
        .ops
        .iter()
        .any(|op| matches!(op, skillc_ir::IrOp::CallTool { .. })));
    assert_eq!(
        candidate.replay_inputs[0].len(),
        function.blocks[0]
            .ops
            .iter()
            .filter(|op| matches!(op, skillc_ir::IrOp::Param { .. }))
            .count(),
        "replay inputs must line up with the function's params"
    );

    let wasm = compile(function).expect("synthesized IR must compile");
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .expect("mined skill must compile to a valid module");
    assert_eq!(&wasm[..4], b"\0asm");
}
