//! Shared runtime state: the port/token of this session, the Polaris store and
//! the single-use WebSocket tickets handed to the web UI.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use polaris_core::store::Store;

const TICKET_TTL: Duration = Duration::from_secs(60);

/// RAM budget for retained UI files. The bundle is ~130 MB on disk; retaining
/// all of it would hold a second copy in memory. Browser immutable caching
/// covers repeats across reloads, so this only needs the working set.
/// shortcut: wholesale clear at budget instead of LRU, upgrade if reloads feel slow.
const ASSET_CACHE_BUDGET: usize = 16 * 1024 * 1024;
const ASSET_CACHE_MAX_FILE: usize = 4 * 1024 * 1024;

/// A UI file read once from disk. The body is a shared `Bytes`: cloning it
/// for a response only bumps a refcount instead of copying megabytes.
#[derive(Clone)]
pub struct CachedAsset {
    pub body: Bytes,
    pub mime: String,
    pub etag: String,
}

/// Strong ETag (quoted) from cheap metadata; never hashes file contents.
pub(crate) fn strong_etag(parts: &[&str]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for part in parts {
        part.hash(&mut hasher);
    }
    format!("\"{:016x}\"", hasher.finish())
}

pub struct Inner {
    pub port: u16,
    pub token: String,
    pub environment_id: String,
    pub store: Mutex<Store>,
    pub tickets: Mutex<HashMap<String, Instant>>,
    pub ui_dir: PathBuf,
    /// File contents read once from the UI bundle (hash-named, never change).
    /// Bounded: total retained bytes never exceed `ASSET_CACHE_BUDGET`.
    pub assets: RwLock<(HashMap<String, CachedAsset>, usize)>,
    /// The UI shell with the bridge script injected, plus its ETag.
    pub index_html: OnceLock<(Bytes, String)>,
    /// The Electron client's settings, read from its profile so the same UI
    /// renders with the same preferences (calm mode, fonts, launch page...).
    pub client_settings: serde_json::Value,
    /// Set once the Tauri window exists (the HTTP server starts first).
    pub window: Mutex<Option<tauri::WebviewWindow>>,
}

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

impl AppState {
    pub fn new(port: u16) -> Self {
        let store = Store::open_default().expect("open polaris store");
        Self::with_parts(port, store, ui_dir(), electron_client_settings())
    }

    /// Build state from explicit parts (tests use an isolated store and UI dir).
    pub fn with_parts(
        port: u16,
        store: Store,
        ui_dir: PathBuf,
        client_settings: serde_json::Value,
    ) -> Self {
        Self(Arc::new(Inner {
            port,
            token: uuid::Uuid::new_v4().to_string(),
            environment_id: "polaris-tauri-local".to_string(),
            store: Mutex::new(store),
            tickets: Mutex::new(HashMap::new()),
            ui_dir,
            assets: RwLock::new((HashMap::new(), 0)),
            index_html: OnceLock::new(),
            client_settings,
            window: Mutex::new(None),
        }))
    }

    /// Reads a UI file once; hashed bundle files never change under the same
    /// name, so later requests are served from memory (a refcounted clone).
    pub fn cached_asset(&self, relative: &str) -> Option<CachedAsset> {
        if let Some(asset) = self.0.assets.read().expect("assets").0.get(relative) {
            return Some(asset.clone());
        }
        let path = self.0.ui_dir.join(relative);
        let metadata = std::fs::metadata(&path).ok()?;
        let bytes = std::fs::read(&path).ok()?;
        let mtime_nanos = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default();
        let len = bytes.len().to_string();
        let asset = CachedAsset {
            body: Bytes::from(bytes),
            mime: mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string(),
            etag: strong_etag(&[relative, &len, &mtime_nanos]),
        };
        // Oversized files are served but not retained; see ASSET_CACHE_BUDGET.
        if asset.body.len() <= ASSET_CACHE_MAX_FILE {
            let mut cache = self.0.assets.write().expect("assets");
            if cache.1 + asset.body.len() > ASSET_CACHE_BUDGET {
                cache.0.clear();
                cache.1 = 0;
            }
            cache.1 += asset.body.len();
            cache.0.insert(relative.to_string(), asset.clone());
        }
        Some(asset)
    }

    pub fn set_window(&self, window: tauri::WebviewWindow) {
        *self.0.window.lock().expect("window") = Some(window);
    }

    pub fn window(&self) -> Option<tauri::WebviewWindow> {
        self.0.window.lock().expect("window").clone()
    }

    pub fn http_base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.0.port)
    }

    pub fn ws_base_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.0.port)
    }

    /// Mint a single-use ticket for a WebSocket upgrade. Expired tickets are
    /// pruned here so the map cannot grow without bound.
    pub fn issue_ticket(&self) -> String {
        let ticket = uuid::Uuid::new_v4().to_string();
        let mut tickets = self.0.tickets.lock().expect("tickets");
        tickets.retain(|_, issued| issued.elapsed() < TICKET_TTL);
        tickets.insert(ticket.clone(), Instant::now());
        ticket
    }

    /// Consume a ticket. Tickets live for a minute, enough for one upgrade.
    pub fn take_ticket(&self, ticket: &str) -> bool {
        let mut tickets = self.0.tickets.lock().expect("tickets");
        match tickets.remove(ticket) {
            Some(issued) => issued.elapsed() < TICKET_TTL,
            None => false,
        }
    }
}

