//! The swarm side of the in-process tool agent (`deepseek:`, `llamacpp:`)
//! against a mock server: what a work unit or a one-shot call gets back, which
//! tools it is offered, and that it stops when nobody reads its stream.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use gaviero_core::agent_session::tool_agent::policy::ToolPolicy;
#[cfg(unix)]
use gaviero_core::mcp::{GavieroMcpServer, McpServerHandle, spawn_mcp_server};
use gaviero_core::mcp::{ExtraMcpServer, ExtraMcpTransport, McpConfigSynth, McpEndpoint};
#[cfg(unix)]
use gaviero_core::memory::{MemoryStores, NullEmbedder};
use gaviero_core::observer::AcpObserver;
use gaviero_core::swarm::backend::executor::complete_to_text;
use gaviero_core::swarm::backend::{
    AgentBackend, BackendConfig, CompletionRequest, StopReason, UnifiedStreamEvent, create_backend,
};

// ── The mock server ─────────────────────────────────────────────

fn text(t: &str) -> Value {
    json!({ "choices": [{ "index": 0, "delta": { "content": t } }] })
}

fn reasoning(t: &str) -> Value {
    json!({ "choices": [{ "index": 0, "delta": { "reasoning_content": t } }] })
}

fn stop(reason: &str) -> Value {
    json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] })
}

fn tool_call(name: &str, args: Value) -> Value {
    json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
        "index": 0, "id": "call", "type": "function",
        "function": { "name": name, "arguments": args.to_string() }
    }] } }] })
}

fn reply(chunks: &[Value]) -> ResponseTemplate {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// Answers the n-th request (from 0) with `reply(n)`.
struct Replies<F>(AtomicUsize, F);

impl<F: Fn(usize) -> ResponseTemplate + Send + Sync> Respond for Replies<F> {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        (self.1)(self.0.fetch_add(1, Ordering::SeqCst))
    }
}

/// A server, and a workspace whose settings send both providers to it.
async fn serve(
    replies: impl Fn(usize) -> ResponseTemplate + Send + Sync + 'static,
) -> (MockServer, TempDir) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Replies(AtomicUsize::new(0), replies))
        .mount(&server)
        .await;
    let dir = workspace(&server.uri());
    (server, dir)
}

fn workspace(uri: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let gaviero = dir.path().join(".gaviero");
    std::fs::create_dir_all(&gaviero).unwrap();
    let settings = json!({ "providers": {
        "llamacpp": { "baseUrl": format!("{uri}/v1") },
        "deepseek": { "baseUrl": uri },
    } });
    std::fs::write(gaviero.join("settings.json"), settings.to_string()).unwrap();
    std::fs::write(gaviero.join("secrets.toml"), "[deepseek]\napi_key = \"none\"\n").unwrap();
    dir
}

