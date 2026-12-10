//! Milestone 5 acceptance tests: the verifier promotes only 100%-equivalent
//! candidates and rejects every divergence with a structured error.

use crate::{verify, ReplayExecutor, VerifiedSkill, VerifyConfig, VerifyError};
use serde_json::{json, Value};
use skillc_codegen::compile;
use skillc_ir::{Block, Function, IrOp, ValueId, ValueTemplate};
use skillc_miner::{Miner, MinerConfig, PromotedCandidate, ToolCall, Trace};
use skillc_runtime::{ExecutionOutcome, SkillRuntime, ToolError, ToolExecutor};
use std::collections::BTreeSet;
use std::collections::VecDeque;

/// Executor for the post-verification run-4 smoke test: serves canned outputs
/// and records every call.
struct Scripted {
    outputs: VecDeque<Value>,
}

impl Scripted {
    fn new(outputs: Vec<Value>) -> Self {
        Self {
            outputs: outputs.into(),
        }
    }
}

impl ToolExecutor for Scripted {
    fn call_tool(&mut self, _server: &str, _tool: &str, _args: Value) -> Result<Value, ToolError> {
        self.outputs
            .pop_front()
            .ok_or_else(|| ToolError::Failed("no scripted output left".into()))
    }
}

/// The GitHub → Postgres → Slack chain, parameterized per run. With
/// `issue_id` as a string, run 2 drifts off the number schema the other runs
/// observed.
fn chain_run(title: &str, email: &str, issue_id: Value, row_id: i64, ts: &str) -> Trace {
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

/// Mine the 3-step chain into a candidate.
fn mined_candidate() -> PromotedCandidate {
    let mut miner = Miner::new(MinerConfig::default());
    assert!(miner
        .observe(&chain_run(
            "Fix login A",
            "alice@acme.com",
            json!(401),
            9001,
            "ts-1"
        ))
        .unwrap()
        .is_none());
    assert!(miner
        .observe(&chain_run(
            "Fix login B",
            "bob@acme.com",
            json!(402),
            9002,
            "ts-2"
        ))
        .unwrap()
        .is_none());
    miner
        .observe(&chain_run(
            "Fix login C",
            "carol@acme.com",
            json!(403),
            9003,
            "ts-3",
        ))
        .unwrap()
        .expect("third structurally identical run must promote the hot path")
}

/// A minimal hand-built single-call function plus its recorded trace.
fn single_call_candidate(args: Value, output: Value) -> PromotedCandidate {
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::CallTool {
                    server: "github-mcp".into(),
                    tool: "create_issue".into(),
                    args_template: ValueTemplate::Literal(args),
                },
                IrOp::Return { value: ValueId(0) },
            ],
        }],
    };
    PromotedCandidate {
        hash: blake3::hash(b"single-call"),
        function,
        traces: vec![Trace {
            trigger: json!({}),
            steps: vec![ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({}),
                output,
                success: true,
            }],
        }],
        replay_inputs: vec![vec![]],
    }
}

/// Happy path: mine → verify → the artifact replays run 4 cleanly.
#[test]
fn verifies_mined_chain_and_artifact_runs_fresh_inputs() {
    let candidate = mined_candidate();
    assert_eq!(candidate.traces.len(), 3, "promotion keeps all three runs");
    assert_eq!(candidate.replay_inputs.len(), 3);

    let verified = verify(&candidate, &VerifyConfig::default())
        .expect("all three recorded runs must replay with 100% equivalence");
    assert_eq!(verified.verified_runs, 3);

    // Exactly the minimal capability allowlist derived from CallTool ops.
    let mut expected = BTreeSet::new();
    expected.insert(("github-mcp".into(), "create_issue".into()));
    expected.insert(("postgres-mcp".into(), "insert_row".into()));
    expected.insert(("slack-mcp".into(), "post_message".into()));
    assert_eq!(verified.allowed_tools, expected);

    // The digest is the BLAKE3 hash of the emitted bytecode, deterministic
    // across verifications.
    assert_eq!(verified.wasm_hash, blake3::hash(&verified.wasm_bytes));
    assert_eq!(
        verified.wasm_hash,
        verify(&candidate, &VerifyConfig::default())
            .unwrap()
            .wasm_hash
    );
    assert!(!verified.wasm_bytes.is_empty());
    assert!(
        verified.max_fuel_used > 0,
        "fuel must be measured, not assumed"
    );

    // Run 4: the persisted artifact executes on inputs never seen while
    // mining, producing the same final output as its last tool call.
    let runtime = SkillRuntime::new().unwrap();
    let skill = runtime.compile(&verified.wasm_bytes).unwrap();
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
    let (outcome, _) = runtime.execute(&skill, &params, executor);
    assert!(matches!(
        outcome,
        Ok(ExecutionOutcome::Completed { ref result, .. }) if *result == json!({ "ok": true, "ts": "ts-4" })
    ));
}

