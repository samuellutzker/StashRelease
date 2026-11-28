//! Server-delegated media fetch for stream links (YouTube etc.) via yt-dlp.
//!
//! The session layer calls [`fetch`] to download a link's media into the data dir and [`list_formats`]
//! to populate the client's "Custom…" resolution dialog. The argument-building and JSON-parsing
//! helpers are kept pure so they can be unit-tested without invoking yt-dlp or the network.

use crate::protocol::MediaFormat;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// The yt-dlp binary: `STASH_YTDLP`, else the server-managed copy, else `PATH` (see [`crate::ytdlp`]).
fn ytdlp_bin() -> String {
    crate::ytdlp::bin()
}

/// The ffmpeg binary yt-dlp shells out to for merging/extraction. Override with `STASH_FFMPEG`.
pub(crate) fn ffmpeg_bin() -> String {
    std::env::var("STASH_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

// ── Optional-dependency probe ───────────────────────────────────────────────────
// The media-fetch feature needs external tools (yt-dlp + ffmpeg) that are NOT part of the base
// install — the server must run fine without them and simply tell the client the feature is
// unavailable instead of failing cryptically. `availability` is a cheap filesystem check (no
// subprocess) run before every ListFormats/FetchMedia so a mid-session install is picked up
// without a restart.

/// Whether `p` names something we could run. On Unix a regular file with any execute bit set; on
/// Windows any regular file, plus `p` with each `PATHEXT` extension appended (so a bare `yt-dlp`
/// resolves to `yt-dlp.exe`). Cross-platform because the server is also cross-compiled for Windows.
#[cfg(unix)]
pub(crate) fn is_runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn is_runnable(p: &Path) -> bool {
    if p.is_file() {
        return true;
    }
    // Windows has no execute bit; executability comes from the extension (PATHEXT).
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.BAT;.CMD;.COM".to_string());
    exts.split(';').any(|ext| {
        let ext = ext.trim().trim_start_matches('.');
        if ext.is_empty() {
            return false;
        }
        let mut with_ext = p.as_os_str().to_owned();
        with_ext.push(".");
        with_ext.push(ext);
        Path::new(&with_ext).is_file()
    })
}

/// Resolve whether `bin` names an executable we can run: an explicit path (has a path separator) is
/// checked directly; a bare name is searched on `PATH`.
pub(crate) fn binary_available(bin: &str) -> bool {
    if bin.contains('/') || bin.contains('\\') {
        return is_runnable(Path::new(bin));
    }
    match std::env::var_os("PATH") {
        Some(path) => std::env::split_paths(&path).any(|dir| is_runnable(&dir.join(bin))),
        None => false,
    }
}

/// The client-facing message shown (as a toast) when the media feature is unavailable.
pub const UNSUPPORTED_MSG: &str =
    "Media fetch not supported: install yt-dlp and ffmpeg on the server";

/// `Ok(())` when server-delegated media fetch is supported here (both yt-dlp and ffmpeg present).
/// Otherwise an `Err` with a message suitable for surfacing straight to the client.
pub fn availability() -> Result<(), String> {
    if !binary_available(&ytdlp_bin()) || !binary_available(&ffmpeg_bin()) {
        return Err(UNSUPPORTED_MSG.to_string());
    }
    Ok(())
}

/// Whether ffmpeg is present (the managed yt-dlp is only installed when the feature could work).
pub fn ffmpeg_available() -> bool {
    binary_available(&ffmpeg_bin())
}

// ── SSRF guard ────────────────────────────────────────────────────────────────
// `is_http_url` only checks the scheme; it doesn't stop a client pointing FetchMedia/ListFormats at
// an internal address (127.0.0.1, 169.254.169.254 cloud metadata, RFC1918/ULA hosts). We resolve the
// host and reject non-public targets before invoking yt-dlp. Best-effort: yt-dlp re-resolves DNS and
// follows redirects, so this is not airtight against DNS rebinding / redirect-to-internal, but it
// blocks the obvious cases.

/// Extract (host, port) from an http(s) URL without pulling in a URL-parsing crate. Returns None if
/// the scheme isn't http(s) or the authority is empty.
fn extract_host(url: &str) -> Option<(String, u16)> {
    let (rest, default_port) = url
        .strip_prefix("https://")
        .map(|r| (r, 443u16))
        .or_else(|| url.strip_prefix("http://").map(|r| (r, 80u16)))?;
    // Authority ends at the first '/', '?' or '#'.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Drop any userinfo ("user:pass@host").
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.is_empty() {
        return None;
    }
    // IPv6 literal: [::1] or [::1]:port
    if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']')?;
        let host = &after[..end];
        let port = after[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return Some((host.to_string(), port));
    }
    // host[:port] (a bare IPv6 without brackets isn't valid in a URL, so rsplit_once is safe here).
    if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Some((h.to_string(), port));
        }
    }
    Some((authority.to_string(), default_port))
}

fn is_v4_cgnat(v4: &Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (64..=127).contains(&o[1]) // 100.64.0.0/10 (RFC6598)
}

fn is_v6_ula(v6: &Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7
}

fn is_v6_link_local(v6: &Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10
}

