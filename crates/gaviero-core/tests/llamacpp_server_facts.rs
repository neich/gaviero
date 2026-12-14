//! A `llamacpp:` chat session asks the server (`GET /props`) which
//! `reasoning_effort` levels its chat template accepts, records them for
//! `effort_support`, and sends only those — against a wiremock llama-server
//! shaped like b13112 serving Qwen4-35B-A3B (`low | high | xhigh`; `medium`
//! is an HTTP 400 there).

use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use gaviero_core::acp::session::AgentOptions;
use gaviero_core::agent_session::Turn;
use gaviero_core::agent_session::registry::{SessionConstruction, create_session};
use gaviero_core::context_planner::{
    ModelSpec, PlannerMetadata, RuntimeConfig, build_provider_profile,
};
use gaviero_core::observer::AcpObserver;
use gaviero_core::swarm::backend::effort::{EffortSupport, effort_support};
use gaviero_core::write_gate::{WriteGatePipeline, WriteMode};

struct Quiet;
impl AcpObserver for Quiet {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
}

struct NoopWriteGateObserver;
impl gaviero_core::observer::WriteGateObserver for NoopWriteGateObserver {
    fn on_proposal_created(&self, _proposal: &gaviero_core::types::WriteProposal) {}
    fn on_proposal_updated(&self, _proposal_id: u64) {}
    fn on_proposal_finalized(&self, _path: &str) {}
}

fn levels(names: &[&str]) -> EffortSupport {
    EffortSupport::Levels(names.iter().map(|n| n.to_string()).collect())
}

#[tokio::test]
async fn session_sends_only_the_levels_the_server_reports() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/props"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "default_generation_settings": { "n_ctx": 131072 },
            "chat_template_caps": {
                "supports_reasoning_effort": true,
                "reasoning_effort_levels": ["low", "high", "xhigh"],
                "reasoning_effort_rejected": ["minimal", "medium", "max"]
            }
        })))
        // Once per session, however many turns it runs.
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"choices\":[{\"finish_reason\":\"stop\",\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                ),
        )
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".gaviero")).unwrap();
    std::fs::write(
        root.join(".gaviero/settings.json"),
        json!({ "providers": { "llamacpp": { "baseUrl": format!("{}/v1", server.uri()) } } })
            .to_string(),
    )
    .unwrap();

    let model = "llamacpp-session-probe-test";
    let spec = format!("llamacpp:{model}");
    assert_eq!(
        effort_support(&spec),
        levels(&["low", "high"]),
        "before the server is asked, only the levels every known template takes"
    );

    let profile = build_provider_profile(&ModelSpec::parse(&spec), &RuntimeConfig::default());
    let mut session = create_session(SessionConstruction {
        write_gate: Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        ))),
        observer: Box::new(Quiet),
        model: spec.clone(),
        ollama_base_url: None,
        workspace_root: root.to_path_buf(),
        additional_roots: vec![],
        agent_id: "llamacpp-server-facts".to_string(),
        conv_id: None,
        options: AgentOptions::default(),
        profile,
        cancel_token: tokio_util::sync::CancellationToken::new(),
        mcp_server: None,
    });

    for effort in ["max", "medium", "auto"] {
        let turn = Turn {
            user_message: "Reply with the word ok.".to_string(),
            memory_selections: vec![],
            graph_selections: vec![],
            file_refs: vec![],
            skill_selections: vec![],
            replay_history: None,
            effort: Some(effort.to_string()),
            auto_approve: true,
            metadata: PlannerMetadata::default(),
        };
        let mut stream = session
            .send_turn(turn)
            .await
            .unwrap_or_else(|e| panic!("turn at {effort} failed: {e:#}"));
        while stream.next().await.is_some() {}
    }

    assert_eq!(effort_support(&spec), levels(&["low", "high", "xhigh"]));
    let sent: Vec<Option<Value>> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .map(|r| {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            body.get("reasoning_effort").cloned()
        })
        .collect();
    assert_eq!(
        sent,
        vec![Some(json!("xhigh")), Some(json!("low")), None],
        "max → the server's strongest, medium → the nearest below, auto → none"
    );
}
