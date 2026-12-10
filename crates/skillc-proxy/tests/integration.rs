//! End-to-end integration tests for `skillc-proxy` over in-memory mock
//! upstreams and a real temp-file `redb` store.

#![forbid(unsafe_code)]

mod common;

use common::{promote_workflow, run_workflow, workflow_steps, workflow_upstreams};
use serde_json::{json, Value};
use skillc_proxy::{Proxy, ProxyConfig};
use skillc_store::SkillStore;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A real temp-file store plus a proxy wired to the workflow mocks.
struct Harness {
    _dir: tempfile::TempDir,
    store: Arc<SkillStore>,
    proxy: Proxy,
}

fn harness(passive_runs: usize, last_issue_output: Value) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SkillStore::open(dir.path().join("skills.redb")).expect("store opens"));
    let proxy = Proxy::new(
        Arc::clone(&store),
        workflow_upstreams(passive_runs, last_issue_output),
        ProxyConfig::default(),
    )
    .expect("proxy accepts non-reserved upstream names");
    Harness {
        _dir: dir,
        store,
        proxy,
    }
}

/// The `skillc__*` tool advertised after promotion, as a (name, inputSchema)
/// pair.
fn skill_tool(tools: &[Value]) -> (String, Value) {
    let tool = tools
        .iter()
        .find(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("skillc__"))
        })
        .expect("promoted skill must be advertised");
    (
        tool["name"].as_str().unwrap().to_owned(),
        tool["inputSchema"].clone(),
    )
}

#[tokio::test]
async fn three_runs_auto_promote_and_advertise_the_skill() {
    let harness = harness(
        4,
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
    );
    let mut notifications = harness.proxy.subscribe();

    promote_workflow(&harness.proxy, 3).await;

    // Auto-promotion emitted tools/list_changed exactly once.
    let notification = notifications.recv().await.expect("notification published");
    assert_eq!(notification["method"], "notifications/tools/list_changed");

    // tools/list now advertises the skill with a valid input schema.
    let tools = harness.proxy.tools_list().await.expect("tools/list");
    let (name, schema) = skill_tool(&tools);
    assert!(name.starts_with("skillc__"));
    assert_eq!(schema["type"], "object");
    assert_eq!(
        schema["properties"],
        json!({
            "p0": { "type": "string" },
            "p1": { "type": "string" },
            "p2": { "type": "string" },
        }),
        "schema must come from the function's Param ops: {schema}"
    );
    assert_eq!(schema["required"], json!(["p0", "p1", "p2"]));

    // The skill and its three recorded runs are persisted.
    let skills = harness.store.list_skills().expect("list_skills");
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].hit_count, 0);
    let hash = skills[0].structural_hash.clone();
    assert_eq!(
        harness
            .store
            .list_traces(&hash, 10)
            .expect("list_traces")
            .len(),
        3,
        "all cluster runs are appended to the audit log"
    );
}

#[tokio::test]
async fn run_four_fast_path_executes_wasm_in_order_and_counts_a_hit() {
    let harness = harness(
        3,
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
    );
    promote_workflow(&harness.proxy, 3).await;
    let hash = harness.store.list_skills().unwrap()[0]
        .structural_hash
        .clone();

    // Run 4 goes through the compiled fast path.
    let (name, _schema) = skill_tool(&harness.proxy.tools_list().await.unwrap());
    let (step_0, step_1, step_2) = {
        let steps = workflow_steps(4);
        (steps[0].1.clone(), steps[1].1.clone(), steps[2].1.clone())
    };
    let message = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {
            "name": name,
            "arguments": {
                "p0": step_0["title"],
                "p1": step_1["author"],
                "p2": step_2["text"],
            },
        },
    });
    let response = harness.proxy.handle_message(&message).await.unwrap();
    assert_eq!(
        response["result"]["structuredContent"],
        json!({ "ok": true, "ts": "ts-4" }),
        "the fast path returns the final synthesized output: {response}"
    );

    // The Wasm called the three upstream tools in order with the expected
    // resolved arguments.
    let executions = harness.proxy.skill_executions();
    assert_eq!(executions.len(), 3, "exactly the three allowlisted calls");
    assert_eq!(executions[0].server, "github-mcp");
    assert_eq!(executions[0].tool, "create_issue");
    assert_eq!(executions[0].arguments, step_0);
    assert_eq!(
        (executions[1].server.as_str(), executions[1].tool.as_str()),
        ("postgres-mcp", "insert_row")
    );
    assert_eq!(
        executions[1].arguments, step_1,
        "issue_id must flow from step 0's output"
    );
    assert_eq!(
        (executions[2].server.as_str(), executions[2].tool.as_str()),
        ("slack-mcp", "post_message")
    );
    assert_eq!(executions[2].arguments, step_2);

    // Telemetry: one clean hit, no deopts.
    let record = harness.store.load_skill(&hash).expect("skill loads");
    assert_eq!((record.hit_count, record.deopt_count), (1, 0));
}

