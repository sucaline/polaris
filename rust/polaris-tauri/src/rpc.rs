//! Effect-RPC JSON protocol over the `/ws` WebSocket.
//!
//! The web UI speaks Effect's RPC wire format: newline-free JSON messages in
//! WebSocket text frames, tagged `Request`/`Ack`/`Interrupt`/`Ping`/`Eof` from
//! the client and `Chunk`/`Exit`/`Defect`/`Pong`/`Request` from the server.
//! This module is the Rust side of that protocol: it decodes client messages,
//! routes by RPC tag and writes the encoded responses back.
//!
//! Handlers live in [`dispatch`]. A method that is not ported yet fails with a
//! defect instead of taking the connection down, so the rest of the UI keeps
//! working while the surface is filled in.

use std::collections::HashMap;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::server;
use crate::state::AppState;
use crate::thread_projection;

type Outbox = mpsc::UnboundedSender<Value>;

pub async fn serve_connection(socket: WebSocket, state: AppState) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(value) = rx.recv().await {
            if sink
                .send(Message::Text(value.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // Request ids of streaming RPCs that stay open until interrupted.
    let mut open_streams: HashMap<String, bool> = HashMap::new();
    while let Some(Ok(message)) = stream.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            eprintln!("[rpc] undecodable frame: {text}");
            continue;
        };
        match value.get("_tag").and_then(Value::as_str).unwrap_or_default() {
            "Ping" => {
                let _ = tx.send(json!({ "_tag": "Pong" }));
            }
            "Request" => handle_request(&state, &tx, &mut open_streams, value),
            "Interrupt" => {
                if let Some(id) = value.get("requestId") {
                    open_streams.remove(&id.to_string());
                }
            }
            // Ack and Eof need no work while every stream is server-driven.
            _ => {}
        }
    }

    open_streams.clear();
    drop(tx);
    let _ = writer.await;
}

fn handle_request(
    state: &AppState,
    tx: &Outbox,
    open_streams: &mut HashMap<String, bool>,
    request: Value,
) {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let tag = request.get("tag").and_then(Value::as_str).unwrap_or_default();
    let payload = request.get("payload").cloned().unwrap_or(Value::Null);

    match tag {
        "server.probe" => exit_success(tx, &id, json!({})),
        "server.reportClientActivity" | "server.reportHostPowerState" => {
            exit_success(tx, &id, Value::Null)
        }
        "server.getConfig" => exit_success(tx, &id, server_config(state)),
        "subscribeServerConfig" => {
            let event = json!({
                "version": 1,
                "type": "snapshot",
                "config": server_config(state),
            });
            let _ = tx.send(json!({ "_tag": "Chunk", "requestId": id, "values": [event] }));
            // The stream stays open for future config changes.
            open_streams.insert(id.to_string(), true);
        }
        "subscribeShell" | "orchestration.subscribeShell" => {
            let values = [
                json!({ "kind": "snapshot", "snapshot": server::shell_snapshot_value(state) }),
                json!({ "kind": "synchronized" }),
            ];
            let _ = tx.send(json!({ "_tag": "Chunk", "requestId": id, "values": values }));
            // Future project/thread changes will be pushed on this id.
            open_streams.insert(id.to_string(), true);
        }
        "orchestration.getThreadProjection" | "getThreadProjection" => {
            match payload_thread_id(&payload) {
                Some(thread_id) => match thread_projection::projection_for(state, &thread_id) {
                    Some(projection) => exit_success(tx, &id, projection),
                    None => exit_thread_not_found(tx, &id, &thread_id),
                },
                None => exit_die(tx, &id, "getThreadProjection: payload.threadId is required"),
            }
        }
        "orchestration.subscribeThread" | "subscribeThread" => {
            // Read-only slice: the snapshot is complete, so `afterSequence`
            // resumes are answered with a fresh snapshot (the client replaces
            // its thread state on snapshot items). No live events follow;
            // dispatchCommand stays unported and the stream stays open.
            match payload_thread_id(&payload) {
                Some(thread_id) => match thread_projection::snapshot_item_for(state, &thread_id) {
                    Some(snapshot) => {
                        let _ = tx.send(json!({
                            "_tag": "Chunk",
                            "requestId": id,
                            "values": [snapshot, { "kind": "synchronized" }],
                        }));
                        open_streams.insert(id.to_string(), true);
                    }
                    None => exit_thread_not_found(tx, &id, &thread_id),
                },
                None => exit_die(tx, &id, "subscribeThread: payload.threadId is required"),
            }
        }
        "subscribeTerminalMetadata" => {
            let _ = tx.send(json!({
                "_tag": "Chunk",
                "requestId": id,
                "values": [{ "type": "snapshot", "terminals": [] }],
            }));
            open_streams.insert(id.to_string(), true);
        }
        "assets.createUrl" => exit_success(
            tx,
            &id,
            json!({
                "relativeUrl": "/favicon.ico",
                "expiresAt": server::now_ms() + 10 * 60_000,
            }),
        ),
        "polaris.t3History.scan" => {
            exit_success(tx, &id, json!({ "_tag": "unavailable", "reason": "missing" }))
        }
        "server.getUsageSummary" => {
            let day = |key: &str| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("1970-01-01")
                    .to_string()
            };
            let time_zone = payload
                .get("timeZone")
                .and_then(Value::as_str)
                .unwrap_or("UTC")
                .to_string();
            exit_success(
                tx,
                &id,
                json!({
                    "contractVersion": 1,
                    "readAt": server::now_iso(),
                    "timeZone": time_zone,
                    "sinceDay": day("sinceDay"),
                    "untilDay": day("untilDay"),
                    "buckets": [],
                    "sources": [],
                    "pricing": {
                        "status": "unavailable",
                        "source": "none",
                        "fetchedAt": null,
                        "knownModels": 0,
                    },
                    "scanDurationMs": 0,
                }),
            )
        }
        "subscribeServerLifecycle" => {
            let _ = tx.send(json!({
                "_tag": "Chunk",
                "requestId": id,
                "values": [server::welcome_event(state)],
            }));
            open_streams.insert(id.to_string(), true);
        }
        other => {
            eprintln!("[rpc] not ported yet: {other} payload={}", compact(&payload));
            exit_die(
                tx,
                &id,
                &format!("polaris-tauri: {other} is not ported to the Rust backend yet"),
            );
        }
    }
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.len() > 400 {
        format!("{}…", &text[..400])
    } else {
        text
    }
}