/// True only for addresses safe to hand to yt-dlp — i.e. not loopback/private/link-local/CGNAT
/// (Tailscale)/unspecified/broadcast/documentation/benchmarking/multicast/reserved, nor the IPv6
/// equivalents. IPv6 forms that embed an IPv4 address (mapped, compatible, NAT64 `64:ff9b::/96`,
/// 6to4 `2002::/16`) are judged by that IPv4 address, so e.g. `64:ff9b::10.0.0.1` can't sneak in.
fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || is_v4_cgnat(v4)
                || o[0] == 0 // 0.0.0.0/8 ("this network")
                || o[0] >= 240 // 240.0.0.0/4 reserved
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol assignments
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))) // 198.18.0.0/15 benchmarking
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                IpAddr::V4(Ipv4Addr::new(
                    (hi >> 8) as u8,
                    hi as u8,
                    (lo >> 8) as u8,
                    lo as u8,
                ))
            };
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(&IpAddr::V4(v4));
            }
            // ::a.b.c.d (deprecated IPv4-compatible); :: and ::1 are handled below.
            if seg[..6].iter().all(|&x| x == 0) && (seg[6] != 0 || seg[7] > 1) {
                return is_public_ip(&embedded(seg[6], seg[7]));
            }
            if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public_ip(&embedded(seg[6], seg[7])); // NAT64
            }
            if seg[0] == 0x2002 {
                return is_public_ip(&embedded(seg[1], seg[2])); // 6to4
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_v6_ula(v6)
                || is_v6_link_local(v6)
                || (seg[0] & 0xffc0) == 0xfec0 // fec0::/10 site-local (deprecated)
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)) // 2001:db8::/32 documentation
        }
    }
}

/// Resolve the URL's host and return true only if every resolved address is public. A literal IP is
/// classified directly (no DNS). Returns false on parse/resolve failure or empty resolution.
pub async fn url_target_is_public(url: &str) -> bool {
    let Some((host, port)) = extract_host(url) else {
        return false;
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_public_ip(&ip);
    }
    // Bind the result to end the borrow of `host` at the statement (the tuple arg borrows it).
    let resolved = tokio::net::lookup_host((host.as_str(), port)).await;
    match resolved {
        Ok(addrs) => {
            let ips: Vec<IpAddr> = addrs.map(|s| s.ip()).collect();
            !ips.is_empty() && ips.iter().all(is_public_ip)
        }
        Err(_) => false,
    }
}

/// Final mime for a fetch. We always merge/convert to an MP4 container, so video → video/mp4 and
/// audio-only → audio/mp4 (m4a). The client only branches on the audio/ vs video/ prefix.
pub fn output_mime(audio_only: bool) -> &'static str {
    if audio_only {
        "audio/mp4"
    } else {
        "video/mp4"
    }
}

/// Build the yt-dlp argument list for a fetch. Pure, so it is unit-tested directly.
///
/// - `audio_only` → extract best audio as m4a.
/// - `format_id` (an explicit pick from the Custom dialog) → that video stream merged with best audio.
/// - `height` (a bucket like 720) → best video ≤ height merged with best audio; `None` = best overall.
///
/// Output is written to `<workdir>/<id>.<ext>`. A `--` guard precedes the URL so a url that begins
/// with `-` can't be interpreted as a yt-dlp option.
pub fn build_fetch_args(
    id: &str,
    url: &str,
    height: Option<u32>,
    audio_only: bool,
    format_id: Option<&str>,
    workdir: &Path,
) -> Vec<String> {
    let out = workdir.join(format!("{id}.%(ext)s"));
    let mut args: Vec<String> = vec![
        "--no-warnings".into(),
        "--no-playlist".into(),
        "-o".into(),
        out.to_string_lossy().into_owned(),
        // Resilience: let yt-dlp ride out transient network hiccups on its own before we ever count
        // an attempt as failed. `--newline` is load-bearing for the idle-timeout in run_fetch_once —
        // it makes the progress meter emit one line per update instead of rewriting a single line
        // with \r, so a large-but-progressing download keeps resetting the idle timer instead of
        // looking silent. `--continue` resumes the partial file across our own retry attempts, and
        // `--concurrent-fragments` lets big files finish well inside the idle window.
        "--newline".into(),
        "--continue".into(),
        "--socket-timeout".into(),
        "30".into(),
        "--fragment-retries".into(),
        "20".into(),
        "--retry-sleep".into(),
        "5".into(),
        "--concurrent-fragments".into(),
        "4".into(),
    ];
    if audio_only {
        args.push("-f".into());
        args.push("ba/b".into());
        args.push("-x".into());
        args.push("--audio-format".into());
        args.push("m4a".into());
    } else {
        // Prefer H.264 (avc1) video + AAC (mp4a) audio: that's what iOS AVPlayer and most Android
        // devices can actually decode in an MP4. Without this yt-dlp often picks AV1/VP9 video +
        // Opus audio (higher quality per bit), which many players can't decode — the video track is
        // dropped and the file plays audio-only (a bug seen in practice). Each selector keeps the
        // compatible combo first, then falls back so a fetch never hard-fails on an odd video.
        let selector = if let Some(fid) = format_id {
            // Explicit user pick from the Custom dialog: honor their video format, but prefer AAC audio.
            format!("{fid}+ba[acodec^=mp4a]/{fid}+ba/b")
        } else if let Some(h) = height {
            format!(
                "bv*[height<={h}][vcodec^=avc1]+ba[acodec^=mp4a]/bv*[height<={h}]+ba/b[height<={h}]/b"
            )
        } else {
            "bv*[vcodec^=avc1]+ba[acodec^=mp4a]/bv*+ba/b".into()
        };
        args.push("-f".into());
        args.push(selector);
        args.push("--merge-output-format".into());
        args.push("mp4".into());
    }
    // Print the final file path (after any merge/convert/move) so we don't have to guess it — this
    // also sidesteps a data_dir containing "~", which yt-dlp expands but our path handling doesn't.
    args.push("--no-simulate".into());
    args.push("--print".into());
    args.push("after_move:filepath".into());
    args.push("--".into());
    args.push(url.into());
    args
}

