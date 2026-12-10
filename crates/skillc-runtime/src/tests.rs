//! Milestone 4 acceptance tests: the runtime executes mined, compiled skills
//! inside its sandbox and reports every failure mode as a clean error.

use crate::{ExecutionOutcome, RuntimeError, SkillRuntime, ToolError, ToolExecutor};
use serde_json::{json, Value};
use skillc_codegen::compile;
use skillc_ir::{Block, BlockId, Function, IrOp, JsonType, Predicate, ValueId, ValueTemplate};
use skillc_miner::{Miner, ToolCall, Trace};
use std::collections::VecDeque;

/// Executor that replays canned outputs in order and records every call.
struct Scripted {
    outputs: VecDeque<Value>,
    calls: Vec<(String, String, Value)>,
}

impl Scripted {
    fn new(outputs: Vec<Value>) -> Self {
        Self {
            outputs: outputs.into(),
            calls: Vec::new(),
        }
    }
}

impl ToolExecutor for Scripted {
    fn call_tool(&mut self, server: &str, tool: &str, args: Value) -> Result<Value, ToolError> {
        self.calls.push((server.into(), tool.into(), args));
        self.outputs
            .pop_front()
            .ok_or_else(|| ToolError::Failed("no scripted output left".into()))
    }
}

/// The GitHub → Postgres → Slack chain, parameterized per run.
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

/// Mine the 3-step chain over three identical-shape runs and compile it.
/// The synthesized params are, in order: title, author email, slack text.
fn mined_chain() -> Vec<u8> {
    let mut miner = Miner::default();
    assert!(miner
        .observe(&chain_run(
            "Fix login A",
            "alice@acme.com",
            401,
            9001,
            "ts-1"
        ))
        .unwrap()
        .is_none());
    assert!(miner
        .observe(&chain_run("Fix login B", "bob@acme.com", 402, 9002, "ts-2"))
        .unwrap()
        .is_none());
    let candidate = miner
        .observe(&chain_run(
            "Fix login C",
            "carol@acme.com",
            403,
            9003,
            "ts-3",
        ))
        .unwrap()
        .expect("third structurally identical run must promote the hot path");
    compile(&candidate.function).expect("mined skill must compile to wasm")
}

/// End-to-end: mine → codegen → runtime, executed with fresh run-4 inputs.
#[test]
fn miner_codegen_runtime_chain_executes_run_4_inputs() {
    let wasm = mined_chain();
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&wasm).unwrap();

    // Run 4: inputs never seen during mining.
    let params = vec![
        json!("Fix login D"),
        json!("dave@acme.com"),
        json!("issue 404 filed"),
    ];
    let executor = Scripted::new(vec![
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
        json!({ "row": 9004 }),
        json!({ "ok": true, "ts": "ts-4" }),
    ]);
    let (outcome, executor) = runtime.execute(&skill, &params, executor);

    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. })
            if *result == json!({ "ok": true, "ts": "ts-4" })
    ));
    assert_eq!(executor.calls.len(), 3);
    assert_eq!(
        executor.calls[0],
        (
            "github-mcp".into(),
            "create_issue".into(),
            json!({ "labels": ["bug"], "title": "Fix login D" })
        )
    );
    assert_eq!(
        executor.calls[1],
        (
            "postgres-mcp".into(),
            "insert_row".into(),
            json!({ "author": "dave@acme.com", "issue_id": 404 })
        )
    );
    assert_eq!(
        executor.calls[2],
        (
            "slack-mcp".into(),
            "post_message".into(),
            json!({ "channel": "#deploys", "text": "issue 404 filed" })
        )
    );
}

/// Schema drift: the guard on step 0's output deopts before the downstream
/// tools execute.
#[test]
fn schema_drift_deopts_before_downstream_tools() {
    let wasm = mined_chain();
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&wasm).unwrap();
    let params = vec![
        json!("Fix login E"),
        json!("erin@acme.com"),
        json!("issue 405 filed"),
    ];

    // The GitHub output drifted: issue_id came back a string, not a number.
    let executor = Scripted::new(vec![
        json!({ "issue_id": "405", "url": "https://git.example/x/405" }),
        json!({ "row": 9005 }),
        json!({ "ok": true, "ts": "ts-5" }),
    ]);
    let (outcome, executor) = runtime.execute(&skill, &params, executor);

    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Deopted { ref detail, .. })
            if *detail == "step 0 output at $.issue_id is no longer Number"
    ));
    assert_eq!(
        executor.calls.len(),
        1,
        "guard must halt before downstream tools"
    );
    assert_eq!(executor.calls[0].0, "github-mcp");
}

