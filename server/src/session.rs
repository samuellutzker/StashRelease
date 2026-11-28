use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tungstenite::Message;
use uuid::Uuid;

use tracing::{error, info, warn};

use crate::auth;
use crate::db::{Database, UpsertResult};
use crate::mirror::MirrorTx;
use crate::protocol::{ClientMsg, ServerMsg};
use crate::upload::UploadRegistry;

/// Reject any client-supplied id that is not a well-formed UUID to prevent path traversal.
pub fn is_valid_uuid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok()
}

/// Accept only http(s) urls for server-side media fetches, so a client can't coerce yt-dlp into
/// reading a local file path or an unexpected scheme.
pub fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Per-connection queue capacities (CON-3). Control messages (sync events, replies) are small; a
/// client that lets this many pile up isn't reading, and is disconnected rather than buffered for
/// without bound — it reconnects and resyncs via SyncMeta, so nothing is lost.
const CTRL_CAPACITY: usize = 1024;
/// File chunks (256 KiB → ~350 KB base64 each) go through a small separate queue that the serving
/// task waits on: real backpressure, so a slow client costs at most this many chunks of memory.
const BULK_CAPACITY: usize = 4;
/// Concurrent file serves per connection; further RequestFiles wait their turn.
const MAX_SERVES_PER_CONN: usize = 2;
/// After the read loop ends, how long the writer may keep flushing before it is cut off (CON-4).
const WRITER_GRACE: Duration = Duration::from_secs(5);

/// A connection's control-message sender. Never blocks: if the queue is full the client is
/// kicked (see [`CTRL_CAPACITY`]).
#[derive(Clone)]
pub struct Tx {
    inner: mpsc::Sender<Message>,
    kick: tokio_util::sync::CancellationToken,
}