/// Locate the file yt-dlp produced. The extension isn't known ahead of time (mp4, m4a, or an
/// occasional mkv fallback), so we match on the file *stem* equalling the item id, ignoring the
/// transient `.part`/`.ytdl` scratch files.
pub fn find_output(workdir: &Path, id: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(workdir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id))
        .filter(|p| {
            !matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("part") | Some("ytdl")
            )
        })
        .collect();
    // Prefer the final container if more than one file lingers.
    candidates.sort_by_key(|p| match p.extension().and_then(|s| s.to_str()) {
        Some("mp4") | Some("m4a") => 0,
        _ => 1,
    });
    candidates.into_iter().next()
}

/// Remove every scratch file for `id` in the work dir (`<id>.…`), e.g. after a fetch is aborted so
/// yt-dlp's partial `.part`/stream files don't linger. Best-effort.
pub fn cleanup_workdir(workdir: &Path, id: &str) {
    let prefix = format!("{id}.");
    if let Ok(entries) = std::fs::read_dir(workdir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Parse `yt-dlp -J` output into the media formats worth offering in the Custom dialog. Pure/testable.
/// Skips storyboards and entries with neither audio nor video.
pub fn parse_formats(json: &str) -> Vec<MediaFormat> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(arr) = v.get("formats").and_then(|f| f.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for f in arr {
        let format_id = f
            .get("format_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if format_id.is_empty() {
            continue;
        }
        let ext = f
            .get("ext")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let vcodec = f.get("vcodec").and_then(|x| x.as_str()).unwrap_or("none");
        let acodec = f.get("acodec").and_then(|x| x.as_str()).unwrap_or("none");
        if ext == "mhtml" || (vcodec == "none" && acodec == "none") {
            continue;
        }
        let height = f.get("height").and_then(|x| x.as_u64()).map(|h| h as u32);
        let filesize = f
            .get("filesize")
            .and_then(|x| x.as_u64())
            .or_else(|| f.get("filesize_approx").and_then(|x| x.as_u64()));
        let has_video = vcodec != "none";
        let label = if has_video {
            match height {
                Some(h) => format!("{h}p ({ext})"),
                None => format!("video ({ext})"),
            }
        } else {
            format!("audio only ({ext})")
        };
        out.push(MediaFormat {
            format_id,
            label,
            height,
            ext,
            filesize,
        });
    }
    out
}

/// List the available formats for `url` (runs `yt-dlp -J`). Network + subprocess.
pub async fn list_formats(url: &str) -> Result<Vec<MediaFormat>, String> {
    // Bound concurrent scans server-wide (RUST-9): duplicates of one URL are coalesced by the
    // session layer, but many different URLs could still spawn many yt-dlp processes.
    let _permit = format_scan_semaphore()
        .acquire()
        .await
        .map_err(|_| "format scan unavailable".to_string())?;
    // Keep an update from swapping the binary while this scan runs.
    let _run = crate::ytdlp::run_guard().await;
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        Command::new(ytdlp_bin())
            .args(crate::ytdlp::js_runtime_args())
            .args(["-J", "--no-warnings", "--no-playlist", "--", url])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp timed out while scanning formats".to_string())?
    .map_err(|e| format!("yt-dlp spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(log_and_reduce_stderr(
            "format scan",
            url,
            &String::from_utf8_lossy(&output.stderr),
        ));
    }
    Ok(parse_formats(&String::from_utf8_lossy(&output.stdout)))
}

/// Concurrent `yt-dlp -J` format scans allowed server-wide.
const MAX_CONCURRENT_FORMAT_SCANS: usize = 4;

fn format_scan_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_FORMAT_SCANS))
}

/// How long a single yt-dlp attempt may go *without producing any output* before we treat it as
/// stuck and kill it. Because `--newline` makes yt-dlp emit a progress line on every update, a large
/// download that is merely slow keeps resetting this — unlike the old fixed total-time cap, which
/// killed healthy 500 MB+ downloads at 30 min. Sized to comfortably span a silent post-processing
/// (ffmpeg merge/extract) pass on a long recording.
const FETCH_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Absolute ceiling for a single attempt regardless of progress, so a pathological source can never
/// hold the fetch slot indefinitely.
const FETCH_HARD_TIMEOUT: Duration = Duration::from_secs(3 * 3600);
/// Total attempts (initial + retries) before a transient failure is surfaced to the user.
const FETCH_MAX_ATTEMPTS: u32 = 3;

