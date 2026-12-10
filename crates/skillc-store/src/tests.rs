//! Milestone 6 acceptance tests: persistence round-trips, fail-closed
//! integrity on read, telemetry, revocation, and trace audit logs.

use crate::{decode, encode, SkillRecord, SkillStore, StoreError, SKILLS};
use redb::ReadableTable;
use serde_json::{json, Value};
use skillc_ir::{Block, Function, IrOp, ValueId};
use skillc_miner::{Miner, MinerConfig, PromotedCandidate, ToolCall, Trace};
use skillc_runtime::{ExecutionOutcome, SkillRuntime, ToolError, ToolExecutor};
use skillc_verify::{verify, VerifiedSkill, VerifyConfig};
use std::collections::{BTreeSet, VecDeque};

/// Executor for the post-reload run-4 smoke test: serves canned outputs.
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

/// The GitHub → Postgres → Slack chain, parameterized per run.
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

/// A minimal artifact for storage-level tests; the Wasm bytes need not be
/// real because the store only ever hashes them.
fn fake_skill(seed: &[u8]) -> VerifiedSkill {
    let wasm_bytes = seed.to_vec();
    VerifiedSkill {
        structural_hash: blake3::hash(seed),
        wasm_hash: blake3::hash(&wasm_bytes),
        wasm_bytes,
        function: Function {
            blocks: vec![Block {
                ops: vec![IrOp::Return { value: ValueId(0) }],
            }],
        },
        allowed_tools: BTreeSet::from([("github-mcp".to_owned(), "create_issue".to_owned())]),
        verified_runs: 1,
        max_fuel_used: 100,
    }
}

#[test]
fn end_to_end_miner_verify_store_reload_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("skills.redb");

    let candidate = mined_candidate();
    let verified = verify(&candidate, &VerifyConfig::default())
        .expect("all three recorded runs must replay with 100% equivalence");
    let hash = verified.structural_hash.to_hex().to_string();

    // Persist, then close the database entirely.
    {
        let store = SkillStore::open(&path).unwrap();
        store
            .promote_skill(&verified, Some("triage-chain"))
            .unwrap();
    }

    // Reopen from disk and reload the skill.
    let store = SkillStore::open(&path).unwrap();
    let record = store.load_skill(&hash).unwrap();
    assert_eq!(record.wasm_hash, verified.wasm_hash.to_hex().as_str());
    assert_eq!(record.wasm_bytes, verified.wasm_bytes);
    assert_eq!(record.function, verified.function);
    assert_eq!(record.allowed_tools, verified.allowed_tools);
    assert_eq!(record.verified_runs, 3);
    assert_eq!(record.name.as_deref(), Some("triage-chain"));
    assert_eq!((record.hit_count, record.deopt_count), (0, 0));

    // The reloaded artifact executes cleanly in the sandbox with run-4
    // inputs, gated by the persisted capability manifest.
    let mut runtime = SkillRuntime::new().unwrap();
    for (server, tool) in &record.allowed_tools {
        runtime = runtime.allow_tool(server.as_str(), tool.as_str());
    }
    let skill = runtime.compile(&record.wasm_bytes).unwrap();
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

#[test]
fn tampered_wasm_bytes_fail_closed_on_load() {
    let (_dir, store) = SkillStore::ephemeral();
    let skill = fake_skill(b"tamper-target");
    store.promote_skill(&skill, None).unwrap();
    let key = skill.structural_hash.to_hex().to_string();

    // Corrupt exactly one stored byte, bypassing the store API, simulating
    // on-disk tampering.
    let txn = store.db.begin_write().unwrap();
    {
        let mut table = txn.open_table(SKILLS).unwrap();
        let mut record: SkillRecord =
            decode(table.get(key.as_str()).unwrap().unwrap().value()).unwrap();
        record.wasm_bytes[0] ^= 0xFF;
        table
            .insert(key.as_str(), encode(&record).as_slice())
            .unwrap();
    }
    txn.commit().unwrap();

    let error = store.load_skill(&key).unwrap_err();
    assert!(
        matches!(&error, StoreError::IntegrityMismatch { stored, computed }
            if stored == &skill.wasm_hash.to_hex().to_string() && computed != stored),
        "expected IntegrityMismatch, got {error}"
    );
}

