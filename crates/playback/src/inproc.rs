//! A Soloist already running inside this process, the way the iPhone app hosts it: there is
//! no process to start or stop, only its WebSocket to attach to and its log file to follow
//! (the app sends Soloist's stderr there). The log gives what a child's stderr gives on the
//! desktop: the expiry and the stream quality, and the last lines when it goes away.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{Instant, sleep};

use crate::client::{CONNECTION_CLOSED, SoloistClient};
use crate::event::PlaybackEvent;
use crate::quality::QualityParser;
use crate::supervisor::{Tail, line_events, push_tail, tail_text};
use crate::{Result, SoloistError};

/// How often the log is read for new lines.
const LOG_POLL: Duration = Duration::from_millis(250);
/// How often `ws.port` is tried while Soloist starts.
const PORT_POLL: Duration = Duration::from_millis(100);

/// What follows an in-process Soloist for its backend: the log follower and the watcher that
/// turns a closed WebSocket into `Exited`. Dropping it stops both; Soloist itself runs on.
pub(crate) struct InProcess {
    follower: AbortHandle,
    watcher: AbortHandle,
}

impl Drop for InProcess {
    fn drop(&mut self) {
        self.follower.abort();
        self.watcher.abort();
    }
}

/// Follows `log` and connects to the Soloist writing `ws.port` in `data_dir`, retrying for up
/// to `limit`: a port an earlier run left behind refuses connections until Soloist writes its
/// own. Both followers start before the connection, so nothing they report is missed.
pub(crate) async fn attach(
    data_dir: &Path,
    log: &Path,
    events: broadcast::Sender<PlaybackEvent>,
    limit: Duration,
) -> Result<(SoloistClient, InProcess)> {
    let tail = Tail::default();
    let followers = InProcess {
        follower: follow(log.to_path_buf(), tail.clone(), events.clone()).abort_handle(),
        watcher: exit_on_close(events.clone(), tail).abort_handle(),
    };
    let deadline = Instant::now() + limit;
    loop {
        if let Some(client) = try_connect(data_dir, &events).await {
            return Ok((client, followers));
        }
        if Instant::now() >= deadline {
            return Err(SoloistError::StartTimeout);
        }
        sleep(PORT_POLL).await;
    }
}

async fn try_connect(
    data_dir: &Path,
    events: &broadcast::Sender<PlaybackEvent>,
) -> Option<SoloistClient> {
    let text = tokio::fs::read_to_string(data_dir.join("ws.port"))
        .await
        .ok()?;
    let port = text.trim().parse().ok()?;
    SoloistClient::connect(port, events.clone()).await.ok()
}

/// Reads `log` from its start, then what is appended, line by line: into `tail`, and as
/// quality and expiry events. A file that shrinks was replaced; it is read again from the
/// start. Runs until aborted.
fn follow(log: PathBuf, tail: Tail, events: broadcast::Sender<PlaybackEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut quality = QualityParser::default();
        let mut offset = 0;
        let mut partial = Vec::new();
        loop {
            if let Ok(mut file) = tokio::fs::File::open(&log).await {
                if file.metadata().await.is_ok_and(|m| m.len() < offset) {
                    offset = 0;
                    partial.clear();
                }
                let mut read = Vec::new();
                if file.seek(SeekFrom::Start(offset)).await.is_ok()
                    && file.read_to_end(&mut read).await.is_ok()
                {
                    offset += read.len() as u64;
                    partial.extend_from_slice(&read);
                }
            }
            while let Some(end) = partial.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = partial.drain(..=end).collect();
                let text = String::from_utf8_lossy(&raw[..end]);
                let line = text.strip_suffix('\r').unwrap_or(&text);
                push_tail(&tail, line);
                for event in line_events(&mut quality, line) {
                    let _ = events.send(event);
                }
            }
            sleep(LOG_POLL).await;
        }
    })
}