// ── Concurrency cap ───────────────────────────────────────────────────────────
// Each yt-dlp fetch opens several parallel connections to the CDN (`--concurrent-fragments 4`), so
// starting a handful of downloads at once bursts many simultaneous connections from the server's
// single IP — a well-known trigger for YouTube's rate-limiting (HTTP 429). `is_transient_failure`
// classifies 429 as retryable, but if sibling downloads keep hammering YouTube throughout the
// backoff window the rate-limit can persist across all attempts, so one download fails while its
// luckier siblings succeed — exactly the "sometimes one doesn't complete" report. A global
// semaphore caps how many fetches actually *run* yt-dlp at once; extra fetches wait for a permit
// (still cancelable by delete while waiting — the acquire happens in the same abortable task),
// spreading connection load over time instead of bursting.

/// Default cap on concurrently-running yt-dlp fetches when no override is set. Modest on purpose:
/// enough to keep a couple of downloads moving without bursting YouTube into a rate-limit.
const DEFAULT_MAX_CONCURRENT_FETCHES: usize = 2;

/// Cap on concurrently-running yt-dlp fetches, from `STASH_MEDIA_MAX_CONCURRENT_FETCHES`
/// (analogous to the other `STASH_*` knobs). Missing/empty/unparsable/`0` all fall back to the
/// default — `0` would wedge every fetch forever, so it is never honored.
fn max_concurrent_fetches() -> usize {
    max_concurrent_fetches_from(
        std::env::var("STASH_MEDIA_MAX_CONCURRENT_FETCHES")
            .ok()
            .as_deref(),
    )
}

fn max_concurrent_fetches_from(val: Option<&str>) -> usize {
    match val.map(str::trim) {
        None | Some("") => DEFAULT_MAX_CONCURRENT_FETCHES,
        Some(s) => match s.parse::<usize>() {
            Ok(0) => {
                warn!(
                    "STASH_MEDIA_MAX_CONCURRENT_FETCHES='0' would block all fetches; using {DEFAULT_MAX_CONCURRENT_FETCHES}"
                );
                DEFAULT_MAX_CONCURRENT_FETCHES
            }
            Ok(n) => n,
            Err(_) => {
                warn!(
                    "STASH_MEDIA_MAX_CONCURRENT_FETCHES='{s}' is not a number; using {DEFAULT_MAX_CONCURRENT_FETCHES}"
                );
                DEFAULT_MAX_CONCURRENT_FETCHES
            }
        },
    }
}

/// The process-wide fetch limiter, initialized once from the environment on first use.
fn fetch_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| {
        let n = max_concurrent_fetches();
        info!("[media] yt-dlp fetch concurrency capped at {n}");
        tokio::sync::Semaphore::new(n)
    })
}

/// Acquire a permit to actually run a yt-dlp fetch, waiting if the concurrency cap is reached.
/// The returned guard must be held for the duration of the download; dropping it (including when
/// the owning task is aborted mid-wait) releases the slot to the next fetch. The permit is awaited
/// inside the caller's spawned task so a delete's `AbortHandle::abort()` cancels a still-queued
/// fetch just as it cancels a running one.
pub async fn acquire_fetch_permit() -> tokio::sync::SemaphorePermit<'static> {
    fetch_semaphore()
        .acquire()
        .await
        // The semaphore is a static that is never closed, so acquire cannot fail.
        .expect("media fetch semaphore is never closed")
}

/// A single yt-dlp failure, tagged with whether it is worth retrying. `message` is the concise line
/// shown to the user (via [`ServerMsg::MediaError`](crate::protocol)).
struct FetchError {
    message: String,
    retryable: bool,
}

/// One line read from a child's stdout or stderr, tagged by origin.
enum StreamLine {
    Out(String),
    Err(String),
}

/// Backoff before the Nth retry (1 = after the first failure). Capped, so a genuinely flaky source
/// doesn't turn into a fast hammer loop.
fn fetch_backoff(attempt: u32) -> Duration {
    match attempt {
        1 => Duration::from_secs(15),
        2 => Duration::from_secs(90),
        _ => Duration::from_secs(180),
    }
}

/// Decide whether a failed yt-dlp download is worth retrying, from its full stderr. Permanent
/// conditions — the video is gone, private, DRM'd, age/geo-gated, or has no matching format — fail
/// identically every time, so retrying just wastes time and hammers YouTube; we surface those at
/// once ("don't retry if it's truly unavailable"). Anything network-shaped
/// (timeouts, 5xx/429, dropped connections, DNS blips, fragment errors) is transient and retried.
/// Unmatched output defaults to *not* retryable — fail fast rather than guess.
fn is_transient_failure(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    // Permanent wins even if a transient-looking phrase also appears somewhere in the log.
    const PERMANENT: &[&str] = &[
        "is not available",
        "video unavailable",
        "drm protected",
        "private video",
        "has been removed",
        "account associated with this video has been terminated",
        "sign in to confirm your age",
        "inappropriate for some users",
        "not made this video available in your country",
        "not available in your country",
        "requested format is not available",
        "no video formats found",
        "unable to extract",
        "unsupported url",
        "this live event has ended",
        "http error 404",
        "http error 403",
    ];
    if PERMANENT.iter().any(|p| s.contains(p)) {
        return false;
    }
    const TRANSIENT: &[&str] = &[
        "timed out",
        "timeout",
        "temporary failure",
        "connection reset",
        "connection refused",
        "connection aborted",
        "connection broken",
        "read operation timed out",
        "unable to download webpage",
        "unable to download api page",
        "unable to download video data",
        "unable to download fragment",
        "unable to download json metadata",
        "http error 5",
        "http error 429",
        "too many requests",
        "giving up after",
        "network is unreachable",
        "eof occurred",
    ];
    TRANSIENT.iter().any(|t| s.contains(t))
}

