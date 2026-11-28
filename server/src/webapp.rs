//! Endpoints that make the web UI usable as an installable web app (PWA) on phones:
//! creating/editing notes and links, the share target ("send to Stash"), a share token for the
//! iOS Shortcut, server-side media fetches, and the PWA assets (manifest, service worker, icons).
//! See PWA_PLAN.md for the design.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use rand_core::{OsRng, RngCore};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::Config;
use crate::db::UpsertResult;
use crate::protocol::{Item, ServerMsg};
use crate::session::is_valid_uuid;
use crate::web::{ingest_file_field, is_authed, WebState};

static MANIFEST: &str = include_str!("../templates/manifest.webmanifest");
static SERVICE_WORKER: &str = include_str!("../templates/sw.js");
static ICON_192: &[u8] = include_bytes!("../templates/icons/icon-192.png");
static ICON_512: &[u8] = include_bytes!("../templates/icons/icon-512.png");
static ICON_MASKABLE: &[u8] = include_bytes!("../templates/icons/maskable-512.png");
static ICON_APPLE: &[u8] = include_bytes!("../templates/icons/apple-touch-icon.png");

/// Max size of a share request (files included) — same cap as the upload endpoint.
const SHARE_BODY_LIMIT: usize = 2 * 1024 * 1024 * 1024;
const TOKEN_PREFIX: &str = "stash_";

/// Routes added to the web UI router. `/api/items` (POST) and `/api/items/:id` (PATCH) are wired in
/// web::router next to their GET/DELETE siblings, since axum can't merge two routers on one path.
pub fn routes() -> Router<Arc<WebState>> {
    Router::new()
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(service_worker))
        .route("/icons/:name", get(icon))
        .route("/api/items/:id/fetch-media", post(fetch_media))
        .route("/api/media/status", get(media_status))
        .route(
            "/share",
            post(share_form).layer(DefaultBodyLimit::max(SHARE_BODY_LIMIT)),
        )
        .route(
            "/api/share",
            post(share_api).layer(DefaultBodyLimit::max(SHARE_BODY_LIMIT)),
        )
        .route(
            "/api/share-token",
            get(token_status).post(token_create).delete(token_revoke),
        )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// A handler error: status + message, turned into a JSON response by [`json_err`].
type ApiErr = (StatusCode, String);

fn api_err(code: StatusCode, msg: impl Into<String>) -> ApiErr {
    (code, msg.into())
}

fn json_err(code: StatusCode, msg: impl Into<String>) -> Response {
    (
        code,
        Json(serde_json::json!({"ok": false, "error": msg.into()})),
    )
        .into_response()
}

// ── PWA assets ─────────────────────────────────────────────────────────────────

async fn manifest() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        MANIFEST,
    )
}

async fn service_worker() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            // Always revalidate, so an updated worker is picked up on the next visit.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SERVICE_WORKER,
    )
}

async fn icon(Path(name): Path<String>) -> Response {
    let bytes = match name.as_str() {
        "icon-192.png" => ICON_192,
        "icon-512.png" => ICON_512,
        "maskable-512.png" => ICON_MASKABLE,
        "apple-touch-icon.png" => ICON_APPLE,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}

// ── Notes and links ────────────────────────────────────────────────────────────

/// True for a bare http(s) URL (no whitespace) — what a link item's content must be.
fn is_link_content(s: &str) -> bool {
    let s = s.trim();
    (s.starts_with("http://") || s.starts_with("https://")) && !s.chars().any(char::is_whitespace)
}

/// The first http(s) URL inside free text ("Look at this https://… !"), trimmed of trailing
/// punctuation. Android apps often share a link as text with the URL embedded.
fn first_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        .map(|w| {
            w.trim_end_matches(|c: char| ".,;:!?)]}>\"'".contains(c))
                .to_string()
        })
        .filter(|u| u.len() > "https://".len())
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().chars().take(60).collect())
        .unwrap_or_default()
}

