//! Which yt-dlp binary the server runs, and keeping it up to date.
//!
//! yt-dlp breaks whenever YouTube changes its player code, so a long-running server needs a fresh
//! copy. Relying on `yt-dlp -U` against whatever is on `PATH` doesn't work in practice: yt-dlp
//! refuses to touch package-manager installs (apt/brew/pip), and the standalone binary usually sits
//! root-owned in `/usr/local/bin` while the server runs as an unprivileged user — `-U` then fails
//! with "Insufficient permissions" on every cycle.
//!
//! So the server manages its **own** copy in `<data_dir>/bin/`, a directory it always owns. It
//! downloads the platform's standalone release binary (no Python needed), verifies it against the
//! release's `SHA2-256SUMS`, checks it runs, and swaps it in with an atomic rename. In Docker that
//! directory lives on the `/data` volume, so the update also survives container restarts.
//! 32-bit ARM Linux (Raspberry Pi OS 32-bit) only gets a zipped build — an executable plus its
//! libraries — which is unpacked into `<data_dir>/bin/dist/<checksum>/`, with `bin/yt-dlp` a
//! symlink to it.
//!
//! Resolution order for the binary that actually runs:
//!   1. `STASH_YTDLP` — an explicit override; updated (best-effort) with yt-dlp's own `-U`.
//!   2. `<data_dir>/bin/yt-dlp` — the server-managed copy, once installed.
//!   3. `yt-dlp` on `PATH`.
//!
//! Updates never replace the binary under a running download: fetches and format scans hold a
//! shared [`run_guard`], and the swap (or an in-place `-U`) takes it exclusively, waiting for
//! running yt-dlp processes to finish first.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use tracing::{info, warn};

/// Where release assets are downloaded from. `latest/download/<asset>` redirects to the newest
/// stable release's asset.
const RELEASE_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";
/// Checksum manifest published with every yt-dlp release (`<sha256>  <asset>` per line).
const SUMS_ASSET: &str = "SHA2-256SUMS";

/// Default hours between update attempts when no override is set.
const UPDATE_DEFAULT_HOURS: u64 = 24;
/// Ceiling for one download of the release binary (~35 MB) or one `-U` run.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(600);
/// Ceiling for the `--version` sanity check of a freshly downloaded binary (the PyInstaller build
/// unpacks itself on first run, which can take a few seconds on slow storage).
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(120);
/// How often to re-check whether running downloads have finished while an update waits to swap.
const LOCK_POLL: Duration = Duration::from_secs(30);
/// Give up on an update cycle if downloads keep the binary busy for this long; the next cycle
/// tries again.
const LOCK_MAX_WAIT: Duration = Duration::from_secs(2 * 3600);

// ── Binary resolution ───────────────────────────────────────────────────────────

/// `<data_dir>/bin`, set once at startup by [`init`]. Unset (e.g. in unit tests) = no managed copy.
static MANAGED_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Record the data dir so the managed copy can be found/installed. Call once at startup.
pub fn init(data_dir: &str) {
    let dir = Path::new(data_dir).join("bin");
    // Absolute, so the path stays valid regardless of the child's working directory.
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let _ = MANAGED_DIR.set(dir);
}

/// File name of the managed binary on this OS.
fn managed_file_name(os: &str) -> &'static str {
    if os == "windows" {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

/// Full path of the managed copy (whether or not it exists yet).
fn managed_path() -> Option<PathBuf> {
    MANAGED_DIR
        .get()
        .map(|d| d.join(managed_file_name(std::env::consts::OS)))
}

/// Where the yt-dlp that will run comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `STASH_YTDLP` — the operator pinned a specific binary.
    Override(String),
    /// The server-managed copy in `<data_dir>/bin`.
    Managed(PathBuf),
    /// Plain `yt-dlp`, searched on `PATH`.
    Path,
}

impl Source {
    pub fn bin(&self) -> String {
        match self {
            Source::Override(s) => s.clone(),
            Source::Managed(p) => p.to_string_lossy().into_owned(),
            Source::Path => "yt-dlp".to_string(),
        }
    }
}

/// Pure resolution rule (see the module docs), so it can be unit-tested.
fn resolve_from(override_bin: Option<&str>, managed: Option<(&Path, bool)>) -> Source {
    if let Some(s) = override_bin.map(str::trim).filter(|s| !s.is_empty()) {
        return Source::Override(s.to_string());
    }
    match managed {
        Some((p, true)) => Source::Managed(p.to_path_buf()),
        _ => Source::Path,
    }
}

