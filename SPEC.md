# Stash — Technical Reference

## Overview

Stash is an Android app for saving and organizing content shared from any app: links, images,
videos, audio, documents, text, APKs, contacts, and archives. An optional self-hosted Rust sync
server keeps items and files in sync across multiple devices over a local network (WebSocket,
no cloud dependency). An iOS client (SwiftUI) speaks the same protocol.

---

## Android App

### Tech Stack

| Layer | Technology |
|---|---|
| Language | Kotlin |
| UI | ViewBinding, Material Design, RecyclerView |
| Database | Room (SQLite), **version 8** |
| Background sync | WorkManager (guaranteed background execution) |
| Sync | OkHttp WebSocket |
| Crypto | MessageDigest SHA-256 (password hash for auth) |
| Build | Gradle, minSdk 26, targetSdk 34 |

### Data Model — `StashItem`

```kotlin
@Entity(tableName = "stash_items")
data class StashItem(
    val id: Long = 0,               // auto-generated primary key
    val title: String,              // display title; auto-derived on save
    val content: String,            // URL (link), text body, or original filename (file)
    val type: String,               // see Content Types below
    val mimeType: String,
    val originalFilename: String,
    val fileSize: Long = -1L,
    val sourceDomain: String,       // e.g. "youtube.com" for links
    val thumbnailPath: String = "", // absolute path to local JPEG thumbnail
    val isPinned: Boolean = false,
    val createdAt: Long,            // Unix epoch ms
    val updatedAt: Long,            // Unix epoch ms — last-writer-wins on edits
    val syncId: String = "",        // UUID assigned on first sync
    val source: String = "local",   // "local" or "cloud"
    val fileLocal: Boolean = true,  // true if file bytes are on this device
    val fileHash: String = "",      // SHA-256 hex for deduplication + integrity
    val removedLocally: Boolean = false,  // ghost state: metadata kept, local file gone
    val serverHasFile: Boolean = false    // server has confirmed receipt of the file
)
```

**Room migrations:**
- v1→v2: add `isPinned`
- v2→v3: add `syncId`, `source`, `fileLocal`
- v3→v4: add `fileHash`
- v4→v5: add `updatedAt`
- v5→v6: add `PendingOp` table (pending offline operations)
- v6→v7: add `removedLocally`
- v7→v8: add `serverHasFile`

### Content Types

| Type | Detection | Examples |
|---|---|---|
| `link` | MIME `text/plain` + URL pattern | web URLs |
| `image` | MIME `image/*` | JPEG, PNG, GIF |
| `video` | MIME `video/*` | MP4, MKV |
| `audio` | MIME `audio/*` | MP3, OGG |
| `document` | PDF, Office, CSV, RTF | |
| `text` | MIME `text/plain` (non-URL) | notes |
| `archive` | ZIP, RAR, 7z, TAR | |
| `apk` | `application/vnd.android.package-archive` | |
| `contact` | vCard MIME types | |
| `other` | everything else | |

Detection uses `ContentTypeDetector.detect(mimeType, text?)`.
When sharing multiple mixed-type files, per-URI MIME type is resolved via `contentResolver.getType(uri)`.

### Receiving Content — `ShareReceiverActivity`

- Declared as a share target in the manifest for all MIME types.
- Handles `ACTION_SEND` (single) and `ACTION_SEND_MULTIPLE`.
- For file URIs: copies file to `filesDir/stash/<type>/<filename>`, computes SHA-256 hash,
  checks for duplicate by hash before inserting (shows "Already in Stash" toast if duplicate),
  generates thumbnail for images (200×200 JPEG) and videos (first frame via `MediaMetadataRetriever`),
  inserts into Room, pushes to sync server if connected.
- For text: detects URL vs plain text, deduplicates URLs by content, inserts into Room, pushes to sync server.
- Assigns a UUID `syncId` on insert.

### Main List — `MainActivity`

