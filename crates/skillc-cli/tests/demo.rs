//! Integration test: the `skillc demo` showcase runs cleanly end to end and
//! reports promotion, warm execution, and the clean schema-drift deopt.

#![forbid(unsafe_code)]

use skillc_cli::demo;

#[tokio::test]
async fn demo_shows_promotion_warm_execution_and_clean_deopt() {
    let raw = demo::run()
        .await
        .expect("demo runs cleanly without panicking");
    let report = demo::strip_ansi(&raw);

    // Runs 1-3: the wiretapped chain and the live JIT promotion.
    assert!(
        report.contains("Run 1 — wiretapped: github-mcp__create_issue -> postgres-mcp__insert_row -> slack-mcp__post_message"),
        "run 1 chain: {report}"
    );
    assert!(
        report.contains("cluster run 2/3 recorded"),
        "run 2 observation: {report}"
    );
    assert!(
        report.contains("LIVE JIT PROMOTION on run 3"),
        "promotion: {report}"
    );
    assert!(
        report.contains("structural hash : "),
        "structural hash: {report}"
    );
    assert!(
        report.contains("wasm hash       : "),
        "blake3 wasm hash: {report}"
    );
    assert!(
        report.contains("wasm size       : "),
        "wasm byte size: {report}"
    );
    assert!(
        report.contains(
            "github-mcp/create_issue\n    postgres-mcp/insert_row\n    slack-mcp/post_message"
        ),
        "minimal capability allowlist: {report}"
    );
    assert!(
        report.contains("verified runs   : 3"),
        "verified run count: {report}"
    );
    assert!(
        report.contains("advertised tool : skillc__"),
        "virtual tool: {report}"
    );

    // Run 4: real measured wasmtime latencies, fuel, and the real tool calls.
    assert!(
        report.contains("Run 4 — cold vs warm wasmtime timing benchmark of skillc__"),
        "run 4 header: {report}"
    );
    assert!(
        report.contains("cold  (engine + Cranelift compile + execute)"),
        "cold: {report}"
    );
    assert!(
        report.contains("warm  (cached CompiledSkill, execute only)"),
        "warm: {report}"
    );
    assert!(report.contains("fuel "), "fuel_consumed: {report}");
    assert!(
        report.contains("virtual tool call via the proxy fast path: "),
        "proxy fast-path call: {report}"
    );
    assert!(
        report.contains(r#"github-mcp/create_issue {"labels":["bug"],"title":"Fix login 4"}"#),
        "real call 1: {report}"
    );
    assert!(
        report.contains(r#"postgres-mcp/insert_row {"author":"user4@acme.com","issue_id":404}"#),
        "real call 2: {report}"
    );
    assert!(
        report
            .contains(r##"slack-mcp/post_message {"channel":"#deploys","text":"deploy note 4"}"##),
        "real call 3: {report}"
    );
    assert!(
        report.contains(r#"fast path: {"ok":true,"ts":"ts-4"}"#),
        "the fast path consumed wiretap counter ts-4: {report}"
    );
    assert!(
        report.contains(r#""ok":true,"ts":"ts-bench""#),
        "the warm timing run uses the isolated benchmark counter, not the \
         wiretap queue (no ts-4 -> ts-6 jump): {report}"
    );
    assert!(
        !report.contains("ts-6"),
        "no benchmark call may jump the wiretap counters: {report}"
    );

    // Run 5: clean guard deopt with steps 1-2 never called.
    assert!(
        report.contains("Run 5 — schema drift"),
        "run 5 header: {report}"
    );
    assert!(
        report.contains("skill deoptimized: "),
        "deopt response: {report}"
    );
    assert!(
        report.contains("issue_id"),
        "deopt reason names the drifted field: {report}"
    );
    assert!(
        report.contains("postgres-mcp 0, slack-mcp 0"),
        "steps 1-2 were never called: {report}"
    );
    assert!(
        report.contains("steps 1-2 never ran"),
        "deopt proof line: {report}"
    );
    assert!(
        report.contains("fast-path hits: 1"),
        "the proxy fast path ran once: {report}"
    );
    assert!(
        report.contains("proxy cache: 1 compiled skill"),
        "cache populated: {report}"
    );
}