#[test]
fn promote_refuses_wasm_hash_mismatch() {
    let (_dir, store) = SkillStore::ephemeral();
    let mut skill = fake_skill(b"honest");
    skill.wasm_hash = blake3::hash(b"other-bytes");
    let error = store.promote_skill(&skill, None).unwrap_err();
    assert!(
        matches!(error, StoreError::HashMismatch { .. }),
        "got {error:?}"
    );
    assert!(
        store.list_skills().unwrap().is_empty(),
        "nothing was written"
    );
}

#[test]
fn promote_is_idempotent_and_preserves_telemetry() {
    let (_dir, store) = SkillStore::ephemeral();
    let skill = fake_skill(b"same-bytes");
    let hash = skill.structural_hash.to_hex().to_string();
    store.promote_skill(&skill, Some("v1")).unwrap();
    store.record_execution(&hash, false).unwrap();
    store.record_execution(&hash, true).unwrap();

    // Re-promote without a name: artifact updated, name and telemetry kept.
    store.promote_skill(&skill, None).unwrap();
    let record = store.load_skill(&hash).unwrap();
    assert_eq!(record.name.as_deref(), Some("v1"));
    assert_eq!((record.hit_count, record.deopt_count), (1, 1));
    assert!(record.last_used_unix.is_some());

    // Re-promote with a new name replaces it, still preserving telemetry.
    store.promote_skill(&skill, Some("v2")).unwrap();
    let record = store.load_skill(&hash).unwrap();
    assert_eq!(record.name.as_deref(), Some("v2"));
    assert_eq!((record.hit_count, record.deopt_count), (1, 1));
    assert_eq!(store.list_skills().unwrap().len(), 1);
}

#[test]
fn record_execution_counts_hits_deopts_and_rejects_unknown() {
    let (_dir, store) = SkillStore::ephemeral();
    let skill = fake_skill(b"counted");
    store.promote_skill(&skill, None).unwrap();
    let hash = skill.structural_hash.to_hex().to_string();

    for _ in 0..3 {
        store.record_execution(&hash, false).unwrap();
    }
    store.record_execution(&hash, true).unwrap();
    let record = store.load_skill(&hash).unwrap();
    assert_eq!((record.hit_count, record.deopt_count), (3, 1));
    assert!(record.last_used_unix.unwrap() >= record.promoted_at_unix);

    let unknown = blake3::hash(b"unknown").to_hex();
    assert!(matches!(
        store.record_execution(&unknown, false),
        Err(StoreError::NotFound)
    ));
}

#[test]
fn list_summaries_and_revoke() {
    let (_dir, store) = SkillStore::ephemeral();
    let alpha = fake_skill(b"alpha");
    let beta = fake_skill(b"beta");
    store.promote_skill(&alpha, Some("alpha")).unwrap();
    store.promote_skill(&beta, None).unwrap();

    let summaries = store.list_skills().unwrap();
    assert_eq!(summaries.len(), 2);
    let summary = summaries
        .iter()
        .find(|summary| summary.name.as_deref() == Some("alpha"))
        .unwrap();
    assert_eq!(
        summary.structural_hash,
        alpha.structural_hash.to_hex().as_str()
    );
    assert_eq!(summary.allowed_tools, alpha.allowed_tools);
    assert_eq!(summary.verified_runs, 1);
    assert_eq!((summary.hit_count, summary.deopt_count), (0, 0));
    assert!(summary.last_used_unix.is_none());

    let hash = alpha.structural_hash.to_hex().to_string();
    store
        .append_trace(
            &hash,
            &chain_run("Fix login Z", "zoe@acme.com", json!(409), 9009, "ts-z"),
        )
        .unwrap();
    store.revoke_skill(&hash).unwrap();
    assert!(matches!(store.load_skill(&hash), Err(StoreError::NotFound)));
    assert!(matches!(
        store.revoke_skill(&hash),
        Err(StoreError::NotFound)
    ));
    assert_eq!(store.list_skills().unwrap().len(), 1);
    // M-1: the trace log is purged together with the revoked skill.
    assert!(store.list_traces(&hash, 10).unwrap().is_empty());
}