- RecyclerView with `ListAdapter` + `DiffUtil`.
- Items grouped by date (Today / Yesterday / This Week / This Month / Older) when sorted by date.
- Pinned items shown in a separate section at the top.
- Filter chips: All, Links, Images, Videos, Audio, Documents, Text, Archives, Apps, Contacts, Other, + "📱 Local" (hides cloud-only items).
- Sort options: Date (newest first / oldest first), Title A→Z, Size (largest first).
- Search bar: filters title, content, and original filename live.
- Swipe right → delete (red, confirmation dialog). Swipe left → share (green).
- Long press → multi-select; select all, delete selected.
- Each card: type emoji or thumbnail, title/content preview, source domain or filename, date, file size, cloud badge (☁) for undownloaded cloud items, upload/download progress bar.
- Cloud-only items (not yet downloaded) appear at 50% alpha.
- Sync status indicator in toolbar (grey = disabled, amber = connecting, green = connected, red = disconnected).

### Item Detail — `ViewItemActivity`

- **Links**: URL, "Open Link", "Share".
- **Text**: inline editable (pencil in toolbar). Saving updates first-line heading (max 60 chars).
- **Images**: full preview. "Open File" + "Share".
- **Video**: centered video container. `VideoView` + `MediaController`. "Open Externally" + "Share".
- **Audio**: play/pause, seek bar, time display. `MediaPlayer`. "Open Externally".
- **Other files**: filename shown. "Open File" + "Share".
- **Cloud-only items**: "☁ Download File" button; thumbnail poster shown if available.
- FileProvider used for all sharing (authority: `<packageName>.fileprovider`).

### Delete Behavior

- **File items** when connected + have syncId:
  - "Remove everywhere": deletes local file + DB entry, sends `delete_item` to server.
  - "Remove locally only": deletes local file, sets `removedLocally=true`. Item stays visible as greyed-out ghost; re-downloading restores it.
  - "Cancel".
- **Link/Text items** when connected + have syncId:
  - "Remove": deletes DB entry, sends `delete_item` to server.
- **Any item** when disconnected / no syncId:
  - "Remove": deletes local file + DB entry.

### Sync Settings — `SyncSettingsActivity`

- Fields: hostname, port (default 9876), password (masked), TLS toggle, "Download all files" checkbox.
- Password stored as **SHA-256 hex** in SharedPreferences (never plaintext).
- QR code scanner: reads `stash://HOST:PORT?tls=1&fp=FINGERPRINT` — sets host, port, TLS, and cert fingerprint. Password is entered manually after scanning.
- "Test connection" button verifies connectivity and shows pinned TLS fingerprint.
- "Reset pinned certificate" clears the TLS fingerprint.

### Sync Client — `StashSyncClient`

Singleton attached to `StashApp`. Lifecycle: `start()` on app init, `restart()` on settings change.

**States:** `DISABLED`, `CONNECTING`, `CONNECTED`, `DISCONNECTED`.

Auto-reconnect: exponential backoff after failure.

**Initial sync on connect:**
1. Assign UUIDs to any items missing a `syncId`.
2. Send `auth` (a SCRAM proof derived from the stored SHA-256 hex — see Auth Protocol — plus the list of known `syncId`s).
3. Server sends `sync_meta` (server omits `thumbnail_b64` for items in `known_ids`).
4. Client sends its own `sync_meta`.
5. Client merges: deduplicates by file hash (keeps local syncId, deletes server duplicate);
   inserts new cloud items; applies last-writer-wins on edits by `updated_at`.
6. If file sync enabled: uploads any local files the server doesn't have (`serverHasFile=false`);
   enqueues auto-downloads for server-only files.

**Offline safety:**
- Deletes are tombstoned server-side; on reconnect the server replays all tombstones before
  the client sends its `sync_meta`, ensuring a deleted item can't be resurrected.
- Pending ops (push_item, delete_item) are stored in the `PendingOp` table and re-sent on reconnect.

**File upload (chunked):**
- Chunk size: **256 KiB** (262 144 bytes) — must match `server/src/constants.rs`.
- Bounded: **max 3 concurrent uploads** via a `kotlinx.coroutines.sync.Semaphore`.
- Before uploading, queries `query_upload_state` to resume from the last confirmed chunk.
- Chunks are base64-encoded JSON frames over the WebSocket.
- Server verifies SHA-256 on final chunk; sends `file_verify_failed` on mismatch → client re-uploads.
- Progress tracked per syncId via `LiveData<Map<String, Int>>`.