#[tokio::test]
async fn schema_drift_deopts_cleanly_without_downstream_calls() {
    // Run 4's create_issue (the fast-path call) returns a schema-drifted
    // string `issue_id` instead of a number.
    let harness = harness(
        3,
        json!({ "issue_id": "404", "url": "https://git.example/x/404" }),
    );
    promote_workflow(&harness.proxy, 3).await;
    let hash = harness.store.list_skills().unwrap()[0]
        .structural_hash
        .clone();

    let (name, _schema) = skill_tool(&harness.proxy.tools_list().await.unwrap());
    let steps = workflow_steps(4);
    let message = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {
            "name": name,
            "arguments": {
                "p0": steps[0].1["title"],
                "p1": steps[1].1["author"],
                "p2": steps[2].1["text"],
            },
        },
    });
    let response = harness.proxy.handle_message(&message).await.unwrap();

    // A clean structured deopt result, not a crash and not an RPC error.
    let structured = &response["result"]["structuredContent"];
    assert_eq!(structured["deopted"], true, "got: {response}");
    assert!(
        structured["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("issue_id")),
        "the deopt reason names the drifted field: {structured}"
    );
    assert_eq!(response["result"]["isError"], false);

    // Downstream tools were never called, and telemetry recorded the deopt.
    let executions = harness.proxy.skill_executions();
    assert_eq!(
        executions.len(),
        1,
        "only step 0 ran before the guard fired"
    );
    assert_eq!(
        (executions[0].server.as_str(), executions[0].tool.as_str()),
        ("github-mcp", "create_issue")
    );
    let record = harness.store.load_skill(&hash).expect("skill loads");
    assert_eq!((record.hit_count, record.deopt_count), (0, 1));
}

#[tokio::test]
async fn tampered_wasm_fails_closed_without_executing() {
    let harness = harness(
        3,
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
    );
    promote_workflow(&harness.proxy, 3).await;
    let hash = harness.store.list_skills().unwrap()[0]
        .structural_hash
        .clone();
    let (name, _schema) = skill_tool(&harness.proxy.tools_list().await.unwrap());
    let db_path = harness._dir.path().join("skills.redb");

    // Drop every handle so the database file is writable, then corrupt one
    // stored wasm byte with a raw redb transaction (same table name/types).
    drop(harness.proxy);
    drop(harness.store);
    {
        use redb::ReadableTable;
        use skillc_store::SkillRecord;
        const SKILLS: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("skills");
        let db = redb::Database::create(&db_path).expect("reopen db");
        let txn = db.begin_write().expect("write txn");
        {
            let mut table = txn.open_table(SKILLS).expect("skills table");
            let stored = table.get(hash.as_str()).expect("key").expect("record");
            let mut record: SkillRecord =
                rmp_serde::from_slice(stored.value()).expect("record decodes");
            drop(stored);
            record.wasm_bytes[0] ^= 0xFF;
            table
                .insert(
                    hash.as_str(),
                    rmp_serde::to_vec(&record).expect("encodes").as_slice(),
                )
                .expect("write back");
        }
        txn.commit().expect("commit");
    }

    // A fresh store/proxy against the tampered file: the call must fail
    // closed with an integrity error and no Wasm — or upstream — execution.
    let store = Arc::new(SkillStore::open(&db_path).expect("reopen store"));
    let mock =
        common::MockUpstream::new("github-mcp").tool("create_issue", json!({ "type": "object" }));
    let mut upstreams: HashMap<String, Arc<dyn skillc_proxy::UpstreamServer>> = HashMap::new();
    upstreams.insert("github-mcp".into(), Arc::new(mock));
    let proxy = Proxy::new(store, upstreams, ProxyConfig::default())
        .expect("proxy accepts non-reserved upstream names");

    let message = json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call",
        "params": { "name": name, "arguments": { "p0": "x", "p1": "y", "p2": "z" } },
    });
    let response = proxy.handle_message(&message).await.unwrap();
    let error = &response["error"];
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("integrity")),
        "expected an integrity error, got: {response}"
    );
    assert_eq!(error["code"], -32603, "internal error, not a crash");
    assert!(
        proxy.skill_executions().is_empty(),
        "no upstream call may happen for a tampered skill"
    );
}