/// Multi-block control flow: a branch over extracted data picks between two
/// tool paths, and the fast path returns early without touching the slow one.
#[test]
fn multi_block_branching_and_early_return() {
    // b0: payload = param; mode = payload.$.mode; branch fast ? b1 : b2
    // b1 (early return): quick = call fast-mcp/quick; return quick
    // b2: thorough = call slow-mcp/thorough; return thorough
    let function = Function {
        blocks: vec![
            Block {
                ops: vec![
                    IrOp::Param {
                        index: 0,
                        schema: JsonType::Object,
                    },
                    IrOp::JsonExtract {
                        source: ValueId(0),
                        path: "$.mode".into(),
                    },
                    IrOp::Branch {
                        condition: Predicate::JsonEq {
                            source: ValueId(1),
                            path: "$".into(),
                            expected: json!("fast"),
                        },
                        then_block: BlockId(1),
                        else_block: BlockId(2),
                    },
                ],
            },
            Block {
                ops: vec![
                    IrOp::CallTool {
                        server: "fast-mcp".into(),
                        tool: "quick".into(),
                        args_template: ValueTemplate::Literal(json!({})),
                    },
                    IrOp::Return { value: ValueId(3) },
                ],
            },
            Block {
                ops: vec![
                    IrOp::CallTool {
                        server: "slow-mcp".into(),
                        tool: "thorough".into(),
                        args_template: ValueTemplate::Literal(json!({})),
                    },
                    IrOp::Return { value: ValueId(5) },
                ],
            },
        ],
    };
    let wasm = compile(&function).unwrap();
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&wasm).unwrap();

    let fast = Scripted::new(vec![json!({ "ok": "quick" })]);
    let (outcome, fast) = runtime.execute(&skill, &[json!({ "mode": "fast" })], fast);
    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. }) if *result == json!({ "ok": "quick" })
    ));
    assert_eq!(
        fast.calls,
        vec![("fast-mcp".into(), "quick".into(), json!({}))]
    );

    let slow = Scripted::new(vec![json!({ "ok": "thorough" })]);
    let (outcome, slow) = runtime.execute(&skill, &[json!({ "mode": "slow" })], slow);
    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. }) if *result == json!({ "ok": "thorough" })
    ));
    assert_eq!(
        slow.calls,
        vec![("slow-mcp".into(), "thorough".into(), json!({}))]
    );
}

/// A one-unit fuel budget exhausts before any tool runs.
#[test]
fn fuel_exhaustion_is_reported_cleanly() {
    let wasm = mined_chain();
    let runtime = SkillRuntime::new().unwrap().with_fuel_budget(1);
    let skill = runtime.compile(&wasm).unwrap();
    let executor = Scripted::new(vec![]);
    let (error, executor) =
        runtime.execute(&skill, &[json!("a"), json!("b"), json!("c")], executor);
    assert_eq!(error.unwrap_err(), RuntimeError::FuelExhausted);
    assert!(executor.calls.is_empty());
}

/// An unlisted `(server, tool)` pair is rejected before the executor runs.
#[test]
fn tool_allowlist_rejection_blocks_executor() {
    let wasm = mined_chain();
    let runtime = SkillRuntime::new()
        .unwrap()
        .allow_tool("github-mcp", "create_issue");
    let skill = runtime.compile(&wasm).unwrap();
    let params = vec![
        json!("Fix login F"),
        json!("frank@acme.com"),
        json!("issue 406 filed"),
    ];
    let executor = Scripted::new(vec![
        json!({ "issue_id": 406, "url": "https://git.example/x/406" }),
    ]);

    let (error, executor) = runtime.execute(&skill, &params, executor);
    assert_eq!(
        error.unwrap_err(),
        RuntimeError::ToolBlocked {
            server: "postgres-mcp".into(),
            tool: "insert_row".into(),
        }
    );
    assert_eq!(
        executor.calls.len(),
        1,
        "blocked call must never reach the executor"
    );
    assert_eq!(executor.calls[0].0, "github-mcp");
}

