//! The loopback server the Tauri window talks to.
//!
//! It does three jobs:
//! - serves the original Polaris web UI (with the desktop bridge injected),
//! - answers the environment HTTP endpoints (descriptor, auth, snapshots),
//! - upgrades `/ws` to the Effect-RPC JSON socket handled in [`crate::rpc`].
//!
//! It binds loopback only and every request that can touch state must carry the
//! per-session bearer token that is handed to the UI at startup.

use std::collections::HashMap;
use std::net::TcpListener;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use serde_json::{Value, json};

use crate::rpc;
use crate::state::AppState;

pub fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn now_iso() -> String {
    // Milliseconds are dropped: the contracts only need second precision.
    let secs = (now_ms() / 1000) as u64;
    epoch_to_iso(secs)
}

pub fn epoch_to_iso(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a calendar date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }), m as u32, d as u32)
}

pub async fn serve(listener: TcpListener, state: AppState) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(listener, router(state)).await?;
    Ok(())
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/.well-known/t3/environment", get(descriptor))
        .route("/api/auth/session", get(auth_session))
        .route("/oauth/token", post(token_exchange))
        .route("/api/auth/websocket-ticket", post(websocket_ticket))
        .route("/api/projects", get(projects_snapshot))
        .route("/api/projects/mutate", post(projects_mutate))
        .route("/api/orchestration/shell", get(shell_snapshot))
        .route("/ws", get(ws_upgrade))
        .route("/__polaris/log", post(debug_log))
        .route(
            "/__polaris/window/{action}",
            post(window_control).get(window_state),
        )
        .fallback(static_files)
        .layer(axum::middleware::from_fn(log_request))
        .with_state(state)
}

/// Print API traffic in dev builds; asset requests would drown it out.
async fn log_request(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Build log strings only when actually logging: asset traffic is frequent.
    let logged = cfg!(debug_assertions) && !request.uri().path().starts_with("/assets");
    let (method, path, auth) = if logged {
        let auth = match request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            Some(value) => format!(" auth={}", value.split_whitespace().next().unwrap_or("?")),
            None => String::new(),
        };
        (
            request.method().to_string(),
            request.uri().path().to_string(),
            auth,
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    let response = next.run(request).await;
    if logged {
        eprintln!("[http] {method} {path}{auth} -> {}", response.status());
    }
    response
}

// ---------------------------------------------------------------------------
// Environment HTTP API
// ---------------------------------------------------------------------------

fn platform() -> Value {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "other"
    };
    json!({ "os": os, "arch": arch })
}

pub fn auth_descriptor() -> Value {
    json!({
        "policy": "desktop-managed-local",
        "bootstrapMethods": ["desktop-bootstrap"],
        "sessionMethods": ["bearer-access-token"],
        "sessionCookieName": "t3_session",
    })
}

pub fn standard_scopes() -> Value {
    json!([
        "orchestration:read",
        "orchestration:operate",
        "terminal:operate",
        "review:write",
        "relay:read"
    ])
}

pub fn descriptor_value(state: &AppState) -> Value {
    json!({
        "environmentId": state.0.environment_id,
        "label": "Polaris",
        "platform": platform(),
        "serverVersion": "5.5.0",
        "orchestrationProtocolVersion": 2,
        "capabilities": {
            "repositoryIdentity": false,
            "connectionProbe": true,
            "attachmentUploads": false,
            "questionAttachments": false,
            "pullRequests": false,
            "pullRequestChecks": false,
            "inlineMessageContext": false,
            "requiredWorktreeBootstrap": false,
        },
    })
}

async fn descriptor(State(state): State<AppState>) -> Json<Value> {
    Json(descriptor_value(&state))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    bearer(headers).is_some_and(|token| token == state.0.token)
}

async fn auth_session(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let ok = authorized(&state, &headers);
    if cfg!(debug_assertions) {
        eprintln!(
            "[auth] session authenticated={ok} presented_len={} expected_len={}",
            bearer(&headers).map(str::len).unwrap_or(0),
            state.0.token.len()
        );
    }
    let mut value = json!({
        "authenticated": ok,
        "auth": auth_descriptor(),
    });
    if ok {
        value["scopes"] = standard_scopes();
        value["sessionMethod"] = json!("bearer-access-token");
        value["expiresAt"] = json!(now_iso());
    }
    Json(value)
}