pub fn resolve() -> Source {
    let managed = managed_path();
    let managed_ok = managed.as_deref().map(crate::media::is_runnable);
    resolve_from(
        std::env::var("STASH_YTDLP").ok().as_deref(),
        managed.as_deref().zip(managed_ok),
    )
}

/// The yt-dlp binary to run right now.
pub fn bin() -> String {
    resolve().bin()
}

// ── Run/update exclusion ────────────────────────────────────────────────────────

fn run_lock() -> &'static RwLock<()> {
    static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(()))
}

/// Held for the lifetime of every yt-dlp invocation (fetch attempt, format scan) so an update can't
/// replace the binary underneath it. Only blocks while an update is actually swapping the binary.
pub async fn run_guard() -> RwLockReadGuard<'static, ()> {
    run_lock().read().await
}

/// Exclusive access for replacing the binary. Polls with `try_write` instead of queueing on the
/// lock, so a long-running download never makes *new* fetches wait behind a pending update.
/// `None` if downloads kept it busy past [`LOCK_MAX_WAIT`].
async fn exclusive() -> Option<RwLockWriteGuard<'static, ()>> {
    let started = std::time::Instant::now();
    let mut announced = false;
    loop {
        if let Ok(g) = run_lock().try_write() {
            return Some(g);
        }
        if started.elapsed() >= LOCK_MAX_WAIT {
            return None;
        }
        if !announced {
            info!(
                "yt-dlp update: waiting for running downloads to finish before swapping the binary"
            );
            announced = true;
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
}

// ── Release asset selection / checksums ─────────────────────────────────────────

/// The standalone release asset for a platform. `musl` only matters on Linux. 32-bit ARM Linux
/// (Raspberry Pi OS 32-bit) only gets a zipped PyInstaller directory, see [`install_zip_dist`].
/// Platforms without any standalone build fall back to the `yt-dlp` zipapp, which needs a recent
/// `python3` (3.10+ as of 2026).
fn asset_name(os: &str, arch: &str, musl: bool) -> &'static str {
    match (os, arch, musl) {
        ("linux", "x86_64", false) => "yt-dlp_linux",
        ("linux", "x86_64", true) => "yt-dlp_musllinux",
        ("linux", "aarch64", false) => "yt-dlp_linux_aarch64",
        ("linux", "aarch64", true) => "yt-dlp_musllinux_aarch64",
        ("linux", "arm", false) => "yt-dlp_linux_armv7l.zip",
        ("macos", _, _) => "yt-dlp_macos", // universal binary
        ("windows", "x86_64", _) => "yt-dlp.exe",
        ("windows", "aarch64", _) => "yt-dlp_arm64.exe",
        ("windows", "x86", _) => "yt-dlp_x86.exe",
        _ => "yt-dlp",
    }
}

/// Whether the *host* uses musl libc (Alpine etc.). Checked at runtime, not from our own build
/// target: the server release is a static musl binary that usually runs on glibc hosts.
fn host_is_musl() -> bool {
    std::env::consts::OS == "linux"
        && Path::new(&format!("/lib/ld-musl-{}.so.1", std::env::consts::ARCH)).exists()
}

fn host_asset() -> &'static str {
    asset_name(std::env::consts::OS, std::env::consts::ARCH, host_is_musl())
}