impl Tx {
    fn new(inner: mpsc::Sender<Message>) -> Self {
        Tx {
            inner,
            kick: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Queue a message; false if the connection is gone or was just kicked for not reading.
    pub fn send(&self, m: Message) -> bool {
        match self.inner.try_send(m) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.kick.is_cancelled() {
                    warn!(
                        "client isn't reading ({CTRL_CAPACITY} messages queued) — disconnecting it"
                    );
                    self.kick.cancel();
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

pub struct ClientRegistry {
    clients: Mutex<HashMap<Uuid, Tx>>,
    /// Item ids with a server-side media fetch (yt-dlp) currently in flight, mapped to the spawned
    /// task's abort handle (None during the tiny window between reserving the id and storing the
    /// handle). Shared across all sessions so the state can be broadcast, resent on connect,
    /// deduplicated, and aborted (e.g. when the item is deleted mid-fetch).
    active_fetches: Mutex<HashMap<String, Option<tokio::task::AbortHandle>>>,
    /// In-flight `yt-dlp -J` format scans keyed by URL, with everyone waiting for the result
    /// (RUST-9: repeated ListFormats for the same link share one subprocess).
    format_scans: Mutex<HashMap<String, Vec<(Tx, String)>>>,
    /// Last media-fetch failure per item id, for clients that can't receive MediaError over a
    /// socket (the web app polls it). Cleared when a new fetch starts or one succeeds.
    fetch_errors: Mutex<HashMap<String, String>>,
}

impl ClientRegistry {
    pub fn new() -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            active_fetches: Mutex::new(HashMap::new()),
            format_scans: Mutex::new(HashMap::new()),
            fetch_errors: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_fetch_error(&self, id: &str, message: Option<String>) {
        let mut e = self.fetch_errors.lock().unwrap_or_else(|e| e.into_inner());
        match message {
            Some(m) => {
                e.insert(id.to_string(), m);
            }
            None => {
                e.remove(id);
            }
        }
    }

    pub fn fetch_errors(&self) -> HashMap<String, String> {
        self.fetch_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Register interest in the formats of `url`. True if the caller should start the scan;
    /// false if one is already running (the caller is answered when it finishes).
    pub fn join_format_scan(&self, url: &str, tx: Tx, id: String) -> bool {
        let mut scans = self.format_scans.lock().unwrap_or_else(|e| e.into_inner());
        match scans.get_mut(url) {
            Some(waiters) => {
                waiters.push((tx, id));
                false
            }
            None => {
                scans.insert(url.to_string(), vec![(tx, id)]);
                true
            }
        }
    }

    /// End the scan of `url`, returning everyone waiting for its result.
    pub fn finish_format_scan(&self, url: &str) -> Vec<(Tx, String)> {
        self.format_scans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(url)
            .unwrap_or_default()
    }

    /// Reserve a media fetch for `id`. Returns true if newly reserved; false if one is already in
    /// flight (so the caller should skip starting a duplicate).
    pub fn begin_fetch(&self, id: &str) -> bool {
        let mut f = self
            .active_fetches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if f.contains_key(id) {
            false
        } else {
            f.insert(id.to_string(), None);
            true
        }
    }

    /// Attach the spawned fetch task's abort handle (only if the reservation still exists — a delete
    /// may have removed it in the meantime).
    pub fn set_fetch_handle(&self, id: &str, handle: tokio::task::AbortHandle) {
        let mut f = self
            .active_fetches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = f.get_mut(id) {
            *slot = Some(handle);
        }
    }

    pub fn end_fetch(&self, id: &str) {
        self.active_fetches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Abort an in-flight fetch (kills its yt-dlp/ffmpeg via kill_on_drop) and forget it. Returns
    /// true if a fetch was in flight for `id`.
    pub fn abort_fetch(&self, id: &str) -> bool {
        match self
            .active_fetches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        {
            Some(handle) => {
                if let Some(h) = handle {
                    h.abort();
                }
                true
            }
            None => false,
        }
    }

    /// Snapshot of the ids currently being fetched (for the on-connect MediaFetching message).
    pub fn active_fetches(&self) -> Vec<String> {
        self.active_fetches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn register(&self, id: Uuid, tx: Tx) {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
    }

    pub fn unregister(&self, id: &Uuid) {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Number of currently-connected client sessions (includes any incoming mirror peers).
    pub fn count(&self) -> usize {
        self.clients.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn broadcast_except(&self, exclude: &Uuid, msg: &ServerMsg) {
        let Ok(text) = serde_json::to_string(msg) else {
            error!("serialize error in broadcast_except");
            return;
        };
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for (id, tx) in clients.iter() {
            if id != exclude {
                let _ = tx.send(Message::Text(text.clone().into()));
            }
        }
    }

    pub fn broadcast_all(&self, msg: &ServerMsg) {
        let Ok(text) = serde_json::to_string(msg) else {
            error!("serialize error in broadcast_all");
            return;
        };
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for tx in clients.values() {
            let _ = tx.send(Message::Text(text.clone().into()));
        }
    }
}

/// RAII guard for an in-flight media fetch: on ANY task exit (normal completion, early return, or
/// panic/abort) it clears the `active_fetches` reservation and broadcasts `MediaFetchEnded`. Without
/// it, a panic between `begin_fetch` and the explicit `end_fetch` would leave the id reserved
/// forever — `begin_fetch` would then reject every future fetch and every client would see it stuck
/// "downloading" (CON-6).
struct FetchGuard {
    registry: Arc<ClientRegistry>,
    id: String,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        self.registry.end_fetch(&self.id);
        self.registry.broadcast_all(&ServerMsg::MediaFetchEnded {
            id: self.id.clone(),
        });
    }
}

/// What a media fetch needs from the server, shared by the WebSocket and web-app entry points.
pub struct MediaCtx {
    pub db: Arc<Database>,
    pub data_dir: Arc<String>,
    pub registry: Arc<ClientRegistry>,
    pub mirror_tx: MirrorTx,
    /// Who asked, for log lines (peer address or "web").
    pub label: String,
}

pub struct MediaRequest {
    pub id: String,
    pub url: String,
    pub height: Option<u32>,
    pub audio_only: bool,
    pub format_id: Option<String>,
}

/// Start a server-side media fetch (yt-dlp) for a link item. Validation failures come back as
/// `Err` before anything starts; the fetch itself runs in the background. Progress reaches every
/// client via the MediaFetchStarted/Ended/Ready broadcasts; failures go to `requester` (if any) and
/// are recorded in the registry for pollers. A fetch already running for the id is not restarted.
pub async fn start_media_fetch(
    ctx: MediaCtx,
    req: MediaRequest,
    requester: Option<Tx>,
) -> Result<(), String> {
    let MediaCtx {
        db,
        data_dir,
        registry,
        mirror_tx,
        label,
    } = ctx;
    let MediaRequest {
        id,
        url,
        height,
        audio_only,
        format_id,
    } = req;
    // yt-dlp/ffmpeg are optional deps — tell the client cleanly if absent.
    crate::media::availability()?;
    if !is_http_url(&url) {
        return Err("invalid url".into());
    }
    // Only attach media to a link the server actually knows about.
    let id2 = id.clone();
    if !matches!(
        on_db(&db, move |db| db.get_item(&id2)).await,
        Ok(Some(it)) if it.item_type == "link"
    ) {
        return Err("unknown or non-link item".into());
    }
    // Dedup: if a fetch for this item is already running, don't start another (that is what broke
    // the yt-dlp pipeline when two downloads raced). The client still sees the in-progress state
    // from the earlier MediaFetchStarted broadcast.
    if !registry.begin_fetch(&id) {
        info!("[{label}] media fetch already in progress for {id}, ignoring duplicate");
        if let Some(tx) = &requester {
            send_msg(tx, &ServerMsg::MediaFetchStarted { id });
        }
        return Ok(());
    }
    info!("[{label}] media fetch begins for {id}: audio_only={audio_only} height={height:?} format_id={format_id:?}");
    registry.set_fetch_error(&id, None);
    registry.broadcast_all(&ServerMsg::MediaFetchStarted { id: id.clone() });
    let fetch_id = id.clone();
    let registry2 = Arc::clone(&registry);
    let fail = {
        let registry = Arc::clone(&registry);
        move |id: String, message: String| {
            registry.set_fetch_error(&id, Some(message.clone()));
            if let Some(tx) = &requester {
                send_msg(tx, &ServerMsg::MediaError { id, message });
            }
        }
    };
    let handle = tokio::spawn(async move {
        // Guard clears the reservation + broadcasts MediaFetchEnded on ANY exit (success, early
        // return, or panic/abort), so the slot can't leak (CON-6).
        let _fetch_guard = FetchGuard {
            registry: Arc::clone(&registry2),
            id: id.clone(),
        };
        // SSRF guard: resolve the host and reject private/loopback/link-local/CGNAT/ULA targets
        // BEFORE acquiring a fetch permit or shelling out to yt-dlp. Runs inside the spawned task so
        // a slow/hanging DNS lookup only delays this one fetch.
        if !crate::media::url_target_is_public(&url).await {
            fail(id, "refusing to fetch a private or loopback address".into());
            return;
        }
        // Cap concurrent yt-dlp fetches so several downloads started at once don't burst YouTube
        // into rate-limiting (429). Waiting inside this task keeps a queued fetch cancelable — a
        // delete's AbortHandle::abort() drops the task, and the FetchGuard cleans up.
        let _fetch_permit = crate::media::acquire_fetch_permit().await;
        let workdir = PathBuf::from(data_dir.as_str()).join("media_work");
        let result = crate::media::fetch(
            &id,
            &url,
            height,
            audio_only,
            format_id.as_deref(),
            &workdir,
        )
        .await;
        match result {
            Ok((path, mime)) => {
                // The item may have been deleted while the fetch ran — don't finalize media for a
                // gone item: that would orphan the file and resurrect it via MediaReady (CON-2).
                let id2 = id.clone();
                if !matches!(
                    on_db(&db, move |db| db.get_item(&id2)).await,
                    Ok(Some(it)) if it.item_type == "link"
                ) {
                    let _ = tokio::fs::remove_file(&path).await;
                    info!(
                        "[{label}] media fetch for {id} finished but the item is gone — discarding"
                    );
                    return;
                }
                let dest = PathBuf::from(data_dir.as_str()).join("files").join(&id);
                // rename fails across filesystems (yt-dlp may have expanded ~ to a different mount
                // than data_dir) — fall back to copy + remove.
                if tokio::fs::rename(&path, &dest).await.is_err() {
                    let copied = tokio::fs::copy(&path, &dest).await;
                    let _ = tokio::fs::remove_file(&path).await;
                    if let Err(e) = copied {
                        error!("[{label}] media finalize error for {id}: {e}");
                        fail(id, format!("failed to store media: {e}"));
                        return;
                    }
                }
                let size = tokio::fs::metadata(&dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                let (id2, mime2) = (id.clone(), mime.clone());
                let set = on_db(&db, move |db| {
                    let _ = db.set_mime_type(&id2, &mime2);
                    db.set_has_file(&id2, true)
                })
                .await;
                if let Err(e) = set {
                    error!("[{label}] set_has_file failed for fetched media {id}: {e}");
                }
                let _ = mirror_tx.send(crate::mirror::MirrorEvent::FileAvailable(id.clone()));
                info!("[{label}] media stored for {id}: {size} bytes ({mime})");
                // broadcast_all (not except): the requester also needs to flip to the "media on
                // server" state, and other clients update has_file + mime.
                registry2.broadcast_all(&ServerMsg::MediaReady {
                    id,
                    mime_type: mime,
                    size,
                });
            }
            Err(message) => {
                warn!("[{label}] media fetch failed for {id}: {message}");
                fail(id, message);
            }
        }
    });
    // Store the abort handle so a delete can cancel the fetch (kill_on_drop then reaps
    // yt-dlp/ffmpeg).
    registry.set_fetch_handle(&fetch_id, handle.abort_handle());
    Ok(())
}

/// Drops a format-scan reservation on any task exit (see `join_format_scan`).
struct FormatScanGuard {
    registry: Arc<ClientRegistry>,
    url: String,
}

impl Drop for FormatScanGuard {
    fn drop(&mut self) {
        self.registry.finish_format_scan(&self.url);
    }
}

/// Run a database call on the blocking pool (CON-5): SQLite work behind the global connection
/// mutex must not occupy an async worker thread while other sessions wait on it.
async fn on_db<T, F>(db: &Arc<Database>, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce(&Database) -> T + Send + 'static,
{
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .expect("database task panicked")
}

fn send_msg(tx: &Tx, msg: &ServerMsg) {
    let Ok(text) = serde_json::to_string(msg) else {
        error!("serialize error in send_msg");
        return;
    };
    let _ = tx.send(Message::Text(text.into()));
}

/// Queue a file-transfer message on the bulk channel, waiting for room. Err = client gone
/// (RUST-11: the serve loop stops instead of reading the rest of the file for nobody).
async fn send_bulk(bulk: &mpsc::Sender<Message>, msg: &ServerMsg) -> Result<(), ()> {
    let text = serde_json::to_string(msg).map_err(|_| ())?;
    bulk.send(Message::Text(text.into())).await.map_err(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub async fn run<S>(
    ws: WebSocketStream<S>,
    addr: SocketAddr,
    db: Arc<Database>,
    registry: Arc<ClientRegistry>,
    upload_registry: Arc<UploadRegistry>,
    auth_store: Arc<auth::AuthStore>,
    data_dir: Arc<String>,
    max_file_size_mb: u64,
    mirror_tx: MirrorTx,
    rate_limiter: Arc<crate::ratelimit::RateLimiter>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let max_chunks = (max_file_size_mb * 1024 * 1024 / crate::constants::CHUNK_SIZE).max(1) as u32;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Message>(CTRL_CAPACITY);
    let (bulk_tx, mut bulk_rx) = mpsc::channel::<Message>(BULK_CAPACITY);
    let tx = Tx::new(ctrl_tx);
    let serve_permits = Arc::new(tokio::sync::Semaphore::new(MAX_SERVES_PER_CONN));

    // Writer: control messages first, so sync events aren't stuck behind a large file transfer.
    // Messages that must stay ordered relative to file chunks (FileTransferComplete) use bulk too.
    let mut write_task = tokio::spawn(async move {
        let (mut ctrl_open, mut bulk_open) = (true, true);
        while ctrl_open || bulk_open {
            let msg = tokio::select! {
                biased;
                m = ctrl_rx.recv(), if ctrl_open => match m {
                    Some(m) => m,
                    None => { ctrl_open = false; continue; }
                },
                m = bulk_rx.recv(), if bulk_open => match m {
                    Some(m) => m,
                    None => { bulk_open = false; continue; }
                },
            };
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    // Challenge: a fresh nonce per connection, plus the SCRAM parameters when a verifier exists.
    let nonce = Uuid::new_v4().to_string();
    send_msg(
        &tx,
        &ServerMsg::Challenge {
            nonce: nonce.clone(),
            scram: auth_store.challenge_params(),
        },
    );

    let ip = addr.ip();

    // Check rate limit before doing any crypto work.
    if !rate_limiter.check(ip) {
        warn!("[{addr}] auth rate-limited");
        send_msg(&tx, &ServerMsg::AuthFail);
        drop((tx, bulk_tx));
        let _ = timeout(WRITER_GRACE, write_task).await;
        return;
    }

    // Wait for auth. Some((known_ids, server_signature)) on success.
    // 20 s: a device's first SCRAM login runs PBKDF2 (600k iterations) before it can answer.
    let auth_result = timeout(Duration::from_secs(20), async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            let Message::Text(text) = msg else { continue };
            let Ok(ClientMsg::Auth {
                hash,
                client_nonce,
                proof,
                known_ids,
            }) = serde_json::from_str::<ClientMsg>(&text)
            else {
                continue;
            };
            if let (Some(cn), Some(proof)) = (client_nonce, proof) {
                // SCRAM: nothing replayable crossed the wire.
                return auth_store
                    .verify_scram(&nonce, &cn, &proof)
                    .map(|sig| (known_ids, Some(sig)));
            }
            // Legacy: the raw SHA-256 hex (older apps / mirror peers).
            return match auth_store.verify_legacy_bounded(&hash).await {
                auth::LegacyOutcome::Ok => {
                    warn!(
                        "[{addr}] legacy (replayable) login — update this device's Stash app; \
                         set allow_legacy_auth = false once all devices are updated"
                    );
                    auth_store.upgrade_from_legacy(hash);
                    Some((known_ids, None))
                }
                auth::LegacyOutcome::Disabled => {
                    warn!("[{addr}] rejected legacy login (allow_legacy_auth = false) — this device's app needs an update");
                    None
                }
                auth::LegacyOutcome::Rejected => None,
            };
        }
        None
    })
    .await
    .unwrap_or(None);

    let (known_ids, server_signature) = match auth_result {
        Some(ok) => {
            rate_limiter.record_success(ip);
            ok
        }
        None => {
            rate_limiter.record_failure(ip);
            send_msg(&tx, &ServerMsg::AuthFail);
            drop((tx, bulk_tx));
            let _ = timeout(WRITER_GRACE, write_task).await;
            return;
        }
    };

    let method = if server_signature.is_some() {
        "scram"
    } else {
        "legacy"
    };
    send_msg(&tx, &ServerMsg::AuthOk { server_signature });
    info!("[{addr}] authenticated ({method})");

    match on_db(&db, |db| db.list_items()).await {
        Ok(mut items) => {
            // Strip thumbnail_b64 for items the client already has to reduce reconnect bandwidth.
            let known_set: std::collections::HashSet<&str> =
                known_ids.iter().map(|s| s.as_str()).collect();
            for item in &mut items {
                if known_set.contains(item.id.as_str()) {
                    item.thumbnail_b64.clear();
                }
            }
            send_msg(&tx, &ServerMsg::SyncMeta { items });
        }
        Err(e) => error!("[{addr}] db error listing items: {e}"),
    }

    // Replay tombstones so the client drops any locally-held deleted items BEFORE it sends
    // its own SyncMeta back. Without this, an offline client that still holds a deleted item
    // would re-sync it and resurrect it for everyone.
    if let Ok(tombstones) = on_db(&db, |db| db.list_tombstones()).await {
        for (id, _) in tombstones {
            send_msg(&tx, &ServerMsg::ItemDeleted { id });
        }
    }

    // Tell the freshly-connected client which items are mid-fetch, so it shows the in-progress
    // "downloading" state (survives app restart; a second client sees it too). Always sent — an
    // empty list clears any stale in-flight state the client held from before a reconnect.
    send_msg(
        &tx,
        &ServerMsg::MediaFetching {
            ids: registry.active_fetches(),
        },
    );

    let client_id = Uuid::new_v4();
    registry.register(client_id, tx.clone());

    let kick = tx.kick.clone();
    'msg: loop {
        let next = tokio::select! {
            m = ws_rx.next() => m,
            _ = kick.cancelled() => break 'msg,
        };
        let Some(Ok(msg)) = next else { break };
        match msg {
            Message::Text(text) => {
                let parsed: Result<ClientMsg, _> = serde_json::from_str(&text);
                match parsed {
                    Ok(ClientMsg::SyncMeta { items }) => {
                        // Bulk reconcile on (re)connect. Newly inserted or newer-edited items are
                        // propagated to other clients + the mirror so offline changes catch up.
                        let items: Vec<crate::protocol::Item> = items
                            .into_iter()
                            .filter(|item| {
                                let ok = is_valid_uuid(&item.id);
                                if !ok {
                                    warn!("[{addr}] sync_meta: skipping item with invalid id");
                                }
                                ok
                            })
                            .collect();
                        // One blocking call for the whole batch; looks up only which ids have a
                        // thumbnail instead of loading every row with its thumbnail (CON-5).
                        let results = on_db(&db, move |db| {
                            let thumb_present = db.thumbnail_presence().unwrap_or_default();
                            items
                                .into_iter()
                                .map(|item| {
                                    // Fill a missing thumbnail without disturbing metadata timestamps.
                                    if !item.thumbnail_b64.is_empty()
                                        && matches!(thumb_present.get(&item.id), Some(false))
                                    {
                                        let _ = db.update_thumbnail(&item.id, &item.thumbnail_b64);
                                    }
                                    let r = db.upsert_item(&item);
                                    (item, r)
                                })
                                .collect::<Vec<_>>()
                        })
                        .await;
                        for (item, result) in results {
                            match result {
                                Ok(UpsertResult::Inserted) | Ok(UpsertResult::Updated) => {
                                    let _ = mirror_tx.send(
                                        crate::mirror::MirrorEvent::ItemUpserted(item.clone()),
                                    );
                                    registry.broadcast_except(
                                        &client_id,
                                        &ServerMsg::ItemAdded { item },
                                    );
                                }
                                Ok(UpsertResult::Unchanged) => {}
                                Err(e) => warn!("[{addr}] sync_meta upsert error: {e}"),
                            }
                        }
                    }
                    Ok(ClientMsg::PushItem { item }) => {
                        if !is_valid_uuid(&item.id) {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "invalid id".to_string(),
                                },
                            );
                            continue 'msg;
                        }
                        let item2 = item.clone();
                        match on_db(&db, move |db| db.upsert_item(&item2)).await {
                            Ok(r @ (UpsertResult::Inserted | UpsertResult::Updated)) => {
                                let verb = if r == UpsertResult::Inserted {
                                    "added"
                                } else {
                                    "updated"
                                };
                                info!(
                                    "[{addr}] item {verb}: {} type={} has_file={}",
                                    item.id, item.item_type, item.has_file
                                );
                                let _ = mirror_tx
                                    .send(crate::mirror::MirrorEvent::ItemUpserted(item.clone()));
                                registry
                                    .broadcast_except(&client_id, &ServerMsg::ItemAdded { item });
                            }
                            // Already current — drop silently (mirror loop prevention).
                            Ok(UpsertResult::Unchanged) => {
                                info!("[{addr}] item unchanged (dropped): {}", item.id);
                            }
                            Err(e) => warn!("[{addr}] upsert error: {e}"),
                        }
                    }
                    Ok(ClientMsg::DeleteItem { id }) => {
                        if !is_valid_uuid(&id) {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "invalid id".to_string(),
                                },
                            );
                            continue 'msg;
                        }
                        // `changed` is false when this id was already tombstoned with no live row —
                        // a re-delivered/echoed delete. We still run the (idempotent) local cleanup
                        // below, but must NOT re-forward to the mirror or re-broadcast, or a two-way
                        // mirror would ping-pong the delete forever (see db::delete_item).
                        let id2 = id.clone();
                        let changed = match on_db(&db, move |db| db.delete_item(&id2)).await {
                            Ok(c) => c,
                            Err(e) => {
                                warn!("[{addr}] delete error for {id}: {e}");
                                true // best-effort: still clean up and notify
                            }
                        };
                        // Abort an in-flight media fetch for this item so we don't waste the box
                        // downloading/merging a video nobody will keep. kill_on_drop reaps yt-dlp;
                        // the aborted task won't run its own cleanup, so we do it here.
                        if registry.abort_fetch(&id) {
                            registry.broadcast_all(&ServerMsg::MediaFetchEnded { id: id.clone() });
                            let workdir = PathBuf::from(data_dir.as_str()).join("media_work");
                            let id_clone = id.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                crate::media::cleanup_workdir(&workdir, &id_clone)
                            })
                            .await;
                            info!("[{addr}] aborted in-flight media fetch for {id}");
                        }
                        let path = PathBuf::from(data_dir.as_str()).join("files").join(&id);
                        let removed = tokio::fs::remove_file(&path).await.is_ok();
                        upload_registry.cleanup(&id);
                        if changed {
                            info!("[{addr}] item deleted: {id} (file_removed={removed})");
                            let _ =
                                mirror_tx.send(crate::mirror::MirrorEvent::ItemDeleted(id.clone()));
                            registry.broadcast_except(&client_id, &ServerMsg::ItemDeleted { id });
                        } else {
                            info!("[{addr}] delete no-op, already tombstoned: {id}");
                        }
                    }
                    Ok(ClientMsg::QueryUploadState { id, total }) => {
                        if !is_valid_uuid(&id) {
                            continue 'msg;
                        }
                        // If the file is already stored (has_file), report it complete so the client
                        // doesn't re-stream it. The upload registry's resume state is cleaned up on
                        // finalize, so without this it would return 0 and the whole file would be
                        // re-uploaded on the next reconnect/sync.
                        let id2 = id.clone();
                        let already_have = matches!(
                            on_db(&db, move |db| db.get_item(&id2)).await,
                            Ok(Some(it)) if it.has_file
                        );
                        let received = if already_have {
                            info!("[{addr}] upload query for {id}: already stored, reporting complete");
                            total
                        } else {
                            let reg = Arc::clone(&upload_registry);
                            let id2 = id.clone();
                            let r =
                                tokio::task::spawn_blocking(move || reg.query_state(&id2, total))
                                    .await
                                    .unwrap_or(0);
                            info!("[{addr}] upload begins for {id}: resuming from {r}/{total}");
                            r
                        };
                        send_msg(&tx, &ServerMsg::UploadState { id, received });
                    }
                    Ok(ClientMsg::RequestFile { id, from_chunk }) => {
                        if !is_valid_uuid(&id) {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "invalid id".to_string(),
                                },
                            );
                            continue 'msg;
                        }
                        let tx2 = tx.clone();
                        let bulk2 = bulk_tx.clone();
                        let permits = Arc::clone(&serve_permits);
                        let data_dir2 = Arc::clone(&data_dir);
                        let db2 = Arc::clone(&db);
                        tokio::spawn(async move {
                            // Cap concurrent serves per connection (CON-3); the rest queue here.
                            let Ok(_permit) = permits.acquire_owned().await else {
                                return;
                            };
                            let path = PathBuf::from(data_dir2.as_str()).join("files").join(&id);
                            match tokio::fs::File::open(&path).await {
                                Ok(mut file) => {
                                    let chunk_size: u64 = crate::constants::CHUNK_SIZE;
                                    let file_len =
                                        file.metadata().await.map(|m| m.len()).unwrap_or(0);
                                    let total = file_len.div_ceil(chunk_size).max(1) as u32;
                                    let start = from_chunk.min(total);
                                    info!("[{addr}] serving file {id}: {file_len} bytes, from chunk {start}/{total}");

                                    if start > 0 {
                                        let _ = file
                                            .seek(std::io::SeekFrom::Start(
                                                start as u64 * chunk_size,
                                            ))
                                            .await;
                                    }

                                    let mut buf = vec![0u8; chunk_size as usize];
                                    let mut chunk_idx = start;
                                    loop {
                                        match file.read(&mut buf).await {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                let encoded = base64::Engine::encode(
                                                    &base64::engine::general_purpose::STANDARD,
                                                    &buf[..n],
                                                );
                                                let sent = send_bulk(
                                                    &bulk2,
                                                    &ServerMsg::FileChunk {
                                                        id: id.clone(),
                                                        chunk: encoded,
                                                        index: chunk_idx,
                                                        total,
                                                    },
                                                )
                                                .await;
                                                if sent.is_err() {
                                                    info!("[{addr}] client gone, stopped serving {id}");
                                                    return;
                                                }
                                                chunk_idx += 1;
                                            }
                                            Err(e) => {
                                                error!("read error for {id}: {e}");
                                                break;
                                            }
                                        }
                                    }
                                    // On the bulk queue, so it can't overtake the last chunks.
                                    let _ =
                                        send_bulk(&bulk2, &ServerMsg::FileTransferComplete { id })
                                            .await;
                                }
                                Err(e) => {
                                    // Distinguish a genuinely-deleted item from one that's just
                                    // not-yet-available (e.g. mirror hasn't pulled the file yet).
                                    // If the item is gone from the DB entirely, tell the client to
                                    // drop its orphaned cloud-only entry instead of retrying forever.
                                    let id2 = id.clone();
                                    match on_db(&db2, move |db| db.get_item(&id2)).await {
                                        Ok(None) => {
                                            warn!("[{addr}] file requested for unknown item {id} — telling client to delete");
                                            send_msg(&tx2, &ServerMsg::ItemDeleted { id });
                                        }
                                        _ => {
                                            warn!("[{addr}] file requested but not present yet: {id} ({e})");
                                            // Keyed + transient: the client retries just this id.
                                            send_msg(&tx2, &ServerMsg::FileUnavailable { id });
                                        }
                                    }
                                }
                            }
                        });
                    }
                    Ok(ClientMsg::PushFileChunk {
                        id,
                        chunk,
                        index,
                        total,
                    }) => {
                        if !is_valid_uuid(&id) {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "invalid id".to_string(),
                                },
                            );
                            continue 'msg;
                        }
                        if total > max_chunks {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: format!("file too large (max {}MB)", max_file_size_mb),
                                },
                            );
                            continue 'msg;
                        }
                        // Cap the encoded chunk so a single frame can't force a large decode
                        // allocation (tungstenite's 64 MB message limit is otherwise the only guard).
                        // A valid 256 KiB chunk base64-encodes to ~350 KiB; CHUNK_SIZE*2 is a
                        // generous ceiling that still rejects abusive frames.
                        if chunk.len() as u64 > crate::constants::CHUNK_SIZE * 2 {
                            warn!(
                                "[{addr}] oversized chunk {index}/{total} for {id} ({} bytes)",
                                chunk.len()
                            );
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "chunk too large".to_string(),
                                },
                            );
                            continue 'msg;
                        }
                        let data = match base64::Engine::decode(
                            &base64::engine::general_purpose::STANDARD,
                            &chunk,
                        ) {
                            Ok(d) => d,
                            Err(_) => {
                                warn!("[{addr}] bad base64 in chunk {index}/{total} for {id}");
                                send_msg(
                                    &tx,
                                    &ServerMsg::Error {
                                        message: format!("bad base64 in chunk {index}"),
                                    },
                                );
                                continue 'msg;
                            }
                        };

                        let reg = Arc::clone(&upload_registry);
                        let id2 = id.clone();
                        let maybe_part = tokio::task::spawn_blocking(move || {
                            reg.receive_chunk(&id2, data, index, total)
                        })
                        .await
                        .unwrap_or(None);

                        if let Some(part_path) = maybe_part {
                            let dest = PathBuf::from(data_dir.as_str()).join("files").join(&id);
                            if let Err(e) = tokio::fs::rename(&part_path, &dest).await {
                                error!("[{addr}] file finalize error: {e}");
                                upload_registry.cleanup(&id);
                                continue 'msg;
                            }
                            upload_registry.cleanup_meta(&id);

                            // Integrity check: the file is only accepted if its SHA-256 matches the
                            // hash recorded with the item. A truncated/corrupt upload is rejected here
                            // instead of silently surfacing as a failed download later.
                            let expected = db
                                .get_item(&id)
                                .ok()
                                .flatten()
                                .map(|i| i.file_hash)
                                .unwrap_or_default();
                            if !expected.is_empty() {
                                let actual =
                                    crate::hash::file_sha256(&dest).await.unwrap_or_default();
                                if actual != expected {
                                    warn!("[{addr}] hash mismatch for {id}: expected {expected}, got {actual} — rejecting");
                                    let _ = tokio::fs::remove_file(&dest).await;
                                    upload_registry.cleanup(&id);
                                    send_msg(&tx, &ServerMsg::FileVerifyFailed { id: id.clone() });
                                    continue 'msg;
                                }
                            }

                            let id2 = id.clone();
                            let (set, item) = on_db(&db, move |db| {
                                (db.set_has_file(&id2, true), db.get_item(&id2))
                            })
                            .await;
                            if let Err(e) = set {
                                error!("[{addr}] set_has_file failed for {id}: {e} — file is on disk but flagged absent, client may re-upload");
                            }
                            let _ = mirror_tx
                                .send(crate::mirror::MirrorEvent::FileAvailable(id.clone()));
                            if let Ok(Some(item)) = item {
                                registry
                                    .broadcast_except(&client_id, &ServerMsg::ItemAdded { item });
                            }
                            // Confirm verified upload completion to the uploader.
                            send_msg(&tx, &ServerMsg::FileTransferComplete { id: id.clone() });
                            info!("[{addr}] stored + verified file {id} → {}", dest.display());
                        }
                    }
                    Ok(ClientMsg::ListFormats { id, url }) => {
                        if !is_valid_uuid(&id) {
                            continue 'msg;
                        }
                        // yt-dlp/ffmpeg are optional deps — tell the client cleanly if absent.
                        if let Err(message) = crate::media::availability() {
                            send_msg(&tx, &ServerMsg::MediaError { id, message });
                            continue 'msg;
                        }
                        if !is_http_url(&url) {
                            send_msg(
                                &tx,
                                &ServerMsg::MediaError {
                                    id,
                                    message: "invalid url".into(),
                                },
                            );
                            continue 'msg;
                        }
                        // Join a scan already running for this URL instead of spawning another
                        // yt-dlp (RUST-9).
                        if !registry.join_format_scan(&url, tx.clone(), id) {
                            continue 'msg;
                        }
                        let registry2 = Arc::clone(&registry);
                        tokio::spawn(async move {
                            // Clears the reservation even if this task panics, so the URL can't
                            // stay "in flight" forever.
                            let _guard = FormatScanGuard {
                                registry: Arc::clone(&registry2),
                                url: url.clone(),
                            };
                            // SSRF guard runs inside the spawned task so a slow/hanging DNS
                            // resolution can't stall the per-connection message loop (every other
                            // inbound frame on this socket queues behind an inline await). Must
                            // complete BEFORE list_formats ever shells out to yt-dlp.
                            let result = if !crate::media::url_target_is_public(&url).await {
                                Err("refusing to fetch a private or loopback address".to_string())
                            } else {
                                crate::media::list_formats(&url).await
                            };
                            for (t, id) in registry2.finish_format_scan(&url) {
                                let msg = match &result {
                                    Ok(formats) => ServerMsg::MediaFormats {
                                        id,
                                        formats: formats.clone(),
                                    },
                                    Err(message) => ServerMsg::MediaError {
                                        id,
                                        message: message.clone(),
                                    },
                                };
                                send_msg(&t, &msg);
                            }
                        });
                    }
                    Ok(ClientMsg::FetchMedia {
                        id,
                        url,
                        height,
                        audio_only,
                        format_id,
                    }) => {
                        if !is_valid_uuid(&id) {
                            send_msg(
                                &tx,
                                &ServerMsg::Error {
                                    message: "invalid id".into(),
                                },
                            );
                            continue 'msg;
                        }
                        let ctx = MediaCtx {
                            db: Arc::clone(&db),
                            data_dir: Arc::clone(&data_dir),
                            registry: Arc::clone(&registry),
                            mirror_tx: mirror_tx.clone(),
                            label: addr.to_string(),
                        };
                        let req = MediaRequest {
                            id: id.clone(),
                            url,
                            height,
                            audio_only,
                            format_id,
                        };
                        if let Err(message) = start_media_fetch(ctx, req, Some(tx.clone())).await {
                            send_msg(&tx, &ServerMsg::MediaError { id, message });
                        }
                    }
                    Ok(ClientMsg::Auth { .. }) => {}
                    Err(e) => warn!("[{addr}] parse error: {e}: {text}"),
                }
            }
            Message::Close(_) => break,
            Message::Ping(data) => {
                let _ = tx.send(Message::Pong(data));
            }
            _ => {}
        }
    }

    registry.unregister(&client_id);
    // Spawned tasks (file serves, media fetches) may still hold sender clones; don't wait for them
    // (CON-4: a fetch can run for hours). Give the writer a moment to flush, then cut it off —
    // that closes both queues, so any remaining serve loop stops at its next send.
    drop((tx, bulk_tx));
    if timeout(WRITER_GRACE, &mut write_task).await.is_err() {
        write_task.abort();
    }
}