async fn token_exchange(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let subject = form.get("subject_token").map(String::as_str).unwrap_or_default();
    if subject != state.0.token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_grant" })),
        )
            .into_response();
    }
    Json(json!({
        "access_token": state.0.token,
        "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": form.get("scope").cloned().unwrap_or_else(|| {
            "orchestration:read orchestration:operate terminal:operate review:write relay:read".to_string()
        }),
    }))
    .into_response()
}

async fn websocket_ticket(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({ "ticket": state.issue_ticket(), "expiresAt": now_iso() })).into_response()
}

fn project_value(project: &polaris_core::model::Project) -> Value {
    json!({
        "id": project.id,
        "title": project.name,
        "workspaceRoot": project.path.display().to_string(),
        "repositoryIdentity": null,
        "faviconPath": null,
        "defaultModelSelection": null,
        "scripts": [],
        "createdAt": epoch_to_iso(project.created_at),
        "updatedAt": epoch_to_iso(project.created_at),
        "deletedAt": null,
    })
}

async fn projects_snapshot(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let store = state.0.store.lock().expect("store");
    let projects: Vec<Value> = store.state.projects.iter().map(project_value).collect();
    Json(json!({ "projects": projects, "updatedAt": now_iso() })).into_response()
}

async fn projects_mutate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mutation): Json<Value>,
) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut store = state.0.store.lock().expect("store");
    let kind = mutation.get("type").and_then(Value::as_str).unwrap_or_default();
    let result = match kind {
        "project.create" => {
            let root = mutation
                .get("workspaceRoot")
                .and_then(Value::as_str)
                .unwrap_or_default();
            store
                .add_project(std::path::Path::new(root))
                .map(|id| store.state.projects.iter().find(|p| p.id == id).map(project_value))
        }
        _ => Err(anyhow::anyhow!("unsupported mutation {kind}")),
    };
    match result {
        Ok(Some(project)) => Json(project).into_response(),
        Ok(None) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "message": error.to_string() })),
        )
            .into_response(),
    }
}

async fn shell_snapshot(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(shell_snapshot_value(&state)).into_response()
}

/// The authoritative shell snapshot: projects and threads from `polaris-core`.
pub fn shell_snapshot_value(state: &AppState) -> Value {
    let store = state.0.store.lock().expect("store");
    let projects: Vec<Value> = store.state.projects.iter().map(orchestration_project).collect();
    let threads: Vec<Value> = store.state.threads.iter().map(orchestration_thread).collect();
    json!({
        "schemaVersion": 1,
        "snapshotSequence": 0,
        "threads": threads,
        "archivedThreads": [],
        "projects": projects,
    })
}

fn orchestration_project(project: &polaris_core::model::Project) -> Value {
    json!({
        "id": project.id,
        "title": project.name,
        "workspaceRoot": project.path.display().to_string(),
        "repositoryIdentity": null,
        "defaultModelSelection": null,
        "scripts": [],
        "createdAt": epoch_to_iso(project.created_at),
        "updatedAt": epoch_to_iso(project.created_at),
    })
}

pub(crate) fn provider_instance(provider: polaris_core::model::ProviderKind) -> &'static str {
    use polaris_core::model::ProviderKind;
    match provider {
        ProviderKind::Claude => "claude",
        ProviderKind::Codex => "codex",
        ProviderKind::OpenCode => "opencode",
    }
}

pub(crate) fn runtime_mode(access: polaris_core::catalog::Access) -> &'static str {
    use polaris_core::catalog::Access;
    match access {
        Access::Supervised => "approval-required",
        Access::AutoEdits => "auto-accept-edits",
        Access::Auto => "auto",
        Access::Full => "full-access",
    }
}

fn orchestration_thread(thread: &polaris_core::model::Thread) -> Value {
    let instance = provider_instance(thread.provider);
    let model = thread
        .model
        .clone()
        .unwrap_or_else(|| thread.provider.models().first().copied().unwrap_or("default").to_string());
    let updated = epoch_to_iso(thread.updated_at);
    json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": thread.id,
        "projectId": thread.project_id,
        "title": thread.title,
        "providerInstanceId": instance,
        "modelSelection": { "instanceId": instance, "model": model },
        "runtimeMode": runtime_mode(thread.access),
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": {
            "parentThreadId": null,
            "relationshipToParent": null,
            "rootThreadId": thread.id,
        },
        "forkedFrom": null,
        "activeProviderThreadId": thread.session_id,
        "latestRunId": null,
        "activeRunId": null,
        "status": "idle",
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": null,
        "hasActionableProposedPlan": false,
        "itemCount": thread.messages.len(),
        "visibleItemCount": thread.messages.len(),
        "createdAt": updated,
        "updatedAt": updated,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "deletedAt": null,
    })
}

