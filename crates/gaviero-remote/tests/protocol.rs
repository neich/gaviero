//! A1 verification: fixture round-trips, schema equality, forward-compat
//! decoding, major rejection, and the UTF-8 offset contract of the
//! `message_complete` fixture.

use std::fs;
use std::path::{Path, PathBuf};

use gaviero_remote::envelope::{
    ClientDecode, ClientEnvelope, ServerDecode, ServerEnvelope, decode_client_frame,
    decode_server_frame,
};
use gaviero_remote::version::{PROTOCOL_VERSION, ProtocolVersion};
use serde_json::Value;

fn fixture_dir(side: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(side)
}

fn fixtures(side: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = fs::read_dir(fixture_dir(side))
        .expect("fixture dir")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read_to_string(&p).expect("read fixture"))
        })
        .collect();
    out.sort();
    out
}

/// Every client fixture decodes, re-encodes to the identical JSON value
/// (field names and enum values — ordering-independent), and round-trips
/// through the typed envelope.
#[test]
fn client_fixtures_round_trip() {
    let fixtures = fixtures("client");
    assert_eq!(fixtures.len(), 21, "one fixture per client frame type");
    for (name, text) in fixtures {
        let parsed: Value = serde_json::from_str(&text).unwrap();
        let env: ClientEnvelope =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: decode failed: {e}"));
        let back = serde_json::to_value(&env).unwrap();
        assert_eq!(back, parsed, "{name}: re-encoded JSON differs");
        let again: ClientEnvelope = serde_json::from_value(back).unwrap();
        assert_eq!(again, env, "{name}: typed round-trip differs");
    }
}

#[test]
fn server_fixtures_round_trip() {
    let fixtures = fixtures("server");
    assert_eq!(fixtures.len(), 23, "one fixture per server frame type");
    for (name, text) in fixtures {
        let parsed: Value = serde_json::from_str(&text).unwrap();
        let env: ServerEnvelope =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: decode failed: {e}"));
        let back = serde_json::to_value(&env).unwrap();
        assert_eq!(back, parsed, "{name}: re-encoded JSON differs");
    }
}

/// An unknown server event (a future minor version) is ignorable, never an
/// error — and an unknown client command is classified so the server can
/// answer `unknown_type` with the right `command_id`.
#[test]
fn unknown_frame_types_are_classified_not_fatal() {
    let json = r#"{
        "version": {"major":1,"minor":1},
        "instance_id": "a3f9c2e14b7d8650",
        "seq": 99, "revision": 20,
        "type": "sparkline_update",
        "payload": { "points": [1,2,3] }
    }"#;
    match decode_server_frame(json).expect("classified, not an error") {
        ServerDecode::UnknownType { frame_type } => assert_eq!(frame_type, "sparkline_update"),
        other => panic!("expected UnknownType, got {other:?}"),
    }

    let json = r#"{
        "version": {"major":1,"minor":1},
        "instance_id": "a3f9c2e14b7d8650",
        "command_id": "cmd-77",
        "type": "rotate_token",
        "payload": {}
    }"#;
    match decode_client_frame(json).expect("classified, not an error") {
        ClientDecode::UnknownType {
            frame_type,
            command_id,
        } => {
            assert_eq!(frame_type, "rotate_token");
            assert_eq!(command_id.as_deref(), Some("cmd-77"));
        }
        other => panic!("expected UnknownType, got {other:?}"),
    }
}

/// A malformed payload for a *known* type stays an error — it must not be
/// silently swallowed as forward-compat.
#[test]
fn malformed_known_payload_is_an_error() {
    let json = r#"{
        "version": {"major":1,"minor":0},
        "instance_id": "a3f9c2e14b7d8650",
        "command_id": "cmd-78",
        "type": "send_prompt",
        "payload": { "conv_id": 7 }
    }"#;
    assert!(decode_client_frame(json).is_err());
}