/// Insert or update an item and tell the other clients and the mirror about it.
fn publish(state: &WebState, item: &Item) -> Result<UpsertResult, StatusCode> {
    let r = state.db.upsert_item(item).map_err(|e| {
        warn!("web app: db upsert failed for {}: {e}", item.id);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    if matches!(r, UpsertResult::Inserted | UpsertResult::Updated) {
        let _ = state
            .mirror_tx
            .send(crate::mirror::MirrorEvent::ItemUpserted(item.clone()));
        state
            .registry
            .broadcast_all(&ServerMsg::ItemAdded { item: item.clone() });
    }
    Ok(r)
}

/// Outcome of creating a note/link.
enum Created {
    New(Item),
    /// The id already existed (a retried request) — nothing changed.
    Existed(String),
    /// The id was deleted meanwhile (tombstoned) — not recreated.
    Dropped(String),
}

/// Create a note or link. `kind` forces "text"/"link"; otherwise a bare URL becomes a link.
fn create_note_or_link(
    state: &WebState,
    id: Option<String>,
    content: &str,
    title: &str,
    kind: Option<&str>,
    created_at: Option<i64>,
) -> Result<Created, ApiErr> {
    let content = content.trim();
    if content.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty content".to_string()));
    }
    let kind = match kind {
        Some("link") | Some("text") => kind.unwrap(),
        Some(_) => {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "type must be text or link",
            ))
        }
        None if is_link_content(content) => "link",
        None => "text",
    };
    if kind == "link" && !is_link_content(content) {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "a link must be an http(s) URL",
        ));
    }
    let id = match id {
        Some(id) if is_valid_uuid(&id) => id,
        Some(_) => return Err((StatusCode::BAD_REQUEST, "invalid id".to_string())),
        None => uuid::Uuid::new_v4().to_string(),
    };
    if let Ok(Some(_)) = state.db.get_item(&id) {
        return Ok(Created::Existed(id));
    }
    let now = now_ms();
    // A client-supplied time (an item created offline) is kept, but never in the future.
    let created = created_at.filter(|t| *t > 0).map_or(now, |t| t.min(now));
    let title = title.trim();
    let item = Item {
        id: id.clone(),
        title: if !title.is_empty() || kind == "link" {
            title.chars().take(500).collect()
        } else {
            first_line(content)
        },
        content: content.to_string(),
        item_type: kind.to_string(),
        mime_type: "text/plain".to_string(),
        is_pinned: false,
        created_at: created,
        updated_at: created,
        has_file: false,
        file_hash: String::new(),
        thumbnail_b64: String::new(),
    };
    match publish(state, &item) {
        Ok(UpsertResult::Unchanged) => Ok(Created::Dropped(id)),
        Ok(_) => Ok(Created::New(item)),
        Err(code) => Err((code, "could not save item".to_string())),
    }
}

#[derive(Deserialize)]
pub struct CreateReq {
    id: Option<String>,
    content: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    created_at: Option<i64>,
}

/// `POST /api/items` — create a note or link. Idempotent when the client supplies the `id`.
pub async fn create_item(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(req): Json<CreateReq>,
) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match create_note_or_link(
        &state,
        req.id,
        &req.content,
        &req.title,
        req.kind.as_deref(),
        req.created_at,
    ) {
        Ok(Created::New(item)) => {
            info!("[web] {} created: {}", item.item_type, item.id);
            Json(serde_json::json!({"ok": true, "id": item.id})).into_response()
        }
        Ok(Created::Existed(id)) => {
            Json(serde_json::json!({"ok": true, "id": id, "existed": true})).into_response()
        }
        Ok(Created::Dropped(id)) => {
            Json(serde_json::json!({"ok": true, "id": id, "dropped": true})).into_response()
        }
        Err((code, msg)) => json_err(code, msg),
    }
}

#[derive(Deserialize)]
pub struct PatchReq {
    title: Option<String>,
    content: Option<String>,
    is_pinned: Option<bool>,
    /// When the edit was made (epoch ms) — an edit queued offline keeps its real time, so it
    /// loses to a newer edit made elsewhere meanwhile (last writer wins, like the apps).
    updated_at: Option<i64>,
}

