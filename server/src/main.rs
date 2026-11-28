mod auth;
mod config;
mod constants;
mod db;
mod hash;
mod media;
mod mirror;
mod protocol;
mod ratelimit;
mod session;
mod setup;
mod thumb;
mod tls;
mod upload;
mod web;
mod webapp;
mod ytdlp;

use tracing::{error, info, warn};

use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;

use config::Config;
use db::Database;
use ratelimit::RateLimiter;
use session::ClientRegistry;
use upload::UploadRegistry;

#[derive(Parser, Debug)]
#[command(name = "stash-server", about = "Stash sync server")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[arg(long, global = true, default_value = "stash-server.toml")]
    config: String,

    #[arg(long)]
    bind: Option<String>,
    #[arg(long)]
    password_hash: Option<String>,
    #[arg(long)]
    data_dir: Option<String>,

    #[command(flatten)]
    web: WebArgs,
}

/// Web UI options; override `web_bind` / `web_cert_path` / `web_key_path` from the config file.
#[derive(clap::Args, Debug, Default)]
struct WebArgs {
    /// Address for the web UI, e.g. 0.0.0.0:9877 (default 127.0.0.1:9877).
    #[arg(long, global = true, value_name = "ADDR")]
    web_bind: Option<String>,
    /// PEM certificate (full chain) for the web UI, e.g. from `tailscale cert` or Let's Encrypt.
    /// Re-read automatically when the file changes. Needs --web-key.
    #[arg(long, global = true, value_name = "PEM", requires = "web_key")]
    web_cert: Option<String>,
    /// PEM private key belonging to --web-cert.
    #[arg(long, global = true, value_name = "PEM", requires = "web_cert")]
    web_key: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    Run {
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        password_hash: Option<String>,
        #[arg(long)]
        data_dir: Option<String>,
    },
    SetPassword {
        #[arg(long)]
        password: String,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::SetPassword { password }) => cmd_set_password(&cli.config, &password),
        Some(Command::Run {
            bind,
            password_hash,
            data_dir,
        }) => {
            cmd_run(&cli.config, bind, password_hash, data_dir, cli.web).await;
        }
        None => {
            cmd_run(
                &cli.config,
                cli.bind,
                cli.password_hash,
                cli.data_dir,
                cli.web,
            )
            .await
        }
    }
}

fn cmd_set_password(config_path: &str, password: &str) {
    let mut cfg = if std::path::Path::new(config_path).exists() {
        Config::load(config_path).unwrap_or_default()
    } else {
        Config::default()
    };
    // The Docker entrypoint runs this on every start. If the password is unchanged and the SCRAM
    // verifier is intact, leave both alone: a new salt would make every device re-derive its key.
    let unchanged = cfg
        .password_hash
        .as_deref()
        .is_some_and(|h| auth::verify_hash(h, &config::sha256_hex(password)))
        && cfg
            .password_scram
            .as_deref()
            .and_then(auth::ScramVerifier::parse)
            .zip(cfg.password_hash.as_deref())
            .is_some_and(|(v, h)| v.matches_hash(h));
    if unchanged {
        info!("Password unchanged; '{}' left as is.", config_path);
        return;
    }
    if let Some(problem) = config::password_problem(password) {
        error!("{problem} Password not changed.");
        std::process::exit(2);
    }
    let (hash, scram) = config::hash_password_with_scram(password);
    cfg.password_hash = Some(hash);
    cfg.password_scram = Some(scram);
    match Config::save(config_path, &cfg) {
        Ok(_) => info!("Password hash saved to '{}'.", config_path),
        Err(e) => error!("Error saving config: {e}"),
    }
}

/// Expand a leading `~` / `~/…` in a path to `$HOME`. The shell does not tilde-expand `~` inside a
/// command argument like `--data-dir=~/stash-data` (only in variable assignments), so without this a
/// literal directory named `~` would be created. `~user` is not handled.
fn expand_tilde(path: &str) -> String {
    expand_tilde_with(path, std::env::var("HOME").ok().as_deref())
}