**File download (on demand + auto-sync):**
- **Max 3 concurrent downloads** via an in-flight set + `pumpDownloads()` queue.
- Sends `request_file { id, from_chunk }` to resume partial downloads.
- Server streams `file_chunk` messages; client writes chunks to a `.part` file via `RandomAccessFile`.
- `file_transfer_complete` → moves `.part` to final path, re-hashes, generates thumbnail.
- `file_unavailable` → retry later (up to 6 retries with 4 s delay; mirror may not have pulled it yet).

---

## Sync Server (Rust)

### Tech Stack

| Layer | Technology |
|---|---|
| Language | Rust (2021 edition) |
| Runtime | Tokio (async, multi-thread) |
| WebSocket | tokio-tungstenite |
| Web UI | Axum |
| Database | SQLite via rusqlite (statically bundled) |
| Auth | SCRAM-SHA-256-style challenge–response (no replayable secret on the wire, mutual auth); also stores `Argon2id(SHA-256(password))` for web login and legacy clients |
| Rate limiting | 5 free failures per address, then lockouts that double (1 min → 1 h), IPv6 counted per /64, and a global limit that admits only previously signed-in devices during a distributed attack (shared between WS auth and web login; see `ratelimit.rs`). Argon2 checks run at most 2 at a time, off the async runtime |
| TLS | tokio-rustls; self-signed cert via rcgen |
| Serialization | serde_json |
| Config | TOML file + CLI overrides |

### Deployment

**Docker (recommended):**
```bash
STASH_PASSWORD=yourpassword docker compose -f docker/compose.yml up -d
```
- Port 9876: sync WebSocket. Port 9877: web UI.
- Data persisted in Docker volume `stash-data`.
- `STASH_PASSWORD` auto-generates a config with Argon2id hash on first run.

**Systemd (bare metal / pre-built binary):**
```bash
stash-server set-password --password yourpassword
stash-server
```

### CLI

```
stash-server [--config stash-server.toml] [--bind 0.0.0.0:9876] [--data-dir ./data]
stash-server set-password --password <plaintext>
```

`set-password` writes `Argon2id(SHA-256(password))` (`password_hash`) and the SCRAM verifier (`password_scram`) to the config file. It leaves both untouched when the password is unchanged.

### Auth Protocol

Modelled on SCRAM-SHA-256 (RFC 5802/7677); implementation and full derivation in `server/src/auth.rs`.
`P` is the lowercase hex `SHA-256(password)` (what clients store), as ASCII bytes.

1. Server sends `{"type":"challenge","nonce":"<uuid>","scram":{"salt":"<b64>","iterations":600000}}`.
   `scram` is omitted while the server has no verifier yet.
2. Client derives `SaltedPassword = PBKDF2-HMAC-SHA256(P, salt, iterations)` (cached per salt), picks a
   `client_nonce` and replies `{"type":"auth","client_nonce":"…","proof":"<b64 ClientProof>","known_ids":[…]}`.
   `AuthMessage = "stash-scram-sha256-v1,<nonce>,<client_nonce>,<salt>,<iterations>"`.
3. Server checks the proof against its stored `StoredKey` and answers
   `{"type":"auth_ok","server_signature":"<b64>"}` or `auth_fail`.
4. Client checks `server_signature` (only a server holding the verifier can produce it) and from then
   on refuses legacy login with that server (downgrade protection). Clients also refuse iteration
   counts outside 100k–10M.

Legacy: older clients send `{"type":"auth","hash":"<SHA-256 hex>"}` (replayable). Accepted while
`allow_legacy_auth` is true (default) or no verifier exists; the first such login creates the
verifier. Set `allow_legacy_auth = false` once every device runs an updated app.