/// The bodies of the completion requests received so far.
async fn requests(server: &MockServer) -> Vec<Value> {
    let received = server.received_requests().await.unwrap();
    received
        .iter()
        .filter(|r| r.url.path().ends_with("/chat/completions"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

// ── The call ────────────────────────────────────────────────────

fn llamacpp() -> Box<dyn AgentBackend> {
    create_backend(&BackendConfig::LlamaCpp { model: "swarm-test".into() }).unwrap()
}

fn deepseek() -> Box<dyn AgentBackend> {
    create_backend(&BackendConfig::Deepseek { model: "deepseek-flash".into() }).unwrap()
}

fn request(root: &Path, tools: &[&str]) -> CompletionRequest {
    CompletionRequest {
        prompt: "go".into(),
        workspace_root: root.to_path_buf(),
        allowed_tools: tools.iter().map(|t| t.to_string()).collect(),
        auto_approve: true,
        ..Default::default()
    }
}

fn offered_tools(body: &Value) -> Vec<&str> {
    let tools = body["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
    tools.iter().map(|t| t["function"]["name"].as_str().unwrap()).collect()
}

/// Waits until `done`, which has to happen within ten seconds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[derive(Default)]
struct Chunks(Mutex<String>);

impl AcpObserver for Chunks {
    fn on_stream_chunk(&self, text: &str) {
        self.0.lock().unwrap().push_str(text);
    }
    fn on_tool_call_started(&self, _: &str) {}
    fn on_streaming_status(&self, _: &str) {}
    fn on_message_complete(&self, _: &str, _: &str) {}
    fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
}

// ── What comes back ─────────────────────────────────────────────

/// Many small pieces, read on several threads: none may be lost or overtaken,
/// not even by the end of the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_long_answer_arrives_whole_and_in_order() {
    let pieces: Vec<String> = (0..400).map(|i| format!("{i} ")).collect();
    let mut chunks: Vec<Value> = pieces.iter().map(|p| text(p)).collect();
    chunks.push(stop("stop"));
    let (_server, dir) = serve(move |_| reply(&chunks)).await;
    for backend in [llamacpp(), deepseek()] {
        for _ in 0..10 {
            let answer = complete_to_text(backend.as_ref(), request(dir.path(), &["Read"]), None)
                .await
                .unwrap();
            assert_eq!(answer.text, pieces.concat(), "{}", backend.name());
        }
    }
}

/// Merge, judge, planner and memory clean-up parse the answer, so the
/// reasoning must not be in it. Who watches the run still sees it, framed once.
#[tokio::test]
async fn reasoning_is_not_part_of_the_answer() {
    let (_server, dir) = serve(|_| {
        reply(&[reasoning("secret "), reasoning("plan"), text("{\"ok\":true}"), stop("stop")])
    })
    .await;
    for backend in [llamacpp(), deepseek()] {
        let seen = Chunks::default();
        let answer =
            complete_to_text(backend.as_ref(), request(dir.path(), &["Read"]), Some(&seen))
                .await
                .unwrap();
        assert_eq!(answer.text, "{\"ok\":true}", "{}", backend.name());
        assert_eq!(
            *seen.0.lock().unwrap(),
            "<think>\nsecret plan\n</think>\n{\"ok\":true}",
            "{}",
            backend.name()
        );
    }
}

// ── Tools ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_swarm_agent_can_run_commands() {
    let (server, dir) = serve(|n| match n {
        0 => reply(&[tool_call("Bash", json!({ "command": "echo hi" })), stop("tool_calls")]),
        _ => reply(&[text("done"), stop("stop")]),
    })
    .await;
    let answer = complete_to_text(llamacpp().as_ref(), request(dir.path(), &["Bash"]), None)
        .await
        .unwrap();
    assert_eq!(answer.text, "done");
    let bodies = requests(&server).await;
    let result = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert_eq!(result["content"], "exit code: 0\nhi\n");
}

/// The one-shot calls allow no tools. They run in the real folder with
/// auto-approve, so a default set would let them change files.
#[tokio::test]
async fn an_agent_is_offered_the_allowed_tools_and_no_others() {
    let (server, dir) = serve(|_| reply(&[text("ok"), stop("stop")])).await;
    for tools in [&[][..], &["Read"][..]] {
        complete_to_text(llamacpp().as_ref(), request(dir.path(), tools), None)
            .await
            .unwrap();
    }
    let bodies = requests(&server).await;
    assert!(bodies[0].get("tools").is_none(), "{}", bodies[0]["tools"]);
    assert_eq!(offered_tools(&bodies[1]), ["Read"]);
    // Nor does the default prompt speak of tools that are not there.
    let prompt = |body: &Value| body["messages"][0]["content"].as_str().unwrap().to_string();
    assert!(!prompt(&bodies[0]).contains("Use the available tools"));
    assert!(prompt(&bodies[1]).contains("Use the available tools"));
}

/// The address comes with the policy that the host worked out: a worktree has
/// no settings file.
#[tokio::test]
async fn an_agent_is_offered_web_search_only_with_an_address() {
    let (server, dir) = serve(|_| reply(&[text("ok"), stop("stop")])).await;
    for address in [None, Some("http://127.0.0.1:9")] {
        let searxng_url = address.map(|url| Arc::new(url.to_string()));
        let request = CompletionRequest {
            tool_policy: Some(ToolPolicy { searxng_url, ..ToolPolicy::default() }),
            ..request(dir.path(), &["Read", "WebSearch"])
        };
        complete_to_text(llamacpp().as_ref(), request, None).await.unwrap();
    }
    let bodies = requests(&server).await;
    assert_eq!(offered_tools(&bodies[0]), ["Read"]);
    assert_eq!(offered_tools(&bodies[1]), ["Read", "WebSearch"]);
}

// ── The run's MCP servers ───────────────────────────────────────

fn mcp_settings(change: impl FnOnce(&mut McpConfigSynth)) -> McpConfigSynth {
    let mut mcp = McpConfigSynth::default();
    change(&mut mcp);
    mcp
}

/// gaviero's own server with an empty memory, and the settings of a run that
/// has it.
#[cfg(unix)]
fn gaviero_server(dir: &Path) -> (McpServerHandle, McpConfigSynth) {
    let stores = MemoryStores::for_tests_in_memory(Arc::new(NullEmbedder::new(16))).unwrap();
    let server = GavieroMcpServer::with_defaults(stores, dir.to_path_buf());
    let endpoint = McpEndpoint::Unix(dir.join("mcp.sock"));
    let handle = spawn_mcp_server(server, &endpoint).unwrap();
    (handle, mcp_settings(|mcp| mcp.endpoint = endpoint))
}

fn request_with(root: &Path, tools: &[&str], mcp: McpConfigSynth) -> CompletionRequest {
    CompletionRequest { mcp: Some(Arc::new(mcp)), ..request(root, tools) }
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_can_call_gavieros_own_tools() {
    let (server, dir) = serve(|n| match n {
        0 => reply(&[
            tool_call("memory_ping", json!({ "nonce": "n-1", "depth": 0 })),
            stop("tool_calls"),
        ]),
        _ => reply(&[text("done"), stop("stop")]),
    })
    .await;
    let (handle, mcp) = gaviero_server(dir.path());
    let request = request_with(dir.path(), &["Read"], mcp);
    let stream = llamacpp().stream_completion(request).await.unwrap();
    // `collect` returns only when the stream ends.
    let events: Vec<UnifiedStreamEvent> = stream.map(Result::unwrap).collect().await;
    assert_eq!(events.last(), Some(&UnifiedStreamEvent::Done(StopReason::EndTurn)));

    let bodies = requests(&server).await;
    let offered = offered_tools(&bodies[0]);
    assert_eq!(offered[0], "Read");
    assert!(offered.contains(&"memory_search"), "{offered:?}");
    let result = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(result["content"].as_str().unwrap().contains("\"receipt\""), "{result}");
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_permissions_and_an_empty_tool_list_keep_the_servers_away() {
    let (server, dir) = serve(|_| reply(&[text("ok"), stop("stop")])).await;
    let (handle, mut mcp) = gaviero_server(dir.path());
    mcp.context7.enabled = true;
    let deny = |mcp: &mut McpConfigSynth, patterns: &[&str]| {
        mcp.permissions.deny = patterns.iter().map(|p| p.to_string()).collect();
    };
    let mut runs = vec![(&["Read"][..], mcp.clone()); 4];
    deny(&mut runs[0].1, &["gaviero:*", "context7:*"]);
    deny(&mut runs[1].1, &["gaviero:memory_search"]);
    runs[2].1.gaviero_enabled = false;
    runs[3].1.enabled = false;
    runs.push((&[], mcp));
    for (tools, mcp) in runs {
        let request = request_with(dir.path(), tools, mcp);
        complete_to_text(llamacpp().as_ref(), request, None).await.unwrap();
    }
    let bodies = requests(&server).await;
    let offered: Vec<_> = bodies.iter().map(offered_tools).collect();
    assert_eq!(offered[0], ["Read"]);
    assert!(!offered[1].contains(&"memory_search"), "{:?}", offered[1]);
    assert!(offered[1].contains(&"memory_ping"), "{:?}", offered[1]);
    assert!(!offered[2].contains(&"memory_ping"), "{:?}", offered[2]);
    assert!(offered[2].len() > 1, "context7 is missing: {:?}", offered[2]);
    assert_eq!(offered[3], ["Read"]);
    assert!(offered[4].is_empty(), "{:?}", offered[4]);
    handle.shutdown().await;
}

/// What failed is for the log: the answer is parsed.
#[tokio::test]
async fn a_server_that_cannot_be_reached_is_left_out() {
    let (server, dir) = serve(|_| reply(&[text("{\"ok\":true}"), stop("stop")])).await;
    let ghost = ExtraMcpServer {
        name: "ghost".into(),
        transport: ExtraMcpTransport::Stdio {
            command: "gaviero-no-such-mcp-server-binary".into(),
            args: vec![],
        },
    };
    let mcp = mcp_settings(|mcp| {
        mcp.endpoint = McpEndpoint::Unix(dir.path().join("nobody.sock"));
        mcp.extra_servers = vec![ghost];
    });
    let seen = Chunks::default();
    let request = request_with(dir.path(), &["Read"], mcp);
    let answer = complete_to_text(llamacpp().as_ref(), request, Some(&seen)).await.unwrap();
    assert_eq!(answer.text, "{\"ok\":true}");
    assert_eq!(*seen.0.lock().unwrap(), "{\"ok\":true}");
    assert_eq!(offered_tools(&requests(&server).await[0]), ["Read"]);
}

// ── A dropped stream (timeout, cancelled run) ───────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_stream_stops_the_agent_and_takes_back_its_files() {
    let (server, dir) = serve(|n| {
        let file = if n == 0 { "old.txt".to_string() } else { format!("new{n}.txt") };
        let args = json!({ "file_path": file, "contents": "changed" });
        reply(&[tool_call("Write", args), stop("tool_calls")])
            .set_delay(Duration::from_millis(50))
    })
    .await;
    let (old, new) = (dir.path().join("old.txt"), dir.path().join("new1.txt"));
    std::fs::write(&old, "original").unwrap();

    let stream = llamacpp()
        .stream_completion(request(dir.path(), &["Write"]))
        .await
        .unwrap();
    until("two files written", || new.exists()).await;
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "changed");
    drop(stream);
    let at_drop = requests(&server).await.len();

    let reverted = || std::fs::read_to_string(&old).unwrap() == "original" && !new.exists();
    until("the files are as before", reverted).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let after = requests(&server).await.len();
    assert!(after <= at_drop + 1, "{at_drop} requests when dropped, {after} later");
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != ".gaviero")
        .collect();
    assert_eq!(files, ["old.txt"]);
    assert!(reverted());
}

/// The files of a sub-agent are the turn's: reported at its end, and taken
/// back when nobody reads the stream any more.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_sub_agent_writes_belongs_to_the_turn() {
    let task = json!({ "description": "write", "prompt": "write the files" });
    let write = |file: String| tool_call("Write", json!({ "file_path": file, "contents": "x" }));
    let (_server, dir) = serve({
        let task = task.clone();
        move |n| match n {
            0 => reply(&[tool_call("Agent", task.clone()), stop("tool_calls")]),
            1 => reply(&[write("sub.txt".into()), stop("tool_calls")]),
            2 => reply(&[text("sub-agent text"), stop("stop")]),
            _ => reply(&[text("done"), stop("stop")]),
        }
    })
    .await;
    let request_for = |root: &Path| request(root, &["Write", "Agent"]);
    let stream = deepseek().stream_completion(request_for(dir.path())).await.unwrap();
    let events: Vec<UnifiedStreamEvent> = stream.map(Result::unwrap).collect().await;
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            UnifiedStreamEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["done"]);
    let written = vec![dir.path().join("sub.txt")];
    assert!(events.contains(&UnifiedStreamEvent::PathsModified(written)), "{events:?}");

    let (server, dir) = serve(move |n| match n {
        0 => reply(&[tool_call("Agent", task.clone()), stop("tool_calls")]),
        _ => reply(&[write(format!("new{n}.txt")), stop("tool_calls")])
            .set_delay(Duration::from_millis(50)),
    })
    .await;
    let stream = llamacpp().stream_completion(request_for(dir.path())).await.unwrap();
    until("two files written", || dir.path().join("new2.txt").exists()).await;
    drop(stream);
    let at_drop = requests(&server).await.len();
    let files = || std::fs::read_dir(dir.path()).unwrap().count();
    until("only .gaviero is left", || files() == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(files(), 1);
    let after = requests(&server).await.len();
    assert!(after <= at_drop + 1, "{at_drop} requests when dropped, {after} later");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_stream_stops_a_running_command() {
    let command = "touch started; sleep 1; touch late";
    let (_server, dir) = serve(move |_| {
        reply(&[tool_call("Bash", json!({ "command": command })), stop("tool_calls")])
    })
    .await;
    let stream = llamacpp()
        .stream_completion(request(dir.path(), &["Bash"]))
        .await
        .unwrap();
    until("the command runs", || dir.path().join("started").exists()).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!dir.path().join("late").exists());
}

