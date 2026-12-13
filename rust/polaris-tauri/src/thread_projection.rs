//! `OrchestrationV2ThreadProjection` mapping for one `polaris-core` thread.
//!
//! The web UI's timeline renders from `visibleTurnItems`, so each stored
//! message becomes one projected turn item (a `Changes` message expands to
//! one `file_change` item per file). User/assistant messages also appear in
//! the projection's `messages` array with the same ids. Control-plane arrays
//! (runs, attempts, checkpoints, ...) have no counterpart in the Rust store
//! and are sent empty; `Worked` renders as a `system_notice`.
//!
//! Mapping choices where the core model has no exact contract counterpart:
//! - `Tool` -> `dynamic_tool` with `input {"summary": ...}` (the core only
//!   keeps a short summary of the tool input), title `"<name>: <summary>"`.
//! - `Error` -> `error` item with failure class `unknown`.
//! - `Worked` -> `system_notice` ("Worked for 1m 23s", as the native app).
//! - User attachments are not mapped (no asset-URL route for stored files
//!   in this backend); the `attachments` arrays are empty.
//! - Per-message timestamps do not exist in the core model, so every item
//!   carries the thread's `updated_at` (the shell snapshot does the same).
//!
//! Item/message ids are derived deterministically from the thread id and
//! ordinal, so re-reading a thread yields stable ids the client can cache.

use serde_json::{Value, json};

use polaris_core::model::{Message, Thread};

use crate::server::{epoch_to_iso, provider_instance, runtime_mode};
use crate::state::AppState;

/// Sequence sent with socket snapshots. The store has no event log, so every
/// snapshot is authoritative and complete; the client replaces its state.
pub const SNAPSHOT_SEQUENCE: u64 = 0;

/// The full projection for `thread_id`, or `None` when the store has no such
/// thread.
pub fn projection_for(state: &AppState, thread_id: &str) -> Option<Value> {
    let thread = {
        let store = state.0.store.lock().expect("store");
        store.state.threads.iter().find(|t| t.id == thread_id)?.clone()
    };
    Some(thread_projection(&thread))
}

/// The `subscribeThread` snapshot stream item for `thread_id`.
pub fn snapshot_item_for(state: &AppState, thread_id: &str) -> Option<Value> {
    Some(json!({
        "kind": "snapshot",
        "snapshotSequence": SNAPSHOT_SEQUENCE,
        "projection": projection_for(state, thread_id)?,
    }))
}

/// `OrchestrationV2ThreadProjection` (JSON encoding: ISO-8601 timestamps)
/// for one core thread.
pub fn thread_projection(thread: &Thread) -> Value {
    let updated = epoch_to_iso(thread.updated_at);
    let (items, messages) = build_items(thread, &updated);
    let visible: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "position": item["ordinal"],
                "visibility": "local",
                "sourceThreadId": thread.id,
                "sourceItemId": item["id"],
                "item": item,
            })
        })
        .collect();

    json!({
        "thread": app_thread_value(thread, &updated),
        "runs": [],
        "attempts": [],
        "nodes": [],
        "subagents": [],
        "providerSessions": [],
        "providerThreads": [],
        "providerTurns": [],
        "runtimeRequests": [],
        "messages": messages,
        "plans": [],
        "turnItems": items,
        "checkpointScopes": [],
        "checkpoints": [],
        "contextHandoffs": [],
        "contextTransfers": [],
        "visibleTurnItems": visible,
        "updatedAt": updated,
    })
}

/// Maps stored messages to `(turnItems, conversation messages)` in order.
/// `ordinal` counts turn items (a `Changes` message expands per file).
fn build_items(thread: &Thread, updated: &str) -> (Vec<Value>, Vec<Value>) {
    let mut items = Vec::new();
    let mut messages = Vec::new();
    for message in &thread.messages {
        match message {
            Message::User { text, .. } => {
                let ordinal = items.len();
                let message_id = message_id(thread, ordinal);
                items.push(base_item(thread, ordinal, "user_message", "completed", updated, true).patch(json!({
                    "createdBy": "user",
                    "creationSource": "web",
                    "messageId": message_id,
                    "inputIntent": "turn_start",
                    "text": text,
                    "attachments": [],
                })));
                messages.push(conversation_message(thread, &message_id, "user", text, "user", "web", updated));
            }
            Message::Assistant { text } => {
                let ordinal = items.len();
                let message_id = message_id(thread, ordinal);
                items.push(base_item(thread, ordinal, "assistant_message", "completed", updated, true).patch(json!({
                    "messageId": message_id,
                    "text": text,
                    "streaming": false,
                })));
                messages.push(conversation_message(thread, &message_id, "assistant", text, "agent", "server", updated));
            }
            Message::Thinking { text } => {
                let ordinal = items.len();
                items.push(base_item(thread, ordinal, "reasoning", "completed", updated, true).patch(json!({
                    "text": text,
                    "streaming": false,
                })));
            }
            Message::Tool { name, summary, output, is_error, .. } => {
                let ordinal = items.len();
                let status = if *is_error {
                    "failed"
                } else if output.is_some() {
                    "completed"
                } else {
                    "idle"
                };
                let name = trimmed(name);
                let summary = trimmed(summary);
                let title = match (name.is_empty(), summary.is_empty()) {
                    (true, true) => Value::Null,
                    (false, true) => json!(name),
                    (true, false) => json!(summary),
                    (false, false) => json!(format!("{name}: {summary}")),
                };
                let done = status != "idle";
                let mut item = base_item(thread, ordinal, "dynamic_tool", status, updated, done)
                    .patch(json!({
                        "toolName": if name.is_empty() { Value::Null } else { json!(name) },
                        "input": if summary.is_empty() { json!({}) } else { json!({ "summary": summary }) },
                    }));
                item["title"] = title;
                if let Some(output) = output {
                    item["output"] = json!(output);
                }
                items.push(item);
            }
            Message::Error { text } => {
                let ordinal = items.len();
                items.push(base_item(thread, ordinal, "error", "failed", updated, true).patch(json!({
                    "failure": {
                        "class": "unknown",
                        "message": failure_message(text),
                        "code": null,
                        "retryable": null,
                    },
                })));
            }
            Message::Changes { files } => {
                for file in files {
                    let file_name = trimmed(&file.path);
                    if file_name.is_empty() {
                        continue;
                    }
                    let ordinal = items.len();
                    items.push(base_item(thread, ordinal, "file_change", "completed", updated, true).patch(json!({
                        "fileName": file_name,
                        "additions": file.added,
                        "deletions": file.removed,
                    })));
                }
            }
            Message::Worked { secs } => {
                let ordinal = items.len();
                let label = if *secs >= 60 {
                    format!("Worked for {}m {}s", secs / 60, secs % 60)
                } else {
                    format!("Worked for {secs}s")
                };
                items.push(base_item(thread, ordinal, "system_notice", "completed", updated, true).patch(json!({
                    "message": label,
                })));
            }
        }
    }
    (items, messages)
}

