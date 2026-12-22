//! The control connection, against the in-process mock server.

mod common;

use common::{assert_requests_valid, version_result};
use rex::api::events::{self, ServerEvent, SessionEnvelope, SessionEvent};
use rex::api::{self, BlockEventKind, terminal};
use rex::testing::MockServer;
use rex::{Client, Error, ErrorCode};
use serde_json::json;
use std::time::Duration;

const T: Duration = Duration::from_secs(5);

#[tokio::test]
async fn hello_names_the_revision_and_client() {
    let server = MockServer::start().await;
    let client =
        Client::builder().endpoint(server.endpoint()).name("tests").kind("agent").label("ci").connect().await.unwrap();
    let hello = &server.hellos()[0];
    assert_eq!(hello["api_revision"], api::API_REVISION);
    assert_eq!(hello["api_min_revision"], api::API_REVISION);
    assert_eq!(hello["client"]["name"], "tests");
    assert_eq!(hello["client"]["kind"], "agent");
    assert_eq!(hello["client"]["label"], "ci");
    assert!(hello.get("reconnect_token").is_none());
    assert_eq!(client.api_revision(), api::API_REVISION);
    assert!(client.client_id().is_some());
    assert!(!client.resumed());
}

#[tokio::test]
async fn typed_calls_round_trip() {
    let server = MockServer::start().await;
    server.reply("server.version", version_result());
    server.on("session.create", |p| {
        assert_eq!(p["initial_windows"][0]["layout"]["block"]["flavor"], terminal::SHELL_FLAVOR);
        Ok(json!({"session_id": "session:1", "initial_windows": [{"window_id": "window:1", "block_ids": ["block:1"], "revision": 1}]}))
    });
    let client = server.client().await.unwrap();
    assert_eq!(client.call(api::server::Version {}).await.unwrap().rex_version, "test");
    let created = client
        .call(api::session::Create {
            label: Some("work".into()),
            initial_windows: vec![api::session::create::InitialWindow {
                window_label: None,
                layout: rex::layout::Layout::shell(),
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(created.initial_windows[0].block_ids, vec!["block:1".to_string()]);
    assert_requests_valid(&server);
}

#[tokio::test]
async fn block_methods_wrap_their_arguments() {
    let server = MockServer::start().await;
    server.on("com.superlogical.terminal.write", |p| {
        assert_eq!(p, json!({"session_id": "session:1", "block_id": "block:1", "args": {"data": "ls\n"}}));
        Ok(json!({"bytes_written": 3}))
    });
    let client = server.client().await.unwrap();
    let block = rex::BlockRef::new("session:1", "block:1");
    let out = client.call_block(&block, terminal::Write { data: "ls\n".into() }).await.unwrap();
    assert_eq!(out.bytes_written, 3);
    assert_requests_valid(&server);
}

#[tokio::test]
async fn server_errors_keep_their_code_status_and_method() {
    let server = MockServer::start().await;
    server.fail("session.view", ErrorCode::SessionNotFound, 404, "no such session");
    let client = server.client().await.unwrap();
    let err = client.call(api::session::View { session_id: "session:x".into() }).await.unwrap_err();
    assert!(err.is_not_found());
    assert_eq!(err.code(), Some(&ErrorCode::SessionNotFound));
    assert!(matches!(&err, Error::Api { method, .. } if method == "session.view"));

    // A method the server doesn't have.
    let err = client.call_raw("session.future_method", json!({})).await.unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::MethodNotFound));

    // An error code this crate doesn't know still decodes, and its status still works.
    server.on("session.list", |_| {
        Err(rex::ApiError { code: ErrorCode::from("brand_new_code"), status: 409, message: "later".into() })
    });
    let err = client.call(api::session::List {}).await.unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::Unknown("brand_new_code".into())));
    assert_eq!(err.api().unwrap().status, 409);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn responses_can_arrive_out_of_order() {
    let server = MockServer::start().await;
    server.on("session.view", |p| {
        if p["session_id"] == "slow" {
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(json!({"revision": 1, "session_id": p["session_id"], "windows": []}))
    });
    let client = server.client().await.unwrap();
    let slow = client.call(api::session::View { session_id: "slow".into() });
    let fast = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let v = client.call(api::session::View { session_id: "fast".into() }).await.unwrap();
        (v.session_id, std::time::Instant::now())
    };
    let (slow, (fast_id, fast_at)) = tokio::join!(slow, fast);
    let slow_at = std::time::Instant::now();
    assert_eq!(slow.unwrap().session_id.as_deref(), Some("slow"));
    assert_eq!(fast_id.as_deref(), Some("fast"));
    assert!(fast_at < slow_at);
}

#[tokio::test]
async fn events_decode_into_typed_enums() {
    let server = MockServer::start().await;
    let client = server.client().await.unwrap();
    let mut events = client.events();

    server.emit(ServerEvent::SessionCreated(events::SessionCreated {
        session: api::types::Session { session_id: "session:1".into(), label: "work".into() },
    }));
    let e = events.recv().await.unwrap();
    assert_eq!(e.seq, 1);
    assert!(matches!(&e.event, ServerEvent::SessionCreated(c) if c.session.session_id == "session:1"));

    // A session event whose block event decodes with its creator's schema.
    server.emit(ServerEvent::Session(SessionEnvelope {
        session_id: "session:1".into(),
        event: SessionEvent::BlockEvent(events::BlockEvent {
            block_id: "block:1".into(),
            creator_name: Some(terminal::CREATOR.into()),
            name: "child_exited".into(),
            payload: json!({"exit_code": 2}),
        }),
    }));
    let e = events.recv().await.unwrap();
    assert_eq!(e.seq, 2);
    let ServerEvent::Session(env) = e.event else { panic!("expected a session event") };
    let SessionEvent::BlockEvent(be) = env.event else { panic!("expected a block event") };
    match be.decode() {
        BlockEventKind::Terminal(terminal::events::Event::ChildExited(x)) => assert_eq!(x.exit_code, 2),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn unknown_events_and_messages_are_kept_or_skipped() {
    let server = MockServer::start().await;
    server.reply("session.list", json!({"sessions": []}));
    let client = server.client().await.unwrap();
    let mut events = client.events();

    server.send_raw(json!({"type": "some_future_message", "x": 1}));
    server.send_raw(json!({"type": "event", "seq": 1, "payload": {"type": "future_event", "payload": {"a": 1}}}));
    // A known event whose payload doesn't match its schema.
    server.send_raw(
        json!({"type": "event", "seq": 2, "payload": {"type": "session_created", "payload": {"session": 5}}}),
    );

    let e = events.recv().await.unwrap();
    assert!(matches!(&e.event, ServerEvent::Other(raw) if raw.name == "future_event" && raw.error.is_none()));
    let e = events.recv().await.unwrap();
    assert!(matches!(&e.event, ServerEvent::Other(raw) if raw.name == "session_created" && raw.error.is_some()));
    // The connection still works.
    client.call(api::session::List {}).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_connection_fails_waiting_calls_and_ends_events() {
    let server = MockServer::start().await;
    server.on("session.view", |_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(json!({}))
    });
    let client = server.client().await.unwrap();
    let mut events = client.events();
    let call = tokio::spawn({
        let c = client.clone();
        async move { c.call(api::session::View { session_id: "s".into() }).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    server.drop_controls();
    let err = tokio::time::timeout(T, call).await.unwrap().unwrap().unwrap_err();
    assert!(matches!(err, Error::ConnectionLost(None)), "{err:?}");
    assert!(matches!(events.recv().await, Err(Error::ConnectionLost(_))));
    assert!(client.is_closed());
    // New calls fail at once.
    assert!(client.call(api::session::List {}).await.unwrap_err().is_disconnect());
}

#[tokio::test]
async fn close_frames_are_reported() {
    let server = MockServer::start().await;
    let client = server.client().await.unwrap();
    server.close_controls(1008, "event backlog exceeded");
    let info = tokio::time::timeout(T, client.closed()).await.unwrap().unwrap();
    assert_eq!((info.code, info.reason.as_str()), (1008, "event backlog exceeded"));
}

#[tokio::test]
async fn no_common_revision_is_a_clear_error() {
    let server = MockServer::start().await;
    server.set_revisions(0, api::API_REVISION - 1);
    let err = server.client().await.unwrap_err();
    assert!(matches!(&err, Error::NoCommonRevision(r) if r.contains("update the server")), "{err:?}");

    // Lowering the minimum lets the client talk to the older server.
    let client = Client::builder().endpoint(server.endpoint()).min_api_revision(0).connect().await.unwrap();
    assert_eq!(client.api_revision(), api::API_REVISION - 1);
}

#[tokio::test]
async fn reconnect_continues_the_client() {
    let server = MockServer::start().await;
    let client = server.client().await.unwrap();
    let id = client.client_id().unwrap().to_owned();
    server.drop_controls();
    tokio::time::timeout(T, client.closed()).await.unwrap();
    let again = client.reconnect().await.unwrap();
    assert!(again.resumed());
    assert_eq!(again.client_id(), Some(id.as_str()));
    assert!(server.hellos()[1]["reconnect_token"].is_string());
}

#[tokio::test]
async fn oversized_requests_are_refused_before_sending() {
    let server = MockServer::start().await;
    server.set_max_message_bytes(65_536);
    let client = server.client().await.unwrap();
    let block = rex::BlockRef::new("s", "b");
    let err = client.call_block(&block, terminal::Write { data: "x".repeat(70_000) }).await.unwrap_err();
    assert!(matches!(err, Error::RequestTooLarge { limit: 65_536, .. }), "{err:?}");
    assert!(server.requests().is_empty());
    assert!(!client.is_closed());
}

#[tokio::test]
async fn results_that_dont_match_keep_the_payload() {
    let server = MockServer::start().await;
    server.reply("server.version", json!({"rex_version": 5}));
    let client = server.client().await.unwrap();
    let err = client.call(api::server::Version {}).await.unwrap_err();
    match err {
        Error::Decode { method, payload, .. } => {
            assert_eq!(method, "server.version");
            assert_eq!(payload["rex_version"], 5);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn close_ends_the_connection() {
    let server = MockServer::start().await;
    let client = server.client().await.unwrap();
    client.close().await;
    assert!(client.is_closed());
    assert!(matches!(client.call(api::session::List {}).await, Err(Error::ConnectionLost(_))));
}

#[tokio::test]
async fn keepalive_pings_keep_a_quiet_connection_open() {
    let server = MockServer::start().await;
    server.reply("session.list", json!({"sessions": []}));
    let client = Client::builder()
        .endpoint(server.endpoint())
        .keepalive(Some(Duration::from_millis(50)))
        .keepalive_timeout(Duration::from_millis(200))
        .connect()
        .await
        .unwrap();
    // Several ping intervals pass with no other traffic; the server's pongs keep it alive.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!client.is_closed());
    client.call(api::session::List {}).await.unwrap();
}

/// The code and message of a call's error, if it failed with one from the server.
async fn refusal(client: &Client, method: &str, payload: serde_json::Value) -> Option<(ErrorCode, String)> {
    match client.call_raw(method, payload).await {
        Ok(_) => None,
        Err(Error::Api { error, .. }) => Some((error.code, error.message)),
        Err(e) => panic!("{method}: {e}"),
    }
}

/// A mock that requires attaching, with the session methods scripted to succeed.
async fn attach_mock() -> MockServer {
    let server = MockServer::start().await;
    server.require_attach();
    for method in ["session.attach", "session.attach_all", "session.detach", "session.new_window", "session.view"] {
        server.reply(method, json!({}));
    }
    server.reply("data.connect", json!({"ticket": "t"}));
    server.reply("session.own_block", json!({}));
    server.reply("client.list", json!({"clients": []}));
    server
}

#[tokio::test]
async fn the_mock_can_refuse_calls_before_attaching() {
    let server = attach_mock().await;
    let client = server.client().await.unwrap();
    let new_window = |id: &str| json!({"session_id": id, "layout": {"block": {"flavor": "f"}}});

    let (code, message) = refusal(&client, "session.new_window", new_window("session:a")).await.unwrap();
    assert_eq!((code, message.as_str()), (ErrorCode::Conflict, "stream is not attached to session session:a"));
    // Calls that name no session, and those the server exempts, work at once.
    assert_eq!(refusal(&client, "client.list", json!({"session_id": "session:a"})).await, None);
    assert_eq!(refusal(&client, "session.detach", json!({"session_id": "session:a"})).await, None);

    // Attaching opens that session only, until detaching.
    assert_eq!(refusal(&client, "session.attach", json!({"session_id": "session:a"})).await, None);
    assert_eq!(refusal(&client, "session.new_window", new_window("session:a")).await, None);
    assert_eq!(refusal(&client, "data.connect", json!({"session_id": "session:a", "block_id": "b"})).await, None);
    assert!(refusal(&client, "session.new_window", new_window("session:b")).await.is_some());
    // Another client isn't attached.
    let other = server.client().await.unwrap();
    assert!(refusal(&other, "session.new_window", new_window("session:a")).await.is_some());
    assert_eq!(refusal(&client, "session.detach", json!({"session_id": "session:a"})).await, None);
    assert!(refusal(&client, "session.new_window", new_window("session:a")).await.is_some());

    // Without require_attach, the mock answers as scripted.
    let lenient = MockServer::start().await;
    lenient.reply("session.view", json!({}));
    let client = lenient.client().await.unwrap();
    assert_eq!(refusal(&client, "session.view", json!({"session_id": "session:a"})).await, None);
}

#[tokio::test]
async fn attach_all_in_the_mock_is_not_enough_for_data_or_ownership() {
    let server = attach_mock().await;
    let client = server.client().await.unwrap();
    assert_eq!(refusal(&client, "session.attach_all", json!({"event_scope": "session"})).await, None);
    assert_eq!(refusal(&client, "session.view", json!({"session_id": "session:a"})).await, None);
    let (code, _) =
        refusal(&client, "data.connect", json!({"session_id": "session:a", "block_id": "b"})).await.unwrap();
    assert_eq!(code, ErrorCode::Conflict);
    let (code, message) =
        refusal(&client, "session.own_block", json!({"session_id": "session:a", "block_id": "b"})).await.unwrap();
    assert_eq!(
        (code, message.as_str()),
        (ErrorCode::BadRequest, "the caller must be a client attached to the session")
    );
}

#[tokio::test]
async fn bootstrap_in_the_mock_attaches_the_sessions_it_returns() {
    let server = attach_mock().await;
    server.reply(
        "session.bootstrap",
        json!({
            "selected_session": null,
            "attached_sessions": [{"session": {"session_id": "session:a"}}, {"session": {"session_id": "session:b"}}],
        }),
    );
    let client = server.client().await.unwrap();
    let bootstrap = json!({"event_scope": "session", "attach_session_ids": ["session:a", "session:b"]});
    assert_eq!(refusal(&client, "session.bootstrap", bootstrap).await, None);
    for id in ["session:a", "session:b"] {
        assert_eq!(refusal(&client, "data.connect", json!({"session_id": id, "block_id": "b"})).await, None);
    }
    // Every session is usable, but only those attached take data connections.
    assert_eq!(refusal(&client, "session.view", json!({"session_id": "session:c"})).await, None);
    assert!(refusal(&client, "data.connect", json!({"session_id": "session:c", "block_id": "b"})).await.is_some());
}

#[tokio::test]
async fn attachments_in_the_mock_survive_a_resumed_connection() {
    let server = attach_mock().await;
    let client = server.client().await.unwrap();
    assert_eq!(refusal(&client, "session.attach", json!({"session_id": "session:a"})).await, None);
    server.drop_controls();
    tokio::time::timeout(T, client.closed()).await.unwrap();
    let again = client.reconnect().await.unwrap();
    assert!(again.resumed());
    assert_eq!(refusal(&again, "session.view", json!({"session_id": "session:a"})).await, None);
}
