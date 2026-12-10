//! The engine's parts, wired the same way wherever it runs: the session, the pages, the
//! liked set, Soloist's loop and the socket server. The desktop (`run`) and the iPhone app
//! (`run_embedded`) differ only in the [`Platform`] they bring, and in what they add around
//! the engine afterwards (the desktop: MPRIS, the tray, the window, the heart key).

use std::{path::PathBuf, sync::Arc};

use playback::config::{KeyCache, SoloistConfig};
use spot_core::{
    creds::CredentialStore,
    library::Library,
    session::SessionCell,
    web::{
        SessionTokens, Web,
        lanes::{BACKGROUND_GAP, Lanes},
        registry::HashRegistry,
    },
};
use tokio::{
    net::UnixListener,
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
};

use crate::{
    core::Core,
    desktop::Desktop,
    engine::{Engine, Parts},
    hinting::Hinting,
    pages::{PageService, WebPageSource},
    server,
    session::{SessionHint, run_session},
    settings::{self, Saver},
    soloist::{Launcher, run_soloist},
};

/// Events waiting for the slowest client; past this it is hung up on and reconnects.
const EVENTS_CAPACITY: usize = 1024;

/// What differs between the places the engine runs.
pub struct Platform {
    /// Where the Spotify login is kept.
    pub credentials: Arc<dyn CredentialStore>,
    /// Where Soloist's API key is kept between launches.
    pub keys: Arc<dyn KeyCache>,
    pub desktop: Arc<dyn Desktop>,
    pub soloist: SoloistConfig,
    pub launcher: Launcher,
    /// A receiver bumped at each wake from sleep, given the session's hints to send on it.
    pub wake: Box<dyn FnOnce(mpsc::Sender<SessionHint>) -> watch::Receiver<u64> + Send>,
    pub settings_path: PathBuf,
}

/// A running engine: the engine itself, its socket server and Soloist's loop.
pub struct Started {
    pub engine: Arc<Engine>,
    pub server: JoinHandle<()>,
    pub soloist: JoinHandle<()>,
}

/// Builds the engine on `platform` and starts serving clients on `listener`.
pub async fn start(listener: UnixListener, platform: Platform) -> Started {
    let Platform {
        credentials,
        keys,
        desktop,
        soloist: mut cfg,
        launcher,
        wake,
        settings_path,
    } = platform;
    let settings = settings::load(&settings_path, settings::defaults()).await;
    let (events, _) = broadcast::channel(EVENTS_CAPACITY);

    // The session: `run_session` is the cell's only writer.
    let cell = Arc::new(SessionCell::empty());
    let lanes = Arc::new(Lanes::new(BACKGROUND_GAP));
    let library = Arc::new(Library::new(cell.clone(), lanes.clone()));
    let registry = Arc::new(HashRegistry::load(HashRegistry::default_path()).await);
    let web = Arc::new(Web::new(
        Arc::new(SessionTokens(cell.clone())),
        lanes,
        registry,
    ));
    let (hints, hints_rx) = mpsc::channel(16);
    let (updates, updates_rx) = mpsc::channel(16);
    tokio::spawn(run_session(cell, credentials, updates, hints_rx));
    let wake = wake(hints.clone());

    // Soloist, playing into the owner's device.
    cfg.pipewire_device = settings.output_device.clone();
    let (to_core, to_core_rx) = mpsc::channel(256);
    let (health, health_rx) = watch::channel(engine_ipc::SoloistHealth::Starting);
    let (soloist, soloist_rx) = mpsc::channel(32);
    let (notices, notices_rx) = mpsc::channel(8);
    let soloist_loop = tokio::spawn(run_soloist(
        cfg,
        launcher,
        keys,
        Arc::new(Hinting::new(web.clone(), hints.clone())),
        to_core,
        health,
        soloist_rx,
        wake,
        notices,
    ));

    // Whether the session is ready: what the pages and the liked set wait for.
    let (ready, ready_rx) = watch::channel(false);
    let pages = PageService::new(
        Arc::new(Hinting::new(
            WebPageSource::new(web.clone(), library.clone()),
            hints.clone(),
        )),
        PageService::default_dir(),
        events.clone(),
    )
    .waiting_for_session(ready_rx.clone());
    let engine = Engine::new(Parts {
        core: Core::new(settings),
        events,
        pages,
        liker: Arc::new(Hinting::new(web.clone(), hints.clone())),
        web,
        library,
        soloist,
        hints,
        saver: Saver::new(settings_path),
        desktop,
    });

    tokio::spawn(engine.clone().on_playback(to_core_rx));
    tokio::spawn(engine.clone().on_session(updates_rx, ready));
    tokio::spawn(engine.clone().on_soloist_health(health_rx));
    tokio::spawn(engine.clone().on_notices(notices_rx));
    tokio::spawn(engine.clone().refresh_liked(ready_rx));
    tokio::spawn(engine.clone().refresh_hashes());
    let server = tokio::spawn(server::serve(listener, engine.clone()));
    Started {
        engine,
        server,
        soloist: soloist_loop,
    }
}