fn exit_success(tx: &Outbox, id: &Value, value: Value) {
    let _ = tx.send(encode_exit_success(id, value));
}

fn exit_die(tx: &Outbox, id: &Value, defect: &str) {
    let _ = tx.send(encode_exit_die(id, defect));
}

fn payload_thread_id(payload: &Value) -> Option<String> {
    payload.get("threadId").and_then(Value::as_str).map(str::to_string)
}

/// Typed `OrchestrationV2GetThreadProjectionError` failure for unknown ids.
fn exit_thread_not_found(tx: &Outbox, id: &Value, thread_id: &str) {
    exit_fail(
        tx,
        id,
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Thread {thread_id} was not found."),
        }),
    );
}

fn exit_fail(tx: &Outbox, id: &Value, error: Value) {
    let _ = tx.send(encode_exit_fail(id, error));
}

pub fn encode_exit_success(id: &Value, value: Value) -> Value {
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": { "_tag": "Success", "value": value },
    })
}

pub fn encode_exit_fail(id: &Value, error: Value) -> Value {
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": {
            "_tag": "Failure",
            "cause": [{ "_tag": "Fail", "error": error }],
        },
    })
}

pub fn encode_exit_die(id: &Value, defect: &str) -> Value {
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": {
            "_tag": "Failure",
            "cause": [{ "_tag": "Die", "defect": defect }],
        },
    })
}

/// `ServerConfig` as far as the Rust backend can answer it today.
fn server_config(state: &AppState) -> Value {
    let home = polaris_core::store::home_dir();
    json!({
        "environment": server::descriptor_value(state),
        "auth": server::auth_descriptor(),
        "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        "keybindingsConfigPath": home.join("keybindings.json").display().to_string(),
        "keybindings": [],
        "issues": [],
        "providers": [],
        "availableEditors": [],
        "observability": {
            "logsDirectoryPath": home.join("logs").display().to_string(),
            "localTracingEnabled": false,
            "otlpTracesEnabled": false,
            "otlpMetricsEnabled": false,
            "otlpLogsEnabled": false,
        },
        "settings": {},
        "shellResumeCompletionMarker": false,
        "threadResumeCompletionMarker": false,
    })
}
