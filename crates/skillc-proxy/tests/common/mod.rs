//! Shared in-memory mock upstreams for the proxy tests: fully deterministic,
//! no OS subprocesses.
// Each test binary links this module and uses a different subset of it.
#![allow(dead_code)]
#![forbid(unsafe_code)]

use serde_json::Value;
use skillc_proxy::{UpstreamError, UpstreamFuture, UpstreamServer, UpstreamTool};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// A scripted upstream server: every `call_tool` pops the next scripted
/// output for that tool and records the invocation.
pub struct MockUpstream {
    name: String,
    tools: HashMap<String, Value>,
    scripts: Mutex<HashMap<String, VecDeque<Value>>>,
    pub calls: Mutex<Vec<(String, Value)>>,
}

impl MockUpstream {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            tools: HashMap::new(),
            scripts: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn tool(mut self, name: &str, input_schema: Value) -> Self {
        self.tools.insert(name.to_owned(), input_schema);
        self
    }

    /// Queue the outputs `call_tool` returns for `tool`, in order. An
    /// unscripted call fails, which keeps tests honest about call counts.
    pub fn script(self, tool: &str, outputs: Vec<Value>) -> Self {
        self.scripts
            .lock()
            .unwrap()
            .insert(tool.to_owned(), outputs.into());
        self
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl UpstreamServer for MockUpstream {
    fn list_tools(&self) -> UpstreamFuture<'_, Result<Vec<UpstreamTool>, UpstreamError>> {
        let name = self.name.clone();
        let tools: Vec<UpstreamTool> = self
            .tools
            .iter()
            .map(|(tool, schema)| UpstreamTool {
                name: tool.clone(),
                description: Some(format!("{name}/{tool} mock")),
                input_schema: schema.clone(),
            })
            .collect();
        Box::pin(async move { Ok(tools) })
    }

    fn call_tool(
        &self,
        tool: String,
        arguments: Value,
    ) -> UpstreamFuture<'_, Result<Value, UpstreamError>> {
        self.calls
            .lock()
            .unwrap()
            .push((tool.to_owned(), arguments));
        let output = self
            .scripts
            .lock()
            .unwrap()
            .get_mut(&tool)
            .and_then(|queue| queue.pop_front());
        Box::pin(async move {
            output.ok_or_else(|| UpstreamError::Rpc {
                code: -32000,
                message: format!("no scripted output for {tool}"),
            })
        })
    }
}

/// The 3-step GitHub -> Postgres -> Slack workflow, run `run` (1-based).
pub fn workflow_steps(run: usize) -> Vec<(&'static str, Value, Value)> {
    let issue_id = 400 + run as i64;
    let row_id = 900 + run as i64;
    vec![
        (
            "github-mcp__create_issue",
            serde_json::json!({ "labels": ["bug"], "title": format!("Fix login {run}") }),
            serde_json::json!({ "issue_id": issue_id, "url": format!("https://git.example/x/{issue_id}") }),
        ),
        (
            "postgres-mcp__insert_row",
            serde_json::json!({ "author": format!("user{run}@acme.com"), "issue_id": issue_id }),
            serde_json::json!({ "row": row_id }),
        ),
        (
            "slack-mcp__post_message",
            serde_json::json!({ "channel": "#deploys", "text": format!("deploy note {run}") }),
            serde_json::json!({ "ok": true, "ts": format!("ts-{run}") }),
        ),
    ]
}

/// The mocks for the workflow, scripted for `runs` full passive runs plus
/// one extra `create_issue` output `last_issue_output` (used by the fast
/// path / deopt tests).
pub fn workflow_upstreams(
    runs: usize,
    last_issue_output: Value,
) -> HashMap<String, std::sync::Arc<dyn UpstreamServer>> {
    let mut issue_outputs: Vec<Value> = (1..=runs)
        .map(|run| {
            let issue_id = 400 + run as i64;
            serde_json::json!({ "issue_id": issue_id, "url": format!("https://git.example/x/{issue_id}") })
        })
        .collect();
    issue_outputs.push(last_issue_output);
    let row_outputs: Vec<Value> = (1..=runs + 1)
        .map(|run| serde_json::json!({ "row": 900 + run as i64 }))
        .collect();
    let message_outputs: Vec<Value> = (1..=runs + 1)
        .map(|run| serde_json::json!({ "ok": true, "ts": format!("ts-{run}") }))
        .collect();

    let any_schema = serde_json::json!({ "type": "object" });
    let mut upstreams: HashMap<String, std::sync::Arc<dyn UpstreamServer>> = HashMap::new();
    upstreams.insert(
        "github-mcp".into(),
        std::sync::Arc::new(
            MockUpstream::new("github-mcp")
                .tool("create_issue", any_schema.clone())
                .script("create_issue", issue_outputs),
        ),
    );
    upstreams.insert(
        "postgres-mcp".into(),
        std::sync::Arc::new(
            MockUpstream::new("postgres-mcp")
                .tool("insert_row", any_schema.clone())
                .script("insert_row", row_outputs),
        ),
    );
    upstreams.insert(
        "slack-mcp".into(),
        std::sync::Arc::new(
            MockUpstream::new("slack-mcp")
                .tool("post_message", any_schema)
                .script("post_message", message_outputs),
        ),
    );
    upstreams
}

/// Drive one passive workflow run through `tools/call` and assert each step
/// returned its exact upstream output.
pub async fn run_workflow(proxy: &skillc_proxy::Proxy, run: usize) {
    for (index, (name, arguments, output)) in workflow_steps(run).into_iter().enumerate() {
        let message = serde_json::json!({
            "jsonrpc": "2.0", "id": index as i64, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let response = proxy
            .handle_message(&message)
            .await
            .expect("request gets a response");
        assert_eq!(
            response["result"]["structuredContent"], output,
            "run {run} step {index} returned the wrong output: {response}"
        );
    }
}

/// Promote the workflow: `runs` passive runs, each followed by an explicit
/// commit. The final commit crosses the threshold and returns the promoted
/// structural hash.
pub async fn promote_workflow(proxy: &skillc_proxy::Proxy, runs: usize) -> String {
    for run in 1..runs {
        run_workflow(proxy, run).await;
        assert_eq!(
            proxy.commit_session().await.expect("commit succeeds"),
            None,
            "no promotion before the threshold"
        );
    }
    run_workflow(proxy, runs).await;
    proxy
        .commit_session()
        .await
        .expect("final commit succeeds")
        .expect("the final commit promotes")
}