/// Fetch a link's media into `workdir`. On success returns the produced file path and its mime; the
/// caller renames it into files/<id>. Network + subprocess (can take a while for large videos).
///
/// A transient failure (timeout, dropped connection, 5xx/429, fragment error) is retried a few times
/// with backoff — resuming the partial download via yt-dlp's `--continue` — so the user can fire and
/// forget. A permanent failure (unavailable/DRM/private/geo/no-format) is surfaced immediately with
/// no retry. Only the outcome of the final attempt reaches the caller.
pub async fn fetch(
    id: &str,
    url: &str,
    height: Option<u32>,
    audio_only: bool,
    format_id: Option<&str>,
    workdir: &Path,
) -> Result<(PathBuf, String), String> {
    tokio::fs::create_dir_all(workdir)
        .await
        .map_err(|e| format!("cannot create media workdir: {e}"))?;
    let args = build_fetch_args(id, url, height, audio_only, format_id, workdir);

    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match run_fetch_once(id, url, &args, audio_only, workdir).await {
            Ok(result) => {
                if attempt > 1 {
                    info!("[media] fetch for {id} succeeded on attempt {attempt}");
                }
                return Ok(result);
            }
            Err(e) => {
                if !e.retryable || attempt >= FETCH_MAX_ATTEMPTS {
                    if e.retryable {
                        warn!(
                            "[media] fetch for {id} gave up after {attempt} attempt(s): {}",
                            e.message
                        );
                    }
                    return Err(e.message);
                }
                let backoff = fetch_backoff(attempt);
                warn!(
                    "[media] fetch for {id} attempt {attempt} failed (transient), retrying in {}s: {}",
                    backoff.as_secs(),
                    e.message
                );
                tokio::time::sleep(backoff).await;
            }
        }
    }
}

/// Run a single yt-dlp attempt, enforcing an *idle* timeout (see [`FETCH_IDLE_TIMEOUT`]) rather than
/// a total-time cap: we stream both pipes line by line and reset the timer on every line, killing the
/// child only if it goes silent (or blows the absolute [`FETCH_HARD_TIMEOUT`]). Returns the produced
/// file + mime, or a classified [`FetchError`].
async fn run_fetch_once(
    id: &str,
    url: &str,
    args: &[String],
    audio_only: bool,
    workdir: &Path,
) -> Result<(PathBuf, String), FetchError> {
    // Held until this attempt's yt-dlp exits, so an update never replaces the binary mid-download.
    // Taken per attempt (not per fetch) so a pending update can slip in between retries.
    let _run = crate::ytdlp::run_guard().await;
    let mut child = Command::new(ytdlp_bin())
        .args(crate::ytdlp::js_runtime_args())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| FetchError {
            // A spawn failure is a config problem (yt-dlp missing/not executable), not transient.
            message: format!("yt-dlp spawn failed: {e}"),
            retryable: false,
        })?;

    let stdout = child.stdout.take().expect("child stdout piped");
    let stderr = child.stderr.take().expect("child stderr piped");
    let (tx, mut rx) = mpsc::channel::<StreamLine>(256);
    let tx_out = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if tx_out.send(StreamLine::Out(l)).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(StreamLine::Err(l)).await.is_err() {
                break;
            }
        }
    });

    // yt-dlp prints the final path (after_move:filepath) to stdout; progress + errors go to stderr.
    let mut stdout_last = String::new();
    let mut stderr_buf = String::new();
    let started = Instant::now();

    // None = the process finished on its own (both pipes hit EOF). Some = we killed it.
    let killed: Option<FetchError> = loop {
        if started.elapsed() >= FETCH_HARD_TIMEOUT {
            let _ = child.start_kill();
            break Some(FetchError {
                message: "yt-dlp exceeded the maximum download time".into(),
                retryable: false,
            });
        }
        match tokio::time::timeout(FETCH_IDLE_TIMEOUT, rx.recv()).await {
            Ok(Some(StreamLine::Out(l))) => {
                if !l.trim().is_empty() {
                    stdout_last = l;
                }
            }
            Ok(Some(StreamLine::Err(l))) => {
                stderr_buf.push_str(&l);
                stderr_buf.push('\n');
            }
            Ok(None) => break None,
            Err(_) => {
                let _ = child.start_kill();
                break Some(FetchError {
                    // A stall is usually a wedged connection — worth resuming via --continue.
                    message: "yt-dlp stalled (no progress) while downloading".into(),
                    retryable: true,
                });
            }
        }
    };

    let status = child.wait().await;
    // Drain any lines still buffered after the process ended so the log/classification sees them.
    while let Ok(line) = rx.try_recv() {
        match line {
            StreamLine::Out(l) if !l.trim().is_empty() => stdout_last = l,
            StreamLine::Err(l) => {
                stderr_buf.push_str(&l);
                stderr_buf.push('\n');
            }
            StreamLine::Out(_) => {}
        }
    }

    if let Some(err) = killed {
        log_full_stderr("download (killed)", url, &stderr_buf);
        return Err(err);
    }

    let status = status.map_err(|e| FetchError {
        message: format!("yt-dlp wait failed: {e}"),
        retryable: true,
    })?;
    if !status.success() {
        let message = log_and_reduce_stderr("download", url, &stderr_buf);
        return Err(FetchError {
            retryable: is_transient_failure(&stderr_buf),
            message,
        });
    }

    // Trust the printed path if it exists; else scan the workdir; else surface stderr so it isn't silent.
    let printed = stdout_last.trim();
    let path = Some(PathBuf::from(printed))
        .filter(|p| !printed.is_empty() && p.exists())
        .or_else(|| find_output(workdir, id))
        .ok_or_else(|| {
            let last = log_and_reduce_stderr("download (no output file)", url, &stderr_buf);
            FetchError {
                retryable: is_transient_failure(&stderr_buf),
                message: format!("yt-dlp finished but produced no output file (stderr: {last})"),
            }
        })?;
    Ok((path, output_mime(audio_only).to_string()))
}

