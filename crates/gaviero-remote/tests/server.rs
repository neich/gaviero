//! A2 verification: adversarial transport tests against the real WSS
//! server with generated TLS fixtures and a real WebSocket client.
#![cfg(feature = "server")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use gaviero_remote::dto::{ClientHello, Limits, WorkspaceInfo};
use gaviero_remote::envelope::{
    ClientEnvelope, ClientFrame, SendPrompt, ServerEnvelope, ServerFrame, StreamChunk,
    StreamingStatus,
};
use gaviero_remote::server::{HubInput, HubOutput, RemoteServerConfig, SpawnedServer, spawn};
use gaviero_remote::version::{PROTOCOL_VERSION, ProtocolVersion};
use gaviero_remote::{SUBPROTOCOL, WS_PATH, close_code};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config};

const TEST_HOST: &str = "remote-test.gaviero.invalid";
const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";
const INSTANCE: &str = "a3f9c2e14b7d8650";

struct TestTls {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
    client_config: Arc<rustls::ClientConfig>,
}

fn make_tls() -> TestTls {
    let key = rcgen::generate_simple_self_signed(vec![TEST_HOST.to_string()]).unwrap();
    let cert_pem = key.cert.pem().into_bytes();
    let key_pem = key.key_pair.serialize_pem().into_bytes();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(key.cert.der().clone()).unwrap();
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TestTls {
        cert_pem,
        key_pem,
        client_config: Arc::new(client_config),
    }
}

fn test_config(tls: &TestTls) -> RemoteServerConfig {
    RemoteServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        extra_bind_addrs: Vec::new(),
        tls_cert_pem: tls.cert_pem.clone(),
        tls_key_pem: tls.key_pem.clone(),
        token: TOKEN.to_string(),
        instance_id: INSTANCE.to_string(),
        tui_version: "0.1.0-test".to_string(),
        workspace: WorkspaceInfo {
            id: "4b156f1de41da274".into(),
            display_name: "gaviero".into(),
        },
        capabilities: vec![],
        machine: None,
        token_path: None,
        token_poll_interval: RemoteServerConfig::TOKEN_POLL_INTERVAL,
        registry: None,
        heartbeat_interval: gaviero_remote::server::registry::HEARTBEAT_INTERVAL,
        stale_after: gaviero_remote::server::registry::STALE_AFTER,
        cli_runs: None,
        confirm_required: vec![
            "/autoapprove".into(),
            "/yolo".into(),
            "/reset".into(),
            "/clear".into(),
        ],
        allowed_slash_commands: vec!["/model".into(), "/help".into()],
        limits: Limits {
            max_frame_bytes: 262_144,
            max_prompt_bytes: 131_072,
            command_rate_per_second: 1000,
        },
        ping_interval: Duration::from_secs(20),
        idle_timeout: Duration::from_secs(60),
        hello_timeout: Duration::from_secs(5),
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn connect_raw(
    tls: &TestTls,
    addr: SocketAddr,
    host: &str,
    token: Option<&str>,
    subprotocol: Option<&str>,
) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
    let tcp = TcpStream::connect(addr).await.expect("tcp connect");
    let url = format!("wss://{host}:{}{}", addr.port(), WS_PATH);
    let mut request = url.into_client_request().unwrap();
    if let Some(token) = token {
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
    }
    if let Some(proto) = subprotocol {
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", proto.parse().unwrap());
    }
    let (ws, _resp) = client_async_tls_with_config(
        request,
        tcp,
        None,
        Some(Connector::Rustls(tls.client_config.clone())),
    )
    .await?;
    Ok(ws)
}

fn client_hello_frame(major: u16) -> String {
    let env = ClientEnvelope {
        version: PROTOCOL_VERSION,
        instance_id: None,
        command_id: "cmd-hello".into(),
        frame: ClientFrame::ClientHello(ClientHello {
            protocol_version: ProtocolVersion { major, minor: 0 },
            client_name: "test-client".into(),
            client_version: "0.0.1".into(),
        }),
    };
    serde_json::to_string(&env).unwrap()
}

async fn next_frame(ws: &mut Ws) -> ServerEnvelope {
    use futures::StreamExt;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for server frame")
            .expect("socket ended")
            .expect("socket error");
        match msg {
            Message::Text(text) => return serde_json::from_str(text.as_str()).expect("decode"),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message: {other:?}"),
        }
    }
}

