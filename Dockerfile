# ── Build stage ───────────────────────────────────────────────────────────────
FROM rust:1-slim-bookworm AS builder

WORKDIR /build

# Pre-cache dependencies before copying source (invalidated only by Cargo.toml/lock changes).
COPY server/Cargo.toml server/Cargo.lock ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs \
 && cargo build --release \
 && rm -rf src

# Copy real source + templates (templates are embedded via include_str! at compile time).
COPY server/src ./src
COPY server/templates ./templates
RUN touch src/main.rs && cargo build --release

# ── Runtime stage ─────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

# Runtime dependencies:
#   ca-certificates — outbound TLS (mirror connections to peers with public certs; yt-dlp HTTPS)
#   ffmpeg          — the server-delegated media-fetch feature needs it to merge/extract streams
#   python3         — the standalone yt-dlp release is a Python zipapp (arch-agnostic; needs python3)
#   wget            — used at build time (below) and by the entrypoint to refresh yt-dlp
# ffmpeg/yt-dlp are only for the optional "download stream links" feature; the server runs fine
# without them (it just tells the client "Media fetch not supported"). We bundle them so the Docker
# image stays a one-command install with the feature working out of the box.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates ffmpeg python3 wget \
 && rm -rf /var/lib/apt/lists/*

# Grab a recent yt-dlp at build time. The distro package lags far behind YouTube's frequent format
# changes, so we fetch the upstream release binary directly. The entrypoint additionally refreshes
# it on start (see STASH_YTDLP_AUTOUPDATE) so a long-lived container keeps up without a rebuild.
RUN wget -qO /usr/local/bin/yt-dlp \
      https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp \
 && chmod a+rx /usr/local/bin/yt-dlp \
 && /usr/local/bin/yt-dlp --version

COPY --from=builder /build/target/release/stash-server /usr/local/bin/stash-server
COPY docker/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

# /data holds the database, uploaded files, TLS certs, and the config file.
VOLUME /data

# 9876 — sync WebSocket (ws:// or wss://)
# 9877 — web UI (HTTP)
EXPOSE 9876 9877

ENTRYPOINT ["/entrypoint.sh"]
