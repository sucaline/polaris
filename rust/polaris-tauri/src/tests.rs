//! Hermetic tests for the pieces the web UI depends on: date encoding,
//! single-use WebSocket tickets, HTTP auth and the Effect-RPC JSON envelopes.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::rpc::{encode_exit_die, encode_exit_fail, encode_exit_success};
use crate::thread_projection::{projection_for, snapshot_item_for};
use crate::server::epoch_to_iso;
use crate::state::AppState;

fn test_state() -> AppState {
    let dir = std::env::temp_dir().join(format!(
        "polaris-tauri-test-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let store = polaris_core::store::Store::open(dir.join("rust-state.json")).expect("store");
    AppState::with_parts(1234, store, dir.join("ui"), serde_json::json!({}))
}

#[test]
fn epoch_to_iso_matches_known_dates() {
    assert_eq!(epoch_to_iso(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(epoch_to_iso(1_700_000_000), "2023-11-14T22:13:20.000Z");
    // Leap day.
    assert_eq!(epoch_to_iso(1_709_164_800), "2024-02-29T00:00:00.000Z");
}

#[test]
fn tickets_are_single_use() {
    let state = test_state();
    let ticket = state.issue_ticket();
    assert!(state.take_ticket(&ticket));
    assert!(!state.take_ticket(&ticket), "a ticket works once");
    assert!(!state.take_ticket("never-issued"));
}

fn store_thread(state: &AppState, thread: polaris_core::model::Thread) {
    state.0.store.lock().expect("store").state.threads.push(thread);
}

fn sample_thread() -> polaris_core::model::Thread {
    use polaris_core::catalog::Access;
    use polaris_core::model::{FileChange, Message, ProviderKind, Thread};
    let mut thread = Thread::new(
        "thread-1".into(),
        "project-1".into(),
        ProviderKind::Claude,
        "  Sample thread  ".into(),
        1_700_000_000,
    );
    thread.session_id = Some("session-9".into());
    thread.model = Some("opus".into());
    thread.access = Access::Supervised;
    thread.settled = Some(true);
    thread.snoozed_until = Some(1_700_000_000);
    thread.messages = vec![
        Message::User { text: "hello".into(), attachments: vec![] },
        Message::Thinking { text: "pondering".into() },
        Message::Tool {
            id: "t1".into(),
            name: "Bash".into(),
            summary: "ls -la".into(),
            output: Some("ok".into()),
            is_error: false,
        },
        Message::Tool {
            id: "t2".into(),
            name: "Read".into(),
            summary: "src/main.rs".into(),
            output: Some("boom".into()),
            is_error: true,
        },
        Message::Assistant { text: "done".into() },
        Message::Changes {
            files: vec![
                FileChange { path: "src/a.rs".into(), added: 3, removed: 1 },
                FileChange { path: "src/b.rs".into(), added: 0, removed: 2 },
            ],
        },
        Message::Worked { secs: 83 },
        Message::Error { text: "it broke".into() },
    ];
    thread
}

#[test]
fn projection_maps_every_message_variant_in_order() {
    let state = test_state();
    store_thread(&state, sample_thread());

    let projection = projection_for(&state, "thread-1").expect("known thread");
    // Stable ids: re-reading yields the identical projection.
    assert_eq!(projection_for(&state, "thread-1").unwrap(), projection);

    // Every required top-level field is present; control-plane arrays empty.
    for key in [
        "thread", "runs", "attempts", "nodes", "subagents", "providerSessions",
        "providerThreads", "providerTurns", "runtimeRequests", "messages", "plans",
        "turnItems", "checkpointScopes", "checkpoints", "contextHandoffs",
        "contextTransfers", "visibleTurnItems", "updatedAt",
    ] {
        assert!(projection.get(key).is_some(), "missing {key}");
    }
    assert_eq!(projection["updatedAt"], "2023-11-14T22:13:20.000Z");
    for key in ["runs", "attempts", "nodes", "plans", "checkpoints"] {
        assert_eq!(projection[key], json!([]), "{key} must be empty");
    }

    let thread = &projection["thread"];
    assert_eq!(thread["id"], "thread-1");
    assert_eq!(thread["projectId"], "project-1");
    assert_eq!(thread["title"], "Sample thread");
    assert_eq!(thread["providerInstanceId"], "claude");
    assert_eq!(thread["modelSelection"]["model"], "opus");
    assert_eq!(thread["runtimeMode"], "approval-required");
    assert_eq!(thread["activeProviderThreadId"], "session-9");
    assert_eq!(thread["settledOverride"], "settled");
    assert_eq!(thread["settledAt"], "2023-11-14T22:13:20.000Z");
    assert_eq!(thread["snoozedUntil"], "2023-11-14T22:13:20.000Z");
    assert_eq!(thread["createdAt"], "2023-11-14T22:13:20.000Z");
    assert_eq!(thread["deletedAt"], Value::Null);

    let types: Vec<&str> = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "user_message", "reasoning", "dynamic_tool", "dynamic_tool",
            "assistant_message", "file_change", "file_change", "system_notice", "error",
        ]
    );

    let items = projection["turnItems"].as_array().unwrap();
    for (ordinal, item) in items.iter().enumerate() {
        assert_eq!(item["ordinal"], ordinal);
        assert_eq!(item["threadId"], "thread-1");
        assert_eq!(item["runId"], Value::Null);
        assert_eq!(item["updatedAt"], "2023-11-14T22:13:20.000Z");
    }
    let ids: std::collections::HashSet<&str> =
        items.iter().map(|item| item["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), items.len(), "item ids are unique");

    // Conversation messages: only user/assistant, ids shared with turn items.
    let messages = projection["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["text"], "hello");
    assert_eq!(messages[0]["id"], items[0]["messageId"]);
    assert_eq!(messages[0]["attachments"], json!([]));
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["id"], items[4]["messageId"]);

    // Tools keep name/summary/output and error state.
    assert_eq!(items[2]["status"], "completed");
    assert_eq!(items[2]["title"], "Bash: ls -la");
    assert_eq!(items[2]["toolName"], "Bash");
    assert_eq!(items[2]["input"]["summary"], "ls -la");
    assert_eq!(items[2]["output"], "ok");
    assert_eq!(items[3]["status"], "failed");
    assert_eq!(items[3]["title"], "Read: src/main.rs");

    // Changes expand per file; Worked becomes a system notice; Error a failure.
    assert_eq!(items[5]["fileName"], "src/a.rs");
    assert_eq!(items[5]["additions"], 3);
    assert_eq!(items[5]["deletions"], 1);
    assert_eq!(items[6]["fileName"], "src/b.rs");
    assert_eq!(items[7]["message"], "Worked for 1m 23s");
    assert_eq!(items[8]["status"], "failed");
    assert_eq!(items[8]["failure"]["class"], "unknown");
    assert_eq!(items[8]["failure"]["message"], "it broke");
    assert_eq!(items[8]["failure"]["code"], Value::Null);

    // Visible rows mirror the items in order.
    let visible = projection["visibleTurnItems"].as_array().unwrap();
    assert_eq!(visible.len(), items.len());
    for (row, item) in visible.iter().zip(items) {
        assert_eq!(row["position"], item["ordinal"]);
        assert_eq!(row["visibility"], "local");
        assert_eq!(row["sourceThreadId"], "thread-1");
        assert_eq!(row["sourceItemId"], item["id"]);
        assert_eq!(row["item"], *item);
    }
}

#[test]
fn projection_unknown_thread_and_blank_title() {
    let state = test_state();
    assert!(projection_for(&state, "nope").is_none());
    assert!(snapshot_item_for(&state, "nope").is_none());

    use polaris_core::model::{ProviderKind, Thread};
    let mut thread = Thread::new(
        "thread-2".into(),
        "project-1".into(),
        ProviderKind::Codex,
        "   ".into(),
        0,
    );
    thread.session_id = Some("  ".into());
    store_thread(&state, thread);

    let snapshot = snapshot_item_for(&state, "thread-2").expect("known thread");
    assert_eq!(snapshot["kind"], "snapshot");
    assert_eq!(snapshot["snapshotSequence"], 0);
    let thread = &snapshot["projection"]["thread"];
    assert_eq!(thread["title"], "Untitled");
    assert_eq!(thread["providerInstanceId"], "codex");
    assert_eq!(thread["activeProviderThreadId"], Value::Null);
    assert_eq!(snapshot["projection"]["turnItems"], json!([]));
    assert_eq!(snapshot["projection"]["visibleTurnItems"], json!([]));
}

#[test]
fn rpc_fail_envelope_matches_effect_wire_format() {
    let id = json!(3);
    assert_eq!(
        encode_exit_fail(&id, json!({ "_tag": "E", "message": "no" })),
        json!({
            "_tag": "Exit",
            "requestId": 3,
            "exit": {
                "_tag": "Failure",
                "cause": [{ "_tag": "Fail", "error": { "_tag": "E", "message": "no" } }],
            },
        })
    );
}

#[test]
fn rpc_exit_envelopes_match_effect_wire_format() {
    let id = json!(7);
    assert_eq!(
        encode_exit_success(&id, json!({ "ok": true })),
        json!({
            "_tag": "Exit",
            "requestId": 7,
            "exit": { "_tag": "Success", "value": { "ok": true } },
        })
    );
    assert_eq!(
        encode_exit_die(&id, "boom"),
        json!({
            "_tag": "Exit",
            "requestId": 7,
            "exit": {
                "_tag": "Failure",
                "cause": [{ "_tag": "Die", "defect": "boom" }],
            },
        })
    );
}

#[tokio::test]
async fn descriptor_is_public_and_names_the_environment() {
    let state = test_state();
    let response = crate::server::router(state.clone())
        .oneshot(Request::get("/.well-known/t3/environment").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["environmentId"], state.0.environment_id);
    assert_eq!(value["orchestrationProtocolVersion"], 2);
}

#[tokio::test]
async fn auth_session_requires_the_session_token() {
    let state = test_state();
    let app = crate::server::router(state.clone());

    let anonymous = app
        .clone()
        .oneshot(Request::get("/api/auth/session").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(anonymous.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["authenticated"], false);

    let authorized = app
        .oneshot(
            Request::get("/api/auth/session")
                .header(header::AUTHORIZATION, format!("Bearer {}", state.0.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(authorized.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["authenticated"], true);
}

#[tokio::test]
async fn websocket_ticket_is_minted_only_for_the_session_token() {
    let state = test_state();
    let app = crate::server::router(state.clone());

    let denied = app
        .clone()
        .oneshot(Request::post("/api/auth/websocket-ticket").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let granted = app
        .oneshot(
            Request::post("/api/auth/websocket-ticket")
                .header(header::AUTHORIZATION, format!("Bearer {}", state.0.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(granted.status(), StatusCode::OK);
    let body = axum::body::to_bytes(granted.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert!(value["ticket"].is_string());
}