/// Unknown payload fields (minor-version additions) are ignored.
#[test]
fn unknown_payload_fields_are_ignored() {
    let text = fs::read_to_string(fixture_dir("server").join("hello.json")).unwrap();
    let mut v: Value = serde_json::from_str(&text).unwrap();
    v["payload"]["shiny_new_field"] = Value::from("ignored");
    v["payload"]["workspace"]["color"] = Value::from("teal");
    let env: ServerEnvelope = serde_json::from_value(v).expect("unknown payload fields ignored");
    let gaviero_remote::envelope::ServerFrame::Hello(h) = &env.frame else {
        panic!("expected hello");
    };
    assert_eq!(h.workspace.id, "4b156f1de41da274");
}

/// 1.1: `before_seq` is optional. The 1.0 fixture (with the cursor) still
/// decodes; the cursorless form decodes to `None` and re-encodes without
/// the key — never as `null`.
#[test]
fn request_messages_cursor_is_optional_since_1_1() {
    let with = fs::read_to_string(fixture_dir("client").join("request_messages.json")).unwrap();
    let env: ClientEnvelope = serde_json::from_str(&with).unwrap();
    let gaviero_remote::envelope::ClientFrame::RequestMessages(r) = &env.frame else {
        panic!("expected request_messages");
    };
    assert_eq!(r.before_seq, Some(57));

    let without = r#"{
        "version": {"major":1,"minor":1},
        "instance_id": "a3f9c2e14b7d8650",
        "command_id": "cmd-1013",
        "type": "request_messages",
        "payload": { "conv_id": "conv-3", "limit": 50 }
    }"#;
    let env: ClientEnvelope = serde_json::from_str(without).expect("cursorless form decodes");
    let gaviero_remote::envelope::ClientFrame::RequestMessages(r) = &env.frame else {
        panic!("expected request_messages");
    };
    assert_eq!(r.before_seq, None);
    let back = serde_json::to_value(&env).unwrap();
    assert!(
        back["payload"].get("before_seq").is_none(),
        "absent cursor must be omitted, not null"
    );
}

/// 1.1 `hello` carries `machine` and the capability strings; a 1.0 `hello`
/// (no `machine`, empty capabilities) still decodes.
#[test]
fn hello_machine_is_optional() {
    let text = fs::read_to_string(fixture_dir("server").join("hello.json")).unwrap();
    let env: ServerEnvelope = serde_json::from_str(&text).unwrap();
    let gaviero_remote::envelope::ServerFrame::Hello(h) = &env.frame else {
        panic!("expected hello");
    };
    let machine = h.machine.as_ref().expect("1.1 fixture carries machine");
    assert_eq!(machine.host, "desk.gaviero.example.com");
    assert!(
        h.capabilities
            .iter()
            .any(|c| c == gaviero_remote::version::capability::LATEST_PAGE)
    );
    assert!(
        h.capabilities
            .iter()
            .any(|c| c == gaviero_remote::version::capability::INSTANCES)
    );

    let mut v: Value = serde_json::from_str(&text).unwrap();
    v["payload"].as_object_mut().unwrap().remove("machine");
    v["payload"]["capabilities"] = Value::Array(vec![]);
    let env: ServerEnvelope = serde_json::from_value(v).expect("1.0 hello decodes");
    let gaviero_remote::envelope::ServerFrame::Hello(h) = &env.frame else {
        panic!("expected hello");
    };
    assert!(h.machine.is_none());
    let back = serde_json::to_value(&env).unwrap();
    assert!(
        back["payload"].get("machine").is_none(),
        "None is omitted, never null"
    );
}