#[tokio::test(start_paused = true)]
async fn idle_session_commits_and_promotes_without_explicit_hook() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SkillStore::open(dir.path().join("skills.redb")).expect("store opens"));
    let proxy = Proxy::new(
        Arc::clone(&store),
        workflow_upstreams(
            3,
            json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
        ),
        ProxyConfig {
            idle_after: Some(Duration::from_secs(30)),
            ..ProxyConfig::default()
        },
    )
    .expect("proxy accepts non-reserved upstream names");

    run_workflow(&proxy, 1).await;
    tokio::time::advance(Duration::from_secs(31)).await;
    // Idle past the threshold: run 1 commits (one cluster run, below the
    // promotion threshold), so no promotion yet.
    assert_eq!(
        proxy.commit_session_if_idle().await.expect("idle commit"),
        None
    );

    run_workflow(&proxy, 2).await;
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(
        proxy.commit_session_if_idle().await.expect("idle commit"),
        None
    );

    // The third idle-committed run crosses the threshold.
    run_workflow(&proxy, 3).await;
    tokio::time::advance(Duration::from_secs(31)).await;
    let promoted = proxy.commit_session_if_idle().await.expect("idle commit");
    assert!(
        promoted.is_some(),
        "the idle trigger must promote the third run"
    );
    assert_eq!(store.list_skills().unwrap().len(), 1);
}

#[tokio::test]
async fn reserved_upstream_server_name_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SkillStore::open(dir.path().join("skills.redb")).expect("store opens"));
    let mut upstreams: HashMap<String, Arc<dyn skillc_proxy::UpstreamServer>> = HashMap::new();
    upstreams.insert(
        "skillc".into(),
        Arc::new(common::MockUpstream::new("skillc").tool("tool", json!({ "type": "object" }))),
    );
    let error = match Proxy::new(store, upstreams, ProxyConfig::default()) {
        Err(error) => error,
        Ok(_) => panic!("upstream servers may not be named skillc"),
    };
    assert!(error.to_string().contains("reserved"), "got: {error}");
}

#[tokio::test]
async fn fast_path_compiles_once_and_reuses_the_cached_skill() {
    // Two scripted fast-path executions after the three passive runs.
    let harness = harness(
        4,
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
    );
    promote_workflow(&harness.proxy, 3).await;
    let hash = harness.store.list_skills().unwrap()[0]
        .structural_hash
        .clone();
    let (name, _schema) = skill_tool(&harness.proxy.tools_list().await.unwrap());
    let steps = workflow_steps(4);
    let arguments = json!({
        "p0": steps[0].1["title"],
        "p1": steps[1].1["author"],
        "p2": steps[2].1["text"],
    });

    async fn fast_call(proxy: &Proxy, name: &str, arguments: Value) -> Value {
        let message = json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let response = proxy.handle_message(&message).await.expect("response");
        response["result"]["structuredContent"].clone()
    }

    let first = fast_call(&harness.proxy, &name, arguments.clone()).await;
    assert_eq!(
        first,
        json!({ "ok": true, "ts": "ts-4" }),
        "first call completes"
    );
    assert_eq!(
        harness.proxy.compiled_cache_len(),
        1,
        "first call populates the cache"
    );

    let second = fast_call(&harness.proxy, &name, arguments).await;
    assert_eq!(
        second,
        json!({ "ok": true, "ts": "ts-5" }),
        "second call completes"
    );
    assert_eq!(
        harness.proxy.compiled_cache_len(),
        1,
        "the warm call must reuse the cached CompiledSkill, not recompile"
    );
    assert_eq!(
        harness.proxy.skill_executions().len(),
        6,
        "both runs still execute all three real upstream calls"
    );
    let record = harness.store.load_skill(&hash).expect("skill loads");
    assert_eq!((record.hit_count, record.deopt_count), (2, 0));
}

/// M-2 regression: promotion (mining → verify → Cranelift compile → store)
/// is offloaded to the blocking pool. This test drives a full promotion on
/// an explicit single-threaded runtime, where any accidental
/// `block_in_place` on the serve thread would panic instead of completing.
#[tokio::test(flavor = "current_thread")]
async fn promotion_compiles_off_the_async_thread() {
    let harness = harness(
        3,
        json!({ "issue_id": 404, "url": "https://git.example/x/404" }),
    );
    let hash = promote_workflow(&harness.proxy, 3).await;
    let skills = harness.store.list_skills().expect("list_skills");
    assert_eq!(skills.len(), 1);
    assert_eq!(
        hash, skills[0].structural_hash,
        "the promoted hash is returned"
    );
    assert_eq!(
        harness
            .store
            .list_traces(&hash, 10)
            .expect("list_traces")
            .len(),
        3,
        "all runs are still persisted"
    );
}