/// Wait for the close frame, skipping data frames, and return its code.
async fn next_close_code(ws: &mut Ws) -> u16 {
    use futures::StreamExt;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for close");
        match msg {
            Some(Ok(Message::Close(Some(frame)))) => return frame.code.into(),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => panic!("socket ended without a close frame"),
        }
    }
}

/// Full happy-path handshake; returns the socket after verifying `hello`.
async fn connect_ok(tls: &TestTls, addr: SocketAddr) -> Ws {
    use futures::SinkExt;
    let mut ws = connect_raw(tls, addr, TEST_HOST, Some(TOKEN), Some(SUBPROTOCOL))
        .await
        .expect("handshake");
    ws.send(Message::Text(client_hello_frame(1).into()))
        .await
        .unwrap();
    let hello = next_frame(&mut ws).await;
    assert_eq!(hello.instance_id, INSTANCE);
    let ServerFrame::Hello(h) = &hello.frame else {
        panic!("first frame must be hello, got {:?}", hello.frame)
    };
    assert_eq!(h.workspace.id, "4b156f1de41da274");
    ws
}

async fn expect_output(server: &mut SpawnedServer, expect: &str) {
    let out = tokio::time::timeout(Duration::from_secs(5), server.outputs.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for HubOutput::{expect}"))
        .expect("output channel closed");
    let got = match &out {
        HubOutput::Command(_) => "Command",
        HubOutput::ClientConnected => "ClientConnected",
        HubOutput::ClientDisconnected => "ClientDisconnected",
        HubOutput::SnapshotNeeded => "SnapshotNeeded",
    };
    assert_eq!(got, expect, "unexpected hub output: {out:?}");
}

fn send_prompt_envelope(command_id: &str) -> String {
    let env = ClientEnvelope {
        version: PROTOCOL_VERSION,
        instance_id: Some(INSTANCE.into()),
        command_id: command_id.into(),
        frame: ClientFrame::SendPrompt(SendPrompt {
            conv_id: "conv-1".into(),
            text: "hi".into(),
        }),
    };
    serde_json::to_string(&env).unwrap()
}

// ── Auth and TLS ─────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn missing_or_wrong_bearer_rejected_before_upgrade() {
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();

    for token in [None, Some("wrong-token")] {
        let err = connect_raw(&tls, server.local_addr, TEST_HOST, token, Some(SUBPROTOCOL))
            .await
            .expect_err("upgrade must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED)
            }
            other => panic!("expected HTTP 401, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_subprotocol_rejected_before_upgrade() {
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let err = connect_raw(&tls, server.local_addr, TEST_HOST, Some(TOKEN), None)
        .await
        .expect_err("upgrade must be rejected");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), http::StatusCode::BAD_REQUEST)
        }
        other => panic!("expected HTTP 400, got {other:?}"),
    }
}

/// The client validates the certificate hostname: a mismatching SNI/URL
/// host fails TLS even though the certificate is otherwise trusted.
#[tokio::test(flavor = "multi_thread")]
async fn certificate_hostname_is_verified() {
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let err = connect_raw(
        &tls,
        server.local_addr,
        "wrong-host.gaviero.invalid",
        Some(TOKEN),
        Some(SUBPROTOCOL),
    )
    .await
    .expect_err("hostname mismatch must fail TLS");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("Tls") || msg.contains("Io"),
        "unexpected error: {msg}"
    );
}