/// 1.6 `permission_request.grants` round-trips in wire spelling and is
/// omitted when empty, so the ask fixture (no grants) still re-encodes
/// byte-identically; every `PermissionGrant` is accepted by
/// `permission_decision`.
#[test]
fn permission_grants_round_trip_and_are_optional() {
    use gaviero_remote::dto::PermissionGrant;
    use gaviero_remote::envelope::{ClientFrame, ServerFrame};

    let text = fs::read_to_string(fixture_dir("server").join("permission_request.json")).unwrap();
    let mut v: Value = serde_json::from_str(&text).unwrap();
    let env: ServerEnvelope = serde_json::from_value(v.clone()).unwrap();
    let ServerFrame::PermissionRequest(r) = &env.frame else {
        panic!("expected permission_request");
    };
    assert!(r.grants.is_empty());

    v["payload"]["tool_name"] = Value::from("mcp__flutter__hot_reload");
    v["payload"].as_object_mut().unwrap().remove("ask");
    v["payload"]["mcp_server"] = Value::from("flutter");
    v["payload"]["grants"] = serde_json::json!([
        "tool_session",
        "mcp_server_session",
        "mcp_server_turn",
        "turn_all"
    ]);
    let env: ServerEnvelope = serde_json::from_value(v.clone()).unwrap();
    let ServerFrame::PermissionRequest(r) = &env.frame else {
        panic!("expected permission_request");
    };
    assert_eq!(
        r.grants,
        [
            PermissionGrant::ToolSession,
            PermissionGrant::McpServerSession,
            PermissionGrant::McpServerTurn,
            PermissionGrant::TurnAll,
        ]
    );
    assert_eq!(serde_json::to_value(&env).unwrap(), v);

    let text = fs::read_to_string(fixture_dir("client").join("permission_decision.json")).unwrap();
    for grant in ["tool_session", "mcp_server_session", "mcp_server_turn", "turn_all"] {
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["payload"].as_object_mut().unwrap().remove("answers");
        v["payload"]["grant"] = Value::from(grant);
        let env: ClientEnvelope = serde_json::from_value(v.clone()).unwrap();
        let ClientFrame::PermissionDecision(d) = &env.frame else {
            panic!("expected permission_decision");
        };
        assert!(d.grant.is_some(), "{grant}");
        assert_eq!(serde_json::to_value(&env).unwrap(), v);
    }
}

/// 1.13 `permission_decision.typed_answers` round-trips beside `answers`
/// and is omitted when absent, so a pre-1.13 decision re-encodes unchanged.
#[test]
fn typed_answers_round_trip_and_are_optional() {
    use gaviero_remote::envelope::ClientFrame;

    let text = fs::read_to_string(fixture_dir("client").join("permission_decision.json")).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    let env: ClientEnvelope = serde_json::from_value(v.clone()).unwrap();
    let ClientFrame::PermissionDecision(d) = &env.frame else {
        panic!("expected permission_decision");
    };
    assert_eq!(
        d.typed_answers.as_deref(),
        Some(&["bincode, behind a feature flag".to_string(), String::new()][..])
    );
    assert_eq!(d.answers.as_deref(), Some(&[vec![], vec![1, 3]][..]));
    assert_eq!(serde_json::to_value(&env).unwrap(), v);

    let mut old = v.clone();
    old["payload"].as_object_mut().unwrap().remove("typed_answers");
    let env: ClientEnvelope = serde_json::from_value(old.clone()).unwrap();
    let ClientFrame::PermissionDecision(d) = &env.frame else {
        panic!("expected permission_decision");
    };
    assert!(d.typed_answers.is_none());
    assert_eq!(serde_json::to_value(&env).unwrap(), old);
}

/// The `GET /v1/instances` body has its own fixture and round-trips.
#[test]
fn instances_fixture_round_trips() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("http")
        .join("instances.json");
    let text = fs::read_to_string(&path).expect("http/instances.json fixture");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let dir: gaviero_remote::dto::InstanceDirectory = serde_json::from_str(&text).unwrap();
    assert_eq!(serde_json::to_value(&dir).unwrap(), parsed);
    assert_eq!(dir.instances.len(), 2);
    assert!(dir.instances.iter().any(|i| i.client_connected));
    for inst in &dir.instances {
        assert!(inst.url.starts_with("wss://"));
        assert!(inst.url.ends_with(gaviero_remote::WS_PATH));
        assert!(
            !inst.workspace.id.contains('/') && !inst.workspace.id.contains('\\'),
            "workspace.id is an opaque hash, never a path"
        );
    }
    // 1.12: one instance reports its status digest.
    let status = dir.instances[1].status.as_ref().expect("status digest");
    assert_eq!((status.working, status.waiting, status.review), (1, 1, 0));
    assert!(status.headline.as_deref().is_some_and(|h| h.chars().count() <= 80));
    assert!(dir.instances[0].status.is_none());
}