/// Mixed-type drift: run 2's `issue_id` is a string, the guard pinning the
/// mined Number schema deopts, and promotion is rejected cleanly.
#[test]
fn mixed_type_drift_rejects_promotion_via_guard_deopt() {
    let mut miner = Miner::new(MinerConfig::default());
    assert!(miner
        .observe(&chain_run(
            "Fix login A",
            "alice@acme.com",
            json!(401),
            9001,
            "ts-1"
        ))
        .unwrap()
        .is_none());
    assert!(miner
        .observe(&chain_run(
            "Fix login B",
            "bob@acme.com",
            json!("402"),
            9002,
            "ts-2"
        ))
        .unwrap()
        .is_none());
    let candidate = miner
        .observe(&chain_run(
            "Fix login C",
            "carol@acme.com",
            json!(403),
            9003,
            "ts-3",
        ))
        .unwrap()
        .expect("same structural shape regardless of literal types");

    let error = verify(&candidate, &VerifyConfig::default())
        .expect_err("a guard deopt during replay must reject promotion");
    assert!(
        matches!(
            &error,
            VerifyError::Deopted { run: 1, detail }
                if detail.contains("$.issue_id") && detail.contains("no longer Number")
        ),
        "expected the run-1 guard deopt, got {error}"
    );
}

/// The skill computes arguments from its inputs; if the recorded arguments
/// disagree, replay rejects with the structured argument mismatch.
#[test]
fn argument_mismatch_rejects_promotion() {
    let mut candidate = mined_candidate();
    candidate.traces[0].steps[0].arguments["title"] = json!("TAMPERED");

    let error = verify(&candidate, &VerifyConfig::default())
        .expect_err("recorded arguments that disagree with the skill's must reject");
    assert!(
        matches!(
            &error,
            VerifyError::ArgumentMismatch { run: 0, step: 0, expected, .. }
                if expected["title"] == json!("TAMPERED")
        ),
        "expected an argument mismatch on run 0 step 0, got {error}"
    );
}

/// A skill that calls more tools than the trace records is rejected.
#[test]
fn unexpected_extra_call_rejects_promotion() {
    // Two calls in the function, only one in the recorded trace.
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::CallTool {
                    server: "github-mcp".into(),
                    tool: "create_issue".into(),
                    args_template: ValueTemplate::Literal(json!({})),
                },
                IrOp::CallTool {
                    server: "slack-mcp".into(),
                    tool: "post_message".into(),
                    args_template: ValueTemplate::Literal(json!({})),
                },
                IrOp::Return { value: ValueId(1) },
            ],
        }],
    };
    let candidate = PromotedCandidate {
        hash: blake3::hash(b"extra-call"),
        function,
        traces: vec![Trace {
            trigger: json!({}),
            steps: vec![ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({}),
                output: json!({ "issue_id": 1 }),
                success: true,
            }],
        }],
        replay_inputs: vec![vec![]],
    };

    let error = verify(&candidate, &VerifyConfig::default())
        .expect_err("calling beyond the recorded trace must reject");
    assert!(
        matches!(error, VerifyError::UnexpectedCall { run: 0, step: 1 }),
        "expected an unexpected-call rejection at step 1, got {error}"
    );
}

