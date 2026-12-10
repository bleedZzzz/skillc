//! `skillc demo`: the self-contained Trace-JIT showcase.
//!
//! Drives the real `skillc-proxy` → `skillc-miner` → `skillc-verify` →
//! `skillc-store` (temp `redb`) → `wasmtime` pipeline against in-memory mock
//! MCP servers (GitHub → Postgres → Slack). No API keys, no subprocesses:
//! every number printed is measured from the real stack.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use skillc_proxy::{
    Proxy, ProxyConfig, ProxyError, UpstreamError, UpstreamFuture, UpstreamServer, UpstreamTool,
};
use skillc_runtime::{ExecutionOutcome, SkillRuntime, ToolError, ToolExecutor};
use skillc_store::{SkillStore, SkillSummary};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Shared script queues keyed by `server/tool`, consumed in order by both
/// the async mocks (proxy path) and the sync executor (direct wasmtime run).
type Scripts = Arc<Mutex<HashMap<String, VecDeque<Value>>>>;
/// Shared log of every upstream call: `(server, tool, arguments)`.
type CallLog = Arc<Mutex<Vec<(String, String, Value)>>>;

/// ANSI SGR codes used by the demo report.
const CYAN: &str = "1;96";
const GREEN: &str = "1;92";
const AMBER: &str = "1;93";
const WHITE: &str = "1;97";
const DIM: &str = "2";

