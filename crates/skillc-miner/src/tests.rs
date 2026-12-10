//! Unit tests for lifting, structural hashing, and threshold gating.

use crate::*;
use serde_json::json;

/// Regression: a trigger holding both a nested expansion and a flat key whose
/// name embeds path syntax must record the flat key as an escaped bracket
/// segment, so synthesis and the runtime resolve the recorded leaf — not the
/// nested one.
#[test]
fn dotted_and_bracketed_keys_encode_unambiguously() {
    let trace = Trace {
        trigger: json!({ "a": { "b": "SECRET-VALUE" }, "a.b": "PUBLIC-VALUE" }),
        steps: vec![ToolCall {
            server: "s".into(),
            tool: "t".into(),
            arguments: json!({ "q": "PUBLIC-VALUE" }),
            output: json!({}),
            success: true,
        }],
    };
    let lifted = lift(&trace);
    assert_eq!(
        lifted.steps[0].args_template,
        SymbolicValue::Object(
            [(
                "q".to_string(),
                SymbolicValue::Ref {
                    source: Source::Trigger,
                    path: "$[\"a.b\"]".into(),
                }
            )]
            .into_iter()
            .collect()
        )
    );
    // And the recorded path must resolve back to the flat leaf, not "a"→"b".
    assert_eq!(
        skillc_ir::json_get(&trace.trigger, "$[\"a.b\"]"),
        Some(&json!("PUBLIC-VALUE"))
    );
}

#[test]
fn is_distinguishing_rejects_common_scalars() {
    assert!(!is_distinguishing(&json!(true)));
    assert!(!is_distinguishing(&json!(false)));
    assert!(!is_distinguishing(&serde_json::Value::Null));
    assert!(!is_distinguishing(&json!(1)));
    assert!(!is_distinguishing(&json!(9)));
    assert!(!is_distinguishing(&json!(-9)));
    assert!(is_distinguishing(&json!(10)));
    assert!(is_distinguishing(&json!(402)));
    assert!(!is_distinguishing(&json!("ab")));
    assert!(is_distinguishing(&json!("abc")));
    assert!(is_distinguishing(&json!("alice@acme.com")));
}

#[test]
fn lifting_links_trigger_and_output_refs() {
    let trace = Trace {
        trigger: json!({ "issue": { "title": "Fix login", "author_email": "alice@acme.com" } }),
        steps: vec![
            ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({ "labels": ["bug"], "title": "Fix login" }),
                output: json!({ "issue_id": 402 }),
                success: true,
            },
            ToolCall {
                server: "postgres-mcp".into(),
                tool: "insert_row".into(),
                arguments: json!({ "author": "alice@acme.com", "issue_id": 402 }),
                output: json!({ "row": 9001 }),
                success: true,
            },
        ],
    };
    let lifted = lift(&trace);
    assert_eq!(
        lifted.steps[0].args_template,
        SymbolicValue::Object(
            [
                (
                    "labels".into(),
                    SymbolicValue::Array(vec![SymbolicValue::Literal("bug".into())])
                ),
                (
                    "title".into(),
                    SymbolicValue::Ref {
                        source: Source::Trigger,
                        path: "$.issue.title".into()
                    }
                ),
            ]
            .into_iter()
            .collect()
        )
    );
    assert_eq!(
        lifted.steps[1].args_template,
        SymbolicValue::Object(
            [
                (
                    "author".into(),
                    SymbolicValue::Ref {
                        source: Source::Trigger,
                        path: "$.issue.author_email".into()
                    }
                ),
                (
                    "issue_id".into(),
                    SymbolicValue::Ref {
                        source: Source::Step(0),
                        path: "$.issue_id".into()
                    }
                ),
            ]
            .into_iter()
            .collect()
        )
    );
}

#[test]
fn same_value_prefers_the_temporally_first_source() {
    let trace = Trace {
        trigger: json!({ "email": "alice@acme.com" }),
        steps: vec![
            ToolCall {
                server: "s".into(),
                tool: "one".into(),
                arguments: json!({}),
                output: json!({ "email": "alice@acme.com" }),
                success: true,
            },
            ToolCall {
                server: "s".into(),
                tool: "two".into(),
                arguments: json!({ "who": "alice@acme.com" }),
                output: json!({}),
                success: true,
            },
        ],
    };
    let lifted = lift(&trace);
    assert_eq!(
        lifted.steps[1].args_template,
        SymbolicValue::Object(
            [(
                "who".into(),
                SymbolicValue::Ref {
                    source: Source::Trigger,
                    path: "$.email".into()
                }
            )]
            .into_iter()
            .collect()
        )
    );
}

