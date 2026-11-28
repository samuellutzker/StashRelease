# Stash as a web app (PWA) — implementation plan

Goal: the server's existing web UI becomes an installable web app that covers the phone use case
without a native app: on a work phone that blocks APKs, on iOS, or anywhere with a browser.
"Send to Stash" from other apps works on Android through the Web Share Target API, and on iOS
through an Apple Shortcut calling a token-authenticated endpoint.

Status legend: ☐ todo · ☑ done. **All items done** (2026-11-28) — see "Results" at the end.

## Design decisions

- **Transport/auth: REST + session cookie over HTTPS.** The web app keeps using the web UI's REST
  API and cookie login rather than the native apps' WebSocket/SCRAM protocol. Over a trusted TLS
  connection the password is protected anyway, and the browser side stays small. The session lifetime
  goes from 7 to 30 days so an installed app doesn't ask for the password every week.
- **A separate, auto-reloading certificate for the web UI.** Browsers only install PWAs and run
  service workers on a *trusted* origin, i.e. a CA-issued cert (Let's Encrypt via DynDNS/Caddy, or
  `tailscale cert`). Those rotate every ~60–90 days. The native apps pin the sync port's certificate
  fingerprint, so the sync port keeps its self-signed pinned cert, and the web UI gets optional
  `web_cert_path` / `web_key_path`. These are re-read when the files change, so renewals apply without
  a restart. `localhost` counts as a secure context, which is what the automated tests use.
- **Offline: cached data + outbox.** The service worker caches the app shell and the last item list.
  Changes made offline (new note/link, edit, pin, delete, shared files) go into an IndexedDB outbox
  and are sent when the app is next open and online. New items get a client-generated UUID, so a
  retried send can't create a duplicate. Background sync while closed and web push are out of scope
  (they wouldn't work on iOS, and push would route through Google/Apple).
- **Share target via the service worker.** The manifest declares `POST /share` (multipart: title,
  text, url, files). The service worker intercepts it, stores the share in the outbox (so sharing
  works offline) and redirects to the app, which uploads it. If no service worker is active yet, the
  server's own `POST /share` handles the request directly.
- **iOS: share token + Shortcut.** Safari has no share target. A revocable **share token**, created in
  Settings and stored only as a SHA-256 hash, authorises `POST /api/share` with
  `Authorization: Bearer …`. It can only *add* items. An Apple Shortcut ("Share Sheet" input → "Get
  Contents of URL") uses it. The README documents the Shortcut step by step.

## Work items

### 1. Server — API the web app needs (`server/src/web.rs`, `session.rs`)
- ☑ `POST /api/items` — create a text or link item from JSON `{id?, content, title?}` (link if the
  content is an http(s) URL). Optional client `id` (UUID) makes retries idempotent. Broadcast to
  clients and the mirror like any other new item.
- ☑ `PATCH /api/items/:id` — edit `title` / `content` / `is_pinned` with a client `updated_at`
  (last-writer-wins via the normal upsert, so a stale offline edit loses to a newer one).
- ☑ `POST /api/upload` accepts an optional `id` field (idempotent retry; an id that already has its
  file is a no-op).
- ☑ `POST /share` (browser share target, cookie auth → 303 to the app) and `POST /api/share`
  (cookie or share token → JSON): multipart `title`, `text`, `url`, `files[]`. A URL becomes a link
  (title from the share), other text a note, and each file a file item.
- ☑ Share token: `POST /api/share-token` (create/replace; shown once), `DELETE` (revoke),
  `GET` (whether one exists). Stored as `share_token_hash` in the config.
- ☑ Server-side media download from the web: `POST /api/items/:id/fetch-media`
  `{height?, audio_only?}` reuses the WebSocket path's fetch logic (extracted into one function used by
  both). `GET /api/media/status` → ids being fetched + last error per id.
- ☑ Session lifetime 7 → 30 days.

### 2. Server — web certificate (`server/src/tls.rs`, `main.rs`, `config.rs`)
- ☑ `web_cert_path` / `web_key_path`: when set, the web UI is served over HTTPS with that cert (even
  if `[tls]` for sync is off). Falls back to the `[tls]` cert as today.
- ☑ Hot reload: a cert resolver checks the files' modification time every few minutes and swaps in
  the new cert without a restart.

### 3. Server — PWA assets
- ☑ `GET /manifest.webmanifest` (name, icons, `display: standalone`, theme colours, `share_target`).
- ☑ `GET /sw.js` (no-cache) and icons `/icons/icon-192.png`, `/icons/icon-512.png`,
  `/icons/maskable-512.png`, `/icons/apple-touch-icon.png` (rendered from the existing app icon).

### 4. Web app (`server/templates/index.html`, `server/templates/sw.js`)
- ☑ PWA shell: manifest link, theme-color, Apple web-app meta tags, service-worker registration, an
  "Install" hint where the browser offers it.
- ☑ Composer: "＋" button → note or link (link title auto-filled server-side isn't in scope; the user
  can type one).
- ☑ Detail view: edit title/content, pin/unpin, "Fetch media" for links (best / 720p / audio only) with
  in-progress state from `/api/media/status`, "Share" via `navigator.share` where available.
- ☑ Offline: cached item list with an "offline" indicator; outbox with pending badges; flush on load,
  `online`, `visibilitychange`, and after a share.
- ☑ Share-target landing: show "Saved to Stash" for the shared items.
- ☑ Settings: share-token section (create / revoke, shows the token and the endpoint once).

### 5. Docs
- ☑ README "Web app" section: why a trusted certificate is needed, Tailscale and Caddy/Let's Encrypt
  recipes, installing on Android (share sheet) and iOS (Add to Home Screen + Shortcut walkthrough), and
  what doesn't work compared with the native apps (from the comparison: no background sync, no pinning,
  iOS share only through the Shortcut).