/// The most informative single line of a yt-dlp failure (its last stderr line), for surfacing to the client.
fn last_error_line(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("yt-dlp failed")
        .to_string()
}

/// Log the full yt-dlp stderr server-side at warn level. The client only ever sees the concise last
/// line, which can hide the real cause (e.g. a DRM/geo message on an earlier line), so a support
/// diagnosis needs only the server log, not a live repro.
fn log_full_stderr(op: &str, url: &str, stderr: &str) {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        warn!("yt-dlp {op} failed for {url} (no stderr)");
    } else {
        warn!("yt-dlp {op} failed for {url}; full stderr:\n{trimmed}");
    }
}

/// Log the full stderr (via [`log_full_stderr`]) and return its last line for the client toast.
fn log_and_reduce_stderr(op: &str, url: &str, stderr: &str) -> String {
    log_full_stderr(op, url, stderr);
    last_error_line(stderr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn audio_args_extract_m4a() {
        let args = build_fetch_args("abc", "https://y/w", Some(720), true, None, Path::new("/w"));
        assert!(args.windows(2).any(|w| w[0] == "-x"));
        assert!(args.windows(2).any(|w| w == ["--audio-format", "m4a"]));
        // Height is ignored for audio-only.
        assert!(!args.iter().any(|a| a.contains("height")));
        // URL is guarded by `--`.
        assert_eq!(args[args.len() - 2], "--");
        assert_eq!(args[args.len() - 1], "https://y/w");
    }

    #[test]
    fn bucket_args_cap_height() {
        let args = build_fetch_args("abc", "u", Some(480), false, None, Path::new("/w"));
        let f = args.iter().position(|a| a == "-f").unwrap();
        assert!(args[f + 1].contains("height<=480"));
        // Prefer a device-decodable H.264/AAC MP4 (else it can play audio-only). Fallback preserved.
        assert!(args[f + 1].starts_with("bv*[height<=480][vcodec^=avc1]+ba[acodec^=mp4a]"));
        assert!(args[f + 1].ends_with("/b[height<=480]/b"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--merge-output-format", "mp4"]));
    }

    #[test]
    fn best_args_have_no_height_cap_but_prefer_avc1() {
        let args = build_fetch_args("abc", "u", None, false, None, Path::new("/w"));
        let f = args.iter().position(|a| a == "-f").unwrap();
        assert!(!args[f + 1].contains("height"));
        assert!(args[f + 1].starts_with("bv*[vcodec^=avc1]+ba[acodec^=mp4a]"));
    }

    #[test]
    fn custom_format_id_is_merged_with_audio() {
        let args = build_fetch_args("abc", "u", None, false, Some("137"), Path::new("/w"));
        let f = args.iter().position(|a| a == "-f").unwrap();
        // Honor the explicit video pick; prefer AAC audio with a fallback.
        assert_eq!(args[f + 1], "137+ba[acodec^=mp4a]/137+ba/b");
    }

    #[test]
    fn output_template_uses_id_and_workdir() {
        let args = build_fetch_args("myid", "u", None, false, None, Path::new("/data/work"));
        let o = args.iter().position(|a| a == "-o").unwrap();
        assert_eq!(args[o + 1], "/data/work/myid.%(ext)s");
    }

    #[test]
    fn output_mime_maps_correctly() {
        assert_eq!(output_mime(true), "audio/mp4");
        assert_eq!(output_mime(false), "video/mp4");
    }

    #[test]
    fn fetch_args_include_resilience_flags() {
        let args = build_fetch_args("abc", "u", Some(720), false, None, Path::new("/w"));
        // --newline is load-bearing for the idle-timeout (progress must be line-separated).
        assert!(args.iter().any(|a| a == "--newline"));
        assert!(args.iter().any(|a| a == "--continue"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--concurrent-fragments", "4"]));
        assert!(args.windows(2).any(|w| w == ["--fragment-retries", "20"]));
        assert!(args.windows(2).any(|w| w == ["--socket-timeout", "30"]));
    }

    #[test]
    fn classify_permanent_failures_are_not_retried() {
        for s in [
            "ERROR: [youtube] x: This video is not available",
            "ERROR: [youtube] x: This video is DRM protected",
            "ERROR: [youtube] x: Private video. Sign in if you've been granted access",
            "ERROR: [youtube] x: Video unavailable. This video has been removed",
            "ERROR: [youtube] x: Sign in to confirm your age",
            "ERROR: The uploader has not made this video available in your country",
            "ERROR: Requested format is not available",
            "ERROR: unable to download webpage: HTTP Error 404: Not Found",
        ] {
            assert!(!is_transient_failure(s), "should NOT retry: {s}");
        }
    }

    #[test]
    fn classify_transient_failures_are_retried() {
        for s in [
            "ERROR: unable to download webpage: <urlopen error timed out>",
            "ERROR: Unable to download API page: HTTP Error 503: Service Unavailable",
            "ERROR: HTTP Error 429: Too Many Requests",
            "ERROR: [download] Got error: [Errno 104] Connection reset by peer",
            "ERROR: unable to download fragment 3",
            "WARNING: Temporary failure in name resolution",
        ] {
            assert!(is_transient_failure(s), "should retry: {s}");
        }
    }

    #[test]
    fn classify_unknown_failure_defaults_to_no_retry() {
        assert!(!is_transient_failure(
            "ERROR: something totally unexpected happened"
        ));
        assert!(!is_transient_failure(""));
    }

    #[test]
    fn max_concurrent_fetches_parses_and_defaults() {
        // Missing / empty / unparsable / zero all fall back to the safe default.
        assert_eq!(
            max_concurrent_fetches_from(None),
            DEFAULT_MAX_CONCURRENT_FETCHES
        );
        assert_eq!(
            max_concurrent_fetches_from(Some("")),
            DEFAULT_MAX_CONCURRENT_FETCHES
        );
        assert_eq!(
            max_concurrent_fetches_from(Some("  ")),
            DEFAULT_MAX_CONCURRENT_FETCHES
        );
        assert_eq!(
            max_concurrent_fetches_from(Some("lots")),
            DEFAULT_MAX_CONCURRENT_FETCHES
        );
        // 0 would deadlock every fetch, so it is never honored.
        assert_eq!(
            max_concurrent_fetches_from(Some("0")),
            DEFAULT_MAX_CONCURRENT_FETCHES
        );
        // A valid positive value is honored (surrounding whitespace tolerated).
        assert_eq!(max_concurrent_fetches_from(Some("1")), 1);
        assert_eq!(max_concurrent_fetches_from(Some("5")), 5);
        assert_eq!(max_concurrent_fetches_from(Some(" 3 ")), 3);
    }

    // Verifies the gating pattern the fetch dispatcher relies on: a Semaphore(N) never lets more
    // than N holders run at once, and every permit is released so nothing starves. Uses a fresh
    // semaphore (not the global) + a dummy async body so it stays fast and deterministic — no
    // network/yt-dlp — mirroring how the pure helpers above are unit-tested.
    #[tokio::test]
    async fn fetch_permit_caps_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        const CAP: usize = 2;
        const TASKS: usize = 6;
        let sem = Arc::new(tokio::sync::Semaphore::new(CAP));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..TASKS {
            let sem = Arc::clone(&sem);
            let live = Arc::clone(&live);
            let peak = Arc::clone(&peak);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.expect("permit");
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // Yield so siblings get a chance to run and expose any over-admission.
                tokio::task::yield_now().await;
                live.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.expect("task");
        }
        assert!(
            peak.load(Ordering::SeqCst) <= CAP,
            "never more than the cap running at once"
        );
        assert_eq!(live.load(Ordering::SeqCst), 0, "every permit released");
    }

    #[test]
    fn fetch_backoff_increases_and_is_capped() {
        assert!(fetch_backoff(1) < fetch_backoff(2));
        assert!(fetch_backoff(2) <= fetch_backoff(3));
        assert_eq!(fetch_backoff(3), fetch_backoff(9)); // capped
    }

    #[test]
    fn parse_formats_extracts_video_and_audio_skips_storyboard() {
        let json = r#"{
            "formats": [
                {"format_id":"sb0","ext":"mhtml","vcodec":"none","acodec":"none"},
                {"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","filesize":123},
                {"format_id":"137","ext":"mp4","vcodec":"avc1","acodec":"none","height":1080},
                {"format_id":"18","ext":"mp4","vcodec":"avc1","acodec":"mp4a","height":360}
            ]
        }"#;
        let fmts = parse_formats(json);
        assert_eq!(fmts.len(), 3, "storyboard must be dropped");
        let audio = fmts.iter().find(|f| f.format_id == "140").unwrap();
        assert!(audio.label.contains("audio only"));
        assert_eq!(audio.filesize, Some(123));
        let hd = fmts.iter().find(|f| f.format_id == "137").unwrap();
        assert_eq!(hd.height, Some(1080));
        assert!(hd.label.contains("1080p"));
    }

    #[test]
    fn parse_formats_handles_garbage() {
        assert!(parse_formats("not json").is_empty());
        assert!(parse_formats("{}").is_empty());
    }

    #[test]
    fn find_output_prefers_final_container_and_ignores_part() {
        let dir = std::env::temp_dir().join(format!("stash-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = "vid1";
        std::fs::write(dir.join(format!("{id}.mp4.part")), b"x").unwrap();
        std::fs::write(dir.join(format!("{id}.mp4")), b"x").unwrap();
        let found = find_output(&dir, id).unwrap();
        assert_eq!(found.extension().unwrap(), "mp4");
        assert!(!found.to_string_lossy().ends_with(".part"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_workdir_removes_only_matching_prefix() {
        let dir = std::env::temp_dir().join(format!("stash-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vid.f137.mp4.part"), b"x").unwrap();
        std::fs::write(dir.join("vid.mp4"), b"x").unwrap();
        std::fs::write(dir.join("other.mp4"), b"x").unwrap();
        cleanup_workdir(&dir, "vid");
        assert!(!dir.join("vid.f137.mp4.part").exists());
        assert!(!dir.join("vid.mp4").exists());
        assert!(dir.join("other.mp4").exists(), "must not touch other ids");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_output_none_when_missing() {
        let dir = std::env::temp_dir().join(format!("stash-media-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(find_output(&dir, "nope").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Real network + yt-dlp (opt-in): `cargo test -- --ignored`. Needs yt-dlp+ffmpeg + network. ─
    const CLIP: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw"; // "Me at the zoo", 19s

    #[tokio::test]
    #[ignore = "hits YouTube; run with --ignored"]
    async fn live_list_formats_returns_media() {
        let fmts = list_formats(CLIP).await.expect("list_formats");
        assert!(!fmts.is_empty());
        assert!(
            fmts.iter().any(|f| f.height.is_some()),
            "expected a video format"
        );
    }

    #[tokio::test]
    #[ignore = "hits YouTube + downloads; run with --ignored"]
    async fn live_fetch_audio_produces_file() {
        let dir = std::env::temp_dir().join(format!("stash-media-live-{}", std::process::id()));
        let (path, mime) = fetch("liveid", CLIP, None, true, None, &dir)
            .await
            .expect("fetch");
        assert!(path.exists());
        assert_eq!(mime, "audio/mp4");
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_available_finds_and_rejects() {
        // An absolute path to a real executable resolves true; a bogus path resolves false.
        assert!(binary_available("/bin/sh"), "/bin/sh should be executable");
        assert!(!binary_available("/nonexistent/definitely-not-here"));
        // A non-executable regular file (this source dir's Cargo.toml) is rejected.
        assert!(!is_runnable(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/Cargo.toml"
        ))));
    }

    #[test]
    fn availability_reports_missing_binary() {
        // Point the yt-dlp override at a path that can't exist → feature reports unsupported.
        std::env::set_var("STASH_YTDLP", "/nonexistent/yt-dlp-xyz");
        let r = availability();
        std::env::remove_var("STASH_YTDLP");
        assert!(r.is_err());
        assert_eq!(r.unwrap_err(), UNSUPPORTED_MSG);
    }

    #[test]
    fn extract_host_parses_scheme_authority() {
        assert_eq!(
            extract_host("https://youtube.com/watch?v=x"),
            Some(("youtube.com".to_string(), 443))
        );
        assert_eq!(
            extract_host("http://example.com:8080/a"),
            Some(("example.com".to_string(), 8080))
        );
        assert_eq!(
            extract_host("http://user:pass@10.0.0.1/x"),
            Some(("10.0.0.1".to_string(), 80))
        );
        assert_eq!(
            extract_host("http://[::1]:9000/x"),
            Some(("::1".to_string(), 9000))
        );
        assert_eq!(extract_host("ftp://example.com"), None);
        assert_eq!(extract_host("http://"), None);
    }

    #[test]
    fn is_public_ip_rejects_internal_targets() {
        let internal = [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.5.5",
            "169.254.169.254", // cloud metadata
            "100.64.0.1",      // CGNAT
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1", // v4-mapped loopback
            "0.1.2.3",
            "224.0.0.1",
            "239.255.255.250", // SSDP
            "240.0.0.1",
            "198.18.0.1",
            "192.0.0.8",
            "100.100.100.100", // Tailscale
            "ff02::1",
            "fec0::1",
            "2001:db8::1",
            "64:ff9b::a00:1",  // NAT64 → 10.0.0.1
            "2002:c0a8:101::", // 6to4 → 192.168.1.1
            "::10.0.0.1",      // IPv4-compatible
        ];
        for s in internal {
            assert!(
                !is_public_ip(&s.parse().unwrap()),
                "{s} must be treated as non-public"
            );
        }
        let public = [
            "8.8.8.8",
            "1.1.1.1",
            "142.250.72.196",
            "2606:4700:4700::1111",
            "64:ff9b::808:808", // NAT64 → 8.8.8.8
            "2002:808:808::1",  // 6to4 → 8.8.8.8
        ];
        for s in public {
            assert!(is_public_ip(&s.parse().unwrap()), "{s} must be public");
        }
    }

    #[tokio::test]
    async fn url_target_rejects_loopback_literal() {
        assert!(!url_target_is_public("http://127.0.0.1:8080/x").await);
        assert!(!url_target_is_public("http://[::1]/x").await);
        assert!(!url_target_is_public("ftp://8.8.8.8").await);
        assert!(url_target_is_public("http://8.8.8.8/x").await);
    }
}