/// The server lifecycle `welcome` event. The first-run gate treats it as the
/// authoritative statement that the workspace is fully bootstrapped.
pub fn welcome_event(state: &AppState) -> Value {
    let cwd = std::env::current_dir().unwrap_or_default();
    let project_name = cwd
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Polaris".to_string());
    json!({
        "version": 1,
        "sequence": 0,
        "type": "welcome",
        "payload": {
            "environment": descriptor_value(state),
            "cwd": cwd.display().to_string(),
            "projectName": project_name,
            "bootstrapStatus": "complete",
        },
    })
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct WsQuery {
    #[serde(rename = "orchestrationProtocol")]
    orchestration_protocol: Option<String>,
    #[serde(rename = "wsTicket")]
    ws_ticket: Option<String>,
}

async fn ws_upgrade(
    State(state): State<AppState>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if query.orchestration_protocol.as_deref() != Some("2") {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "code": "orchestration_protocol_incompatible",
                "message": "Update this client to one that supports orchestration protocol 2.",
                "orchestrationProtocolVersion": 2,
            })),
        )
            .into_response();
    }
    let ticket_ok = query.ws_ticket.as_deref().is_some_and(|t| state.take_ticket(t));
    let bearer_ok = authorized(&state, &headers);
    if !ticket_ok && !bearer_ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| rpc::serve_connection(socket, state))
}

// ---------------------------------------------------------------------------
// UI assets
// ---------------------------------------------------------------------------

/// True when `If-None-Match` covers `etag` (exact, weak `W/`, list, or `*`).
fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*"
                    || candidate == etag
                    || candidate.strip_prefix("W/") == Some(etag)
            })
        })
}

fn not_modified(etag: &str, cache: &str) -> Response {
    (
        StatusCode::NOT_MODIFIED,
        [(header::ETAG, etag.to_string()), (header::CACHE_CONTROL, cache.to_string())],
        "",
    )
        .into_response()
}

async fn static_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let requested = uri.path().trim_start_matches('/');
    let requested = if requested.is_empty() { "index.html" } else { requested };

    // Never answer an unknown API path with the SPA shell: a client decoding
    // HTML as JSON is much harder to diagnose than a plain 404.
    if requested.starts_with("api/")
        || requested.starts_with(".well-known/")
        || requested == "ws"
        || requested.starts_with("oauth/")
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "No such endpoint yet." })),
        )
            .into_response();
    }

    if requested == "index.html" {
        return index_with_bridge(&state, &headers);
    }
    if !is_safe_relative(requested) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(asset) = state.cached_asset(requested) {
        // Vite output under assets/ is content-hashed: cache it forever.
        let cache: &'static str = if requested.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "public, max-age=3600"
        };
        if if_none_match_matches(&headers, &asset.etag) {
            return not_modified(&asset.etag, cache);
        }
        return (
            [
                (header::CONTENT_TYPE, asset.mime),
                (header::CACHE_CONTROL, cache.to_string()),
                (header::ETAG, asset.etag),
            ],
            asset.body,
        )
            .into_response();
    }

    // Single-page app: unknown paths are routes, so hand back the shell.
    if !requested.contains('.') {
        return index_with_bridge(&state, &headers);
    }
    StatusCode::NOT_FOUND.into_response()
}

/// Relative path with no traversal: rejects `..`, absolute paths and Windows
/// separators/drive prefixes without touching the filesystem.
fn is_safe_relative(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && path.split('/').all(|part| part != ".." && part != ".")
}

fn index_with_bridge(state: &AppState, headers: &HeaderMap) -> Response {
    // Built once per session (the bridge embeds this session's token); the
    // cached Bytes clones by refcount, and its ETag revalidates SPA routes.
    let (html, etag) = state.0.index_html.get_or_init(|| {
        let raw = std::fs::read_to_string(state.0.ui_dir.join("index.html"))
            .unwrap_or_else(|_| "<!doctype html><title>Polaris</title>".to_string());
        let script = format!("<script>{}</script>", bridge_script(state));
        let markup = match raw.find("<head>") {
            Some(at) => {
                let at = at + "<head>".len();
                format!("{}{}{}", &raw[..at], script, &raw[at..])
            }
            None => format!("{script}{raw}"),
        };
        let len = markup.len().to_string();
        let etag = crate::state::strong_etag(&[&len, &markup]);
        (axum::body::Bytes::from(markup), etag)
    });
    if if_none_match_matches(headers, etag) {
        return not_modified(etag, "no-store");
    }
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::ETAG, etag.clone()),
        ],
        html.clone(),
    )
        .into_response()
}

