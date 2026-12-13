# Polaris Tauri (port in progress)

The Electron UI from [`apps/web`](../../apps/web) running inside a Tauri window,
with a Rust backend instead of the Node server. The window loads the original
web UI unchanged, so the look is the Electron look by construction.

This branch (`tauri`) combines the `electron` UI tree with the `rust/` native
app, so the reference UI and the Rust core live side by side.

```
Tauri window (WebView2 / WKWebView / WebKitGTK)
        │  http://127.0.0.1:<ephemeral>
        ▼
polaris-tauri local server (axum)
  ├─ serves apps/web/dist, injecting a desktopBridge shim
  ├─ environment HTTP API (descriptor, auth, snapshots)
  ├─ /ws: Effect-RPC JSON protocol
  └─ handlers ──► polaris-core (store, providers, git, usage, …)
```

- `src/main.rs`: Tauri bootstrap. Binds loopback first, then opens the window on it.
- `src/server.rs`: HTTP endpoints, UI asset serving, bridge injection.
- `src/rpc.rs`: Effect-RPC wire format and method dispatch over `/ws`.
- `src/bridge.js`: the Electron-preload equivalent (`window.desktopBridge`).
- `src/state.rs`: per-session token, WebSocket tickets, the `polaris-core` store.

## Run

The web UI has to be built first (`apps/web/dist`):

```sh
pnpm --filter @t3tools/web exec vp build     # or: vp run --filter @t3tools/web build
```

Then:

```sh
cd rust
POLARIS_HOME=$(mktemp -d) cargo run -p polaris-tauri
```

Dev isolation: use a temporary `POLARIS_HOME`, never the real one. To give an
isolated run some content, seed it:

```sh
POLARIS_HOME=<temp> cargo run -p polaris-tauri --example seed -- <project path>
```

On first real launch the store is empty, so the backend imports existing
Polaris/Electron data with `polaris_core::import` - the same first-launch import
the Iced app does. That is what lets both apps show the same projects and
threads side by side.

## Port status

Every RPC in the web UI's protocol is dispatched from `rpc::handle_request`.
Methods not ported yet answer with an Effect-RPC defect exit, which the UI
handles as a failed call instead of a broken connection, and are logged as
`[rpc] not ported yet: <tag>`.

| Area                                                                         | Status              |
| ---------------------------------------------------------------------------- | ------------------- |
| Environment descriptor, bearer auth, WebSocket ticket                        | ported              |
| `server.probe`, `server.getConfig`, `subscribeServerConfig`, client activity | ported (first pass) |
| Projects HTTP snapshot/create                                                | ported              |
| Orchestration shell (HTTP snapshot and WS subscription)                      | ported              |
| Server lifecycle `welcome` event                                             | ported              |
| Terminal metadata, asset URLs, T3 history scan                               | minimal answers     |
| Usage summary (`server.getUsageSummary` from real transcripts)               | ported              |
| Thread detail read (`getThreadProjection`, `subscribeThread` snapshot)       | ported (read-only)  |
| Thread history paging, `dispatchCommand` (sending)                           | not ported          |
| Preview automation (`previewAutomation.connect`)                             | not ported          |
| Provider setup, pull requests, skills, schedules, remote/SSH                 | not ported          |

## Known gaps

- **Windows titlebar.** Electron uses a hidden titlebar with overlaid native
  caption buttons. Tauri only supports that overlay on macOS, so Windows keeps
  the native frame for now; the web content itself is identical.
- **Data.** Without an import source (or with an isolated home) the store is
  empty, so the UI shows a fresh workspace.
- **Composer** needs `dispatchCommand` before a turn can be sent from the UI;
  reading threads already works.

## Not a fork of the UI

`apps/web` is kept exactly as the Electron app ships it. The Tauri-specific
pieces live only in this crate (the bridge script and the local server), so UI
changes made upstream stay mergeable.