| Type | Fields | Description |
|---|---|---|
| `challenge` | `nonce`, `scram`? (`salt`, `iterations`) | Auth challenge |
| `auth_ok` | `server_signature`? | Authenticated (signature present for a SCRAM login) |
| `auth_fail` | — | Wrong password / rate limited |
| `sync_meta` | `items: Item[]` | Full item list on connect |
| `item_added` | `item: Item` | Broadcast to other clients |
| `item_deleted` | `id` | Broadcast; also replayed on every connect (tombstones) |
| `file_chunk` | `id`, `chunk` (base64), `index`, `total` | File data |
| `file_transfer_complete` | `id` | All chunks delivered |
| `file_verify_failed` | `id` | SHA-256 mismatch after upload — client should re-upload |
| `upload_state` | `id`, `received` | Reply to `query_upload_state`; consecutive chunks already held |
| `file_unavailable` | `id` | Item exists but file not yet on this server |
| `error` | `message` | Error notification |

**Client → Server:**

| Type | Fields | Description |
|---|---|---|
| `auth` | `client_nonce` + `proof` (SCRAM) or `hash` (legacy), `known_ids` | Login + already-known syncIds |
| `sync_meta` | `items: Item[]` | Send local items on connect |
| `push_item` | `item: Item` | Add or update item |
| `delete_item` | `id` | Delete item + write tombstone |
| `request_file` | `id`, `from_chunk` | Request file (resume-aware) |
| `push_file_chunk` | `id`, `chunk`, `index`, `total` | Upload one 256 KiB chunk |
| `query_upload_state` | `id`, `total` | Ask how many consecutive chunks server already has |

**Item object:**

```json
{
  "id": "<syncId UUID>",
  "title": "...",
  "content": "<URL or original filename>",
  "type": "image",
  "mime_type": "image/jpeg",
  "is_pinned": false,
  "created_at": 1716840000000,
  "updated_at": 1716840000000,
  "has_file": true,
  "file_hash": "<sha256 hex>",
  "thumbnail_b64": "<base64 JPEG, optional — omitted for known_ids>"
}
```

`content` for file items carries the **original filename** (not a local path).
`updated_at` drives last-writer-wins on edits; treated as `created_at` if zero (legacy clients).

### Server Storage

- Config: `stash-server.toml` (default), overridable via `--config`.
- Data dir: `--data-dir` / config `data_dir` (default `./data`). Created on startup.
- SQLite DB: `<data_dir>/stash.db` — tables: `items`, `deleted_items` (tombstones).
- Files: `<data_dir>/files/<syncId>` (flat, no subdirectories).
- Partial uploads: `<data_dir>/uploads/<syncId>.part` + `<syncId>.count`.
- TLS certs (if auto-generated): `<data_dir>/tls/cert.pem` + `key.pem`.

### Tombstone System

Every delete goes through `db.delete_item(id)` — the single tombstone write point.

- Writes a row to `deleted_items(id TEXT PRIMARY KEY, deleted_at INTEGER)`.
- Deletes the row from `items`.
- `db.upsert_item()` checks tombstones before inserting — blocks resurrection if `deleted_at >= item.updated_at`.
- On every client connect, `session.rs` replays all tombstones as `ItemDeleted` messages **before** receiving the client's `sync_meta`. This means a deleted item can never be resurrected by a reconnecting offline client.
- Background GC: `db.prune_tombstones(tombstone_retention_days, default 365)` runs at startup then every 24 h. The retention must exceed the longest time a device stays offline, or that device can resurrect items deleted meanwhile.

### Server Session Handling

- Each client runs in its own Tokio task.
- Outbound messages go through an unbounded `mpsc` channel drained by a write task — session logic never blocks on WebSocket I/O.
- File uploads: chunks written to a `.part` file at the correct byte offset; re-hash on completion; `has_file` set in DB and broadcast to other clients.
- File downloads: streamed from disk; supports resume via `from_chunk`.
- Upload resume: `query_upload_state` → server counts consecutive chunks from index 0 (based on `.count` file).
- Broadcast: item add/delete/file events sent to all OTHER connected clients via `ClientRegistry`.