/// A skill that completes while recorded steps were never consumed is
/// rejected, even when its output would match.
#[test]
fn unconsumed_recorded_steps_reject_promotion() {
    // The function stops after the first call; the trace records two steps.
    let mut candidate = single_call_candidate(json!({}), json!({ "issue_id": 1 }));
    candidate.traces[0].steps.push(ToolCall {
        server: "slack-mcp".into(),
        tool: "post_message".into(),
        arguments: json!({}),
        output: json!({ "ok": true }),
        success: true,
    });

    let error = verify(&candidate, &VerifyConfig::default())
        .expect_err("completing with recorded steps left over must reject");
    assert!(
        matches!(
            error,
            VerifyError::UnconsumedSteps {
                run: 0,
                remaining: 1
            }
        ),
        "expected one unconsumed recorded step, got {error}"
    );
}

/// A skill that transforms the recorded output (here: extracts a field
/// instead of returning the response) fails the 100%-output equivalence.
#[test]
fn final_output_mismatch_rejects_promotion() {
    let function = Function {
        blocks: vec![Block {
            ops: vec![
                IrOp::CallTool {
                    server: "github-mcp".into(),
                    tool: "create_issue".into(),
                    args_template: ValueTemplate::Literal(json!({})),
                },
                IrOp::JsonExtract {
                    source: ValueId(0),
                    path: "$.url".into(),
                },
                IrOp::Return { value: ValueId(1) },
            ],
        }],
    };
    let candidate = PromotedCandidate {
        hash: blake3::hash(b"output-mismatch"),
        function,
        traces: vec![Trace {
            trigger: json!({}),
            steps: vec![ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({}),
                output: json!({ "issue_id": 1, "url": "https://git.example/x/1" }),
                success: true,
            }],
        }],
        replay_inputs: vec![vec![]],
    };

    let error = verify(&candidate, &VerifyConfig::default())
        .expect_err("a transformed final output is not 100% equivalent");
    assert!(
        matches!(
            &error,
            VerifyError::OutputMismatch { run: 0, expected, actual }
                if expected == &json!({ "issue_id": 1, "url": "https://git.example/x/1" })
                    && actual == &json!("https://git.example/x/1")
        ),
        "expected an output mismatch, got {error}"
    );
}

/// A fuel budget too small for even one replay run rejects promotion cleanly.
#[test]
fn insufficient_fuel_budget_rejects_promotion() {
    let candidate = mined_candidate();
    let config = VerifyConfig {
        fuel_budget: 1,
        ..VerifyConfig::default()
    };

    let error = verify(&candidate, &config)
        .expect_err("a one-unit fuel budget must exhaust before any useful work");
    assert!(
        matches!(error, VerifyError::FuelExhausted { run: 0 }),
        "expected fuel exhaustion on run 0, got {error}"
    );
}

/// The replay executor is deterministic and side-effect free: same trace
/// replayed twice yields the same outputs, and a clean replay leaves no
/// mismatch recorded.
#[test]
fn replay_executor_serves_recorded_outputs_deterministically() {
    let candidate = mined_candidate();
    let trace = &candidate.traces[0];
    let mut executor = ReplayExecutor::new(trace.steps.clone());

    for step in &trace.steps {
        let output = executor
            .call_tool(&step.server, &step.tool, step.arguments.clone())
            .expect("recorded step must replay");
        assert_eq!(output, step.output);
    }
    assert_eq!(executor.consumed(), trace.steps.len());
    assert!(
        executor.mismatch.is_none(),
        "a clean replay records no mismatch"
    );
}

/// Compiled skill sanity: the miner's function must always compile before
/// verification is attempted (defensive pairing with skillc-codegen).
#[test]
fn mined_chain_compiles() {
    let candidate = mined_candidate();
    assert!(compile(&candidate.function).is_ok());
}

/// The verified artifact's fields round-trip the candidate's identity.
#[test]
fn verified_skill_copies_candidate_identity() {
    let candidate = mined_candidate();
    let verified: VerifiedSkill =
        verify(&candidate, &VerifyConfig::default()).expect("happy path must verify");
    assert_eq!(verified.structural_hash, candidate.hash);
    assert_eq!(verified.function, candidate.function);
}