fn expand_tilde_with(path: &str, home: Option<&str>) -> String {
    match home {
        Some(h) if path == "~" => h.to_string(),
        Some(h) if path.starts_with("~/") => {
            format!("{}/{}", h.trim_end_matches('/'), &path[2..])
        }
        _ => path.to_string(),
    }
}

async fn cmd_run(
    config_path: &str,
    bind_override: Option<String>,
    hash_override: Option<String>,
    data_dir_override: Option<String>,
    web_args: WebArgs,
) {
    // First-run: if no valid config exists, open the setup wizard and block until done.
    setup::run_if_needed(config_path).await;

    let mut file_cfg = if std::path::Path::new(config_path).exists() {
        Config::load(config_path).unwrap_or_else(|e| {
            warn!("Config warning: {e}");
            Config::default()
        })
    } else {
        Config::default()
    };
    // Command-line options win over the config file.
    if let Some(b) = web_args.web_bind {
        file_cfg.web_bind = Some(b);
    }
    if let (Some(c), Some(k)) = (web_args.web_cert, web_args.web_key) {
        file_cfg.web_cert_path = Some(c);
        file_cfg.web_key_path = Some(k);
    }

    let bind = bind_override
        .or(file_cfg.bind)
        .unwrap_or_else(|| "0.0.0.0:9876".to_string());

    let hash_override_set = hash_override.is_some();
    let password_hash = hash_override.or(file_cfg.password_hash).unwrap_or_else(|| {
        error!("No password hash set. Run `stash-server set-password --password <pw>` first.");
        std::process::exit(1);
    });

    if config::is_legacy_hash(&password_hash) {
        error!(
            "Config uses a legacy SHA-256 password hash. Upgrade by running:\n  \
             stash-server --config {} set-password --password <your-password>",
            config_path
        );
        std::process::exit(1);
    }

    // Sync auth: SCRAM when a verifier exists (see auth.rs); legacy raw-hash logins for older
    // apps unless `allow_legacy_auth = false`. Only persist an upgraded verifier into the config
    // file if the hash came from it (not from --password-hash).
    let from_file = !hash_override_set;
    let allow_legacy = file_cfg.allow_legacy_auth.unwrap_or(true);
    let auth_store = auth::AuthStore::new(
        password_hash,
        if from_file {
            file_cfg.password_scram.as_deref()
        } else {
            None
        },
        allow_legacy,
        from_file.then(|| config_path.to_string()),
    );
    auth_store.set_session_epoch(file_cfg.session_epoch.unwrap_or(0));
    if !auth_store.has_scram() {
        info!(
            "sync auth: no SCRAM verifier yet — it is created on the first login from a device \
             (or run `stash-server set-password`)"
        );
    }
    if allow_legacy {
        info!(
            "sync auth: legacy (replayable) login still accepted for older apps; set \
             allow_legacy_auth = false in the config once all devices are updated"
        );
    }

    let data_dir = expand_tilde(
        &data_dir_override
            .or(file_cfg.data_dir)
            .unwrap_or_else(|| "./data".to_string()),
    );
    let max_file_size_mb = file_cfg.max_file_size_mb.unwrap_or(2048);
    let tombstone_retention_days = file_cfg
        .tombstone_retention_days
        .filter(|d| *d > 0)
        .unwrap_or(config::DEFAULT_TOMBSTONE_RETENTION_DAYS);
    let web_bind = file_cfg
        .web_bind
        .unwrap_or_else(|| "127.0.0.1:9877".to_string());

    std::fs::create_dir_all(&data_dir).expect("cannot create data dir");
    std::fs::create_dir_all(format!("{}/files", data_dir)).expect("cannot create files dir");

    let data_dir = Arc::new(data_dir);

    let db =
        Arc::new(Database::open(&format!("{}/stash.db", data_dir)).expect("cannot open database"));
    let registry = Arc::new(ClientRegistry::new());
    let upload_registry = Arc::new(UploadRegistry::new(&data_dir));
    let listener = TcpListener::bind(&bind).await.expect("cannot bind");
    thumb::spawn_backfill(Arc::clone(&db), Arc::clone(&data_dir));

    // Optional TLS for the sync WebSocket (wss://).
    let tls = match file_cfg.tls.as_ref().filter(|t| t.enabled) {
        Some(t) => {
            // Expand a leading ~ in user-supplied cert/key paths, same as data_dir.
            let cert_path = t.cert_path.as_deref().map(expand_tilde);
            let key_path = t.key_path.as_deref().map(expand_tilde);
            match tls::load(&data_dir, cert_path.as_deref(), key_path.as_deref()) {
                Ok(t) => Some(Arc::new(t)),
                Err(e) => {
                    error!("TLS enabled but failed to initialise: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        None => None,
    };

    // Mirror broadcast channel — sessions send events; mirror task forwards them to peer.
    let mirror_tx = mirror::new_channel();

    // Live mirror-connection status for the web UI (1 while the peer session is up).
    let mirror_connected = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mirror_configured = file_cfg.mirror.is_some();

    // Start mirror task if configured.
    if let Some(mirror_cfg) = file_cfg.mirror.clone() {
        mirror::spawn(
            mirror_cfg.host,
            mirror_cfg.password_hash,
            mirror_cfg.tls,
            mirror_cfg.fingerprint,
            Arc::clone(&db),
            Arc::clone(&registry),
            mirror_tx.clone(),
            Arc::clone(&data_dir),
            Arc::clone(&mirror_connected),
        );
    }

    // Prune old tombstones at startup, then every 24 hours. A tombstone is what stops a device that
    // was offline during a delete from re-uploading the item, so it must outlive any realistic
    // offline stretch (SYNC-4: the old 30 days let a phone back from a long trip resurrect
    // deletions). They are tiny rows, so default to a year; `tombstone_retention_days` tunes it.
    {
        let db = Arc::clone(&db);
        let days = tombstone_retention_days;
        tokio::spawn(async move {
            let retention_ms = i64::from(days) * 24 * 60 * 60 * 1_000;
            loop {
                match db.prune_tombstones(retention_ms) {
                    Ok(0) => info!("tombstone GC: nothing to prune"),
                    Ok(n) => info!("tombstone GC: pruned {n} tombstone(s) older than {days} days"),
                    Err(e) => warn!("tombstone GC error: {e}"),
                }
                tokio::time::sleep(tokio::time::Duration::from_secs(24 * 60 * 60)).await;
            }
        });
    }

    // yt-dlp breaks whenever YouTube changes its player code, so keep it fresh while the process
    // runs. The first attempt runs right away: it installs the server-managed copy in
    // <data_dir>/bin on first start (see ytdlp.rs). Disable with STASH_YTDLP_AUTOUPDATE=0, tune with
    // STASH_YTDLP_UPDATE_HOURS (default 24).
    ytdlp::init(&data_dir);
    let ytdlp_every = ytdlp::update_interval();
    ytdlp::log_startup_status(ytdlp_every.is_some());
    if let Some(every) = ytdlp_every {
        info!(
            "yt-dlp auto-update enabled: every {}h (STASH_YTDLP_AUTOUPDATE=0 disables)",
            every.as_secs() / 3600
        );
        tokio::spawn(async move {
            loop {
                ytdlp::run_update().await;
                tokio::time::sleep(every).await;
            }
        });
    }

    let scheme = if tls.is_some() { "wss" } else { "ws" };
    info!("stash-server listening on {scheme}://{bind}  (data: {data_dir}, max_file: {max_file_size_mb}MB)");
    if let Some(t) = &tls {
        info!(
            "TLS enabled — certificate SHA-256 fingerprint:\n    {}",
            t.fingerprint
        );
    }
    // SEC-5: the web UI takes the admin password; serve it over TLS when possible. A dedicated,
    // CA-issued web certificate (web_cert_path/web_key_path — needed to install the web app on a
    // phone) wins; otherwise the [tls] certificate is used, unless web_tls = false.
    let web_cert = match (&file_cfg.web_cert_path, &file_cfg.web_key_path) {
        (Some(c), Some(k)) => {
            let (c, k) = (expand_tilde(c), expand_tilde(k));
            match tls::ReloadingCert::load(&c, &k) {
                Ok(rc) => {
                    info!("web UI certificate: {c} (reloaded automatically when renewed)");
                    Some(rc)
                }
                Err(e) => {
                    error!("web UI certificate could not be loaded ({e:#}) — falling back");
                    None
                }
            }
        }
        (None, None) => None,
        _ => {
            warn!("set both web_cert_path and web_key_path to use a web UI certificate");
            None
        }
    };
    let web_acceptor = if let Some(rc) = &web_cert {
        let rc2 = Arc::clone(rc);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                match rc2.reload_if_changed() {
                    Ok(true) => info!("web UI certificate renewed — now serving {}", rc2.fingerprint()),
                    Ok(false) => {}
                    Err(e) => warn!("web UI certificate changed but could not be loaded ({e:#}); keeping the current one"),
                }
            }
        });
        Some(rc.acceptor())
    } else if file_cfg.web_tls.unwrap_or(true) {
        tls.as_ref().map(|t| t.acceptor.clone())
    } else {
        None
    };
    let web_scheme = if web_acceptor.is_some() {
        "https"
    } else {
        "http"
    };
    info!("web UI listening on {web_scheme}://{web_bind}  (--web-bind 0.0.0.0:9877, or web_bind in the config file, for LAN access)");
    let web_is_local = web_bind
        .parse::<std::net::SocketAddr>()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false);
    if web_acceptor.is_none() && !web_is_local {
        warn!(
            "web UI is reachable from the network over plain HTTP — the admin password and session \
             cookie can be sniffed. Enable [tls] (the web UI then uses HTTPS) or bind it to 127.0.0.1"
        );
    }

    // Shared credential store: the web UI updates it live on a password change.
    let auth_store: Arc<auth::AuthStore> = Arc::new(auth_store);

    // Shared rate limiter for both WS and web login.
    let rate_limiter = Arc::new(RateLimiter::new());

    // Spawn web UI server
    {
        let web_state = Arc::new(web::WebState {
            db: Arc::clone(&db),
            auth: Arc::clone(&auth_store),
            config_path: config_path.to_string(),
            data_dir: Arc::clone(&data_dir),
            registry: Arc::clone(&registry),
            mirror_tx: mirror_tx.clone(),
            mirror_connected: Arc::clone(&mirror_connected),
            mirror_configured,
            tls_fingerprint: tls.as_ref().map(|t| t.fingerprint.clone()),
            rate_limiter: Arc::clone(&rate_limiter),
            secure_cookies: web_acceptor.is_some(),
            hsts: web_cert.is_some(),
            share_token_hash: std::sync::RwLock::new(file_cfg.share_token_hash.clone()),
        });
        let web_addr: std::net::SocketAddr = web_bind.parse().unwrap_or_else(|_| {
            warn!("Invalid web_bind '{web_bind}', using 127.0.0.1:9877");
            "127.0.0.1:9877".parse().unwrap()
        });
        let app = web::router(web_state);
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(web_addr)
                .await
                .expect("cannot bind web UI listener");
            match web_acceptor {
                Some(acceptor) => web::serve_tls(listener, app, acceptor).await,
                None => axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .await
                .expect("web UI server error"),
            }
        });
    }

    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                error!("accept error: {e}");
                continue;
            }
        };
        let (db, registry, upload_registry, auth_store, data_dir, mirror_tx, tls, rate_limiter) = (
            Arc::clone(&db),
            Arc::clone(&registry),
            Arc::clone(&upload_registry),
            Arc::clone(&auth_store),
            Arc::clone(&data_dir),
            mirror_tx.clone(),
            tls.clone(),
            Arc::clone(&rate_limiter),
        );
        tokio::spawn(async move {
            let res = match tls {
                Some(tls) => match tls.acceptor.accept(stream).await {
                    Ok(tls_stream) => {
                        handle_connection(
                            tls_stream,
                            addr,
                            db,
                            registry,
                            upload_registry,
                            auth_store,
                            data_dir,
                            max_file_size_mb,
                            mirror_tx,
                            rate_limiter,
                        )
                        .await
                    }
                    Err(e) => {
                        error!("[{addr}] TLS handshake error: {e}");
                        return;
                    }
                },
                None => {
                    handle_connection(
                        stream,
                        addr,
                        db,
                        registry,
                        upload_registry,
                        auth_store,
                        data_dir,
                        max_file_size_mb,
                        mirror_tx,
                        rate_limiter,
                    )
                    .await
                }
            };
            if let Err(e) = res {
                error!("[{addr}] connection error: {e}");
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection<S>(
    stream: S,
    addr: SocketAddr,
    db: Arc<Database>,
    registry: Arc<ClientRegistry>,
    upload_registry: Arc<UploadRegistry>,
    auth_store: Arc<auth::AuthStore>,
    data_dir: Arc<String>,
    max_file_size_mb: u64,
    mirror_tx: mirror::MirrorTx,
    rate_limiter: Arc<RateLimiter>,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ws = accept_async(stream).await?;
    info!("[{addr}] connected");
    session::run(
        ws,
        addr,
        db,
        registry,
        upload_registry,
        auth_store,
        data_dir,
        max_file_size_mb,
        mirror_tx,
        rate_limiter,
    )
    .await;
    info!("[{addr}] disconnected");
    Ok(())
}

// ── Mirror file-sync integration tests ────────────────────────────────────────
//
// These spin up real loopback WebSocket servers wired exactly like production
// (session::run per connection, mirror::spawn for the outbound peer link) plus the
// real web router, then exercise web uploads and assert the file BYTES — not just the
// metadata — propagate between a mirror and its main server in both directions.
#[cfg(test)]
mod sync_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tower::ServiceExt; // oneshot

    /// One running server node: a WS server (session::run) + the web router, all sharing one DB,
    /// registry, upload registry, mirror channel and data dir — same wiring as main().
    struct Node {
        db: Arc<Database>,
        data_dir: Arc<String>,
        mirror_tx: mirror::MirrorTx,
        web: Arc<web::WebState>,
        ws_addr: std::net::SocketAddr,
        password_hash: String,
    }

    async fn start_node(tag: &str) -> Node {
        let base = std::env::temp_dir().join(format!(
            "stash_sync_{tag}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(base.join("files")).unwrap();
        std::fs::create_dir_all(base.join("uploads")).unwrap();
        let data_dir = Arc::new(base.to_string_lossy().to_string());

        let db = Arc::new(Database::open(&format!("{}/stash.db", data_dir)).unwrap());
        let registry = Arc::new(ClientRegistry::new());
        let upload_registry = Arc::new(UploadRegistry::new(&data_dir));
        // pw_lock holds the Argon2id hash (what the server stores and verifies against).
        // password_hash in the Node is the SHA-256 hex (what mirrors send during auth).
        // With a SCRAM verifier, so the mirror links in these tests authenticate via SCRAM.
        let (argon2, scram) = config::hash_password_with_scram("secret");
        let pw_lock: Arc<auth::AuthStore> =
            Arc::new(auth::AuthStore::new(argon2, Some(&scram), false, None));
        let password_hash = config::sha256_hex("secret");
        let mirror_tx = mirror::new_channel();
        let mirror_connected = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = listener.local_addr().unwrap();

        let rate_limiter = Arc::new(RateLimiter::new());

        // Accept loop running real sessions.
        {
            let (db, registry, upload_registry, pw_lock, data_dir, mirror_tx, rate_limiter) = (
                Arc::clone(&db),
                Arc::clone(&registry),
                Arc::clone(&upload_registry),
                Arc::clone(&pw_lock),
                Arc::clone(&data_dir),
                mirror_tx.clone(),
                Arc::clone(&rate_limiter),
            );
            tokio::spawn(async move {
                loop {
                    let Ok((stream, addr)) = listener.accept().await else {
                        break;
                    };
                    let (db, registry, upload_registry, pw_lock, data_dir, mirror_tx, rate_limiter) = (
                        Arc::clone(&db),
                        Arc::clone(&registry),
                        Arc::clone(&upload_registry),
                        Arc::clone(&pw_lock),
                        Arc::clone(&data_dir),
                        mirror_tx.clone(),
                        Arc::clone(&rate_limiter),
                    );
                    tokio::spawn(async move {
                        let _ = handle_connection(
                            stream,
                            addr,
                            db,
                            registry,
                            upload_registry,
                            pw_lock,
                            data_dir,
                            2048,
                            mirror_tx,
                            rate_limiter,
                        )
                        .await;
                    });
                }
            });
        }

        let web = Arc::new(web::WebState {
            db: Arc::clone(&db),
            auth: pw_lock,
            config_path: base.join("conf.toml").to_string_lossy().to_string(),
            data_dir: Arc::clone(&data_dir),
            registry,
            mirror_tx: mirror_tx.clone(),
            mirror_connected,
            mirror_configured: false,
            tls_fingerprint: None,
            rate_limiter,
            secure_cookies: false,
            hsts: false,
            share_token_hash: std::sync::RwLock::new(None),
        });

        Node {
            db,
            data_dir,
            mirror_tx,
            web,
            ws_addr,
            password_hash,
        }
    }

    /// Make this node mirror `peer` (outbound mirror::spawn connection, like a mirror→main link).
    fn link_mirror(node: &Node, peer: &Node) {
        mirror::spawn(
            peer.ws_addr.to_string(),
            peer.password_hash.clone(),
            false,
            None,
            Arc::clone(&node.db),
            Arc::clone(&node.web.registry),
            node.mirror_tx.clone(),
            Arc::clone(&node.data_dir),
            Arc::new(AtomicUsize::new(0)),
        );
    }

    async fn login_cookie(node: &Node) -> String {
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("password=secret"))
            .unwrap();
        let resp = web::router(Arc::clone(&node.web))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    /// Upload a file through the real web /api/upload multipart handler. Returns the new item id.
    async fn web_upload(
        node: &Node,
        cookie: &str,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> String {
        let boundary = "X-STASH-TEST-BOUNDARY";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header("cookie", cookie)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let resp = web::router(Arc::clone(&node.web))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "upload must succeed");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        v["id"].as_str().unwrap().to_string()
    }

    fn file_path(node: &Node, id: &str) -> PathBuf {
        PathBuf::from(node.data_dir.as_str()).join("files").join(id)
    }

    /// Poll until `cond` is true or the timeout elapses.
    async fn wait_until<F: Fn() -> bool>(cond: F, label: &str) {
        for _ in 0..100 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("timed out waiting for: {label}");
    }

    /// Fix 2 (mirror → main): a file uploaded via the web UI on a MIRROR must have its bytes
    /// pushed to the main server, not just its metadata.
    #[tokio::test]
    async fn web_upload_on_mirror_pushes_file_to_main() {
        let main = start_node("main_a").await;
        let mirror = start_node("mirror_a").await;
        link_mirror(&mirror, &main);
        // Give the mirror time to connect + finish the initial handshake.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let cookie = login_cookie(&mirror).await;
        let bytes = vec![0xABu8; 700 * 1024]; // > CHUNK_SIZE so multiple chunks are exercised
        let id = web_upload(
            &mirror,
            &cookie,
            "photo.bin",
            "application/octet-stream",
            &bytes,
        )
        .await;

        // Bytes must land on main and match.
        let main_path = file_path(&main, &id);
        wait_until(|| main_path.exists(), "file present on main").await;
        let got = std::fs::read(&main_path).unwrap();
        assert_eq!(got, bytes, "main server's file bytes must match the upload");
        // And main must mark has_file=true once verified.
        wait_until(
            || matches!(main.db.get_item(&id), Ok(Some(it)) if it.has_file),
            "main marks has_file=true",
        )
        .await;
    }

    /// Fix 2 (main → mirror): a file uploaded via the web UI on the MAIN server must sync to mirrors.
    #[tokio::test]
    async fn web_upload_on_main_syncs_to_mirror() {
        let main = start_node("main_b").await;
        let mirror = start_node("mirror_b").await;
        link_mirror(&mirror, &main);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let cookie = login_cookie(&main).await;
        let bytes = vec![0x5Au8; 500 * 1024];
        let id = web_upload(
            &main,
            &cookie,
            "doc.bin",
            "application/octet-stream",
            &bytes,
        )
        .await;

        let mirror_path = file_path(&mirror, &id);
        wait_until(|| mirror_path.exists(), "file present on mirror").await;
        let got = std::fs::read(&mirror_path).unwrap();
        assert_eq!(got, bytes, "mirror's file bytes must match the upload");
    }

    /// Fix 3: a small .txt upload becomes an inline text item (content = the text, no file on disk),
    /// and that text syncs to the peer.
    #[tokio::test]
    async fn web_upload_small_text_is_inline_and_syncs() {
        let main = start_node("main_c").await;
        let mirror = start_node("mirror_c").await;
        link_mirror(&mirror, &main);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let cookie = login_cookie(&mirror).await;
        let text = "First line is the title\nsecond line\nthird";
        let id = web_upload(&mirror, &cookie, "note.txt", "text/plain", text.as_bytes()).await;

        // On the mirror: text item, content holds the text, title is the first line, no file stored.
        let item = mirror.db.get_item(&id).unwrap().unwrap();
        assert_eq!(item.item_type, "text");
        assert_eq!(item.content, text);
        assert_eq!(item.title, "First line is the title");
        assert!(!item.has_file, "small text item must not store a file");
        assert!(
            !file_path(&mirror, &id).exists(),
            "no file should be written for inline text"
        );

        // The text item must sync to main with its content intact.
        wait_until(
            || matches!(main.db.get_item(&id), Ok(Some(it)) if it.content == text && it.item_type == "text"),
            "text item synced to main",
        ).await;
    }

    /// Fix 3 (boundary): a .txt larger than 64 KB is stored as a document file, not inline.
    #[tokio::test]
    async fn web_upload_large_text_is_document_with_file() {
        let main = start_node("main_d").await;
        let cookie = login_cookie(&main).await;
        let big = "x".repeat(70 * 1024); // > 64 KB
        let id = web_upload(&main, &cookie, "big.txt", "text/plain", big.as_bytes()).await;

        let item = main.db.get_item(&id).unwrap().unwrap();
        assert_ne!(
            item.item_type, "text",
            "large text file must not be an inline text item"
        );
        assert!(item.has_file, "large text file must be stored on disk");
        assert!(
            file_path(&main, &id).exists(),
            "large text file must exist on disk"
        );
    }
}

#[cfg(test)]
mod tilde_tests {
    use super::expand_tilde_with;

    #[test]
    fn expands_leading_tilde() {
        assert_eq!(expand_tilde_with("~", Some("/home/sam")), "/home/sam");
        assert_eq!(
            expand_tilde_with("~/stash-data", Some("/home/sam")),
            "/home/sam/stash-data"
        );
        // Trailing slash on HOME must not double up.
        assert_eq!(expand_tilde_with("~/x", Some("/home/sam/")), "/home/sam/x");
    }

    #[test]
    fn leaves_other_paths_untouched() {
        assert_eq!(
            expand_tilde_with("/abs/path", Some("/home/sam")),
            "/abs/path"
        );
        assert_eq!(expand_tilde_with("./data", Some("/home/sam")), "./data");
        // ~user is not handled — left as-is.
        assert_eq!(expand_tilde_with("~bob/x", Some("/home/sam")), "~bob/x");
        // No HOME → leave the tilde alone rather than guess.
        assert_eq!(expand_tilde_with("~/x", None), "~/x");
    }
}