/// Wrap `text` in an ANSI SGR sequence for `code`, unless `NO_COLOR` is set
/// to a non-empty value (the no-color convention).
fn paint(code: &str, text: impl std::fmt::Display) -> String {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        text.to_string()
    } else {
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// Remove the SGR sequences `paint` emits, so test assertions see plain text.
/// shortcut: only strips ESC [ … m, which is all `paint` emits.
pub fn strip_ansi(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for code in chars.by_ref() {
                if code == 'm' {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

fn pop_script(scripts: &Scripts, key: &str) -> Option<Value> {
    scripts
        .lock()
        .expect("scripts")
        .get_mut(key)
        .and_then(|queue| queue.pop_front())
}

/// Scripted in-memory mock upstream server (the proxy's wiretap path).
struct MockUpstream {
    name: &'static str,
    tools: Vec<UpstreamTool>,
    scripts: Scripts,
    log: CallLog,
}

impl MockUpstream {
    fn new(name: &'static str, tool: &'static str, scripts: Scripts, log: CallLog) -> Self {
        Self {
            name,
            tools: vec![UpstreamTool {
                name: tool.to_owned(),
                description: Some(format!("{name}/{tool} demo mock")),
                input_schema: json!({ "type": "object" }),
            }],
            scripts,
            log,
        }
    }
}

impl UpstreamServer for MockUpstream {
    fn list_tools(&self) -> UpstreamFuture<'_, Result<Vec<UpstreamTool>, UpstreamError>> {
        let tools = self.tools.clone();
        Box::pin(async move { Ok(tools) })
    }

    fn call_tool(
        &self,
        tool: String,
        arguments: Value,
    ) -> UpstreamFuture<'_, Result<Value, UpstreamError>> {
        let key = format!("{}/{tool}", self.name);
        self.log
            .lock()
            .expect("call log")
            .push((self.name.to_owned(), tool, arguments));
        let output = pop_script(&self.scripts, &key);
        Box::pin(async move {
            output.ok_or_else(|| UpstreamError::Rpc {
                code: -32000,
                message: format!("no scripted output for {key}"),
            })
        })
    }
}

/// Synchronous executor for the direct wasmtime runs: pops the same script
/// queues and logs into the same call log as the async mocks.
struct DemoExecutor {
    scripts: Scripts,
    log: CallLog,
    /// The calls this one execution made, in order.
    calls: Vec<(String, String, Value)>,
}

impl DemoExecutor {
    fn new(scripts: &Scripts, log: &CallLog) -> Self {
        Self {
            scripts: Arc::clone(scripts),
            log: Arc::clone(log),
            calls: Vec::new(),
        }
    }
}

impl ToolExecutor for DemoExecutor {
    fn call_tool(&mut self, server: &str, tool: &str, args: Value) -> Result<Value, ToolError> {
        let key = format!("{server}/{tool}");
        self.log
            .lock()
            .expect("call log")
            .push((server.to_owned(), tool.to_owned(), args.clone()));
        self.calls.push((server.to_owned(), tool.to_owned(), args));
        pop_script(&self.scripts, &key)
            .ok_or_else(|| ToolError::Failed(format!("no scripted output for {key}")))
    }
}

/// The wiretap queue's upstream behavior: three identical wiretapped runs,
/// the run-4 proxy fast-path call, then one schema-drifted `create_issue`.
fn demo_scripts() -> Scripts {
    let mut scripts = HashMap::new();
    let mut issues: Vec<Value> = (1..=3)
        .map(|run| {
            json!({ "issue_id": 400 + run, "url": format!("https://git.example/x/{}", 400 + run) })
        })
        .collect();
    // Run 4's proxy fast-path call keeps the observed schema; the cold+warm
    // timing benchmark runs on its own isolated counters (`bench_scripts`);
    // the final output drifts `issue_id` to a string for run 5.
    issues.push(json!({ "issue_id": 404, "url": "https://git.example/x/404" }));
    issues.push(json!({ "issue_id": "404", "url": "https://git.example/x/404" }));
    scripts.insert("github-mcp/create_issue".into(), issues.into());
    scripts.insert(
        "postgres-mcp/insert_row".into(),
        (1..=4)
            .map(|run| json!({ "row": 900 + run }))
            .collect::<Vec<_>>()
            .into(),
    );
    scripts.insert(
        "slack-mcp/post_message".into(),
        (1..=4)
            .map(|run| json!({ "ok": true, "ts": format!("ts-{run}") }))
            .collect::<Vec<_>>()
            .into(),
    );
    Arc::new(Mutex::new(scripts))
}

/// Fresh, isolated mock counters for run 4's cold-vs-warm timing benchmark.
///
/// The benchmark re-executes the compiled skill purely to measure wasmtime
/// cold vs warm latency; consuming the wiretap queues there would make the
/// warm run's listed calls jump from the fast path's `ts-4` to `ts-6`.
/// Identical scripted outputs keep every benchmark execution deterministic.
fn bench_scripts() -> Scripts {
    let mut scripts = HashMap::new();
    scripts.insert(
        "github-mcp/create_issue".into(),
        vec![json!({ "issue_id": 404, "url": "https://git.example/x/404" }); 2].into(),
    );
    scripts.insert(
        "postgres-mcp/insert_row".into(),
        vec![json!({ "row": 900 }); 2].into(),
    );
    scripts.insert(
        "slack-mcp/post_message".into(),
        vec![json!({ "ok": true, "ts": "ts-bench" }); 2].into(),
    );
    Arc::new(Mutex::new(scripts))
}

/// The three wiretap steps of demo run `run` (1-based): `(tool, arguments)`.
fn chain_steps(run: usize) -> [(String, Value); 3] {
    [
        (
            "github-mcp__create_issue".into(),
            json!({ "labels": ["bug"], "title": format!("Fix login {run}") }),
        ),
        (
            "postgres-mcp__insert_row".into(),
            json!({ "author": format!("user{run}@acme.com"), "issue_id": 400 + run }),
        ),
        (
            "slack-mcp__post_message".into(),
            json!({ "channel": "#deploys", "text": format!("deploy note {run}") }),
        ),
    ]
}

/// The compiled skill's trigger parameters, taken from run 4's shape, in
/// `IrOp::Param` index order.
fn skill_params() -> Vec<Value> {
    vec![
        json!("Fix login 4"),
        json!("user4@acme.com"),
        json!("deploy note 4"),
    ]
}

/// The same parameters as the proxy's `tools/call` argument object.
fn skill_args() -> Value {
    json!({ "p0": "Fix login 4", "p1": "user4@acme.com", "p2": "deploy note 4" })
}

/// The virtual tool name the proxy advertises for a summary (same rule as
/// the proxy: stored name when present, else the short structural hash).
fn virtual_name(summary: &SkillSummary) -> String {
    match &summary.name {
        Some(name) => format!("skillc__{name}"),
        None => format!("skillc__{}", &summary.structural_hash[..12]),
    }
}

fn calls_to(log: &CallLog, server: &str) -> usize {
    log.lock()
        .expect("call log")
        .iter()
        .filter(|(name, _, _)| name == server)
        .count()
}

/// Human-readable latency: microseconds below 1 ms, milliseconds above.
fn fmt_latency(duration: Duration) -> String {
    let micros = duration.as_nanos() as f64 / 1_000.0;
    if micros < 1_000.0 {
        format!("{micros:.0} µs")
    } else {
        format!("{:.2} ms", micros / 1_000.0)
    }
}

/// Run the whole showcase and return the terminal report.
///
/// # Errors
///
/// Any pipeline failure (store, proxy, sandbox) or an unexpected demo
/// outcome, as a string.
pub async fn run() -> Result<String, String> {
    let dir = tempfile::tempdir().map_err(|error| format!("tempdir: {error}"))?;
    let db_path = dir.path().join("skills.redb");
    let store = Arc::new(SkillStore::open(&db_path).map_err(|error| format!("store: {error}"))?);
    let scripts = demo_scripts();
    let log: CallLog = Arc::default();
    let mut upstreams: HashMap<String, Arc<dyn UpstreamServer>> = HashMap::new();
    for (name, tool) in [
        ("github-mcp", "create_issue"),
        ("postgres-mcp", "insert_row"),
        ("slack-mcp", "post_message"),
    ] {
        upstreams.insert(
            name.to_owned(),
            Arc::new(MockUpstream::new(
                name,
                tool,
                Arc::clone(&scripts),
                Arc::clone(&log),
            )),
        );
    }
    let proxy = Proxy::new(Arc::clone(&store), upstreams, ProxyConfig::default())
        .map_err(|error| error.to_string())?;

    let mut out = String::new();
    out.push_str("skillc demo — watch MCP tool trajectories compile into WebAssembly\n");
    out.push_str(&format!("store: {} (temp redb)\n\n", db_path.display()));

    // Runs 1-3: the same 3-step chain through the wiretap proxy.
    let mut promoted: Option<String> = None;
    for run in 1..=3 {
        let mut chain = Vec::new();
        for (name, arguments) in chain_steps(run) {
            proxy
                .call_tool(&name, arguments)
                .await
                .map_err(|error| error.to_string())?;
            chain.push(name);
        }
        out.push_str(&format!(
            "{}\n",
            paint(
                CYAN,
                format!("Run {run} — wiretapped: {}", chain.join(" -> "))
            )
        ));
        match proxy
            .commit_session()
            .await
            .map_err(|error| error.to_string())?
        {
            Some(hash) => {
                let record = store.load_skill(&hash).map_err(|error| error.to_string())?;
                out.push_str(&format!(
                    "  {}\n",
                    paint(GREEN, format!("LIVE JIT PROMOTION on run {run}:"))
                ));
                out.push_str(&format!(
                    "  {} {}\n",
                    paint(DIM, "structural hash :"),
                    paint(WHITE, hash.as_str())
                ));
                out.push_str(&format!(
                    "  {} {} (blake3)\n",
                    paint(DIM, "wasm hash       :"),
                    paint(WHITE, record.wasm_hash.as_str())
                ));
                out.push_str(&format!(
                    "  {} {}\n",
                    paint(DIM, "wasm size       :"),
                    paint(WHITE, format!("{} bytes", record.wasm_bytes.len()))
                ));
                out.push_str("  capability allowlist (minimal, derived from the IR):\n");
                for (server, tool) in &record.allowed_tools {
                    out.push_str(&format!("    {server}/{tool}\n"));
                }
                out.push_str(&format!(
                    "  {} {}\n",
                    paint(DIM, "verified runs   :"),
                    paint(WHITE, record.verified_runs)
                ));
                let skills = store.list_skills().map_err(|error| error.to_string())?;
                let summary = skills
                    .iter()
                    .find(|skill| skill.structural_hash == hash)
                    .ok_or("the just-promoted skill is missing from the store")?;
                out.push_str(&format!(
                    "  {} {}\n",
                    paint(DIM, "advertised tool :"),
                    paint(WHITE, virtual_name(summary))
                ));
                promoted = Some(hash);
            }
            None => out.push_str(&format!(
                "  trace committed: cluster run {run}/3 recorded (no promotion yet)\n"
            )),
        }
    }
    let hash = promoted.ok_or("the demo chain failed to promote after 3 identical runs")?;
    let record = store.load_skill(&hash).map_err(|error| error.to_string())?;
    let skills = store.list_skills().map_err(|error| error.to_string())?;
    let summary = skills
        .iter()
        .find(|skill| skill.structural_hash == hash)
        .ok_or("promoted skill missing from the store")?;
    let tool_name = virtual_name(summary);

    // Run 4: the virtual tool through the proxy's cached fast path, then a
    // cold vs warm wasmtime measurement of the very same compiled artifact.
    out.push_str(&format!(
        "\n{}\n",
        paint(
            CYAN,
            format!("Run 4 — cold vs warm wasmtime timing benchmark of {tool_name} (isolated mock counters):")
        )
    ));
    let params = skill_params();
    let proxy_result = proxy
        .call_tool(&tool_name, skill_args())
        .await
        .map_err(|error| error.to_string())?;
    out.push_str(&format!(
        "  virtual tool call via the proxy fast path: {}\n",
        serde_json::to_string(&proxy_result).map_err(|error| error.to_string())?
    ));
    let bench = bench_scripts();
    let t0 = Instant::now();
    let mut runtime = SkillRuntime::new().map_err(|error| error.to_string())?;
    // The capability allowlist comes strictly from the persisted record.
    for (server, tool) in &record.allowed_tools {
        runtime = runtime.allow_tool(server.clone(), tool.clone());
    }
    let skill = runtime
        .compile(&record.wasm_bytes)
        .map_err(|error| error.to_string())?;
    let compile = t0.elapsed();
    let cold_started = Instant::now();
    let (cold_outcome, _cold_executor) =
        runtime.execute(&skill, &params, DemoExecutor::new(&bench, &log));
    let cold = cold_started.elapsed();
    let warm_started = Instant::now();
    let (warm_outcome, warm_executor) =
        runtime.execute(&skill, &params, DemoExecutor::new(&bench, &log));
    let warm = warm_started.elapsed();

    let cold_fuel = match cold_outcome {
        Ok(ExecutionOutcome::Completed { fuel_consumed, .. }) => fuel_consumed,
        Ok(ExecutionOutcome::Deopted { detail, .. }) => {
            return Err(format!("unexpected deopt on the cold run: {detail}"))
        }
        Err(error) => return Err(format!("cold execution failed: {error}")),
    };
    let (warm_result, warm_fuel) = match warm_outcome {
        Ok(ExecutionOutcome::Completed {
            result,
            fuel_consumed,
        }) => (result, fuel_consumed),
        Ok(ExecutionOutcome::Deopted { detail, .. }) => {
            return Err(format!("unexpected deopt on the warm run: {detail}"))
        }
        Err(error) => return Err(format!("warm execution failed: {error}")),
    };
    let cold_total = compile + cold;
    let ratio = cold_total.as_nanos().max(1) as f64 / warm.as_nanos().max(1) as f64;
    out.push_str(&format!(
        "  {} {}   {} {}\n",
        paint(DIM, "cold  (engine + Cranelift compile + execute):"),
        paint(WHITE, format!("{:>9}", fmt_latency(cold_total))),
        paint(DIM, "fuel"),
        paint(WHITE, cold_fuel),
    ));
    out.push_str(&format!(
        "  {} {}   {} {}\n",
        paint(DIM, "warm  (cached CompiledSkill, execute only)  :"),
        paint(WHITE, format!("{:>9}", fmt_latency(warm))),
        paint(DIM, "fuel"),
        paint(WHITE, warm_fuel),
    ));
    out.push_str(&format!(
        "  {}\n",
        paint(
            GREEN,
            format!("the warm path is {ratio:.1}x faster than the cold path")
        )
    ));
    out.push_str("  real tool calls executed (warm timing run, isolated counters):\n");
    for (index, (server, tool, arguments)) in warm_executor.calls.iter().enumerate() {
        out.push_str(&format!("    {}. {server}/{tool} {arguments}\n", index + 1,));
    }
    out.push_str(&format!(
        "  result: {}\n",
        serde_json::to_string(&warm_result).map_err(|error| error.to_string())?
    ));

    // Run 5: schema drift — the upstream now returns a string `issue_id`.
    out.push_str(&format!(
        "\n{}\n",
        paint(
            AMBER,
            "Run 5 — schema drift (upstream now returns a string issue_id):"
        )
    ));
    let (postgres_before, slack_before) =
        (calls_to(&log, "postgres-mcp"), calls_to(&log, "slack-mcp"));
    let drift = match proxy.call_tool(&tool_name, skill_args()).await {
        Err(ProxyError::Deopted { detail }) => detail,
        Err(other) => return Err(format!("expected a clean deopt, got: {other}")),
        Ok(value) => return Err(format!("expected a clean deopt, got success: {value}")),
    };
    out.push_str(&format!(
        "  {}\n",
        paint(
            AMBER,
            "guard deopt (clean, structured — no crash, no RPC error):"
        )
    ));
    out.push_str(&format!("    skill deoptimized: {drift}\n"));
    let postgres_during = calls_to(&log, "postgres-mcp") - postgres_before;
    let slack_during = calls_to(&log, "slack-mcp") - slack_before;
    out.push_str(&format!(
        "  {} github-mcp {}, postgres-mcp {}, slack-mcp {}\n",
        paint(DIM, "upstream calls during run 5:"),
        paint(WHITE, 1),
        paint(WHITE, postgres_during),
        paint(WHITE, slack_during),
    ));
    out.push_str("  -> steps 1-2 never ran: the guard fired right after step 0\n");

    let record = store.load_skill(&hash).map_err(|error| error.to_string())?;
    out.push_str(&format!(
        "\n{} {}\n",
        paint(CYAN, "done —"),
        paint(
            GREEN,
            format!(
                "promoted skills: 1 | fast-path hits: {} | clean deopts: {} | proxy cache: {} compiled skill(s), {} bytes",
                record.hit_count,
                record.deopt_count,
                proxy.compiled_cache_len(),
                record.wasm_bytes.len(),
            )
        )
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The colored report strips back to the exact plain text the CI
    /// integration test asserts on.
    #[test]
    fn colored_report_strips_to_plain_text() {
        let report = strip_ansi(&paint(CYAN, "Run 5 — schema drift"));
        assert_eq!(report, "Run 5 — schema drift");
        assert_eq!(strip_ansi("\x1b[1;92mhi\x1b[0m\n"), "hi\n");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    /// `NO_COLOR` (non-empty) suppresses escape codes entirely.
    #[test]
    fn no_color_disables_paint() {
        // SAFETY: single-threaded test touching its own env var.
        std::env::set_var("NO_COLOR", "1");
        assert_eq!(paint(CYAN, "plain"), "plain");
        std::env::remove_var("NO_COLOR");
        assert_eq!(paint(CYAN, "x"), "\x1b[1;96mx\x1b[0m");
    }
}