/// Turn-item fields every item type carries. `finished` sets `completedAt`.
fn base_item(
    thread: &Thread,
    ordinal: usize,
    kind: &str,
    status: &str,
    updated: &str,
    finished: bool,
) -> ItemBuilder {
    ItemBuilder(json!({
        "id": item_id(thread, ordinal),
        "type": kind,
        "threadId": thread.id,
        "runId": null,
        "nodeId": null,
        "providerThreadId": non_empty(&thread.session_id),
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": status,
        "title": null,
        "startedAt": updated,
        "completedAt": if finished { json!(updated) } else { Value::Null },
        "updatedAt": updated,
    }))
}

struct ItemBuilder(Value);

impl ItemBuilder {
    /// Merge type-specific fields into the base object.
    fn patch(mut self, fields: Value) -> Value {
        if let (Value::Object(base), Value::Object(extra)) = (&mut self.0, fields) {
            base.extend(extra);
        }
        self.0
    }
}

fn conversation_message(
    thread: &Thread,
    id: &str,
    role: &str,
    text: &str,
    created_by: &str,
    creation_source: &str,
    updated: &str,
) -> Value {
    json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "id": id,
        "threadId": thread.id,
        "runId": null,
        "nodeId": null,
        "role": role,
        "text": text,
        "attachments": [],
        "streaming": false,
        "createdAt": updated,
        "updatedAt": updated,
    })
}

/// `OrchestrationV2AppThread` for the projection's `thread` field. Mirrors
/// `orchestration_thread` in server.rs (shell shape, plus the AppThread-only
/// required fields), since that helper is private to its module.
fn app_thread_value(thread: &Thread, updated: &str) -> Value {
    let instance = provider_instance(thread.provider);
    let model = match thread.model.as_deref().map(trimmed) {
        Some(model) if !model.is_empty() => model.to_string(),
        _ => thread
            .provider
            .models()
            .first()
            .copied()
            .unwrap_or("default")
            .to_string(),
    };
    let (settled_override, settled_at) = match thread.settled {
        Some(true) => (json!("settled"), json!(updated)),
        Some(false) => (json!("active"), Value::Null),
        None => (Value::Null, Value::Null),
    };
    let mut value = json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": thread.id,
        "projectId": non_empty_str(&thread.project_id).unwrap_or("unknown-project"),
        "title": title_or_untitled(&thread.title),
        "providerInstanceId": instance,
        "modelSelection": { "instanceId": instance, "model": model },
        "runtimeMode": runtime_mode(thread.access),
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "activeProviderThreadId": non_empty(&thread.session_id),
        "lineage": {
            "parentThreadId": null,
            "relationshipToParent": null,
            "rootThreadId": thread.id,
        },
        "forkedFrom": null,
        "createdAt": updated,
        "updatedAt": updated,
        "archivedAt": null,
        "settledOverride": settled_override,
        "settledAt": settled_at,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    if let Some(until) = thread.snoozed_until {
        value["snoozedUntil"] = json!(epoch_to_iso(until));
    }
    if let Some(at) = thread.snoozed_at {
        value["snoozedAt"] = json!(epoch_to_iso(at));
    }
    value
}

fn item_id(thread: &Thread, ordinal: usize) -> String {
    format!("{}-item-{ordinal}", thread.id)
}

fn message_id(thread: &Thread, ordinal: usize) -> String {
    format!("{}-message-{ordinal}", thread.id)
}

fn trimmed(value: &str) -> &str {
    value.trim()
}

/// Trimmed value when non-empty (entity ids must be trimmed non-empty).
fn non_empty_str(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn non_empty(value: &Option<String>) -> Value {
    match value.as_deref().and_then(non_empty_str) {
        Some(value) => json!(value),
        None => Value::Null,
    }
}

fn title_or_untitled(title: &str) -> String {
    match non_empty_str(title) {
        Some(title) => title.to_string(),
        None => "Untitled".to_string(),
    }
}

/// Provider failure messages are trimmed, non-empty and capped at 4096 chars.
fn failure_message(text: &str) -> String {
    let message: String = trimmed(text).chars().take(4096).collect();
    let message = message.trim_end().to_string();
    if message.is_empty() {
        "Provider error".to_string()
    } else {
        message
    }
}

