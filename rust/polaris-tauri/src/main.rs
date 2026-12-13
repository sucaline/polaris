#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Polaris Tauri shell: a real Tauri window around the original Polaris web UI.
//!
//! The UI is served by an in-process Rust server on loopback (see [`server`]),
//! which also speaks the environment HTTP + WebSocket RPC protocol the web UI
//! already knows. The actual product logic lives in `polaris-core`.

mod rpc;
mod server;
mod state;
mod usage_api;
mod thread_projection;

#[cfg(test)]
mod tests;

use std::net::TcpListener;

fn main() {
    // Bind before the window exists so the UI can be pointed at the real port.
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking listener");
    let port = listener.local_addr().expect("loopback address").port();

    let state = state::AppState::with_parts(
        port,
        state::open_store(),
        state::ui_dir(),
        state::electron_client_settings(),
    );
    // First-launch import runs off-thread: the window must not wait on a
    // possibly locked Electron database being copied and read.
    state::spawn_import(state.clone());

    tauri::Builder::default()
        .setup(move |app| {
            let server_state = state.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = server::serve(listener, server_state).await {
                    eprintln!("polaris: local server stopped: {error}");
                }
            });

            let url = format!("http://127.0.0.1:{port}/");
            let url = url.parse().expect("loopback url");
            let builder =
                tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url))
                    .title("Polaris")
                    .inner_size(1100.0, 780.0)
                    .min_inner_size(840.0, 620.0)
                    .decorations(false)
                    .shadow(true)
                    // Keep the WebView2 process tree as lean as possible:
                    // one process, software rasterization (a GPU process cost
                    // 100-230 MB private in measurements), tiny caches, a
                    // capped V8 heap, and no background networking, sync,
                    // component updates, or crash reporting. The first
                    // disables are wry's own defaults, repeated because this
                    // replaces them wholesale.
                    // shortcut: single-process trades fault isolation for RAM;
                    // drop it if renderer crashes ever take the window down.
                    .additional_browser_args(
                        "--single-process \
                         --disable-gpu --disable-gpu-rasterization \
                         --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,Translate,PrintPreview,MediaRouter,OptimizationHints,AutofillServerCommunication,CertificateTransparency,WebPayments \
                         --disable-background-networking --disable-sync \
                         --disable-component-update --disable-domain-reliability \
                         --disable-crashpad --no-first-run --disable-default-apps \
                         --disk-cache-size=1048576 --media-cache-size=0 \
                         --js-flags=--max-old-space-size=48",
                    )
                    .background_color(tauri::window::Color(10, 10, 10, 255));
            // The Electron shell runs a hidden titlebar with overlaid traffic
            // lights on macOS. Tauri only supports that overlay there; on
            // Windows the caption buttons are drawn by the UI instead.
            #[cfg(target_os = "macos")]
            let builder = builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true);
            let window = builder.build()?;
            state.set_window(window);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("polaris tauri app");
}
