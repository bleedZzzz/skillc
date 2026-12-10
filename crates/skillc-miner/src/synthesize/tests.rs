//! Synthesis scenario tests: multi-step chains, divergent traces, and
//! ambiguous-value guards.

use crate::*;
use serde_json::json;
use skillc_ir::{
    json_get, validate, DeoptReason, IrOp, JsonType, Predicate, ValueId, ValueTemplate,
};
use std::collections::BTreeMap;

/// GitHub -> Postgres -> Slack chain with varying ids/emails across runs.
/// `title` and `author_email` come from the trigger; `issue_id` flows from
/// step 0's output; `text` varies but links to nothing; `channel` and the
/// `labels` entry stay identical in every run.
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

fn object(entries: &[(&str, ValueTemplate)]) -> ValueTemplate {
    ValueTemplate::Object(
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

#[test]
fn three_run_chain_synthesizes_a_valid_parameterized_function() {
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
    let function = &candidate.function;

    assert!(validate(function).is_ok());
    assert_eq!(candidate.hash, structural_hash(&lift(&candidate.traces[0])));

    // Ops layout: params first by discovery, extract + type guard, one call
    // per step, return of the last step's output.
    let ops = &function.blocks[0].ops;
    assert_eq!(ops.len(), 9);
    assert_eq!(
        ops[0],
        IrOp::Param {
            index: 0,
            schema: JsonType::String
        }
    );
    assert_eq!(
        ops[1],
        IrOp::CallTool {
            server: "github-mcp".into(),
            tool: "create_issue".into(),
            args_template: object(&[
                (
                    "labels",
                    ValueTemplate::Array(vec![ValueTemplate::Literal("bug".into())])
                ),
                ("title", ValueTemplate::Ref { id: ValueId(0) }),
            ]),
        }
    );
    assert_eq!(
        ops[2],
        IrOp::Param {
            index: 1,
            schema: JsonType::String
        }
    );
    assert_eq!(
        ops[3],
        IrOp::JsonExtract {
            source: ValueId(1),
            path: "$.issue_id".into()
        }
    );
    assert_eq!(
        ops[4],
        IrOp::Guard {
            condition: Predicate::JsonIs {
                source: ValueId(3),
                schema: JsonType::Number
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "step 0 output at $.issue_id is no longer Number".into(),
            },
        }
    );
    assert_eq!(
        ops[5],
        IrOp::CallTool {
            server: "postgres-mcp".into(),
            tool: "insert_row".into(),
            args_template: object(&[
                ("author", ValueTemplate::Ref { id: ValueId(2) }),
                ("issue_id", ValueTemplate::Ref { id: ValueId(3) }),
            ]),
        }
    );
    assert_eq!(
        ops[6],
        IrOp::Param {
            index: 2,
            schema: JsonType::String
        }
    );
    assert_eq!(
        ops[7],
        IrOp::CallTool {
            server: "slack-mcp".into(),
            tool: "post_message".into(),
            args_template: object(&[
                ("channel", ValueTemplate::Literal("#deploys".into())),
                ("text", ValueTemplate::Ref { id: ValueId(6) }),
            ]),
        }
    );
    assert_eq!(ops[8], IrOp::Return { value: ValueId(7) });

    // Replay handoff: one argument list per recorded trace, indexed by param.
    assert_eq!(candidate.traces.len(), 3);
    assert_eq!(candidate.replay_inputs.len(), 3);
    assert_eq!(
        candidate.replay_inputs[0],
        vec![
            json!("Fix login A"),
            json!("alice@acme.com"),
            json!("issue 401 filed")
        ]
    );
    assert_eq!(
        candidate.replay_inputs[2],
        vec![
            json!("Fix login C"),
            json!("carol@acme.com"),
            json!("issue 403 filed")
        ]
    );
}

#[test]
fn reused_trigger_field_emits_one_deduplicated_param() {
    let run = |email: &str| Trace {
        trigger: json!({ "user": { "email": email } }),
        steps: vec![
            ToolCall {
                server: "s".into(),
                tool: "one".into(),
                arguments: json!({ "from": email }),
                output: json!({ "sent": true }),
                success: true,
            },
            ToolCall {
                server: "s".into(),
                tool: "two".into(),
                arguments: json!({ "cc": email }),
                output: json!({}),
                success: true,
            },
        ],
    };
    let mut miner = Miner::default();
    assert_eq!(miner.observe(&run("alice@acme.com")).unwrap(), None);
    assert_eq!(miner.observe(&run("bob@acme.com")).unwrap(), None);
    let candidate = miner
        .observe(&run("carol@acme.com"))
        .unwrap()
        .expect("must promote");
    let function = &candidate.function;
    assert!(validate(function).is_ok());

    let ops = &function.blocks[0].ops;
    let param_count = ops
        .iter()
        .filter(|op| matches!(op, IrOp::Param { .. }))
        .count();
    assert_eq!(
        param_count, 1,
        "one trigger field reused by two steps is one param"
    );
    assert_eq!(ops.len(), 4);
    assert_eq!(
        ops[0],
        IrOp::Param {
            index: 0,
            schema: JsonType::String
        }
    );
    assert_eq!(
        ops[1],
        IrOp::CallTool {
            server: "s".into(),
            tool: "one".into(),
            args_template: object(&[("from", ValueTemplate::Ref { id: ValueId(0) })]),
        }
    );
    assert_eq!(
        ops[2],
        IrOp::CallTool {
            server: "s".into(),
            tool: "two".into(),
            args_template: object(&[("cc", ValueTemplate::Ref { id: ValueId(0) })]),
        }
    );
    assert_eq!(ops[3], IrOp::Return { value: ValueId(2) });

    assert_eq!(
        candidate.replay_inputs,
        vec![
            vec![json!("alice@acme.com")],
            vec![json!("bob@acme.com")],
            vec![json!("carol@acme.com")],
        ]
    );
}

#[test]
fn divergent_traces_do_not_merge() {
    let mut miner = Miner::default();
    let base = chain_run("Fix login A", "alice@acme.com", 401, 9001, "ts-1");
    let mut divergent = chain_run("Fix login B", "bob@acme.com", 402, 9002, "ts-2");
    // Different tool name: a different node, a different structural hash.
    divergent.steps[1].tool = "upsert_row".into();

    assert_eq!(miner.observe(&base).unwrap(), None);
    assert_eq!(miner.observe(&divergent).unwrap(), None);
    // Cluster "base" is at 2/3; the divergent run went to its own cluster.
    assert_eq!(miner.observe(&base).unwrap(), None);
    assert!(miner.observe(&base).unwrap().is_some());
}

#[test]
fn coincidental_value_matches_are_isolated_by_clustering() {
    // Run 1: step 1's `id` argument equals step 0's output id — a real or
    // coincidental link; either way it lifts to a ref.
    // Run 2: identical call shape, but step 0 outputs a different id, so the
    // same argument stays a literal. The templates differ structurally, the
    // runs land in different clusters, and three observations never merge.
    let run_with_link = Trace {
        trigger: json!({}),
        steps: vec![
            ToolCall {
                server: "s".into(),
                tool: "make".into(),
                arguments: json!({}),
                output: json!({ "id": 402 }),
                success: true,
            },
            ToolCall {
                server: "s".into(),
                tool: "use".into(),
                arguments: json!({ "id": 402 }),
                output: json!({}),
                success: true,
            },
        ],
    };
    let mut run_without_link = run_with_link.clone();
    run_without_link.steps[0].output = json!({ "id": 999 });

    let mut miner = Miner::default();
    assert_eq!(miner.observe(&run_with_link).unwrap(), None);
    assert_eq!(miner.observe(&run_without_link).unwrap(), None);
    assert_eq!(miner.observe(&run_with_link).unwrap(), None);
}

#[test]
fn ambiguous_values_are_never_linked() {
    // Bools, small ints, and short strings never link — not to the trigger,
    // not to earlier outputs — so the compiled skill needs no params and no
    // extracts (and therefore no guards) at all.
    let run = Trace {
        trigger: json!({ "flag": true }),
        steps: vec![
            ToolCall {
                server: "s".into(),
                tool: "one".into(),
                arguments: json!({ "flag": true, "count": 1, "tag": "hi" }),
                output: json!({ "ok": true, "count": 1 }),
                success: true,
            },
            ToolCall {
                server: "s".into(),
                tool: "two".into(),
                arguments: json!({ "flag": true, "count": 1, "tag": "hi" }),
                output: json!({ "done": true }),
                success: true,
            },
        ],
    };
    let mut miner = Miner::default();
    assert_eq!(miner.observe(&run).unwrap(), None);
    assert_eq!(miner.observe(&run).unwrap(), None);
    let candidate = miner.observe(&run).unwrap().expect("must synthesize");
    let function = &candidate.function;

    let ops = &function.blocks[0].ops;
    assert_eq!(
        ops.len(),
        3,
        "two call tools plus return, no params/extracts"
    );
    assert!(ops.iter().all(|op| !matches!(
        op,
        IrOp::JsonExtract { .. } | IrOp::Param { .. } | IrOp::Guard { .. }
    )));
    let expected_args = || {
        object(&[
            ("count", ValueTemplate::Literal(json!(1))),
            ("flag", ValueTemplate::Literal(json!(true))),
            ("tag", ValueTemplate::Literal(json!("hi"))),
        ])
    };
    assert_eq!(
        ops[0],
        IrOp::CallTool {
            server: "s".into(),
            tool: "one".into(),
            args_template: expected_args(),
        }
    );
    assert_eq!(
        ops[1],
        IrOp::CallTool {
            server: "s".into(),
            tool: "two".into(),
            args_template: expected_args(),
        }
    );
    assert_eq!(ops[2], IrOp::Return { value: ValueId(1) });
}

#[test]
fn json_get_resolves_lifted_paths() {
    // The shared resolver lives in skillc-ir; miner and runtime must agree.
    let value = json!({ "a": { "b": [10, 20] }, "c": 7 });
    assert_eq!(json_get(&value, "$.a.b[1]"), Some(&json!(20)));
    assert_eq!(json_get(&value, "$.c"), Some(&json!(7)));
    assert_eq!(json_get(&value, "$"), Some(&value));
    assert_eq!(json_get(&value, "$.a.b[5]"), None);
    assert_eq!(json_get(&value, "$.missing"), None);
    assert_eq!(json_get(&value, "a.b"), None);
}