/// Its worktree is committed when the agent has ended, so nothing may write
/// there any more.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_background_command_ends_with_the_agent() {
    let start = tool_call(
        "Bash",
        json!({
            "command": "while :; do echo x >> ticks; sleep 0.05; done",
            "run_in_background": true,
        }),
    );
    let wait = |secs: u64| {
        tool_call("BashOutput", json!({ "bash_id": "bash_1", "wait_secs": secs }))
    };
    let ticks = |root: &Path| std::fs::metadata(root.join("ticks")).map_or(0, |m| m.len());
    let assert_it_is_quiet = async |root: &Path| {
        let now = ticks(root);
        assert!(now > 0);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ticks(root), now);
    };

    let (_server, dir) = serve({
        let (start, wait) = (start.clone(), wait(1));
        move |n| match n {
            0 => reply(&[start.clone(), stop("tool_calls")]),
            1 => reply(&[wait.clone(), stop("tool_calls")]),
            _ => reply(&[text("done"), stop("stop")]),
        }
    })
    .await;
    let answer = complete_to_text(llamacpp().as_ref(), request(dir.path(), &["Bash"]), None)
        .await
        .unwrap();
    // Nothing is added to an answer that is parsed.
    assert_eq!(answer.text, "done");
    assert_it_is_quiet(dir.path()).await;

    let wait = wait(600);
    let (_server, dir) = serve(move |n| match n {
        0 => reply(&[start.clone(), stop("tool_calls")]),
        _ => reply(&[wait.clone(), stop("tool_calls")]),
    })
    .await;
    let stream = llamacpp()
        .stream_completion(request(dir.path(), &["Bash"]))
        .await
        .unwrap();
    until("it writes", || ticks(dir.path()) > 2).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_it_is_quiet(dir.path()).await;
}