/// Find `asset`'s lowercase hex SHA-256 in a `SHA2-256SUMS` manifest.
fn parse_sums(manifest: &str, asset: &str) -> Option<String> {
    manifest.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        // `sha256sum` marks binary-mode entries with a leading '*'.
        let name = parts.next()?.trim_start_matches('*');
        (name == asset && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// ── Update scheduling ──────────────────────────────────────────────────────────

/// Interval between update attempts, from the environment. `None` = disabled.
/// `STASH_YTDLP_AUTOUPDATE=0` disables it (and, with it, installing the managed copy);
/// `STASH_YTDLP_UPDATE_HOURS` overrides the 24 h default (`0` also disables; an unparsable value
/// keeps the default).
pub fn update_interval() -> Option<Duration> {
    update_interval_from(
        std::env::var("STASH_YTDLP_AUTOUPDATE").ok().as_deref(),
        std::env::var("STASH_YTDLP_UPDATE_HOURS").ok().as_deref(),
    )
}

fn update_interval_from(autoupdate: Option<&str>, hours: Option<&str>) -> Option<Duration> {
    if autoupdate.map(str::trim) == Some("0") {
        return None;
    }
    let h = match hours.map(str::trim) {
        None | Some("") => UPDATE_DEFAULT_HOURS,
        Some(s) => {
            match s.parse::<u64>() {
                Ok(h) => h,
                Err(_) => {
                    warn!("STASH_YTDLP_UPDATE_HOURS='{s}' is not a number; using {UPDATE_DEFAULT_HOURS}");
                    UPDATE_DEFAULT_HOURS
                }
            }
        }
    };
    (h > 0).then(|| Duration::from_secs(h * 3600))
}

/// One update attempt. Best-effort by design: every failure only logs, and the next cycle retries.
pub async fn run_update() {
    match resolve() {
        Source::Override(bin) => self_update_in_place(&bin).await,
        Source::Managed(path) => {
            if let Err(e) = update_managed(&path, false).await {
                warn!("yt-dlp update failed (will retry next cycle): {e}");
            }
        }
        Source::Path => {
            let Some(path) = managed_path() else {
                return;
            };
            // Only install when the feature could actually work — without ffmpeg there is no point
            // downloading ~35 MB the server can't use.
            if !crate::media::ffmpeg_available() {
                info!(
                    "yt-dlp: not installing a server-managed copy because ffmpeg is missing \
                     (install ffmpeg to enable stream-link downloads)"
                );
                return;
            }
            info!(
                "yt-dlp: installing a server-managed copy at {} (takes precedence over any yt-dlp on \
                 PATH; set STASH_YTDLP to pin a specific binary, STASH_YTDLP_AUTOUPDATE=0 to opt out)",
                path.display()
            );
            if let Err(e) = update_managed(&path, true).await {
                warn!("yt-dlp install failed (will retry next cycle): {e}");
            }
        }
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("stash-server")
        .connect_timeout(Duration::from_secs(30))
        .timeout(UPDATE_TIMEOUT)
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

async fn get_bytes(client: &reqwest::Client, asset: &str) -> Result<Vec<u8>, String> {
    let url = format!("{RELEASE_BASE}/{asset}");
    let resp = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("download of {asset} failed: {e}"))?;
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("download of {asset} failed: {e}"))
}

/// Install or refresh the managed copy at `dest`. Cheap when already current: compares the local
/// file's hash with the release manifest and only downloads on a mismatch.
async fn update_managed(dest: &Path, installing: bool) -> Result<(), String> {
    let dir = dest
        .parent()
        .ok_or_else(|| format!("bad managed path {}", dest.display()))?;
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // Leftover from a swap on Windows, where a running .exe can be renamed but not deleted.
    let _ = tokio::fs::remove_file(dir.join("yt-dlp.old")).await;

    let asset = host_asset();
    let client = http_client()?;

    // Two rounds: the manifest and the asset are fetched via separate `latest` redirects, so a
    // release published in between yields a mismatch — re-reading the manifest resolves that.
    let mut last_err = String::new();
    for _ in 0..2 {
        let manifest = get_bytes(&client, SUMS_ASSET).await?;
        let manifest = String::from_utf8_lossy(&manifest);
        let expected = parse_sums(&manifest, asset)
            .ok_or_else(|| format!("{asset} not listed in the release's {SUMS_ASSET}"))?;

        if !installing && is_current(dest, asset, &expected).await {
            info!("yt-dlp update: server-managed yt-dlp is up to date");
            return Ok(());
        }

        let bytes = get_bytes(&client, asset).await?;
        let got = sha256_hex(&bytes);
        if got != expected {
            last_err = format!("checksum mismatch for {asset} (expected {expected}, got {got})");
            continue;
        }
        if let Some(exe) = asset.strip_suffix(".zip") {
            return install_zip_dist(dest, dir, bytes, &expected, exe, installing).await;
        }
        return install_verified(dest, dir, &bytes, installing).await;
    }
    Err(last_err)
}

/// Whether the managed copy at `dest` is the release build with checksum `sha`.
async fn is_current(dest: &Path, asset: &str, sha: &str) -> bool {
    if asset.ends_with(".zip") {
        // `dest` is a link into `dist/<checksum prefix>/`.
        return tokio::fs::read_link(dest)
            .await
            .is_ok_and(|t| t.starts_with(Path::new(DIST_DIR).join(dist_name(sha))))
            && crate::media::is_runnable(dest);
    }
    tokio::fs::read(dest)
        .await
        .is_ok_and(|current| sha256_hex(&current) == sha)
}

/// Subdirectory of `<data_dir>/bin` holding unpacked zip releases, one directory per release.
const DIST_DIR: &str = "dist";

fn dist_name(sha: &str) -> &str {
    &sha[..16.min(sha.len())]
}

/// Install a release that ships as a zipped directory (an executable plus its `_internal/`
/// libraries): unpack it into `dist/<checksum prefix>/`, check it runs, then point `dest` at it
/// with a symlink swapped in atomically. Older unpacked releases are deleted while the exclusive
/// lock is held, so no running download can still be using them.
async fn install_zip_dist(
    dest: &Path,
    dir: &Path,
    zip_bytes: Vec<u8>,
    sha: &str,
    exe: &str,
    installing: bool,
) -> Result<(), String> {
    let dist = dir.join(DIST_DIR);
    let name = dist_name(sha).to_string();
    let target = dist.join(&name);
    let staging = dist.join(format!(".{name}.download"));
    {
        let (staging, target) = (staging.clone(), target.clone());
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let _ = std::fs::remove_dir_all(&staging);
            std::fs::create_dir_all(&staging)
                .map_err(|e| format!("cannot create {}: {e}", staging.display()))?;
            if let Err(e) = unpack_zip(&zip_bytes, &staging) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
            // Not the current release (that would have been "up to date"), so nothing runs from it.
            let _ = std::fs::remove_dir_all(&target);
            std::fs::rename(&staging, &target)
                .map_err(|e| format!("cannot move {} into place: {e}", staging.display()))
        })
        .await
        .map_err(|e| format!("unpacking failed: {e}"))??;
    }

    let exe_path = target.join(exe);
    let version = match binary_version(&exe_path).await {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&target).await;
            return Err(format!(
                "downloaded yt-dlp does not run ({e}){}; keeping the current one",
                run_failure_hint(&e, dir)
            ));
        }
    };

    let Some(_exclusive) = exclusive().await else {
        return Err("downloads kept yt-dlp busy for too long; skipping this cycle".into());
    };
    swap_link(&Path::new(DIST_DIR).join(&name).join(exe), dir, dest)
        .map_err(|e| format!("cannot replace {}: {e}", dest.display()))?;
    // Prune older releases (and leftovers of interrupted installs).
    if let Ok(entries) = std::fs::read_dir(&dist) {
        for entry in entries.flatten() {
            if entry.file_name() != name.as_str() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    if installing {
        info!(
            "yt-dlp: installed server-managed yt-dlp {version} at {}",
            dest.display()
        );
    } else {
        info!("yt-dlp update: updated server-managed yt-dlp to {version}");
    }
    Ok(())
}

/// Unpack a zip into `out`, keeping the archive's Unix permissions. Rejects entries that would
/// land outside `out` (`..`, absolute paths) and symlinks — yt-dlp's release has neither.
fn unpack_zip(bytes: &[u8], out: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("bad zip archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("bad zip archive: {e}"))?;
        let label = entry
            .name()
            .map(|n| n.into_owned())
            .unwrap_or_else(|_| format!("entry {i}"));
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| format!("unsafe path in zip archive: {label}"))?;
        if entry.is_symlink() {
            return Err(format!("unexpected symlink in zip archive: {label}"));
        }
        let path = out.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)
                .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let mut file = std::fs::File::create(&path)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        std::io::copy(&mut entry, &mut file).map_err(|e| format!("cannot unpack {label}: {e}"))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o755));
        }
    }
    Ok(())
}