// ── H2: UUID validation tests ─────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tx_kicks_a_client_that_stops_reading() {
        // CON-3: a full control queue disconnects the client instead of buffering without bound.
        let (inner, _rx) = mpsc::channel::<Message>(2);
        let tx = Tx::new(inner);
        assert!(tx.send(Message::Text("1".into())));
        assert!(tx.send(Message::Text("2".into())));
        assert!(!tx.kick.is_cancelled());
        assert!(!tx.send(Message::Text("3".into())), "queue full");
        assert!(tx.kick.is_cancelled(), "client must be kicked");
    }

    #[test]
    fn tx_send_to_closed_connection_is_false_without_kick() {
        let (inner, rx) = mpsc::channel::<Message>(2);
        drop(rx);
        let tx = Tx::new(inner);
        assert!(!tx.send(Message::Text("x".into())));
        assert!(!tx.kick.is_cancelled());
    }

    #[test]
    fn format_scans_are_coalesced_per_url() {
        // RUST-9: the first requester starts the scan; later ones just wait for its result.
        let reg = ClientRegistry::new();
        let mk = || Tx::new(mpsc::channel::<Message>(4).0);
        assert!(reg.join_format_scan("https://y/1", mk(), "a".into()));
        assert!(!reg.join_format_scan("https://y/1", mk(), "b".into()));
        assert!(reg.join_format_scan("https://y/2", mk(), "c".into()));
        let waiters: Vec<String> = reg
            .finish_format_scan("https://y/1")
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(waiters, vec!["a", "b"]);
        // Finished → the next request starts a fresh scan.
        assert!(reg.join_format_scan("https://y/1", mk(), "d".into()));
    }

    #[tokio::test]
    async fn send_bulk_waits_for_room_and_fails_once_closed() {
        let (bulk, mut rx) = mpsc::channel::<Message>(1);
        let msg = ServerMsg::FileTransferComplete { id: "x".into() };
        send_bulk(&bulk, &msg).await.unwrap();
        // Queue full: the second send waits until the reader makes room.
        let b2 = bulk.clone();
        let m2 = msg.clone();
        let pending = tokio::spawn(async move { send_bulk(&b2, &m2).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pending.is_finished(), "must apply backpressure");
        rx.recv().await.unwrap();
        pending.await.unwrap().unwrap();
        // Reader gone → Err, so a serve loop stops (RUST-11).
        drop(rx);
        assert!(send_bulk(&bulk, &msg).await.is_err());
    }

    /// H2 — is_valid_uuid must accept proper UUIDs and reject path-traversal / arbitrary strings.
    /// The SyncMeta + PushItem + DeleteItem handlers all gate on this function before touching
    /// the DB or filesystem, so rejecting "../evil" prevents path traversal of the files/ dir.
    #[test]
    fn valid_uuid_accepted() {
        assert!(is_valid_uuid("550e8400-e29b-41d4-a716-446655440000"));
        // Uppercase also valid per RFC 4122
        assert!(is_valid_uuid("550E8400-E29B-41D4-A716-446655440000"));
    }

    #[test]
    fn path_traversal_id_rejected() {
        // Bug scenario (H2): a client-supplied id like "../evil" would escape the files/ dir
        // when constructing PathBuf::from(data_dir).join("files").join(id).
        // is_valid_uuid must return false for any non-UUID string.
        assert!(!is_valid_uuid("../evil"));
        assert!(!is_valid_uuid("../../etc/passwd"));
        assert!(!is_valid_uuid(""));
        assert!(!is_valid_uuid("not-a-uuid-at-all"));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716")); // truncated
    }

    #[test]
    fn sync_meta_with_non_uuid_id_not_stored() {
        // Simulate the SyncMeta handler path: upsert_item is ONLY called after is_valid_uuid
        // passes (in PushItem/DeleteItem; SyncMeta items skip individual UUID checks but the
        // SyncMeta path trusts client IDs to be UUIDs for file ops). The critical guard is on
        // PushItem and DeleteItem. Verify that a DB upsert of a non-UUID id does NOT cause a
        // path traversal: the UUID check must happen before any filesystem access.
        // This test verifies the guard function itself is sufficient.
        let evil_ids = ["../evil", "../../etc/passwd", "/abs/path", ""];
        for id in &evil_ids {
            assert!(
                !is_valid_uuid(id),
                "is_valid_uuid({id:?}) must return false to block path traversal"
            );
        }
    }

    // On reconnect the server sends SyncMeta, THEN an ItemDeleted for every tombstone, so a
    // reconnecting client purges deleted items before re-syncing. This exercises the DB logic
    // the session relies on (no live WebSocket needed).
    #[test]
    fn test_sync_meta_includes_tombstones_for_reconnect() {
        use crate::db::{Database, UpsertResult};
        use crate::protocol::Item;

        let db = Database::open(":memory:").unwrap();
        let x = Item {
            id: "X".to_string(),
            title: "to-delete".to_string(),
            content: "c".to_string(),
            item_type: "text".to_string(),
            mime_type: String::new(),
            is_pinned: false,
            created_at: 10,
            updated_at: 10,
            has_file: false,
            file_hash: String::new(),
            thumbnail_b64: String::new(),
        };
        db.upsert_item(&x).unwrap();
        db.delete_item("X").unwrap();

        // Server reconnect path: tombstone is listed so an ItemDeleted gets replayed.
        let tombstoned: Vec<String> = db
            .list_tombstones()
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(
            tombstoned.contains(&"X".to_string()),
            "reconnecting client must be told X was deleted"
        );

        // And a stale re-sync of X (same updated_at) must be dropped, not resurrected.
        assert_eq!(db.upsert_item(&x).unwrap(), UpsertResult::Unchanged);
        assert!(db.get_item("X").unwrap().is_none());
    }
}