/// A llama-server with one slot answers nobody else while it generates for an
/// agent that is gone. Closing the connection is what tells it to stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_stream_closes_the_connection_to_the_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = workspace(&format!("http://{}", listener.local_addr().unwrap()));
    let (closed, was_closed) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = [0u8; 4];
            socket.read_exact(&mut head).await.unwrap();
            if &head != b"POST" {
                // `GET /props`: this server has none.
                let none = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(none.as_bytes()).await.unwrap();
                continue;
            }
            let start = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
            socket.write_all(start.as_bytes()).await.unwrap();
            // Generates for ever, until writing fails.
            let piece = format!("data: {}\n\n", text("word "));
            while socket.write_all(piece.as_bytes()).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = closed.send(());
            return;
        }
    });

    let mut stream = llamacpp()
        .stream_completion(request(dir.path(), &["Read"]))
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first, UnifiedStreamEvent::TextDelta("word ".into()));
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), was_closed)
        .await
        .expect("the server still generates")
        .unwrap();
}

/// A failed turn ends with its error and then `Done`, after all of its text.
#[tokio::test]
async fn a_failed_turn_ends_with_its_error() {
    let (_server, dir) = serve(|n| match n {
        0 => reply(&[text("so far"), tool_call("Glob", json!({ "pattern": "*" })), stop("tool_calls")]),
        _ => ResponseTemplate::new(400).set_body_string("context full"),
    })
    .await;
    let stream = llamacpp()
        .stream_completion(request(dir.path(), &["Glob"]))
        .await
        .unwrap();
    let events: Vec<UnifiedStreamEvent> = stream.map(Result::unwrap).collect().await;
    assert_eq!(events.first(), Some(&UnifiedStreamEvent::TextDelta("so far".into())));
    let [.., error, done] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert!(
        matches!(error, UnifiedStreamEvent::Error(e) if e.contains("context full")),
        "{error:?}"
    );
    assert_eq!(done, &UnifiedStreamEvent::Done(StopReason::Error));
}