/// Atomically make `dest` a symlink to `target` (relative to `dir`).
#[cfg(unix)]
fn swap_link(target: &Path, dir: &Path, dest: &Path) -> std::io::Result<()> {
    let tmp = dir.join(".yt-dlp.link");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    std::fs::rename(&tmp, dest).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(not(unix))]
fn swap_link(_target: &Path, _dir: &Path, _dest: &Path) -> std::io::Result<()> {
    // Zipped releases are only selected for 32-bit ARM Linux.
    Err(std::io::Error::other(
        "zipped yt-dlp releases are only supported on Unix",
    ))
}

/// Extra explanation for a freshly downloaded yt-dlp that fails its `--version` check.
fn run_failure_hint(err: &str, dir: &Path) -> String {
    if err.contains("ermission denied") {
        format!(
            " — is {} (or the temp dir it unpacks into) mounted noexec?",
            dir.display()
        )
    } else if err.contains("unsupported version of Python") {
        " — there is no standalone yt-dlp build for this platform, and the Python version needs a \
         newer python3 than this system has; install a newer Python or point STASH_YTDLP at a \
         working yt-dlp"
            .to_string()
    } else {
        String::new()
    }
}

/// Write a checksum-verified binary next to `dest`, make sure it runs, and atomically swap it in.
async fn install_verified(
    dest: &Path,
    dir: &Path,
    bytes: &[u8],
    installing: bool,
) -> Result<(), String> {
    let tmp = dir.join(format!(".yt-dlp.download{}", std::env::consts::EXE_SUFFIX));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(|e| format!("cannot chmod {}: {e}", tmp.display()))?;
    }

    let version = match binary_version(&tmp).await {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!(
                "downloaded yt-dlp does not run ({e}){}; keeping the current one",
                run_failure_hint(&e, dir)
            ));
        }
    };

    let Some(_exclusive) = exclusive().await else {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err("downloads kept yt-dlp busy for too long; skipping this cycle".into());
    };
    swap_into_place(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {e}", dest.display())
    })?;
    if installing {
        info!(
            "yt-dlp: installed server-managed yt-dlp {version} at {}",
            dest.display()
        );
    } else {
        info!("yt-dlp update: updated server-managed yt-dlp to {version}");
    }
    Ok(())
}