#[test]
fn duplicate_paths_pick_the_lexicographically_first_match() {
    let trace = Trace {
        trigger: json!({}),
        steps: vec![
            ToolCall {
                server: "s".into(),
                tool: "one".into(),
                arguments: json!({}),
                output: json!({ "b": 402, "a": 402 }),
                success: true,
            },
            ToolCall {
                server: "s".into(),
                tool: "two".into(),
                arguments: json!({ "x": 402 }),
                output: json!({}),
                success: true,
            },
        ],
    };
    let lifted = lift(&trace);
    assert_eq!(
        lifted.steps[1].args_template,
        SymbolicValue::Object(
            [(
                "x".into(),
                SymbolicValue::Ref {
                    source: Source::Step(0),
                    path: "$.a".into()
                }
            )]
            .into_iter()
            .collect()
        )
    );
}

/// A two-step run whose varying literals all link (name from the trigger, id
/// from step 0's output). Distinct `row` values change only concrete values.
fn two_step_trace(row: i64) -> Trace {
    Trace {
        trigger: json!({ "name": format!("row-{row}") }),
        steps: vec![
            ToolCall {
                server: "a".into(),
                tool: "make".into(),
                arguments: json!({ "name": format!("row-{row}") }),
                output: json!({ "id": row }),
                success: true,
            },
            ToolCall {
                server: "b".into(),
                tool: "log".into(),
                arguments: json!({ "id": row }),
                output: json!({}),
                success: true,
            },
        ],
    }
}

#[test]
fn runs_differing_only_in_literals_share_one_hash() {
    let a = lift(&two_step_trace(401));
    let b = lift(&two_step_trace(402));
    assert_eq!(structural_hash(&a), structural_hash(&b));
}

#[test]
fn different_tool_sequences_hash_differently() {
    let mut divergent = two_step_trace(401);
    divergent.steps[1].tool = "warn".into();
    assert_ne!(
        structural_hash(&lift(&two_step_trace(401))),
        structural_hash(&lift(&divergent))
    );
}

#[test]
fn failed_steps_never_count_toward_promotion() {
    let mut miner = Miner::default();
    let mut failed = two_step_trace(401);
    failed.steps[0].success = false;
    assert_eq!(miner.observe(&failed).unwrap(), None);
    assert_eq!(miner.observe(&two_step_trace(402)).unwrap(), None);
    assert_eq!(miner.observe(&two_step_trace(403)).unwrap(), None);
    // Only the three successful runs count: the cluster promotes here.
    assert!(miner.observe(&two_step_trace(404)).unwrap().is_some());
}

#[test]
fn traces_below_min_steps_are_ignored() {
    let mut miner = Miner::default();
    let single_step = Trace {
        trigger: json!({ "name": "row-1" }),
        steps: vec![ToolCall {
            server: "a".into(),
            tool: "make".into(),
            arguments: json!({ "name": "row-1" }),
            output: json!({ "id": 402 }),
            success: true,
        }],
    };
    for _ in 0..5 {
        assert_eq!(miner.observe(&single_step).unwrap(), None);
    }
}

#[test]
fn promotion_happens_exactly_once() {
    let mut miner = Miner::default();
    assert_eq!(miner.observe(&two_step_trace(401)).unwrap(), None);
    assert_eq!(miner.observe(&two_step_trace(402)).unwrap(), None);
    assert!(miner.observe(&two_step_trace(403)).unwrap().is_some());
    assert_eq!(miner.observe(&two_step_trace(404)).unwrap(), None);
}

/// M-1 regression: once a cluster promotes, its retained in-memory traces
/// and runs are released — they persist in the store's audit log instead,
/// and an unbounded `Miner` must not keep them alive forever.
#[test]
fn promotion_releases_the_clusters_retained_history() {
    let mut miner = Miner::new(MinerConfig::default());
    assert!(miner
        .observe(&two_step_trace(1))
        .expect("observe")
        .is_none());
    assert!(miner
        .observe(&two_step_trace(2))
        .expect("observe")
        .is_none());
    let candidate = miner
        .observe(&two_step_trace(3))
        .expect("observe")
        .expect("third run promotes");
    assert_eq!(
        candidate.traces.len(),
        3,
        "the candidate still carries all runs"
    );

    assert!(
        miner
            .clusters
            .values()
            .all(|cluster| cluster.traces.is_empty() && cluster.runs.is_empty()),
        "promoted clusters must release their retained history"
    );
    // The promoted flag still suppresses re-promotion after the clear.
    assert!(miner
        .observe(&two_step_trace(4))
        .expect("observe")
        .is_none());
}