/// Once the WebSocket closes, one `Exited` with the log's last lines. In-process, Soloist has
/// no exit code: its socket closing is how it is known to be gone.
fn exit_on_close(events: broadcast::Sender<PlaybackEvent>, tail: Tail) -> JoinHandle<()> {
    let mut seen = events.subscribe();
    tokio::spawn(async move {
        loop {
            match seen.recv().await {
                Ok(PlaybackEvent::Error(e)) if e == CONNECTION_CLOSED => {
                    // The follower may still be reading the last lines; give it one round.
                    sleep(LOG_POLL * 2).await;
                    let _ = events.send(PlaybackEvent::Exited {
                        code: None,
                        tail: tail_text(&tail),
                    });
                    return;
                }
                Err(RecvError::Closed) => return,
                _ => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::broadcast;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;

    use crate::SoloistError;
    use crate::backend::{Playback, SoloistBackend};
    use crate::config::SoloistConfig;
    use crate::event::PlaybackEvent;

    const WAIT: Duration = Duration::from_secs(3);
    const EXPIRY: &str =
        "00:17:30.863 I [f:128                           ] client expires in 89 days\x1b[0m";
    const QUALITY: [&str; 3] = [
        "20:19:59.979 I [f:347                           ]     codec: flac\x1b[0m",
        "20:19:59.979 I [f:348                           ]     bitrate: 700000 bits/s\x1b[0m",
        "20:19:59.979 I [f:349                           ]     sample rate: 44100 Hz\x1b[0m",
    ];

    /// A fake Soloist WebSocket: its port, and the server side once a client connects.
    async fn soloist() -> (u16, JoinHandle<WebSocketStream<TcpStream>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        (port, accept)
    }

    fn config(dir: &Path) -> SoloistConfig {
        let mut config = SoloistConfig::from_vars(|_| None);
        config.data_dir = dir.join("data");
        config.cache_dir = dir.join("cache");
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    fn write_port(config: &SoloistConfig, port: u16) {
        std::fs::write(config.data_dir.join("ws.port"), format!("{port}\n")).unwrap();
    }

    async fn append(log: &PathBuf, lines: &[&str]) {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .await
            .unwrap();
        for line in lines {
            file.write_all(line.as_bytes()).await.unwrap();
            file.write_all(b"\n").await.unwrap();
        }
        file.flush().await.unwrap();
    }

    /// Events until one matches `f`, which is returned.
    async fn until<T>(
        events: &mut broadcast::Receiver<PlaybackEvent>,
        mut f: impl FnMut(&PlaybackEvent) -> Option<T>,
    ) -> T {
        timeout(WAIT, async {
            loop {
                let event = events.recv().await.expect("events ended");
                if let Some(found) = f(&event) {
                    return found;
                }
            }
        })
        .await
        .expect("never came")
    }

    #[tokio::test]
    async fn attach_reads_expiry_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        append(&log, &[EXPIRY]).await;
        let (port, _server) = soloist().await;
        write_port(&config, port);
        let backend = SoloistBackend::attach(&config, &log).await.unwrap();
        let mut events = backend.subscribe();
        let days = until(&mut events, |e| match e {
            PlaybackEvent::ExpiresInDays(d) => Some(*d),
            _ => None,
        })
        .await;
        assert_eq!(days, 89);
    }

    #[tokio::test]
    async fn attach_reports_quality_appended_later() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        let (port, _server) = soloist().await;
        write_port(&config, port);
        let backend = SoloistBackend::attach(&config, &log).await.unwrap();
        let mut events = backend.subscribe();
        append(&log, &QUALITY).await;
        let quality = until(&mut events, |e| match e {
            PlaybackEvent::Quality(q) => Some(q.clone()),
            _ => None,
        })
        .await;
        assert_eq!(quality.codec, "flac");
        assert_eq!(quality.bitrate_bps, 700_000);
    }

    #[tokio::test]
    async fn attach_ignores_a_stale_ws_port() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        // A port nothing listens on any more, as an earlier run leaves it.
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_port(&config, dead.local_addr().unwrap().port());
        drop(dead);
        let (port, server) = soloist().await;
        let late = config.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            write_port(&late, port);
        });
        let _backend = SoloistBackend::attach(&config, &log).await.unwrap();
        timeout(WAIT, server).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn attach_times_out_without_soloist() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        let got =
            SoloistBackend::attach_with_timeout(&config, &log, Duration::from_millis(300)).await;
        assert!(matches!(got, Err(SoloistError::StartTimeout)));
    }

    #[tokio::test]
    async fn attached_shutdown_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        let (port, server) = soloist().await;
        write_port(&config, port);
        let backend = SoloistBackend::attach(&config, &log).await.unwrap();
        let mut server = timeout(WAIT, server).await.unwrap().unwrap();
        backend.shutdown().await.unwrap();
        // Soloist lives as long as the app: nothing tells it to close.
        let said = timeout(Duration::from_millis(300), server.next()).await;
        assert!(
            !matches!(said, Ok(Some(Ok(Message::Close(_))))),
            "shutdown closed Soloist's socket"
        );
    }

    #[tokio::test]
    async fn websocket_close_is_exited() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let log = dir.path().join("soloist.log");
        append(&log, &["last words"]).await;
        let (port, server) = soloist().await;
        write_port(&config, port);
        let backend = SoloistBackend::attach(&config, &log).await.unwrap();
        let mut events = backend.subscribe();
        let server = timeout(WAIT, server).await.unwrap().unwrap();
        drop(server);
        let (code, tail) = until(&mut events, |e| match e {
            PlaybackEvent::Exited { code, tail } => Some((*code, tail.clone())),
            _ => None,
        })
        .await;
        assert_eq!(code, None);
        assert!(tail.contains("last words"), "tail: {tail:?}");
    }
}