/// A module importing a host function outside the ABI contract is rejected at
/// instantiation.
#[test]
fn unknown_import_is_rejected_at_instantiation() {
    let mut module = wasm_encoder::Module::new();
    let mut types = wasm_encoder::TypeSection::new();
    types
        .ty()
        .function(vec![], vec![wasm_encoder::ValType::I32]);
    module.section(&types);
    let mut imports = wasm_encoder::ImportSection::new();
    imports.import(
        "env",
        "not_in_the_abi",
        wasm_encoder::EntityType::Function(0),
    );
    module.section(&imports);
    let mut functions = wasm_encoder::FunctionSection::new();
    functions.function(0); // type 0: the local `run` body
    module.section(&functions);
    let mut exports = wasm_encoder::ExportSection::new();
    exports.export("run", wasm_encoder::ExportKind::Func, 1); // func 1 = after the import
    module.section(&exports);
    let mut code = wasm_encoder::CodeSection::new();
    let mut body = wasm_encoder::Function::new(vec![]);
    body.instruction(&wasm_encoder::Instruction::I32Const(0));
    body.instruction(&wasm_encoder::Instruction::End);
    code.function(&body);
    module.section(&code);

    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&module.finish()).unwrap();
    let (error, _) = runtime.execute(&skill, &[], Scripted::new(vec![]));
    let error = error.unwrap_err();
    assert!(
        matches!(error, RuntimeError::Sandbox(_)),
        "unknown import must surface as a sandbox error, got {error:?}"
    );
}

/// End-to-end regression for the reserved-`$ref` bypass: a literal
/// `{"$ref": 0}` payload (e.g. a JSON-Schema argument) must reach the tool
/// verbatim as data, never reinterpreted as a reference slot.
#[test]
fn literal_ref_key_payload_passes_through_as_data() {
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::CallTool {
                    server: "schema-mcp".into(),
                    tool: "validate".into(),
                    args_template: ValueTemplate::Literal(json!({ "schema": { "$ref": 0 } })),
                },
                IrOp::Return { value: ValueId(0) },
            ],
        }],
    };
    let wasm = compile(&function).unwrap();
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&wasm).unwrap();
    let executor = Scripted::new(vec![json!({ "valid": true })]);
    let (outcome, executor) = runtime.execute(&skill, &[], executor);

    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. }) if *result == json!({ "valid": true })
    ));
    assert_eq!(
        executor.calls,
        vec![(
            "schema-mcp".into(),
            "validate".into(),
            json!({ "schema": { "$ref": 0 } }),
        )]
    );
}

/// Regression: escaped keys (containing `.` or `[`) must resolve to the flat
/// key's value, not to a nested expansion — miner and runtime share the same
/// parser, so the lifted path round-trips.
#[test]
fn json_extract_resolves_escaped_keys() {
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::Param {
                    index: 0,
                    schema: JsonType::Object,
                },
                IrOp::JsonExtract {
                    source: ValueId(0),
                    path: "$[\"a.b\"]".into(),
                },
                IrOp::Return { value: ValueId(1) },
            ],
        }],
    };
    let wasm = compile(&function).unwrap();
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&wasm).unwrap();
    let (outcome, _) = runtime.execute(
        &skill,
        &[json!({ "a": { "b": "nested" }, "a.b": "flat" })],
        Scripted::new(vec![]),
    );

    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. }) if *result == json!("flat")
    ));
}

/// Regression: an oversized upstream tool response must be rejected cleanly
/// at the host handle budget instead of being retained without bound.
#[test]
fn oversized_tool_response_hits_handle_budget() {
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::CallTool {
                    server: "big-mcp".into(),
                    tool: "dump".into(),
                    args_template: ValueTemplate::Literal(json!({})),
                },
                IrOp::Return { value: ValueId(0) },
            ],
        }],
    };
    let wasm = compile(&function).unwrap();
    let runtime = SkillRuntime::new().unwrap().with_max_handle_bytes(1024);
    let skill = runtime.compile(&wasm).unwrap();
    let executor = Scripted::new(vec![Value::String("x".repeat(4096))]);

    let (error, executor) = runtime.execute(&skill, &[], executor);
    assert_eq!(error.unwrap_err(), RuntimeError::HandleBudgetExceeded);
    assert_eq!(
        executor.calls.len(),
        1,
        "the tool call itself ran; only retention was refused"
    );
}
