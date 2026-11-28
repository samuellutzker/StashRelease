# Stash

Save anything — links, files, images, text — and sync it across your devices over your home network. No cloud, no accounts. A self-hosted Rust server holds the canonical copy; Android and iOS clients sync to it directly.

```
/         Android app  (Kotlin, Room, OkHttp)
/server/  Sync server  (Rust, Tokio, SQLite) + web UI
/ios/     iOS client   (SwiftUI)
```

## Highlights

- **Your own cloud.** Run the server on your LAN, or expose it over the internet via a DynDNS address or VPN — no third-party cloud involved either way. Single self-contained binary or Docker image.
- **Chunked file transfer with resume.** Uploads and downloads survive interruptions and restart from the last confirmed chunk. SHA-256 integrity check on receipt.
- **Optional TLS** (`wss://`) with self-signed cert auto-generation and **fingerprint pinning** (trust-on-first-use, MITM-resistant).
- **Server-to-server mirror.** Two servers sync bidirectionally; files propagate reactively.
- **Embedded web UI.** Browse, download, and manage items in a browser. Live-updates as items change. Edit all server settings (TLS, mirror, password) and restart without touching the terminal.
- **Challenge–response login.** Devices prove they know the password with a fresh SCRAM-SHA-256-style proof per connection — nothing replayable crosses the wire, and the server proves its identity back. The server stores only an Argon2id hash and a SCRAM verifier. Escalating login lockouts per address, plus a global limit against distributed guessing.

## Quick start — Docker

Edit `docker/compose.yml` and set your password (default is `changeme`), then:

```bash
docker compose -f docker/compose.yml up -d
```

- Port **9876** — WebSocket sync (point clients here)
- Port **9877** — web UI (HTTPS when `[tls]` is enabled — recommended whenever it is reachable from the network)

Data persists in a Docker volume. To update: rebuild the image and restart the container.

The image bundles **ffmpeg**, **Deno** (the JavaScript runtime yt-dlp needs for YouTube) and
**yt-dlp**, so the optional "download stream links" feature works out of the box. The server keeps
its own up-to-date yt-dlp in the data volume (`/data/bin`), checking for a new release on start and
every 24 h — no image rebuild needed when YouTube changes.

## Sync server — bare metal

```bash
cd server
cargo build --release

./stash-server set-password --password 'a long passphrase, 12+ characters'
./stash-server
```

Key config options in `stash-server.toml` (or via the web UI):

```toml
bind     = "0.0.0.0:9876"
web_bind = "0.0.0.0:9877"
data_dir = "./data"
# allow_legacy_auth = false   # once every device runs an app with SCRAM login (see SPEC.md)

[tls]
enabled = true          # auto-generates a self-signed cert; logs its fingerprint

[mirror]
host          = "192.168.1.x:9876"
password_hash = "<sha256-hex-of-peer-password>"
tls           = true
```