/// A directory body from a server older than 1.12 (no `status`) still parses.
#[test]
fn old_instance_body_without_status_parses() {
    let body = serde_json::json!({
        "protocol_version": { "major": 1, "minor": 11 },
        "host": "desk.gaviero.example.com",
        "generated_at": "2026-09-09T12:00:00Z",
        "instances": [{
            "instance_id": "a3f9c2e14b7d8650",
            "workspace": { "id": "4b156f1de41da274", "display_name": "gaviero" },
            "url": "wss://4b156f1de41da274-desk.gaviero.example.com/v1/ws",
            "port": 52093,
            "tui_version": "0.1.0",
            "started_at": "2026-09-09T11:58:03Z",
            "client_connected": false,
            "last_activity_at": "2026-09-09T11:59:00Z"
        }]
    });
    let dir: gaviero_remote::dto::InstanceDirectory = serde_json::from_value(body).unwrap();
    assert!(dir.instances[0].status.is_none());
    // And an empty digest serializes without a headline.
    let digest = gaviero_remote::dto::InstanceStatusDigest::default();
    assert!(serde_json::to_value(&digest).unwrap().get("headline").is_none());
}

#[test]
fn incompatible_major_is_rejected() {
    let theirs = ProtocolVersion { major: 2, minor: 0 };
    assert!(PROTOCOL_VERSION.check_compatible(&theirs).is_err());
    assert!(
        PROTOCOL_VERSION
            .check_compatible(&ProtocolVersion { major: 1, minor: 3 })
            .is_ok()
    );
}

/// PROTOCOL.md promises the message_complete fixture's offsets are valid
/// UTF-8 byte offsets: every offset on a char boundary, the block slice is
/// the fenced block, spans inside the block.
#[test]
fn message_complete_fixture_offsets_are_utf8_correct() {
    let text = fs::read_to_string(fixture_dir("server").join("message_complete.json")).unwrap();
    let env: ServerEnvelope = serde_json::from_str(&text).unwrap();
    let gaviero_remote::envelope::ServerFrame::MessageComplete(mc) = &env.frame else {
        panic!("expected message_complete");
    };
    let content = &mc.message.content;
    assert!(
        !content.is_ascii(),
        "fixture must contain non-ASCII content — the offset bug is invisible in ASCII"
    );
    for block in &mc.message.code_blocks {
        let (start, end) = (block.start_byte as usize, block.end_byte as usize);
        assert!(content.is_char_boundary(start) && content.is_char_boundary(end));
        let slice = &content[start..end];
        assert!(
            slice.starts_with("```"),
            "block range includes the opening fence"
        );
        for span in &block.spans {
            let (s, e) = (span.start_byte as usize, span.end_byte as usize);
            assert!(content.is_char_boundary(s) && content.is_char_boundary(e));
            assert!(s >= start && e <= end, "span inside its block");
        }
    }
}

/// The committed schema matches the DTOs. Regenerate with
/// `cargo test -p gaviero-remote regenerate_schema -- --ignored`.
#[test]
fn schema_matches_committed() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("protocol.schema.json");
    let committed: Value = serde_json::from_str(
        &fs::read_to_string(&path).expect("protocol.schema.json is committed"),
    )
    .unwrap();
    assert_eq!(
        gaviero_remote::schema::protocol_schema(),
        committed,
        "DTOs changed: run `cargo test -p gaviero-remote regenerate_schema -- --ignored` and review the diff"
    );
}

/// Explicit regeneration path — the only test allowed to write the tree.
#[test]
#[ignore = "rewrites protocol.schema.json; run explicitly after a DTO change"]
fn regenerate_schema() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("protocol.schema.json");
    let mut out = serde_json::to_string_pretty(&gaviero_remote::schema::protocol_schema()).unwrap();
    out.push('\n');
    fs::write(&path, out).unwrap();
}