### Web UI
- Files: `GET /api/file/:id` answers single byte ranges (`Range: bytes=…` → 206 / 416, `Accept-Ranges: bytes`), so the web app's image viewer and audio/video players can stream and seek. Uploads may carry a `thumbnail_b64` field before `file` (a ≤64 KB base64 JPEG the browser made: 160×160, centre-cropped); without one, image/video items get a thumbnail from ffmpeg (EXIF rotation applied), and a startup pass fills in missing ones (see `thumb.rs`).
- Hardening: every response carries `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` and a Content-Security-Policy (same-origin only, no framing; stored files get `sandbox`); `Strict-Transport-Security` only with a CA-issued `--web-cert`. State-changing requests whose `Origin` (or `Sec-Fetch-Site`) shows another site — including another port on the same host — get 403; `/share` and Bearer-token calls are exempt. Session cookies are HMAC-signed with the password hash and a `session_epoch`: `POST /api/logout-all` bumps the epoch (all other browsers signed out, this one gets a fresh cookie), `POST /logout` clears this browser's cookie. Changing the password needs the current one.
- Served over HTTPS with the `[tls]` certificate whenever TLS is enabled (`web_tls = false` opts out, e.g. behind a TLS-terminating proxy); the session cookie is then `Secure`. Without TLS on a non-loopback `web_bind` the server logs a warning: the login password would cross the network in the clear.

Served by Axum on a separate port (default `127.0.0.1:9877`, or `0.0.0.0:9877` in Docker).

- Browse and download all items.
- Live updates via SSE (Server-Sent Events).
- Settings editor: bind address, password, TLS config, mirror config.
- One-click server restart (applies startup-time settings).
- Displays TLS fingerprint and mirror connection status.
- Login protected by the same password (SHA-256 + Argon2id verify); session cookie signed with HMAC-SHA256 (7-day TTL, `SameSite=Lax`).


#### Web app (PWA) API — see `server/src/webapp.rs`, `PWA_PLAN.md`
All cookie-authenticated unless noted. JSON bodies; errors are `{"ok":false,"error":…}`.

| Method & path | Purpose |
|---|---|
| `POST /api/items` | Create a note/link `{id?, content, title?, type?, created_at?}`; a bare http(s) URL becomes a link. A client `id` makes retries idempotent (`existed: true`). |
| `PATCH /api/items/:id` | Edit `{title?, content?, is_pinned?, updated_at?}`; last-writer-wins on `updated_at` (`applied: false` when stale). |
| `POST /api/upload` | Multipart file upload; optional `id` (before the file) and `title` fields. |
| `POST /share` | Manifest share target (multipart `title`, `text`, `url`, `files`). Redirects to `/?share=ok&n=N` (or `share=login` / `share=error`). Normally intercepted by the service worker, which queues the share and redirects to `/?share=queued`. |
| `POST /api/share` | Same as `/share` for scripts/the iOS Shortcut; cookie **or** `Authorization: Bearer <share token>`. JSON `{ok, items:[{id,type}]}`. |
| `GET/POST/DELETE /api/share-token` | Whether a token exists / create-or-replace (returns the token once; only its SHA-256 is stored as `share_token_hash`) / revoke. |
| `POST /api/items/:id/fetch-media` | Server-side yt-dlp fetch for a link `{height?, audio_only?}` → 202. |
| `GET /api/media/status` | `{fetching:[ids], errors:{id:msg}, supported}`. |
| `GET /manifest.webmanifest`, `/sw.js`, `/icons/*` | PWA assets (public). |

The service worker caches the app shell; the page caches the item list and keeps an IndexedDB
outbox of create/upload/patch/delete operations (client-generated ids, edit timestamps) that it
sends when online. `web_cert_path`/`web_key_path` give the web UI a CA-issued certificate (re-read
when it changes); session cookies last 30 days.

### TLS

Enabled via `[tls] enabled = true` in config or the web UI.

- Self-signed certificate auto-generated under `<data_dir>/tls/` if no `cert_path`/`key_path` given.
- SHA-256 fingerprint logged on startup, shown in web UI and `/api/status`.
- Clients pin the fingerprint trust-on-first-use; any cert change is refused (MITM protection).
- Mirror connections use a per-connection pinning TLS connector if a fingerprint is configured.