/// `PATCH /api/items/:id` — edit title/content/pin.
pub async fn patch_item(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<PatchReq>,
) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !is_valid_uuid(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid id");
    }
    let mut item = match state.db.get_item(&id) {
        Ok(Some(it)) => it,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "no such item"),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if let Some(t) = req.title {
        item.title = t.trim().chars().take(500).collect();
    }
    if let Some(c) = req.content {
        // Only notes and links carry their content; a file item's content is its filename.
        if item.item_type == "text" || item.item_type == "link" {
            if item.item_type == "link" && !is_link_content(&c) {
                return json_err(StatusCode::BAD_REQUEST, "a link must be an http(s) URL");
            }
            if c.trim().is_empty() {
                return json_err(StatusCode::BAD_REQUEST, "empty content");
            }
            item.content = c.trim().to_string();
        }
    }
    if let Some(p) = req.is_pinned {
        item.is_pinned = p;
    }
    let now = now_ms();
    item.updated_at = match req.updated_at {
        Some(t) if t > 0 => t.min(now),
        // Without a client time, make sure the edit is newer than the stored version.
        _ => now.max(item.updated_at + 1),
    };
    match publish(&state, &item) {
        Ok(UpsertResult::Unchanged) => {
            Json(serde_json::json!({"ok": true, "applied": false})).into_response()
        }
        Ok(_) => Json(serde_json::json!({"ok": true, "applied": true})).into_response(),
        Err(code) => json_err(code, "could not save item"),
    }
}

// ── Share target / share API ───────────────────────────────────────────────────

/// Turn a share (multipart `title`, `text`, `url`, and `files`/`file` parts) into items. Files are
/// stored as they stream in; the text fields become one link (if there is a URL) or one note.
async fn ingest_share(state: &WebState, mut multipart: Multipart) -> Result<Vec<Item>, ApiErr> {
    let (mut title, mut text, mut url) = (String::new(), String::new(), String::new());
    let mut items: Vec<Item> = Vec::new();
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return Err(api_err(StatusCode::BAD_REQUEST, format!("bad share: {e}"))),
        };
        match field.name().unwrap_or("") {
            "title" => title = field.text().await.unwrap_or_default(),
            "text" => text = field.text().await.unwrap_or_default(),
            "url" => url = field.text().await.unwrap_or_default(),
            "files" | "file" => {
                let id = uuid::Uuid::new_v4().to_string();
                match ingest_file_field(state, &mut field, id, "", None).await {
                    Ok(item) => items.push(item),
                    // A share can include an empty placeholder part; skip it.
                    Err((StatusCode::BAD_REQUEST, m)) if m == "empty file" => {}
                    Err(e) => return Err(e),
                }
            }
            _ => {}
        }
    }

    let link = Some(url.trim().to_string())
        .filter(|u| is_link_content(u))
        .or_else(|| first_url(&text));
    let made = if let Some(u) = link {
        // The rest of the text (often the page title) becomes the link's title/comment.
        let rest = text.replace(&u, "");
        let t = if title.trim().is_empty() {
            first_line(&rest)
        } else {
            title.clone()
        };
        Some(create_note_or_link(state, None, &u, &t, Some("link"), None))
    } else if !text.trim().is_empty() {
        Some(create_note_or_link(
            state,
            None,
            &text,
            &title,
            Some("text"),
            None,
        ))
    } else if items.is_empty() && !title.trim().is_empty() {
        Some(create_note_or_link(
            state,
            None,
            &title,
            "",
            Some("text"),
            None,
        ))
    } else {
        None
    }
    .transpose()?;
    if let Some(Created::New(item)) = made {
        items.push(item);
    }
    Ok(items)
}

/// `POST /share` — the manifest's share target when no service worker is handling it (the worker
/// normally intercepts it so sharing works offline). Browser form post → redirect back to the app.
async fn share_form(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    if !is_authed(&headers, &state.auth) {
        return Redirect::to("/?share=login").into_response();
    }
    match ingest_share(&state, multipart).await {
        Ok(items) => {
            info!("[web] share target: {} item(s) saved", items.len());
            Redirect::to(&format!("/?share=ok&n={}", items.len())).into_response()
        }
        Err(_) => Redirect::to("/?share=error").into_response(),
    }
}