// ── Handshake, versioning, eviction ──────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn wrong_major_closed_4002_without_evicting_live_client() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();

    let mut first = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    // Wrong-major client: closed 4002 before registration.
    let mut bad = connect_raw(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some(TOKEN),
        Some(SUBPROTOCOL),
    )
    .await
    .unwrap();
    bad.send(Message::Text(client_hello_frame(2).into()))
        .await
        .unwrap();
    assert_eq!(
        next_close_code(&mut bad).await,
        close_code::UNSUPPORTED_VERSION
    );

    // The live client was not evicted: it still receives events.
    server
        .handle
        .try_send(HubInput::Event {
            revision: 1,
            frame: ServerFrame::StreamingStatus(StreamingStatus {
                conv_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                status: "thinking".into(),
            }),
        })
        .unwrap();
    let frame = next_frame(&mut first).await;
    assert!(matches!(frame.frame, ServerFrame::StreamingStatus(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn second_valid_client_evicts_first_with_4005() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();

    let mut first = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let _second = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientDisconnected").await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    assert_eq!(next_close_code(&mut first).await, close_code::REPLACED);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_rotation_closes_4006_and_old_token_stops_working() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();

    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    server
        .handle
        .try_send(HubInput::TokenRotated {
            new_token: "rotated-token".into(),
        })
        .unwrap();
    assert_eq!(next_close_code(&mut ws).await, close_code::TOKEN_ROTATED);
    expect_output(&mut server, "ClientDisconnected").await;

    let err = connect_raw(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some(TOKEN),
        Some(SUBPROTOCOL),
    )
    .await
    .expect_err("old token must be rejected");
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(_)
    ));

    let _ws = connect_raw(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some("rotated-token"),
        Some(SUBPROTOCOL),
    )
    .await
    .expect("new token accepted");
}

// ── Ordering and coalescing ──────────────────────────────────────