### Mirror (Server-to-Server Sync)

Optional peer sync configured in `[mirror]`:

```toml
[mirror]
host = "192.168.1.100:9876"
password_hash = "<SHA-256 hex of peer's password>"
tls = true
fingerprint = "AA:BB:..."  # optional — pin peer's cert
```

`password_hash` is the SHA-256 hex of the peer's password (same value that the Android/iOS client
stores). The mirror uses it for a SCRAM login like the apps do, and only falls back to sending it as
the legacy `auth.hash` to a peer that doesn't offer SCRAM (never after the peer has done SCRAM once).

- Reconnects on disconnect with exponential backoff (1 s → 64 s cap).
- Bidirectional initial sync on connect; live events forwarded in both directions.
- Loop prevention: events received FROM the peer are stored directly, not re-forwarded through the mirror channel. Only events from local client sessions go through `mirror_tx`.
- Files propagate reactively: when `has_file` becomes true locally, the mirror uploads to the peer.

---

## iOS App

### Tech Stack

| Layer | Technology |
|---|---|
| Language | Swift |
| UI | SwiftUI |
| Sync | URLSessionWebSocketTask |
| Storage | `Codable` JSON + flat files on disk |
| Crypto | CryptoKit (SHA-256) |
| TLS pinning | `URLSessionDelegate` (`TLSPinningDelegate`) |

### Auth

Same protocol as Android: SCRAM login (`Scram` in `StashCrypto.swift`, PBKDF2 via CommonCrypto),
legacy `SHA-256(password)` hex only for servers that don't offer SCRAM.

### Storage

- Items: `Documents/stash_items.json` (Codable array, re-written on each change).
- Files: `Documents/stash_files/<syncId>`.

---

## FileProvider Configuration (Android)

Paths exposed (`res/xml/file_paths.xml`):
- `filesDir/stash/` — locally saved files
- `filesDir/stash_files/` — files downloaded from sync server
- Cache dir (`.`) — for sharing temp files

---

## Key Design Decisions

- **No cloud**: server is self-hosted. Data never leaves the local network.
- **Ghost state**: "Remove locally only" keeps the item in the DB as a cloud reference (`removedLocally=true`, greyed out). Re-downloading restores it. Links and text items cannot be ghosted — they are always deleted everywhere.
- **File deduplication**: if the same file already exists in Stash (by SHA-256 hash), the incoming share is rejected with "Already in Stash" rather than duplicated.
- **Sync deduplication**: if server and client hold the same file under different syncIds (detected by `file_hash`), the client keeps its own syncId and sends `delete_item` for the server's duplicate. One canonical copy, clean history.
- **Thumbnail sync**: compressed 80×80 JPEG thumbnails (≈1–3 KB) are included in sync metadata so cloud-only items show a preview without downloading the full file. Omitted for `known_ids` to save bandwidth on reconnect.
- **Password security**: password is never stored or transmitted in plaintext. Clients store SHA-256(password) and log in with a per-connection SCRAM proof derived from it, so nothing replayable leaves the device; the server stores `Argon2id(SHA-256(password))` plus a SCRAM verifier. Login throttling (5 free failures per address, then lockouts that double (1 min → 1 h), IPv6 counted per /64, and a global limit that admits only previously signed-in devices during a distributed attack) limits brute-force attempts. New passwords need at least 12 characters.
- **Tombstones**: deletes are durable — a tombstone row is written before the item is removed. On every reconnect the server replays tombstones to the client before accepting any sync data, making it impossible for an offline device to resurrect a deleted item.
- **Chunked transfer with resume**: both uploads and downloads support resuming mid-transfer. The server tracks consecutive received chunks per upload; clients query before uploading. Downloads resume from the last delivered chunk index.
- **Bounded concurrency**: upload and download pipelines each cap at 3 concurrent transfers to keep the WebSocket from saturating and progress bars from jumping.
- **File sync is opt-in**: the user can sync metadata only (fast) or metadata + files (full backup).