/// `POST /api/share` — the same, for scripts and the iOS Shortcut: session cookie or
/// `Authorization: Bearer <share token>`. JSON response.
async fn share_api(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    multipart: Multipart,
) -> Response {
    if !is_authed(&headers, &state.auth) && !share_token_ok(&state, &headers, peer) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match ingest_share(&state, multipart).await {
        Ok(items) => {
            info!("[web] share api: {} item(s) saved", items.len());
            let list: Vec<_> = items
                .iter()
                .map(|i| serde_json::json!({"id": i.id, "type": i.item_type}))
                .collect();
            Json(serde_json::json!({"ok": true, "items": list})).into_response()
        }
        Err((code, msg)) => json_err(code, msg),
    }
}

// ── Share token ────────────────────────────────────────────────────────────────

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Check `Authorization: Bearer <token>` against the stored hash. Failures count toward the same
/// per-IP lockout as password logins (the token is 256-bit random, so this is belt and braces).
fn share_token_ok(
    state: &WebState,
    headers: &HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> bool {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
    else {
        return false;
    };
    let ip = peer
        .map(|c| c.0.ip())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    if !state.rate_limiter.check(ip) {
        return false;
    }
    let stored = state
        .share_token_hash
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let ok = stored.is_some_and(|h| {
        let got = sha256_hex(presented);
        // Constant-time comparison of the two hex digests.
        got.len() == h.len()
            && got
                .bytes()
                .zip(h.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    });
    if ok {
        state.rate_limiter.record_success(ip);
    } else {
        state.rate_limiter.record_failure(ip);
    }
    ok
}

fn save_token_hash(state: &WebState, hash: Option<String>) -> Result<(), ApiErr> {
    let mut cfg = Config::load(&state.config_path).unwrap_or_default();
    cfg.share_token_hash = hash.clone();
    Config::save(&state.config_path, &cfg).map_err(|e| {
        warn!("web app: could not save share token: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not save config".to_string(),
        )
    })?;
    *state
        .share_token_hash
        .write()
        .unwrap_or_else(|e| e.into_inner()) = hash;
    Ok(())
}

async fn token_status(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let exists = state
        .share_token_hash
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    Json(serde_json::json!({"exists": exists})).into_response()
}

/// Create (or replace) the share token. The token itself is returned only here; the server keeps
/// just its hash.
async fn token_create(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let token = format!("{TOKEN_PREFIX}{}", hex::encode(raw));
    if let Err((code, msg)) = save_token_hash(&state, Some(sha256_hex(&token))) {
        return json_err(code, msg);
    }
    info!("[web] share token created");
    Json(serde_json::json!({"ok": true, "token": token})).into_response()
}

async fn token_revoke(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Err((code, msg)) = save_token_hash(&state, None) {
        return json_err(code, msg);
    }
    info!("[web] share token revoked");
    Json(serde_json::json!({"ok": true})).into_response()
}

// ── Server-side media fetch from the web app ───────────────────────────────────

#[derive(Deserialize, Default)]
struct FetchReq {
    height: Option<u32>,
    #[serde(default)]
    audio_only: bool,
}

/// `POST /api/items/:id/fetch-media` — start a server-side yt-dlp download for a link (the same
/// path the Android app uses). Progress: poll `/api/media/status`; the item's `has_file` flips
/// when the media is stored.
async fn fetch_media(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<FetchReq>>,
) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !is_valid_uuid(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid id");
    }
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let url = match state.db.get_item(&id) {
        Ok(Some(it)) if it.item_type == "link" => it.content,
        Ok(_) => return json_err(StatusCode::BAD_REQUEST, "not a link"),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let ctx = crate::session::MediaCtx {
        db: Arc::clone(&state.db),
        data_dir: Arc::clone(&state.data_dir),
        registry: Arc::clone(&state.registry),
        mirror_tx: state.mirror_tx.clone(),
        label: "web".into(),
    };
    let media_req = crate::session::MediaRequest {
        id,
        url,
        height: req.height,
        audio_only: req.audio_only,
        format_id: None,
    };
    match crate::session::start_media_fetch(ctx, media_req, None).await {
        Ok(()) => (StatusCode::ACCEPTED, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(m) if m == crate::media::UNSUPPORTED_MSG => {
            json_err(StatusCode::SERVICE_UNAVAILABLE, m)
        }
        Err(m) => json_err(StatusCode::BAD_REQUEST, m),
    }
}

/// `GET /api/media/status` — ids with a fetch running, and the last error per id.
async fn media_status(State(state): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if !is_authed(&headers, &state.auth) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(serde_json::json!({
        "fetching": state.registry.active_fetches(),
        "errors": state.registry.fetch_errors(),
        "supported": crate::media::availability().is_ok(),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn state(dir: &std::path::Path) -> Arc<WebState> {
        std::fs::create_dir_all(dir.join("files")).unwrap();
        let cfg = dir.join("conf.toml").to_string_lossy().to_string();
        std::fs::write(&cfg, "").unwrap();
        Arc::new(WebState {
            db: Arc::new(crate::db::Database::open(":memory:").unwrap()),
            auth: Arc::new(crate::auth::AuthStore::new(
                crate::config::hash_password("pw"),
                None,
                true,
                None,
            )),
            config_path: cfg,
            data_dir: Arc::new(dir.to_string_lossy().to_string()),
            registry: Arc::new(crate::session::ClientRegistry::new()),
            mirror_tx: crate::mirror::new_channel(),
            mirror_connected: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            mirror_configured: false,
            tls_fingerprint: None,
            rate_limiter: Arc::new(crate::ratelimit::RateLimiter::new()),
            secure_cookies: false,
            hsts: false,
            share_token_hash: std::sync::RwLock::new(None),
        })
    }

    fn tmpdir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("stash-webapp-{}", uuid::Uuid::new_v4()))
    }

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8_lossy(&body).to_string())
    }

    async fn cookie(app: &Router) -> String {
        let (st, h, _) = send(
            app,
            Request::post("/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("password=pw"))
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        h.get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    fn json_req(method: &str, uri: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("cookie", cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// (name, filename+mime or None for a text field, value)
    /// A multipart part: (field name, Some((filename, mime)) for a file, value).
    type Part<'a> = (&'a str, Option<(&'a str, &'a str)>, &'a [u8]);

    fn multipart(parts: &[Part]) -> (String, Vec<u8>) {
        let b = "XBOUNDARYX";
        let mut body = Vec::new();
        for (name, file, val) in parts {
            body.extend_from_slice(format!("--{b}\r\n").as_bytes());
            match file {
                Some((fname, mime)) => body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{fname}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
                ),
                None => body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            body.extend_from_slice(val);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{b}--\r\n").as_bytes());
        (format!("multipart/form-data; boundary={b}"), body)
    }

    fn items_of(st: &WebState) -> Vec<Item> {
        st.db.list_items().unwrap()
    }

    #[tokio::test]
    async fn create_note_and_link_idempotently() {
        let dir = tmpdir();
        let st = state(&dir);
        let app = crate::web::router(Arc::clone(&st));
        let c = cookie(&app).await;

        let (s, _, _) = send(
            &app,
            json_req("POST", "/api/items", "", serde_json::json!({"content":"x"})),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        let id = uuid::Uuid::new_v4().to_string();
        let body =
            serde_json::json!({"id": id, "content": "  https://example.com/a  ", "title": "Ex"});
        let (s, _, b) = send(&app, json_req("POST", "/api/items", &c, body.clone())).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        // Retried request (lost response) → no duplicate.
        let (_, _, b2) = send(&app, json_req("POST", "/api/items", &c, body)).await;
        assert!(b2.contains("\"existed\":true"), "{b2}");
        let (_, _, _) = send(
            &app,
            json_req(
                "POST",
                "/api/items",
                &c,
                serde_json::json!({"content":"Groceries\nmilk"}),
            ),
        )
        .await;

        let all = items_of(&st);
        assert_eq!(all.len(), 2);
        let link = all.iter().find(|i| i.id == id).unwrap();
        assert_eq!(
            (
                link.item_type.as_str(),
                link.content.as_str(),
                link.title.as_str()
            ),
            ("link", "https://example.com/a", "Ex")
        );
        let note = all.iter().find(|i| i.item_type == "text").unwrap();
        assert_eq!(note.title, "Groceries");

        // A forced link must be http(s).
        let (s, _, _) = send(
            &app,
            json_req(
                "POST",
                "/api/items",
                &c,
                serde_json::json!({"content":"javascript:alert(1)","type":"link"}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_edits_pin_and_last_writer_wins() {
        let dir = tmpdir();
        let st = state(&dir);
        let app = crate::web::router(Arc::clone(&st));
        let c = cookie(&app).await;
        let id = uuid::Uuid::new_v4().to_string();
        send(
            &app,
            json_req(
                "POST",
                "/api/items",
                &c,
                serde_json::json!({"id": id, "content":"note", "created_at": 1000}),
            ),
        )
        .await;

        let (s, _, b) = send(
            &app,
            json_req(
                "PATCH",
                &format!("/api/items/{id}"),
                &c,
                serde_json::json!({"title":"T","is_pinned":true,"updated_at":5000}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains("\"applied\":true"));
        // An older offline edit loses.
        let (_, _, b) = send(
            &app,
            json_req(
                "PATCH",
                &format!("/api/items/{id}"),
                &c,
                serde_json::json!({"title":"stale","updated_at":3000}),
            ),
        )
        .await;
        assert!(b.contains("\"applied\":false"), "{b}");
        let it = st.db.get_item(&id).unwrap().unwrap();
        assert_eq!((it.title.as_str(), it.is_pinned), ("T", true));
        // Without a client time the edit always applies.
        send(
            &app,
            json_req(
                "PATCH",
                &format!("/api/items/{id}"),
                &c,
                serde_json::json!({"content":"new body"}),
            ),
        )
        .await;
        assert_eq!(st.db.get_item(&id).unwrap().unwrap().content, "new body");
        let (s, _, _) = send(
            &app,
            json_req(
                "PATCH",
                &format!("/api/items/{}", uuid::Uuid::new_v4()),
                &c,
                serde_json::json!({"title":"x"}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_with_client_id_is_idempotent() {
        let dir = tmpdir();
        let st = state(&dir);
        let app = crate::web::router(Arc::clone(&st));
        let c = cookie(&app).await;
        let id = uuid::Uuid::new_v4().to_string();
        let parts: Vec<Part> = vec![
            ("id", None, id.as_bytes()),
            ("file", Some(("pic.png", "image/png")), b"\x89PNGfake"),
        ];
        for _ in 0..2 {
            let (ct, body) = multipart(&parts);
            let (s, _, b) = send(
                &app,
                Request::post("/api/upload")
                    .header("content-type", ct)
                    .header("cookie", &c)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{b}");
        }
        let all = items_of(&st);
        assert_eq!(all.len(), 1);
        assert_eq!(
            (
                all[0].id.as_str(),
                all[0].item_type.as_str(),
                all[0].has_file
            ),
            (id.as_str(), "image", true)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn share_target_and_share_token() {
        let dir = tmpdir();
        let st = state(&dir);
        let app = crate::web::router(Arc::clone(&st));
        let c = cookie(&app).await;

        // Browser share target: an Android-style share (URL inside text) + a file.
        let (ct, body) = multipart(&[
            ("title", None, b""),
            ("text", None, b"Great talk https://youtu.be/xyz"),
            (
                "files",
                Some(("doc.pdf", "application/pdf")),
                b"%PDF-1.4 fake",
            ),
        ]);
        let (s, h, _) = send(
            &app,
            Request::post("/share")
                .header("content-type", ct.clone())
                .header("cookie", &c)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::SEE_OTHER);
        assert_eq!(h.get(header::LOCATION).unwrap(), "/?share=ok&n=2");
        let all = items_of(&st);
        let link = all.iter().find(|i| i.item_type == "link").unwrap();
        assert_eq!(
            (link.content.as_str(), link.title.as_str()),
            ("https://youtu.be/xyz", "Great talk")
        );
        assert!(all.iter().any(|i| i.item_type == "document" && i.has_file));

        // Not signed in → back to the app with a hint, nothing stored.
        let (s, h, _) = send(
            &app,
            Request::post("/share")
                .header("content-type", ct.clone())
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::SEE_OTHER);
        assert_eq!(h.get(header::LOCATION).unwrap(), "/?share=login");

        // Share token for the iOS Shortcut.
        let (s, _, b) = send(
            &app,
            Request::post("/api/share-token")
                .header("cookie", &c)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let token = serde_json::from_str::<serde_json::Value>(&b).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(token.starts_with("stash_"));
        // Only the hash is stored, in memory and in the config file.
        let saved = Config::load(&st.config_path)
            .unwrap()
            .share_token_hash
            .unwrap();
        assert_eq!(saved, sha256_hex(&token));
        assert!(!std::fs::read_to_string(&st.config_path)
            .unwrap()
            .contains(&token));

        let (ct2, body2) = multipart(&[("text", None, b"a note from a shortcut")]);
        let bearer = format!("Bearer {token}");
        let (s, _, b) = send(
            &app,
            Request::post("/api/share")
                .header("content-type", ct2.clone())
                .header("authorization", &bearer)
                .body(Body::from(body2.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(b.contains("\"type\":\"text\""));
        // The token can only add: reading items with it is refused.
        let (s, _, _) = send(
            &app,
            Request::get("/api/items")
                .header("authorization", &bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        // Wrong token, then revoked token → 401.
        let (s, _, _) = send(
            &app,
            Request::post("/api/share")
                .header("content-type", ct2.clone())
                .header("authorization", "Bearer stash_nope")
                .body(Body::from(body2.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        send(
            &app,
            Request::delete("/api/share-token")
                .header("cookie", &c)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let (s, _, _) = send(
            &app,
            Request::post("/api/share")
                .header("content-type", ct2)
                .header("authorization", &bearer)
                .body(Body::from(body2))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pwa_assets_are_served() {
        let dir = tmpdir();
        let app = crate::web::router(state(&dir));
        let (s, h, b) = send(
            &app,
            Request::get("/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            h.get(header::CONTENT_TYPE).unwrap(),
            "application/manifest+json"
        );
        let m: serde_json::Value = serde_json::from_str(&b).expect("manifest must be valid JSON");
        assert_eq!(m["share_target"]["action"], "/share");
        assert_eq!(m["display"], "standalone");
        for icon in m["icons"].as_array().unwrap() {
            let (s, h, _) = send(
                &app,
                Request::get(icon["src"].as_str().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(h.get(header::CONTENT_TYPE).unwrap(), "image/png");
        }
        let (s, h, b) = send(&app, Request::get("/sw.js").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert!(b.contains("handleShare"));
        let (s, _, _) = send(
            &app,
            Request::get("/icons/../conf.toml")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_ne!(s, StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fetch_media_validates_and_status_reports() {
        let dir = tmpdir();
        let st = state(&dir);
        let app = crate::web::router(Arc::clone(&st));
        let c = cookie(&app).await;
        let id = uuid::Uuid::new_v4().to_string();
        send(
            &app,
            json_req(
                "POST",
                "/api/items",
                &c,
                serde_json::json!({"id": id, "content":"just text"}),
            ),
        )
        .await;
        let (s, _, _) = send(
            &app,
            json_req(
                "POST",
                &format!("/api/items/{id}/fetch-media"),
                &c,
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "a note can't have media fetched"
        );
        let (s, _, b) = send(
            &app,
            Request::get("/api/media/status")
                .header("cookie", &c)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert!(v["fetching"].is_array() && v["errors"].is_object() && v["supported"].is_boolean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn url_detection() {
        assert!(is_link_content("https://example.com/a?b=c"));
        assert!(is_link_content("  http://x.y  "));
        assert!(!is_link_content("https://example.com and more"));
        assert!(!is_link_content("javascript:alert(1)"));
        assert_eq!(
            first_url("Watch this: https://youtu.be/abc). Great!").as_deref(),
            Some("https://youtu.be/abc")
        );
        assert_eq!(first_url("no link here"), None);
        assert_eq!(first_url("https://"), None);
        assert_eq!(first_line("\n\n  Hello world  \nmore"), "Hello world");
    }
}
