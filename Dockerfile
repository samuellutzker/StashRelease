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

# ── Media tools stage ─────────────────────────────────────────────────────────
# Fetches the optional media-feature tools with checksum verification, so the runtime image needs
# neither curl nor Python:
#   yt-dlp — the standalone (PyInstaller) release binary. Only a fallback for an offline first
#            start: the server installs and keeps its own copy in /data/bin (see server/src/ytdlp.rs),
#            which persists on the volume and updates without root.
#   deno   — yt-dlp needs an external JavaScript runtime for full YouTube support (only Deno is
#            enabled by default). Pinned; bump DENO_VERSION occasionally.
# Architectures without standalone builds (e.g. 32-bit ARM) get the yt-dlp zipapp (needs python3,
# installed below) and no Deno — the server logs a warning and YouTube may miss formats.
FROM debian:bookworm-slim AS media-tools
ARG TARGETARCH
ARG DENO_VERSION=2.9.8
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl unzip \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /tools
RUN set -eu; \
    arch="${TARGETARCH:-$(dpkg --print-architecture)}"; \
    case "$arch" in \
      amd64) yt=yt-dlp_linux;         deno=deno-x86_64-unknown-linux-gnu.zip ;; \
      arm64) yt=yt-dlp_linux_aarch64; deno=deno-aarch64-unknown-linux-gnu.zip ;; \
      *)     yt=yt-dlp;               deno= ;; \
    esac; \
    base=https://github.com/yt-dlp/yt-dlp/releases/latest/download; \
    curl -fsSL -o SHA2-256SUMS "$base/SHA2-256SUMS"; \
    curl -fsSL -o "$yt" "$base/$yt"; \
    grep -E "  \*?$yt\$" SHA2-256SUMS | sha256sum -c -; \
    mv "$yt" yt-dlp && chmod 0755 yt-dlp; \
    if [ -n "$deno" ]; then \
      d=https://github.com/denoland/deno/releases/download/v${DENO_VERSION}; \
      curl -fsSL -o "$deno" "$d/$deno"; \
      curl -fsSL "$d/$deno.sha256sum" | sha256sum -c -; \
      unzip -q "$deno" deno && chmod 0755 deno && rm "$deno"; \
    else \
      echo "no Deno build for $arch" > deno.missing; \
    fi

# ── Runtime stage ─────────────────────────────────────────────────────────────
FROM debian:bookworm-slim
ARG TARGETARCH

# Runtime dependencies:
#   ca-certificates — outbound TLS (mirror connections to peers with public certs; yt-dlp HTTPS and
#                     the server's own yt-dlp updates)
#   ffmpeg          — the server-delegated media-fetch feature needs it to merge/extract streams
#   python3         — only on architectures that fall back to the yt-dlp zipapp (see above)
# ffmpeg/yt-dlp/deno are only for the optional "download stream links" feature; the server runs fine
# without them (it just tells the client "Media fetch not supported"). We bundle them so the Docker
# image stays a one-command install with the feature working out of the box.
RUN arch="${TARGETARCH:-$(dpkg --print-architecture)}"; \
    case "$arch" in amd64|arm64) py= ;; *) py=python3 ;; esac; \
    apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates ffmpeg $py \
 && rm -rf /var/lib/apt/lists/*

COPY --from=media-tools /tools/ /usr/local/bin/
RUN rm -f /usr/local/bin/SHA2-256SUMS /usr/local/bin/deno.missing \
 && /usr/local/bin/yt-dlp --version \
 && { [ ! -x /usr/local/bin/deno ] || /usr/local/bin/deno --version; }

COPY --from=builder /build/target/release/stash-server /usr/local/bin/stash-server
COPY docker/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

# /data holds the database, uploaded files, TLS certs, the config file, and the server-managed
# yt-dlp (/data/bin).
VOLUME /data

# 9876 — sync WebSocket (ws:// or wss://)
# 9877 — web UI (HTTP)
EXPOSE 9876 9877

ENTRYPOINT ["/entrypoint.sh"]