/// Replace `dest` with `tmp`. On Unix `rename` replaces atomically (running processes keep the old
/// inode). Windows can't rename over an existing file, but can rename one that is running — so the
/// current copy is moved aside first and deleted on the next cycle.
fn swap_into_place(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    if cfg!(windows) && dest.exists() {
        let old = dest.with_file_name("yt-dlp.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(dest, &old)?;
        if let Err(e) = std::fs::rename(tmp, dest) {
            let _ = std::fs::rename(&old, dest);
            return Err(e);
        }
        let _ = std::fs::remove_file(&old);
        return Ok(());
    }
    std::fs::rename(tmp, dest)
}

/// `<bin> --version`, trimmed.
async fn binary_version(bin: &Path) -> Result<String, String> {
    let out = tokio::time::timeout(
        VERSION_CHECK_TIMEOUT,
        Command::new(bin)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || v.is_empty() {
        return Err(format!(
            "exit {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(v)
}

// ── In-place `-U` for an operator-pinned binary (STASH_YTDLP) ─────────────────────

/// The one line of `-U` output worth logging: the last non-empty line of stdout on success
/// ("yt-dlp is up to date …" / "Updated yt-dlp to …"), of stderr on failure (the ERROR line),
/// falling back to the other stream when the preferred one is silent.
fn update_verdict(success: bool, stdout: &str, stderr: &str) -> String {
    let last_line = |s: &str| {
        s.lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    };
    let (preferred, fallback) = if success {
        (stdout, stderr)
    } else {
        (stderr, stdout)
    };
    last_line(preferred)
        .or_else(|| last_line(fallback))
        .unwrap_or_else(|| "(no output)".to_string())
}

/// An actionable hint for the two `-U` failures that will never fix themselves.
fn self_update_hint(verdict: &str) -> Option<&'static str> {
    if verdict.contains("Insufficient permissions") {
        Some(
            "the server's user can't write the yt-dlp binary or its directory. Unset STASH_YTDLP \
             to let the server manage its own copy in <data_dir>/bin, or fix the ownership",
        )
    } else if verdict.contains("package manager") || verdict.contains("cannot update") {
        Some(
            "this yt-dlp is managed by a package manager, which -U won't touch. Unset STASH_YTDLP \
             to let the server manage its own copy in <data_dir>/bin, or update it with that \
             package manager",
        )
    } else {
        None
    }
}

/// `yt-dlp -U` on the pinned binary, holding the run lock exclusively: for the zipapp build `-U`
/// rewrites the file in place, which would corrupt a download that is running from it.
async fn self_update_in_place(bin: &str) {
    if !crate::media::binary_available(bin) {
        info!("yt-dlp update: STASH_YTDLP={bin} is not an executable, skipping");
        return;
    }
    let Some(_exclusive) = exclusive().await else {
        warn!("yt-dlp update: downloads kept yt-dlp busy for too long; skipping this cycle");
        return;
    };
    let result = tokio::time::timeout(
        UPDATE_TIMEOUT,
        Command::new(bin)
            .arg("-U")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match result {
        Err(_) => warn!(
            "yt-dlp self-update timed out after {}s",
            UPDATE_TIMEOUT.as_secs()
        ),
        Ok(Err(e)) => warn!("yt-dlp self-update spawn failed: {e}"),
        Ok(Ok(out)) => {
            let verdict = update_verdict(
                out.status.success(),
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
            );
            if out.status.success() {
                info!("yt-dlp self-update: {verdict}");
            } else if let Some(hint) = self_update_hint(&verdict) {
                warn!("yt-dlp self-update failed: {verdict} — {hint}");
            } else {
                warn!("yt-dlp self-update failed (will retry next cycle): {verdict}");
            }
        }
    }
}

// ── Startup diagnostics ───────────────────────────────────────────────────────────

/// Log which yt-dlp will be used and whether YouTube will work well with it. Called once at startup.
pub fn log_startup_status(autoupdate: bool) {
    let source = resolve();
    match &source {
        Source::Override(b) => info!("yt-dlp: using STASH_YTDLP={b} (updated with its own -U)"),
        Source::Managed(p) => info!("yt-dlp: using server-managed copy at {}", p.display()),
        Source::Path if crate::media::binary_available("yt-dlp") => {
            if autoupdate {
                info!("yt-dlp: found on PATH; a server-managed copy will be installed shortly");
            } else {
                info!("yt-dlp: using yt-dlp from PATH (auto-update disabled)");
            }
        }
        Source::Path => {
            if !autoupdate {
                info!("yt-dlp: not installed and auto-update disabled — stream-link downloads unavailable");
            }
        }
    }
    if crate::media::ffmpeg_available() {
        match js_runtime() {
            JsRuntime::Deno => {}
            JsRuntime::Other(name) => info!(
                "yt-dlp: Deno not found; using {name} as yt-dlp's JavaScript runtime for YouTube"
            ),
            JsRuntime::None => warn!(
                "yt-dlp: no JavaScript runtime found on PATH (Deno, Node.js, QuickJS or Bun). \
                 YouTube downloads need one and may miss formats or fail without it — install Deno \
                 (https://deno.com), or Node.js 22 where Deno has no build (32-bit ARM)"
            ),
        }
    }
}

// ── JavaScript runtime ─────────────────────────────────────────────────────────

/// Since late 2025 yt-dlp needs an external JavaScript runtime for full YouTube support, and only
/// Deno is enabled by default. Deno has no 32-bit ARM build, so e.g. a Raspberry Pi more likely has
/// Node.js: when Deno is missing, the first other runtime found is enabled explicitly.
/// (yt-dlp name, binary name), in yt-dlp's own preference order.
const JS_RUNTIMES: &[(&str, &str)] = &[
    ("deno", "deno"),
    ("node", "node"),
    ("quickjs", "qjs"),
    ("bun", "bun"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsRuntime {
    /// Deno is installed — yt-dlp's default, nothing to pass.
    Deno,
    /// Another runtime, enabled with `--js-runtimes <name>`.
    Other(&'static str),
    None,
}

fn pick_js_runtime(available: impl Fn(&str) -> bool) -> JsRuntime {
    match JS_RUNTIMES.iter().find(|(_, bin)| available(bin)) {
        Some(("deno", _)) => JsRuntime::Deno,
        Some((name, _)) => JsRuntime::Other(name),
        None => JsRuntime::None,
    }
}

/// Looked up once (at the first call); installing a runtime later takes a restart.
fn js_runtime() -> JsRuntime {
    static RT: OnceLock<JsRuntime> = OnceLock::new();
    *RT.get_or_init(|| pick_js_runtime(crate::media::binary_available))
}

/// Arguments to put before every yt-dlp invocation to enable the JavaScript runtime.
pub fn js_runtime_args() -> Vec<&'static str> {
    match js_runtime() {
        JsRuntime::Other(name) => vec!["--js-runtimes", name],
        JsRuntime::Deno | JsRuntime::None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_interval_defaults_to_24h() {
        assert_eq!(
            update_interval_from(None, None),
            Some(Duration::from_secs(24 * 3600))
        );
        assert_eq!(
            update_interval_from(Some("1"), None),
            Some(Duration::from_secs(24 * 3600))
        );
    }

    #[test]
    fn update_interval_disabled_by_master_switch_or_zero_hours() {
        assert_eq!(update_interval_from(Some("0"), None), None);
        assert_eq!(update_interval_from(Some("0"), Some("6")), None);
        assert_eq!(update_interval_from(None, Some("0")), None);
    }

    #[test]
    fn update_interval_honors_hours_override_and_survives_garbage() {
        assert_eq!(
            update_interval_from(None, Some("6")),
            Some(Duration::from_secs(6 * 3600))
        );
        assert_eq!(
            update_interval_from(None, Some("often")),
            Some(Duration::from_secs(24 * 3600))
        );
        assert_eq!(
            update_interval_from(None, Some("")),
            Some(Duration::from_secs(24 * 3600))
        );
    }

    #[test]
    fn update_verdict_picks_the_right_stream() {
        assert_eq!(
            update_verdict(
                true,
                "Latest version: stable@2026.07.10\nyt-dlp is up to date\n",
                ""
            ),
            "yt-dlp is up to date"
        );
        assert_eq!(
            update_verdict(
                false,
                "checking...\n",
                "ERROR: Insufficient permissions to write to /usr/local/bin\n"
            ),
            "ERROR: Insufficient permissions to write to /usr/local/bin"
        );
        assert_eq!(update_verdict(false, "some note\n", "\n"), "some note");
        assert_eq!(update_verdict(true, "", ""), "(no output)");
    }

    #[test]
    fn self_update_hint_recognizes_unfixable_failures() {
        // Exact messages from yt-dlp's update.py.
        assert!(self_update_hint(
            "ERROR: Insufficient permissions to write to /usr/local/bin/yt-dlp"
        )
        .is_some());
        assert!(self_update_hint(
            "ERROR: You installed yt-dlp from a manual build or with a package manager; Use that to update"
        )
        .is_some());
        assert!(self_update_hint("ERROR: Unable to obtain version info (timed out)").is_none());
    }

    #[test]
    fn resolution_order_is_override_then_managed_then_path() {
        let managed = Path::new("/data/bin/yt-dlp");
        assert_eq!(
            resolve_from(Some("/opt/yt-dlp"), Some((managed, true))),
            Source::Override("/opt/yt-dlp".into())
        );
        // Blank override is ignored.
        assert_eq!(
            resolve_from(Some("  "), Some((managed, true))),
            Source::Managed(managed.to_path_buf())
        );
        // Managed path known but not installed yet → PATH.
        assert_eq!(resolve_from(None, Some((managed, false))), Source::Path);
        assert_eq!(resolve_from(None, None), Source::Path);
        assert_eq!(Source::Path.bin(), "yt-dlp");
    }

    #[test]
    fn asset_names_match_release_assets() {
        assert_eq!(asset_name("linux", "x86_64", false), "yt-dlp_linux");
        assert_eq!(asset_name("linux", "x86_64", true), "yt-dlp_musllinux");
        assert_eq!(
            asset_name("linux", "aarch64", false),
            "yt-dlp_linux_aarch64"
        );
        assert_eq!(
            asset_name("linux", "aarch64", true),
            "yt-dlp_musllinux_aarch64"
        );
        assert_eq!(asset_name("macos", "aarch64", false), "yt-dlp_macos");
        assert_eq!(asset_name("macos", "x86_64", false), "yt-dlp_macos");
        assert_eq!(asset_name("windows", "x86_64", false), "yt-dlp.exe");
        assert_eq!(asset_name("windows", "aarch64", false), "yt-dlp_arm64.exe");
        // 32-bit ARM (Raspberry Pi OS) → the zipped PyInstaller build, no Python needed.
        assert_eq!(asset_name("linux", "arm", false), "yt-dlp_linux_armv7l.zip");
        // No standalone build at all → the Python zipapp.
        assert_eq!(asset_name("linux", "arm", true), "yt-dlp");
        assert_eq!(asset_name("linux", "riscv64", false), "yt-dlp");
        assert_eq!(managed_file_name("windows"), "yt-dlp.exe");
        assert_eq!(managed_file_name("linux"), "yt-dlp");
    }

    #[test]
    fn parse_sums_finds_exact_asset() {
        let h1 = "a".repeat(64);
        let h2 = "B".repeat(64);
        let manifest =
            format!("{h1}  yt-dlp\n{h1}  yt-dlp_linux.zip\n{h2} *yt-dlp_linux\nnot a line\n");
        assert_eq!(parse_sums(&manifest, "yt-dlp"), Some(h1.clone()));
        // Exact name match only (not the .zip), binary-mode '*' stripped, hex lowercased.
        assert_eq!(parse_sums(&manifest, "yt-dlp_linux"), Some("b".repeat(64)));
        assert_eq!(parse_sums(&manifest, "yt-dlp_macos"), None);
        // Malformed hashes are rejected.
        assert_eq!(parse_sums("deadbeef  yt-dlp\n", "yt-dlp"), None);
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn exclusive_waits_for_running_guard() {
        // While a run guard is held, try_write fails (an update would wait) …
        let g = run_guard().await;
        assert!(run_lock().try_write().is_err());
        drop(g);
        // … and succeeds as soon as it's released.
        assert!(exclusive().await.is_some());
    }

    /// A zip in the shape of yt-dlp's armv7l release: `<exe>` plus `_internal/`.
    fn fake_dist_zip(version: &str) -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let exe = SimpleFileOptions::default().unix_permissions(0o755);
        let lib = SimpleFileOptions::default().unix_permissions(0o644);
        w.add_directory("_internal/", exe).unwrap();
        w.start_file("_internal/lib.txt", lib).unwrap();
        w.write_all(b"library").unwrap();
        w.start_file("yt-dlp_fake", exe).unwrap();
        // Like PyInstaller, finds `_internal/` next to its real path (it resolves the symlink).
        write!(
            w,
            "#!/bin/sh\ncd \"$(dirname \"$(readlink -f \"$0\")\")\" && test -f _internal/lib.txt && echo {version}\n"
        )
        .unwrap();
        w.finish().unwrap().into_inner()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zip_release_installs_behind_a_symlink_and_prunes_the_old_one() {
        let dir = std::env::temp_dir().join(format!("stash-ytdlp-zip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("yt-dlp");
        let (sha1, sha2) = ("a".repeat(64), "b".repeat(64));

        install_zip_dist(
            &dest,
            &dir,
            fake_dist_zip("2026.01.01"),
            &sha1,
            "yt-dlp_fake",
            true,
        )
        .await
        .unwrap();
        assert!(crate::media::is_runnable(&dest));
        assert_eq!(binary_version(&dest).await.unwrap(), "2026.01.01");
        assert!(is_current(&dest, "x.zip", &sha1).await);
        assert!(!is_current(&dest, "x.zip", &sha2).await);

        install_zip_dist(
            &dest,
            &dir,
            fake_dist_zip("2026.02.02"),
            &sha2,
            "yt-dlp_fake",
            false,
        )
        .await
        .unwrap();
        assert_eq!(binary_version(&dest).await.unwrap(), "2026.02.02");
        assert!(is_current(&dest, "x.zip", &sha2).await);
        let left: Vec<_> = std::fs::read_dir(dir.join(DIST_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            left,
            vec![dist_name(&sha2).to_string()],
            "old release pruned"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zip_release_that_does_not_run_keeps_the_current_one() {
        let dir = std::env::temp_dir().join(format!("stash-ytdlp-zip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("yt-dlp");
        let sha1 = "c".repeat(64);
        install_zip_dist(
            &dest,
            &dir,
            fake_dist_zip("2026.01.01"),
            &sha1,
            "yt-dlp_fake",
            true,
        )
        .await
        .unwrap();
        // Wrong executable name inside the archive → the version check fails.
        let err = install_zip_dist(
            &dest,
            &dir,
            fake_dist_zip("x"),
            &"d".repeat(64),
            "missing",
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("keeping the current one"), "{err}");
        assert_eq!(binary_version(&dest).await.unwrap(), "2026.01.01");
        assert!(!dir.join(DIST_DIR).join(dist_name(&"d".repeat(64))).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpack_rejects_paths_outside_the_target() {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("../evil", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"x").unwrap();
        let bytes = w.finish().unwrap().into_inner();
        let dir = std::env::temp_dir().join(format!("stash-ytdlp-zip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(unpack_zip(&bytes, &dir)
            .unwrap_err()
            .contains("unsafe path"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn js_runtime_prefers_deno_then_falls_back() {
        let has = |list: &'static [&'static str]| move |b: &str| list.contains(&b);
        assert_eq!(pick_js_runtime(has(&["deno", "node"])), JsRuntime::Deno);
        assert_eq!(
            pick_js_runtime(has(&["node", "qjs"])),
            JsRuntime::Other("node")
        );
        assert_eq!(pick_js_runtime(has(&["qjs"])), JsRuntime::Other("quickjs"));
        assert_eq!(pick_js_runtime(has(&[])), JsRuntime::None);
    }

    #[test]
    fn python_too_old_gets_an_explanation() {
        let hint = run_failure_hint(
            "exit Some(1): ImportError: You are using an unsupported version of Python.",
            Path::new("/data/bin"),
        );
        assert!(hint.contains("STASH_YTDLP"), "{hint}");
    }

    /// Live end-to-end install into a temp dir. Needs network; run with `--ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_install_and_up_to_date_check() {
        let dir = std::env::temp_dir().join(format!("stash-ytdlp-{}", uuid::Uuid::new_v4()));
        let dest = dir.join(managed_file_name(std::env::consts::OS));
        update_managed(&dest, true).await.expect("install");
        assert!(crate::media::is_runnable(&dest));
        // Second run is a hash comparison only.
        update_managed(&dest, false)
            .await
            .expect("up-to-date check");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