pub fn ui_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("POLARIS_UI_DIR") {
        return PathBuf::from(dir);
    }
    let beside_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("ui")));
    if let Some(dir) = beside_exe {
        if dir.is_dir() {
            return dir;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/web/dist")
}

/// Opens the store only. The first-launch import of existing
/// Polaris/Electron data runs in the background ([`spawn_import`]) so it
/// never delays the window; the store stays empty (and the import retries
/// next launch) if every source is unreadable right now.
pub fn open_store() -> Store {
    Store::open_default().expect("open polaris store")
}

/// Imports existing Polaris/Electron data into an empty store on a detached
/// thread. A source locked by the running Electron app fails soft: each
/// failure is logged and the whole import retries a few times before giving
/// up (the next launch, still empty, tries again). `import::run` saves.
pub fn spawn_import(state: AppState) {
    std::thread::spawn(move || {
        for attempt in 1..=3 {
            if attempt > 1 {
                std::thread::sleep(Duration::from_secs(3));
            }
            let outcome = {
                let mut store = state.0.store.lock().expect("store");
                if !store.state.projects.is_empty() {
                    return;
                }
                let sources = polaris_core::import::discover();
                if sources.is_empty() {
                    eprintln!("polaris: no import sources found");
                    return;
                }
                polaris_core::import::run(&mut store, &sources)
            };
            match outcome {
                Ok(report) => {
                    eprintln!("polaris: imported {report}");
                    return;
                }
                Err(error) => {
                    eprintln!("polaris: import attempt {attempt} failed: {error:#}")
                }
            }
        }
        eprintln!(
            "polaris: import did not succeed (source locked by another app?); \
             starting empty, will retry on next launch"
        );
    });
}

/// The user's real home, ignoring `POLARIS_HOME`: the Electron profile lives
/// there and a dev run still wants to render exactly like the installed app.
fn real_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The Electron client's saved preferences, so the same UI renders with the
/// same theme, fonts and feature switches instead of fresh-install defaults.
pub fn electron_client_settings() -> serde_json::Value {
    let path = real_home()
        .join(".polaris")
        .join("userdata")
        .join("client-settings.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(ui: PathBuf) -> AppState {
        let dir = ui.parent().unwrap().to_path_buf();
        let store = Store::open(dir.join("rust-state.json")).unwrap();
        AppState::with_parts(1234, store, ui, serde_json::json!({}))
    }

    #[test]
    fn issue_ticket_prunes_expired_tickets() {
        let dir = std::env::temp_dir().join(format!("polaris-state-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state(dir.join("ui"));
        state.0.tickets.lock().unwrap().insert(
            "stale".to_string(),
            Instant::now() - Duration::from_secs(120),
        );
        let fresh = state.issue_ticket();
        let tickets = state.0.tickets.lock().unwrap();
        assert!(!tickets.contains_key("stale"), "expired ticket pruned on issue");
        assert!(tickets.contains_key(&fresh));
        drop(tickets);
        assert!(state.take_ticket(&fresh));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cached_asset_shares_body_and_has_stable_etag() {
        let dir = std::env::temp_dir().join(format!("polaris-state-test-{}", uuid::Uuid::new_v4()));
        let ui = dir.join("ui/assets");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(ui.join("app-abc123.js"), b"console.log(1);").unwrap();
        let state = test_state(dir.join("ui"));

        let first = state.cached_asset("assets/app-abc123.js").unwrap();
        let second = state.cached_asset("assets/app-abc123.js").unwrap();
        assert_eq!(first.body, second.body);
        assert_eq!(first.body.as_ptr(), second.body.as_ptr(), "clone shares storage, no copy");
        assert_eq!(first.etag, second.etag);
        assert!(first.etag.starts_with('"') && first.etag.ends_with('"'));
        assert!(state.cached_asset("assets/missing.js").is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn oversized_asset_is_served_but_not_retained() {
        let dir = std::env::temp_dir().join(format!("polaris-state-test-{}", uuid::Uuid::new_v4()));
        let ui = dir.join("ui/assets");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(
            ui.join("big-abc123.js"),
            vec![0u8; ASSET_CACHE_MAX_FILE + 1],
        )
        .unwrap();
        let state = test_state(dir.join("ui"));

        assert!(state.cached_asset("assets/big-abc123.js").is_some());
        let cache = state.0.assets.read().unwrap();
        assert!(cache.0.is_empty(), "oversized file must not be retained");
        assert_eq!(cache.1, 0);
        drop(cache);
        std::fs::remove_dir_all(dir).ok();
    }
}