/// Plan C invariant 15: a rotation that only touches the shared token
/// file — no `HubInput::TokenRotated` — still closes the live client with
/// 4006, and afterwards only the new token pairs.
#[tokio::test(flavor = "multi_thread")]
async fn token_file_change_rotates_and_closes_4006() {
    let tls = make_tls();
    let dir = std::env::temp_dir().join(format!(
        "gaviero-remote-token-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let token_file = dir.join("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();

    let mut config = test_config(&tls);
    config.token_path = Some(token_file.clone());
    config.token_poll_interval = Duration::from_millis(100);
    let mut server = spawn(config).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    // Another instance (or the user) rotates: atomic replace of the file.
    let new_token = "rotated-token-fedcba9876543210fedcba9876543210";
    let tmp = dir.join("token.tmp");
    std::fs::write(&tmp, new_token).unwrap();
    std::fs::rename(&tmp, &token_file).unwrap();

    assert_eq!(next_close_code(&mut ws).await, close_code::TOKEN_ROTATED);
    expect_output(&mut server, "ClientDisconnected").await;

    // Old token is dead, new token pairs.
    let err = connect_raw(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some(TOKEN),
        Some(SUBPROTOCOL),
    )
    .await
    .expect_err("old token must be rejected after a file rotation");
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status() == 401
    ));
    let mut ws2 = connect_raw(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some(new_token),
        Some(SUBPROTOCOL),
    )
    .await
    .expect("new token pairs");
    {
        use futures::SinkExt;
        ws2.send(Message::Text(client_hello_frame(1).into()))
            .await
            .unwrap();
    }
    let hello = next_frame(&mut ws2).await;
    assert!(matches!(hello.frame, ServerFrame::Hello(_)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn interleaved_chunks_coalesce_per_conversation_in_order() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let chunk = |conv: &str, turn: &str, text: &str| HubInput::Event {
        revision: 1,
        frame: ServerFrame::StreamChunk(StreamChunk {
            conv_id: conv.into(),
            turn_id: turn.into(),
            text: text.into(),
        }),
    };
    server
        .handle
        .try_send(chunk("conv-a", "turn-a", "a1 "))
        .unwrap();
    server
        .handle
        .try_send(chunk("conv-b", "turn-b", "b1 "))
        .unwrap();
    server
        .handle
        .try_send(chunk("conv-a", "turn-a", "a2"))
        .unwrap();
    server
        .handle
        .try_send(chunk("conv-b", "turn-b", "b2"))
        .unwrap();

    let mut seen = Vec::new();
    let mut last_seq = 0;
    for _ in 0..2 {
        let env = next_frame(&mut ws).await;
        assert!(env.seq > last_seq, "seq must be monotonic");
        last_seq = env.seq;
        let ServerFrame::StreamChunk(c) = env.frame else {
            panic!("expected chunk")
        };
        seen.push((c.conv_id, c.text));
    }
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("conv-a".to_string(), "a1 a2".to_string()),
            ("conv-b".to_string(), "b1 b2".to_string()),
        ],
        "chunks must coalesce per conversation, never across"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn non_chunk_event_flushes_preceding_chunk_run() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    server
        .handle
        .try_send(HubInput::Event {
            revision: 1,
            frame: ServerFrame::StreamChunk(StreamChunk {
                conv_id: "conv-a".into(),
                turn_id: "turn-a".into(),
                text: "partial text".into(),
            }),
        })
        .unwrap();
    server
        .handle
        .try_send(HubInput::Event {
            revision: 1,
            frame: ServerFrame::StreamingStatus(StreamingStatus {
                conv_id: "conv-a".into(),
                turn_id: "turn-a".into(),
                status: "running tool".into(),
            }),
        })
        .unwrap();

    let first = next_frame(&mut ws).await;
    let ServerFrame::StreamChunk(c) = first.frame else {
        panic!("chunk must be flushed before the status that follows it")
    };
    assert_eq!(c.text, "partial text");
    let second = next_frame(&mut ws).await;
    assert!(matches!(second.frame, ServerFrame::StreamingStatus(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn newer_snapshot_replaces_queued_snapshot() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let snap = |revision: u64| {
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/server/snapshot.json"),
        )
        .unwrap();
        let env: ServerEnvelope = serde_json::from_str(&text).unwrap();
        let ServerFrame::Snapshot(mut s) = env.frame else {
            unreachable!()
        };
        s.revision = revision;
        Box::new(s)
    };
    server
        .handle
        .try_send(HubInput::Snapshot(snap(10)))
        .unwrap();
    server
        .handle
        .try_send(HubInput::Snapshot(snap(11)))
        .unwrap();

    let env = next_frame(&mut ws).await;
    let ServerFrame::Snapshot(s) = env.frame else {
        panic!("expected snapshot")
    };
    assert_eq!(s.revision, 11, "older queued snapshot must be replaced");
}

// ── Command intake ───────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn commands_flow_and_duplicates_are_dropped() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    ws.send(Message::Text(send_prompt_envelope("cmd-1").into()))
        .await
        .unwrap();
    ws.send(Message::Text(send_prompt_envelope("cmd-1").into()))
        .await
        .unwrap();
    ws.send(Message::Text(send_prompt_envelope("cmd-2").into()))
        .await
        .unwrap();

    let out = tokio::time::timeout(Duration::from_secs(5), server.outputs.recv())
        .await
        .unwrap()
        .unwrap();
    let HubOutput::Command(env) = out else {
        panic!("expected command")
    };
    assert_eq!(env.command_id, "cmd-1");
    let out = tokio::time::timeout(Duration::from_secs(5), server.outputs.recv())
        .await
        .unwrap()
        .unwrap();
    let HubOutput::Command(env) = out else {
        panic!("duplicate must be dropped silently")
    };
    assert_eq!(env.command_id, "cmd-2");
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_command_type_answered_with_command_error() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let raw = format!(
        r#"{{"version":{{"major":1,"minor":1}},"instance_id":"{INSTANCE}","command_id":"cmd-x","type":"rotate_token","payload":{{}}}}"#
    );
    ws.send(Message::Text(raw.into())).await.unwrap();
    let env = next_frame(&mut ws).await;
    let ServerFrame::CommandError(e) = env.frame else {
        panic!("expected command_error")
    };
    assert_eq!(e.command_id, "cmd-x");
    assert_eq!(e.code, gaviero_remote::dto::ErrorCode::UnknownType);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_instance_id_rejected_as_invalid_payload() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let env = ClientEnvelope {
        version: PROTOCOL_VERSION,
        instance_id: Some("stale-instance".into()),
        command_id: "cmd-stale".into(),
        frame: ClientFrame::SendPrompt(SendPrompt {
            conv_id: "c".into(),
            text: "hi".into(),
        }),
    };
    ws.send(Message::Text(serde_json::to_string(&env).unwrap().into()))
        .await
        .unwrap();
    let frame = next_frame(&mut ws).await;
    let ServerFrame::CommandError(e) = frame.frame else {
        panic!("expected command_error")
    };
    assert_eq!(e.code, gaviero_remote::dto::ErrorCode::InvalidPayload);
}

#[tokio::test(flavor = "multi_thread")]
async fn command_flood_hits_rate_limit() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut config = test_config(&tls);
    config.limits.command_rate_per_second = 2;
    let mut server = spawn(config).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    for i in 0..6 {
        ws.send(Message::Text(
            send_prompt_envelope(&format!("cmd-{i}")).into(),
        ))
        .await
        .unwrap();
    }
    let mut rate_limited = false;
    for _ in 0..6 {
        let env = next_frame(&mut ws).await;
        if let ServerFrame::CommandError(e) = env.frame
            && e.code == gaviero_remote::dto::ErrorCode::RateLimited
        {
            rate_limited = true;
            break;
        }
    }
    assert!(rate_limited, "flood must produce rate_limited errors");
}

// ── Malformed input ──────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn oversized_frame_closed_4004() {
    use futures::SinkExt;
    let tls = make_tls();
    let mut config = test_config(&tls);
    config.limits.max_frame_bytes = 4096;
    let server = spawn(config).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;

    let big = send_prompt_envelope(&"x".repeat(8192));
    ws.send(Message::Text(big.into())).await.unwrap();
    assert_eq!(next_close_code(&mut ws).await, close_code::FRAME_TOO_LARGE);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_json_closed_4003() {
    use futures::SinkExt;
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    ws.send(Message::Text("{not json".into())).await.unwrap();
    assert_eq!(next_close_code(&mut ws).await, close_code::PROTOCOL_ERROR);
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_frame_closed_4003() {
    use futures::SinkExt;
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    ws.send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    assert_eq!(next_close_code(&mut ws).await, close_code::PROTOCOL_ERROR);
}

// ── Backpressure and liveness ────────────────────────────────────

/// A client that stops reading cannot grow server memory without bound:
/// the bounded outbound queue fills and the hub drops the client (4008).
#[tokio::test(flavor = "multi_thread")]
async fn slow_client_is_dropped() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let _ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    // Distinct non-chunk frames (no coalescing), large enough to overrun
    // both the 128-frame queue and the socket buffers while unread.
    let blob = "y".repeat(32 * 1024);
    for i in 0..400 {
        let _ = server.handle.try_send(HubInput::Event {
            revision: 1,
            frame: ServerFrame::StreamingStatus(StreamingStatus {
                conv_id: format!("conv-{}", i % 7),
                turn_id: "turn".into(),
                status: blob.clone(),
            }),
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        if let Ok(out) = server.outputs.try_recv()
            && matches!(out, HubOutput::ClientDisconnected)
        {
            return; // dropped as slow — pass
        }
    }
    expect_output(&mut server, "ClientDisconnected").await;
}

/// A half-open connection (peer stops reading and ponging) is closed by
/// the ping/idle deadline.
#[tokio::test(flavor = "multi_thread")]
async fn ping_timeout_closes_half_open_connection() {
    let tls = make_tls();
    let mut config = test_config(&tls);
    config.ping_interval = Duration::from_millis(100);
    config.idle_timeout = Duration::from_millis(350);
    let mut server = spawn(config).await.unwrap();
    let ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    // Stop reading entirely: no pongs, no traffic.
    std::mem::forget(ws);
    expect_output(&mut server, "ClientDisconnected").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_with_4007() {
    let tls = make_tls();
    let mut server = spawn(test_config(&tls)).await.unwrap();
    let mut ws = connect_ok(&tls, server.local_addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    server.handle.try_send(HubInput::Shutdown).unwrap();
    assert_eq!(next_close_code(&mut ws).await, close_code::SERVER_SHUTDOWN);
}

// ── Plan C C3: registry + GET /v1/instances + directory port ──────

use gaviero_remote::INSTANCES_PATH;
use gaviero_remote::dto::{InstanceDirectory, InstanceInfo, MachineInfo};
use gaviero_remote::server::registry::{self, RegistryConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn registry_entry(id: &str, name: &str, port: u16) -> InstanceInfo {
    InstanceInfo {
        instance_id: id.into(),
        workspace: WorkspaceInfo {
            id: format!("ws-{id}"),
            display_name: name.into(),
        },
        url: format!("wss://{TEST_HOST}:{port}{WS_PATH}"),
        port,
        tui_version: "0.1.0-test".into(),
        started_at: "2026-09-09T12:00:00Z".into(),
        client_connected: false,
        last_activity_at: None,
        status: None,
    }
}

async fn https_get(
    tls: &TestTls,
    addr: SocketAddr,
    host: &str,
    token: Option<&str>,
    path: &str,
) -> (u16, String, String) {
    let tcp = TcpStream::connect(addr).await.expect("tcp");
    let connector = tokio_rustls::TlsConnector::from(tls.client_config.clone());
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).unwrap();
    let mut stream = connector.connect(name, tcp).await.expect("tls");
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

fn with_registry(
    mut config: RemoteServerConfig,
    dir: &std::path::Path,
    id: &str,
) -> RemoteServerConfig {
    let port = 1; // rewritten after bind is unknown; heartbeat uses this until first write after spawn — tests wait for heartbeat and re-check url/port from disk if needed.
    config.machine = Some(MachineInfo {
        host: TEST_HOST.into(),
        directory_url: None,
    });
    config.registry = Some(RegistryConfig {
        dir: dir.to_path_buf(),
        entry: registry_entry(id, id, port),
    });
    config.heartbeat_interval = Duration::from_millis(80);
    config.stale_after = Duration::from_secs(90);
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn instances_get_requires_bearer_and_does_not_evict() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let config = with_registry(test_config(&tls), dir.path(), "alpha");
    let mut server = spawn(config).await.unwrap();
    let addr = server.local_addr;
    let mut ws = connect_ok(&tls, addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let (status, _, body) = https_get(&tls, addr, TEST_HOST, None, INSTANCES_PATH).await;
    assert_eq!(status, 401);
    assert!(body.trim().is_empty() || !body.contains("token"));

    // Live client still there: a prompt is accepted.
    use futures::SinkExt;
    ws.send(Message::Text(
        send_prompt_envelope("cmd-still-alive").into(),
    ))
    .await
    .unwrap();
    expect_output(&mut server, "Command").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn instances_get_lists_fresh_entries_and_sets_no_store() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let config = with_registry(test_config(&tls), dir.path(), INSTANCE);
    let server = spawn(config).await.unwrap();
    let addr = server.local_addr;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let dir_body = loop {
        let (status, head, body) =
            https_get(&tls, addr, TEST_HOST, Some(TOKEN), INSTANCES_PATH).await;
        assert_eq!(status, 200);
        assert!(
            head.to_ascii_lowercase()
                .contains("cache-control: no-store"),
            "head={head}"
        );
        let parsed: InstanceDirectory = serde_json::from_str(&body).unwrap();
        if parsed.instances.iter().any(|i| i.instance_id == INSTANCE) {
            break parsed;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("heartbeat never appeared: {body}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(dir_body.host, TEST_HOST);
    assert!(!dir_body.instances[0].url.contains('\\'));
}

#[tokio::test(flavor = "multi_thread")]
async fn instances_get_omits_and_deletes_stale_entry() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let stale = registry_entry("stale-one", "stale", 9);
    registry::write_entry(dir.path(), &stale).unwrap();
    let path = dir.path().join("stale-one.json");
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    drop(f);

    let config = with_registry(test_config(&tls), dir.path(), INSTANCE);
    let server = spawn(config).await.unwrap();
    let (status, _, body) = https_get(
        &tls,
        server.local_addr,
        TEST_HOST,
        Some(TOKEN),
        INSTANCES_PATH,
    )
    .await;
    assert_eq!(status, 200);
    let parsed: InstanceDirectory = serde_json::from_str(&body).unwrap();
    assert!(
        parsed
            .instances
            .iter()
            .all(|i| i.instance_id != "stale-one"),
        "{body}"
    );
    assert!(!path.exists(), "stale file must be deleted");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_servers_share_a_registry_dir() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let a = spawn(with_registry(test_config(&tls), dir.path(), "inst-a"))
        .await
        .unwrap();
    let mut cfg_b = with_registry(test_config(&tls), dir.path(), "inst-b");
    cfg_b.instance_id = "inst-b".into();
    let b = spawn(cfg_b).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (_, _, body) =
            https_get(&tls, a.local_addr, TEST_HOST, Some(TOKEN), INSTANCES_PATH).await;
        let parsed: InstanceDirectory = serde_json::from_str(&body).unwrap();
        let ids: Vec<_> = parsed
            .instances
            .iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        if ids.contains(&"inst-a") && ids.contains(&"inst-b") {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("expected both instances, got {ids:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = b;
}

#[tokio::test(flavor = "multi_thread")]
async fn client_connected_flips_within_one_heartbeat() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let mut server = spawn(with_registry(test_config(&tls), dir.path(), INSTANCE))
        .await
        .unwrap();
    let addr = server.local_addr;
    let _ws = connect_ok(&tls, addr).await;
    expect_output(&mut server, "ClientConnected").await;
    expect_output(&mut server, "SnapshotNeeded").await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (_, _, body) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), INSTANCES_PATH).await;
        let parsed: InstanceDirectory = serde_json::from_str(&body).unwrap();
        if parsed
            .instances
            .iter()
            .any(|i| i.instance_id == INSTANCE && i.client_connected)
        {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("client_connected never flipped: {body}");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// The registry entry read from disk once it satisfies `pred`.
async fn wait_for_entry(
    dir: &std::path::Path,
    what: &str,
    pred: impl Fn(&InstanceInfo) -> bool,
) -> InstanceInfo {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let listed = registry::read_directory(dir, TEST_HOST, Duration::from_secs(90));
        if let Some(entry) = listed
            .instances
            .into_iter()
            .find(|i| i.instance_id == INSTANCE && pred(i))
        {
            return entry;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("{what}");
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn activity_frames_stamp_last_activity_without_a_client() {
    use gaviero_remote::dto::{Message as WireMessage, Role};
    use gaviero_remote::envelope::MessageComplete;

    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let mut config = with_registry(test_config(&tls), dir.path(), INSTANCE);
    // Only the activity path may write promptly; the timer stays out of it.
    config.heartbeat_interval = Duration::from_secs(3600);
    let server = spawn(config).await.unwrap();
    // The first heartbeat tick fires at once.
    let entry = wait_for_entry(dir.path(), "first heartbeat never appeared", |_| true).await;
    assert_eq!(entry.last_activity_at, None);

    let message = |role| {
        ServerFrame::MessageComplete(MessageComplete {
            conv_id: "conv-a".into(),
            message: WireMessage {
                seq: 1,
                role,
                content: "hi".into(),
                truncated: false,
                full_bytes: None,
                tool_calls: Vec::new(),
                code_blocks: Vec::new(),
            },
        })
    };
    // Streaming output and the agent's reply are not activity.
    for frame in [
        ServerFrame::StreamChunk(StreamChunk {
            conv_id: "conv-a".into(),
            turn_id: "turn-a".into(),
            text: "partial".into(),
        }),
        message(Role::Assistant),
    ] {
        server
            .handle
            .try_send(HubInput::Event { revision: 1, frame })
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let entry = wait_for_entry(dir.path(), "entry vanished", |_| true).await;
    assert_eq!(entry.last_activity_at, None, "non-activity frames must not stamp");

    // A prompt sent is, and the entry is rewritten without waiting for the timer.
    server
        .handle
        .try_send(HubInput::Event {
            revision: 2,
            frame: message(Role::User),
        })
        .unwrap();
    let entry = wait_for_entry(dir.path(), "prompt never stamped last_activity_at", |i| {
        i.last_activity_at.is_some()
    })
    .await;
    let stamp = entry.last_activity_at.unwrap();
    assert!(stamp.ends_with('Z') && stamp.contains('T'), "{stamp}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_input_reaches_heartbeat_file() {
    use gaviero_remote::dto::InstanceStatusDigest;
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let mut config = with_registry(test_config(&tls), dir.path(), INSTANCE);
    // Only the status path may write promptly; the timer stays out of it.
    config.heartbeat_interval = Duration::from_secs(3600);
    let server = spawn(config).await.unwrap();
    let entry = wait_for_entry(dir.path(), "first heartbeat never appeared", |_| true).await;
    assert_eq!(entry.status, None);
    let digest = InstanceStatusDigest {
        working: 1,
        waiting: 2,
        review: 0,
        headline: Some("Waiting: permission · Refactor parser".into()),
    };
    server
        .handle
        .try_send(HubInput::Status(Some(digest.clone())))
        .unwrap();
    let entry = wait_for_entry(dir.path(), "status never reached the entry", |i| i.status.is_some()).await;
    assert_eq!(entry.status, Some(digest));
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_deletes_registry_entry() {
    let tls = make_tls();
    let dir = tempfile::tempdir().unwrap();
    let server = spawn(with_registry(test_config(&tls), dir.path(), INSTANCE))
        .await
        .unwrap();
    let path = dir.path().join(format!("{INSTANCE}.json"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !path.exists() {
        if tokio::time::Instant::now() > deadline {
            panic!("heartbeat file never appeared");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    server.handle.try_send(HubInput::Shutdown).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while path.exists() {
        if tokio::time::Instant::now() > deadline {
            panic!("heartbeat file survived shutdown");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn instances_get_flood_returns_429() {
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let addr = server.local_addr;
    let mut saw_429 = false;
    for _ in 0..40 {
        let (status, _, _) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), INSTANCES_PATH).await;
        if status == 429 {
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "flooding GET /v1/instances must hit the 10/s cap");
}

// ── 1.11: GET /v1/cli-runs ───────────────────────────────────────

use gaviero_remote::CLI_RUNS_PATH;
use gaviero_remote::server::CliRunSource;

/// One run, `run-1`; records what each detail call asked for.
#[derive(Default)]
struct FakeCliRuns {
    asked: std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>,
}

impl CliRunSource for FakeCliRuns {
    fn list(&self, host: &str) -> serde_json::Value {
        serde_json::json!({ "host": host, "runs": [{ "id": "run-1", "state": "running" }] })
    }

    fn detail(
        &self,
        id: &str,
        agent_id: Option<&str>,
        output_token: Option<&str>,
    ) -> Option<serde_json::Value> {
        self.asked.lock().unwrap().push((
            id.to_string(),
            agent_id.map(str::to_string),
            output_token.map(str::to_string),
        ));
        (id == "run-1").then(|| serde_json::json!({ "run": { "id": id }, "selected_id": agent_id }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_runs_are_served_behind_the_bearer() {
    let tls = make_tls();
    let source = Arc::new(FakeCliRuns::default());
    let mut config = test_config(&tls);
    config.machine = Some(MachineInfo {
        host: TEST_HOST.into(),
        directory_url: None,
    });
    config.cli_runs = Some(source.clone());
    let server = spawn(config).await.unwrap();
    let addr = server.local_addr;

    let (status, _, _) = https_get(&tls, addr, TEST_HOST, None, CLI_RUNS_PATH).await;
    assert_eq!(status, 401);
    let (status, _, _) =
        https_get(&tls, addr, TEST_HOST, None, &format!("{CLI_RUNS_PATH}/run-1")).await;
    assert_eq!(status, 401);
    assert!(source.asked.lock().unwrap().is_empty(), "no read without a token");

    let (status, head, body) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), CLI_RUNS_PATH).await;
    assert_eq!(status, 200, "{body}");
    assert!(head.to_ascii_lowercase().contains("cache-control: no-store"), "{head}");
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list["host"], TEST_HOST);
    assert_eq!(list["runs"][0]["id"], "run-1");

    let path = format!("{CLI_RUNS_PATH}/run-1?agent_id=scout&output_token=1%3A2");
    let (status, _, body) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), &path).await;
    assert_eq!(status, 200, "{body}");
    let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(detail["selected_id"], "scout");
    assert_eq!(
        source.asked.lock().unwrap().last().cloned(),
        Some(("run-1".into(), Some("scout".into()), Some("1:2".into())))
    );

    // Empty query values read as absent.
    let path = format!("{CLI_RUNS_PATH}/run-1?agent_id=&output_token=");
    let (status, _, _) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), &path).await;
    assert_eq!(status, 200);
    assert_eq!(
        source.asked.lock().unwrap().last().cloned(),
        Some(("run-1".into(), None, None))
    );

    let (status, _, _) =
        https_get(&tls, addr, TEST_HOST, Some(TOKEN), &format!("{CLI_RUNS_PATH}/gone")).await;
    assert_eq!(status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_source_cli_runs_are_not_found() {
    let tls = make_tls();
    let server = spawn(test_config(&tls)).await.unwrap();
    let addr = server.local_addr;
    let (status, _, _) = https_get(&tls, addr, TEST_HOST, Some(TOKEN), CLI_RUNS_PATH).await;
    assert_eq!(status, 404);
    let (status, _, _) =
        https_get(&tls, addr, TEST_HOST, Some(TOKEN), &format!("{CLI_RUNS_PATH}/x")).await;
    assert_eq!(status, 404);
}