/// M-1 regression: the per-hash trace log is capped at
/// [`MAX_TRACES_PER_SKILL`]; the oldest records beyond the cap are dropped
/// and the database cannot grow without bound on one skill.
#[test]
fn trace_log_is_capped_per_hash() {
    let (_dir, store) = SkillStore::ephemeral();
    let hash = blake3::hash(b"capped").to_hex().to_string();
    for index in 0..(super::MAX_TRACES_PER_SKILL as u32 + 5) {
        let trace = Trace {
            trigger: json!({ "n": index }),
            steps: vec![ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({ "n": index }),
                output: json!({ "id": index }),
                success: true,
            }],
        };
        store.append_trace(&hash, &trace).unwrap();
    }
    let all = store
        .list_traces(&hash, super::MAX_TRACES_PER_SKILL * 2)
        .unwrap();
    assert_eq!(
        all.len(),
        super::MAX_TRACES_PER_SKILL,
        "log length is capped"
    );
    // The *newest* records survive; the oldest five were dropped.
    assert_eq!(all[0].trace.trigger, json!({ "n": 5 }));
    assert_eq!(
        all.last().unwrap().trace.trigger,
        json!({ "n": super::MAX_TRACES_PER_SKILL as u32 + 4 })
    );
    // A different hash's log is unaffected.
    let other = blake3::hash(b"other").to_hex().to_string();
    assert!(store.list_traces(&other, 5).unwrap().is_empty());
}

#[test]
fn traces_append_and_query_with_limit() {
    let (_dir, store) = SkillStore::ephemeral();
    let hash = blake3::hash(b"traced").to_hex().to_string();
    for index in 0..4u32 {
        let trace = Trace {
            trigger: json!({ "n": index }),
            steps: vec![ToolCall {
                server: "github-mcp".into(),
                tool: "create_issue".into(),
                arguments: json!({ "n": index }),
                output: json!({ "id": index }),
                success: true,
            }],
        };
        store.append_trace(&hash, &trace).unwrap();
    }

    // The most recent `limit` traces, oldest first.
    let recent = store.list_traces(&hash, 2).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].trace.trigger, json!({ "n": 2 }));
    assert_eq!(recent[1].trace.trigger, json!({ "n": 3 }));
    assert!(recent.iter().all(|record| record.structural_hash == hash));
    assert!(recent.iter().all(|record| record.recorded_at_unix > 0));

    // A limit beyond the log length returns everything.
    let all = store.list_traces(&hash, 10).unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all[3].trace.trigger, json!({ "n": 3 }));

    // Unknown hashes read as an empty log.
    let absent = blake3::hash(b"absent").to_hex();
    assert!(store.list_traces(&absent, 5).unwrap().is_empty());
}

#[test]
fn malformed_hashes_are_rejected_cleanly() {
    let (_dir, store) = SkillStore::ephemeral();
    assert!(matches!(
        store.load_skill("not-a-hash"),
        Err(StoreError::InvalidHash(_))
    ));
    assert!(matches!(
        store.record_execution("nope", false),
        Err(StoreError::InvalidHash(_))
    ));
    assert!(matches!(
        store.list_traces("nope", 1),
        Err(StoreError::InvalidHash(_))
    ));
}