/// The preload-equivalent for the Tauri shell. Runs before any UI script and
/// exposes the same globals the Electron preload does, backed by this server.
fn bridge_script(state: &AppState) -> String {
    let bootstrap = json!({
        "httpBaseUrl": state.http_base_url(),
        "wsBaseUrl": state.ws_base_url(),
        "token": state.0.token,
        "environmentId": state.0.environment_id,
        "platform": if cfg!(target_os = "windows") { "win32" } else if cfg!(target_os = "macos") { "darwin" } else { "linux" },
        "debug": cfg!(debug_assertions),
        "clientSettings": state.0.client_settings,
    });
    format!(
        "const __POLARIS_TAURI__ = {bootstrap};\n{}",
        include_str!("bridge.js")
    )
}

async fn debug_log(Json(body): Json<Value>) -> StatusCode {
    eprintln!("[web] {body}");
    StatusCode::NO_CONTENT
}

/// Window controls for the frameless shell, reached over HTTP because the UI
/// page is a remote origin to Tauri and has no IPC access.
async fn window_control(
    State(state): State<AppState>,
    axum::extract::Path(action): axum::extract::Path<String>,
) -> StatusCode {
    let Some(window) = state.window() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match action.as_str() {
        "minimize" => {
            let _ = window.minimize();
        }
        "maximize" => match window.is_maximized() {
            Ok(true) => {
                let _ = window.unmaximize();
            }
            _ => {
                let _ = window.maximize();
            }
        },
        "close" => {
            let _ = window.close();
        }
        "drag" => {
            let _ = window.start_dragging();
        }
        _ => return StatusCode::NOT_FOUND,
    }
    StatusCode::NO_CONTENT
}

async fn window_state(State(state): State<AppState>) -> Json<Value> {
    let maximized = state
        .window()
        .and_then(|window| window.is_maximized().ok())
        .unwrap_or(false);
    Json(json!({ "maximized": maximized }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_state() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "polaris-server-test-{}",
            uuid::Uuid::new_v4()
        ));
        let ui = dir.join("ui");
        std::fs::create_dir_all(ui.join("assets")).unwrap();
        std::fs::write(ui.join("index.html"), "<html><head></head><body>x</body></html>").unwrap();
        std::fs::write(ui.join("assets/app-abc123.js"), b"console.log(1);").unwrap();
        let store = polaris_core::store::Store::open(dir.join("rust-state.json")).unwrap();
        (AppState::with_parts(1234, store, ui, serde_json::json!({})), dir)
    }

    fn if_none_match(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, value.parse().unwrap());
        headers
    }

    #[test]
    fn if_none_match_covers_exact_weak_list_and_star() {
        let etag = "\"abc123\"";
        assert!(if_none_match_matches(&if_none_match(etag), etag));
        assert!(if_none_match_matches(&if_none_match("W/\"abc123\""), etag));
        assert!(if_none_match_matches(&if_none_match("\"nope\", \"abc123\""), etag));
        assert!(if_none_match_matches(&if_none_match("*"), etag));
        assert!(!if_none_match_matches(&if_none_match("\"other\""), etag));
        assert!(!if_none_match_matches(&HeaderMap::new(), etag));
    }

    #[tokio::test]
    async fn asset_and_index_revalidate_with_etag() {
        let (state, dir) = test_state();
        let app = router(state.clone());

        let first = app
            .clone()
            .oneshot(Request::get("/assets/app-abc123.js").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_string();
        assert!(etag.starts_with('"'));

        let fresh = app
            .clone()
            .oneshot(
                Request::get("/assets/app-abc123.js")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fresh.status(), StatusCode::NOT_MODIFIED);
        let body = axum::body::to_bytes(fresh.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        let stale = app
            .clone()
            .oneshot(
                Request::get("/assets/app-abc123.js")
                    .header(header::IF_NONE_MATCH, "\"stale\"")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::OK);

        let index = app
            .clone()
            .oneshot(Request::get("/").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let index_etag = index.headers()[header::ETAG].to_str().unwrap().to_string();
        let index_fresh = app
            .oneshot(
                Request::get("/some/spa/route")
                    .header(header::IF_NONE_MATCH, &index_etag)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(index_fresh.status(), StatusCode::NOT_MODIFIED);
        std::fs::remove_dir_all(dir).ok();
    }
}
