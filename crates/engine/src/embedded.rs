//! The engine inside the iPhone app. The app hosts Soloist in its own process and starts this
//! with where everything is; the engine serves the same socket protocol the desktop window
//! speaks, so the app's SwiftUI talks to it exactly as the egui window does.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use log::{info, warn};
use playback::config::{KeyCache, SoloistConfig};
use serde::Deserialize;
use spot_core::creds::FileStore;
use tokio::sync::{mpsc, watch};

use crate::{
    desktop::Desktop,
    run::bind,
    session::SessionHint,
    settings,
    soloist::Launcher,
    wire::{self, Platform, Started},
};

/// Where the app keeps what the engine needs, as the app sends it (JSON).
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedConfig {
    /// The engine's socket. Under 104 bytes: the app puts it in its `tmp/`.
    pub socket: PathBuf,
    /// The data dir the in-process Soloist was started with (its `ws.port` is there).
    pub soloist_data_dir: PathBuf,
    /// Where the app sends Soloist's stderr.
    pub soloist_log: PathBuf,
    pub device_name: String,
    /// The Spotify login, a file in the app's container (iOS encrypts it at rest).
    pub session_file: PathBuf,
}

/// Runs the engine for the iPhone app until the process ends (or a client asks it to quit).
/// `Err` is why it couldn't start. The settings, page cache and pathfinder hashes go where
/// `XDG_CONFIG_HOME` / `XDG_CACHE_HOME` say; the app points them into its container first.
/// `wake` is how the app tells it it came back from a suspension.
pub async fn run_embedded(cfg: EmbeddedConfig, wake: Wake) -> Result<(), String> {
    let listener = bind(&cfg.socket).await.map_err(|e| e.to_string())?;
    info!("listening on {}", cfg.socket.display());
    let mut soloist = SoloistConfig::from_vars(|_| None);
    soloist.data_dir = cfg.soloist_data_dir;
    soloist.device_name = cfg.device_name;
    let Started { engine, server, .. } = wire::start(
        listener,
        Platform {
            credentials: Arc::new(FileStore {
                path: cfg.session_file,
            }),
            keys: Arc::new(NoKeys),
            desktop: Arc::new(PhoneDesktop),
            soloist,
            launcher: Launcher::Attach {
                log: cfg.soloist_log,
            },
            wake: Box::new(move |hints| wake.install(hints)),
            settings_path: settings::default_path(),
        },
    )
    .await;
    engine.quit_requested().await;
    info!("quitting: asked to");
    server.abort();
    engine.flush_settings().await;
    let _ = std::fs::remove_file(&cfg.socket);
    Ok(())
}

/// The phone's resume from sleep: iOS suspends the whole app, and after a suspension
/// librespot's old session still looks valid until its keep-alive notices, minutes later. The
/// app calls [`Wake::wake`] when it comes back, and the engine does what the desktop does on a
/// resume (`sleep.rs`): the session reconnects and Soloist's loop asks for fresh state.
#[derive(Clone, Default)]
pub struct Wake(Arc<Mutex<Option<Waker>>>);

struct Waker {
    hints: mpsc::Sender<SessionHint>,
    wakes: watch::Sender<u64>,
}

impl Wake {
    /// Tells the engine it came back. Whether the session supervisor was told: false before the
    /// engine is wired, or (logged) when its hints are full or it has stopped.
    pub fn wake(&self) -> bool {
        let waker = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(waker) = waker.as_ref() else {
            return false;
        };
        info!("back from a suspension");
        // `send_modify` updates the value even while no one subscribes.
        waker
            .wakes
            .send_modify(|wakes| *wakes = wakes.wrapping_add(1));
        // Called from the app's thread, outside the runtime: no waiting for room.
        match waker.hints.try_send(SessionHint::Woke) {
            Ok(()) => true,
            Err(e) => {
                warn!("the session wasn't told of the wake: {e}");
                false
            }
        }
    }

    /// How many wakes so far; `None` before the engine is wired.
    pub fn wakes(&self) -> Option<u64> {
        let waker = self.0.lock().unwrap_or_else(|e| e.into_inner());
        waker.as_ref().map(|w| *w.wakes.borrow())
    }

    /// The engine's side: keeps the session's hints, and returns the receiver it bumps.
    fn install(&self, hints: mpsc::Sender<SessionHint>) -> watch::Receiver<u64> {
        let (wakes, woken) = watch::channel(0);
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Waker { hints, wakes });
        woken
    }
}

/// The app starts Soloist with its own key; the engine never needs one.
struct NoKeys;

#[async_trait]
impl KeyCache for NoKeys {
    async fn load(&self) -> Option<String> {
        None
    }
    async fn save(&self, _key: &str) {}
    async fn forget(&self) -> playback::Result<()> {
        Ok(())
    }
}

/// What the desktop's notifications, autostart and keyring are on the phone.
struct PhoneDesktop;

#[async_trait]
impl Desktop for PhoneDesktop {
    fn notify(&self, summary: &str, body: &str) {
        info!("notice: {summary}: {body}");
    }
    async fn set_autostart(&self, _on: bool) -> Result<(), String> {
        Err("Start at login isn't a thing on iPhone.".into())
    }
    async fn forget_soloist_key(&self) -> Result<(), String> {
        Err("This build carries its own Soloist key.".into())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use engine_ipc::{EngineClient, Role, SoloistHealth};
    use tokio::time::{sleep, timeout};

    use super::*;

    fn config(dir: &std::path::Path) -> EmbeddedConfig {
        EmbeddedConfig {
            socket: dir.join("e.sock"),
            soloist_data_dir: dir.join("soloist-data"),
            soloist_log: dir.join("soloist.log"),
            device_name: "LOUDAUTO iPhone".into(),
            session_file: dir.join("spotify-session.json"),
        }
    }

    /// Starts the engine on `wake` and waits for its Welcome.
    async fn started(dir: &std::path::Path, wake: Wake) -> (EngineClient, engine_ipc::EngineState) {
        let cfg = config(dir);
        let socket = cfg.socket.clone();
        tokio::spawn(run_embedded(cfg, wake));
        let (client, state, _events) = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(connected) = EngineClient::connect_at(&socket, Role::Window).await {
                    return connected;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("no Welcome");
        (client, state)
    }

    #[tokio::test]
    async fn embedded_answers_hello() {
        let dir = tempfile::tempdir().unwrap();
        let (_client, state) = started(dir.path(), Wake::default()).await;
        // No Soloist runs here: it is still being attached to, or failed; not a hang.
        assert!(
            matches!(
                state.soloist,
                SoloistHealth::Starting | SoloistHealth::Failed { .. }
            ),
            "{:?}",
            state.soloist
        );
    }

    #[tokio::test]
    async fn a_wake_reaches_the_session_and_soloists_loop() {
        let wake = Wake::default();
        assert!(
            !wake.wake(),
            "before the engine is wired there is nothing to tell"
        );
        assert_eq!(wake.wakes(), None);
        let dir = tempfile::tempdir().unwrap();
        let _engine = started(dir.path(), wake.clone()).await;
        assert!(wake.wake(), "the session supervisor got the wake");
        assert_eq!(wake.wakes(), Some(1), "Soloist's loop was told");
        assert!(wake.wake());
        assert_eq!(wake.wakes(), Some(2), "every wake counts");
    }
}