**Optional — download stream links.** To let clients pull media from a stashed link (YouTube etc.),
install `ffmpeg` and [Deno](https://docs.deno.com/runtime/getting_started/installation/) on the
server (from your package manager). That's all: once ffmpeg is present, the server downloads the
standalone [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) release build (no Python needed; on 32-bit
Raspberry Pi OS the zipped armv7l build, unpacked into `<data_dir>/bin/dist/`) into `<data_dir>/bin/`,
verifies it against the release's SHA-256 checksums, and keeps it current (on start and every 24 h).
It lives in a directory the server owns, so updates work even when the server runs as an
unprivileged user, and it takes precedence over any `yt-dlp` on `PATH`. Without ffmpeg the server
runs normally and just reports "Media fetch not supported" to the client. Deno is needed because
yt-dlp requires a JavaScript runtime for full YouTube support; without it formats go missing or
extraction fails (the server logs a warning at startup). Deno has no 32-bit ARM build: there, install
Node.js 22 (nodejs.org publishes `linux-armv7l` builds; Debian's own `nodejs` package is too old),
and the server enables it for yt-dlp automatically when Deno is missing (QuickJS and Bun work too).

Knobs (environment variables):

- `STASH_YTDLP_AUTOUPDATE=0` — don't download or update yt-dlp at all (uses an existing managed copy,
  else `yt-dlp` from `PATH`).
- `STASH_YTDLP_UPDATE_HOURS` — update interval (default 24; `0` disables).
- `STASH_YTDLP=/path/to/yt-dlp` — pin a specific binary instead; the server then only tries
  `yt-dlp -U` on it, which needs write access to it and its directory and doesn't work for
  package-manager installs.
- `STASH_FFMPEG` — a non-`PATH` ffmpeg.

Updates never swap the binary under a running download: the server waits for running yt-dlp
processes to finish first.

### systemd

```ini
[Service]
ExecStart=/opt/stash-server/stash-server --config /opt/stash-server/stash-server.toml
Restart=always
```

## Web app (install on any phone)

The web UI doubles as an installable app (a PWA), which is handy where a native app isn't an option:
a work phone that blocks APK installs, iOS, or any device with a browser. It covers browsing,
search, new notes and links, uploads, edit/pin/delete, downloading files, and server-side media
fetches. It keeps working offline: it shows the last-loaded list, and changes made offline are
shown as *pending* and sent once you're back online.

**Sharing into Stash ("send to")**
- **Android:** once installed, Stash appears in the share sheet of other apps (links, text, files).
  This works offline too; shares are stored and uploaded later.
- **iOS:** web apps can't join the share sheet, so use an Apple Shortcut (below).

### Requirement: a trusted HTTPS address

Phones only install web apps from an address with a **trusted (CA-issued) certificate**. The
self-signed certificate that the native apps pin is not enough. Give the web UI its own certificate,
either on the command line (e.g. in the systemd unit's `ExecStart=`):

```bash
stash-server --data-dir ~/stash-data --web-bind 0.0.0.0:9877 \
  --web-cert /path/to/fullchain.pem --web-key /path/to/privkey.pem
```

or in the config file (`stash-server.toml`; the command-line options win if both are set):

```toml
web_bind      = "0.0.0.0:9877"
web_cert_path = "/path/to/fullchain.pem"
web_key_path  = "/path/to/privkey.pem"
```

The files are re-read automatically when renewed, so no restart is needed. The server's user must be
able to read them. The sync port keeps its self-signed certificate, so the native apps are unaffected.

Ways to get one:
- **Tailscale (easiest, private).** Install Tailscale on the server and your phones, enable
  [HTTPS certificates](https://tailscale.com/kb/1153/enabling-https), then run
  `sudo tailscale cert --cert-file /home/<user>/stash-data/web.crt --key-file
  /home/<user>/stash-data/web.key <machine>.<tailnet>.ts.net` (then `chown` both files to the
  server's user) and pass those two paths as `--web-cert` / `--web-key`. Re-run that command monthly (e.g. from cron); the server picks up the
  renewed files. Open `https://<machine>.<tailnet>.ts.net:9877` on the phone. Only your own devices
  can reach it.
- **Your own domain + Let's Encrypt** (e.g. a DynDNS name). Either point the two paths at
  certbot's `fullchain.pem`/`privkey.pem` (readable by the server's user), or put a reverse proxy
  such as Caddy in front (`stash.example.com { reverse_proxy 127.0.0.1:9877 }`), keep
  `web_bind = "127.0.0.1:9877"` and set `web_tls = false`.

`localhost` also counts as secure, which is enough for trying it out on the server itself.

On a plain `http://<ip>:port` address (or with the self-signed certificate) the browser can't
install the app: "Install" / "Add to Home screen" then only creates a bookmark-style shortcut, often
named after the address, with no offline use or share sheet. The web UI shows a hint when that's the case.

### Installing
- **Android (Chrome):** open the address, sign in, then menu → *Install app* (or the *Install*
  button in Stash's header).
- **iPhone/iPad (Safari):** open the address, sign in, then Share → *Add to Home Screen*.

You stay signed in for 30 days.

### iOS Shortcut (share sheet on iPhone/iPad)
1. In Stash's web UI: Settings → *Share token* → **Create token**, and copy the token. It can only
   *add* items; revoke or replace it there anytime.
2. In the Shortcuts app create a shortcut named e.g. "Stash". In its details turn on
   **Show in Share Sheet** and limit it to *URLs* and *Text*.
3. Add the action **Get Contents of URL**:
   - URL: `https://<your-address>:9877/api/share`
   - Method: **POST**
   - Headers: `Authorization` = `Bearer <your token>`
   - Request Body: **Form**, with a field `text` (type Text) = *Shortcut Input*
4. Optionally add **Show Notification** ("Saved to Stash").

For photos and files, make a second shortcut that accepts *Images* and *Files*, with a form field
`files` of type **File** = *Shortcut Input*. A field `title` (Text) sets a title or comment.
The server turns a URL (also one inside the shared text) into a link item, other text into a note,
and each file into a file item. These steps follow the endpoint's contract; they haven't been
run on an iPhone yet.

### Compared with the native apps
The web app shows images in the item view (tap for full screen) and plays audio and video,
including media the server fetched for a link. Seeking streams just the part you jump to. Images
and videos you add or share get a list thumbnail, made by the browser. When the browser can't make
one (the iOS Shortcut, or items stored earlier), the server makes it with ffmpeg if installed.

Missing in the web app:
- syncing in the background while it's closed (it syncs whenever it's open);
- certificate pinning (it relies on the CA-issued certificate instead);
- the iOS share sheet (use the Shortcut);
- keeping large media files on the device for offline playback (they stream from the server).

On iOS, Safari may also clear a web app's offline data if you don't use it for a while. The
server still has everything.

## Security: exposing the web UI

The password is the only thing protecting the web UI, and whoever has it controls the server. The
server does its part:
- Wrong passwords: 5 free tries per address, then lockouts that double each time (1 min up to 1 h).
  IPv6 addresses count per /64. If logins fail from many addresses at once, only devices that signed
  in before may try until it calms down. Password checks are capped so a flood can't max out the CPU.
- New passwords need at least 12 characters. Changing it needs the current one. After signing in
  with a shorter, older password, the web UI asks you to change it.
- Browser sessions last 30 days. Settings → "Sign out all other browsers" ends all of them (e.g.
  after losing a phone), and changing the password does too.
- Requests from other websites (including other ports on the same host) can't act on your behalf.
  Pages can't be embedded in frames, and stored files are always downloaded, never shown as pages.
- Media downloads refuse private and local network addresses (best effort: yt-dlp still follows
  redirects).

Recommendations:
- **Best: don't expose it at all.** Use Tailscale (see above): only your devices can reach the
  server, and you get the trusted certificate needed to install the web app anyway.
- **On the public internet:** only over HTTPS (`--web-cert`/`--web-key` or a reverse proxy), with a
  long random password or passphrase. Behind a reverse proxy, forward the original `Host` (Caddy
  does by default; nginx needs `proxy_set_header Host $host;` or `X-Forwarded-Host`).
- Keep the sync port (`bind`) on TLS too. It uses the same password.

## Android app

Install the APK from Releases, or build:

```bash
./gradlew assembleDebug
# → app/build/outputs/apk/debug/app-debug.apk
```

## iOS app

SwiftUI client in [`ios/`](ios/README.md) — same protocol, same sync guarantees. See its README for build steps.
