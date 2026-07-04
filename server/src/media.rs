//! Server-delegated media fetch for stream links (YouTube etc.) via yt-dlp.
//!
//! The session layer calls [`fetch`] to download a link's media into the data dir and [`list_formats`]
//! to populate the client's "Custom…" resolution dialog. The argument-building and JSON-parsing
//! helpers are kept pure so they can be unit-tested without invoking yt-dlp or the network.

use crate::protocol::MediaFormat;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// The yt-dlp binary. Override with `STASH_YTDLP` for a non-PATH install (e.g. inside Docker).
fn ytdlp_bin() -> String {
    std::env::var("STASH_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string())
}

/// The ffmpeg binary yt-dlp shells out to for merging/extraction. Override with `STASH_FFMPEG`.
fn ffmpeg_bin() -> String {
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
fn is_runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_runnable(p: &Path) -> bool {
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
fn binary_available(bin: &str) -> bool {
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

/// True only for addresses safe to hand to yt-dlp — i.e. not loopback/private/link-local/CGNAT/
/// unspecified/broadcast/documentation (and the v6 equivalents / v4-mapped v6).
fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || is_v4_cgnat(v4))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(&IpAddr::V4(v4));
            }
            !(v6.is_loopback() || v6.is_unspecified() || is_v6_ula(v6) || is_v6_link_local(v6))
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
    ];
    if audio_only {
        args.push("-f".into());
        args.push("ba/b".into());
        args.push("-x".into());
        args.push("--audio-format".into());
        args.push("m4a".into());
    } else {
        let selector = if let Some(fid) = format_id {
            format!("{fid}+ba/b")
        } else if let Some(h) = height {
            // Prefer video ≤ h merged with best audio; then a combined stream ≤ h; then, as a last
            // resort, best available (unconstrained) so a fetch never fails just because nothing
            // matched the height cap.
            format!("bv*[height<={h}]+ba/b[height<={h}]/b")
        } else {
            "bv*+ba/b".into()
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
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        Command::new(ytdlp_bin())
            .args(["-J", "--no-warnings", "--no-playlist", "--", url])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp timed out while scanning formats".to_string())?
    .map_err(|e| format!("yt-dlp spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(last_error_line(&output.stderr));
    }
    Ok(parse_formats(&String::from_utf8_lossy(&output.stdout)))
}

/// Fetch a link's media into `workdir`. On success returns the produced file path and its mime;
/// the caller renames it into files/<id>. Network + subprocess (can take a while for large videos).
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
    // Cap the whole download so a stuck yt-dlp/ffmpeg can't hold the slot forever (kill_on_drop
    // reaps the child when the timeout future is dropped).
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(1800),
        Command::new(ytdlp_bin())
            .args(&args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp timed out while downloading".to_string())?
    .map_err(|e| format!("yt-dlp spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(last_error_line(&output.stderr));
    }
    // yt-dlp printed the final path (after_move:filepath). Trust it if it exists; otherwise fall back
    // to scanning the workdir, and if that also fails surface yt-dlp's stderr so it isn't silent.
    let printed = String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| PathBuf::from(l.trim()));
    let path = printed
        .filter(|p| p.exists())
        .or_else(|| find_output(workdir, id))
        .ok_or_else(|| {
            format!(
                "yt-dlp finished but produced no output file (stderr: {})",
                last_error_line(&output.stderr)
            )
        })?;
    Ok((path, output_mime(audio_only).to_string()))
}

/// The most informative single line of a yt-dlp failure (its last stderr line), for surfacing to the client.
fn last_error_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("yt-dlp failed")
        .to_string()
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
        assert!(args
            .windows(2)
            .any(|w| w == ["--merge-output-format", "mp4"]));
    }

    #[test]
    fn best_args_have_no_height_cap() {
        let args = build_fetch_args("abc", "u", None, false, None, Path::new("/w"));
        let f = args.iter().position(|a| a == "-f").unwrap();
        assert!(!args[f + 1].contains("height"));
    }

    #[test]
    fn custom_format_id_is_merged_with_audio() {
        let args = build_fetch_args("abc", "u", None, false, Some("137"), Path::new("/w"));
        let f = args.iter().position(|a| a == "-f").unwrap();
        assert_eq!(args[f + 1], "137+ba/b");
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