- ☑ SPEC.md: new endpoints, share token, web cert.

### 6. Tests
- ☑ Rust: create/patch/idempotent upload, share via cookie and token (wrong/revoked token → 401;
  the token can't read items), manifest/sw served, media-fetch validation, cert hot reload.
- ☑ Browser E2E (Playwright + Chromium against a real server on `http://localhost`, a secure context):
  login → service worker active → manifest valid; create a note; go offline → create + delete queued
  and shown as pending → back online → synced; a share-target POST to `/share` (with the service
  worker in control, offline too) → item saved; screenshots for review.

## Out of scope (documented as limitations)
Background sync while closed, web push notifications, certificate pinning in the browser, the SCRAM
login in the browser (HTTPS + cookie instead), and keeping large media files offline in the browser.

## Results

- **Server:** 119 Rust tests pass (new: notes/links, idempotent create/upload, last-writer-wins
  patch, share target and share token incl. revocation and "token can't read", PWA assets, media
  fetch validation, certificate hot reload incl. a broken renewal keeping the old cert). Clippy and
  fmt are clean.
- **Browser E2E** (`server/e2e/`, also a CI job): Chrome parses the manifest without errors and
  reports the app installable. It covers the composer, pin/edit, offline create + delete with a
  reload served from the service-worker cache, the outbox flush on reconnect, share-target posts
  online and offline (URL extracted from shared text, files), the share token from Settings, and no
  page errors or horizontal overflow at phone width.
- **Found and fixed along the way:**
  - At phone width the status label was hidden, so "offline / pending" was invisible. It now shows
    in compact form.
  - The detail sheet's action buttons overflowed; they now wrap.
  - A long status label pushed the header wider than the screen.
  - Toasts covered the sheet's buttons; they now appear at the top.
  - The login handler kept the plain password in `sessionStorage`, never read — removed.
- **Not verified here:** a real phone install. Chrome's installability check passes, but the Android
  share sheet itself can't be driven from a headless browser; the same code path was exercised by
  posting to `/share`. The iOS Shortcut was not run on a device (the endpoint is tested).
