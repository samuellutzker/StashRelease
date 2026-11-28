//! Item thumbnails (`thumbnail_b64`): a small base64 JPEG that every client shows in its list
//! before (or instead of) downloading the file.
//!
//! The native apps make the thumbnail on the device. Files added through the web app get one from
//! the browser (which decodes everything it can display and honours photo rotation); when that is
//! missing — the iOS Shortcut, a share posted without the service worker, or items stored before —
//! the server makes one with ffmpeg, if installed. Without ffmpeg such items simply have none.

use base64::Engine;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

use crate::db::Database;

/// Edge length of a server-made thumbnail (square, centre-cropped). The web app makes the same.
pub const SIZE: u32 = 160;
/// Upper bound for a thumbnail we accept from a client or produce (they're ~3–8 KB). Thumbnails
/// travel with every item list and sync, so a bloated one costs everyone.
pub const MAX_B64_LEN: usize = 64 * 1024;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(60);

fn looks_like_jpeg(bytes: &[u8]) -> bool {
    bytes.len() > 4 && bytes[..3] == [0xFF, 0xD8, 0xFF]
}

/// A client-supplied thumbnail, if it is a plausible base64 JPEG of acceptable size.
pub fn accept_client_thumb(b64: &str) -> Option<String> {
    let b64 = b64.trim();
    let b64 = b64.strip_prefix("data:image/jpeg;base64,").unwrap_or(b64);
    if b64.is_empty() || b64.len() > MAX_B64_LEN {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    looks_like_jpeg(&bytes).then(|| b64.to_string())
}

/// Whether items of this type get a thumbnail.
pub fn wants_thumb(item_type: &str) -> bool {
    matches!(item_type, "image" | "video")
}

/// The EXIF orientation (1–8) of a JPEG, if present. Only the first bytes are needed: the EXIF
/// block sits right after the start-of-image marker.
fn jpeg_orientation(bytes: &[u8]) -> Option<u16> {
    if !looks_like_jpeg(bytes) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker = bytes[i + 1];
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if marker == 0xDA || len < 2 {
            return None; // start of scan: no EXIF before the image data
        }
        let seg = bytes.get(i + 4..i + 2 + len)?;
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return tiff_orientation(&seg[6..]);
        }
        i += 2 + len;
    }
    None
}

fn tiff_orientation(t: &[u8]) -> Option<u16> {
    let le = match t.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = t.get(o..o + 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = t.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    for n in 0..count.min(256) {
        let e = ifd + 2 + n * 12;
        if u16_at(e)? == 0x0112 {
            return u16_at(e + 8).filter(|o| (1..=8).contains(o));
        }
    }
    None
}

/// ffmpeg filter that turns a photo with EXIF `orientation` upright (empty for "already upright").
fn orientation_filter(orientation: Option<u16>) -> &'static str {
    match orientation {
        Some(2) => "hflip,",
        Some(3) => "hflip,vflip,",
        Some(4) => "vflip,",
        Some(5) => "transpose=0,",
        Some(6) => "transpose=1,",
        Some(7) => "transpose=3,",
        Some(8) => "transpose=2,",
        _ => "",
    }
}

/// One ffmpeg thumbnail run at most at a time — it's a background nicety, not worth a busy Pi.
fn permits() -> &'static tokio::sync::Semaphore {
    static P: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    &P
}

/// Make a thumbnail for the file at `path` with ffmpeg. None when ffmpeg is missing or can't
/// decode the file (e.g. HEIC on an older ffmpeg).
pub async fn generate(path: &Path, item_type: &str) -> Option<String> {
    if !wants_thumb(item_type) || !crate::media::ffmpeg_available() {
        return None;
    }
    let _permit = permits().acquire().await.ok()?;
    let crop =
        format!("scale={SIZE}:{SIZE}:force_original_aspect_ratio=increase,crop={SIZE}:{SIZE}");
    let attempts: Vec<(Vec<&str>, String)> = if item_type == "video" {
        // A frame a second in (past black intros); very short clips: the first frame.
        vec![(vec!["-ss", "1"], crop.clone()), (vec![], crop.clone())]
    } else {
        // Photos: ffmpeg's EXIF handling differs between versions, so switch its own rotation off
        // and apply the orientation ourselves.
        let head = {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 128 * 1024];
            let mut f = tokio::fs::File::open(path).await.ok()?;
            let n = f.read(&mut buf).await.ok()?;
            buf.truncate(n);
            buf
        };
        let rotate = orientation_filter(jpeg_orientation(&head));
        vec![(vec!["-noautorotate"], format!("{rotate}{crop}"))]
    };
    for (pre, filter) in attempts {
        let mut cmd = Command::new(crate::media::ffmpeg_bin());
        cmd.args(["-v", "error", "-nostdin"])
            .args(&pre)
            .arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-an", "-sn", "-vf", &filter])
            .args(["-q:v", "5", "-f", "mjpeg", "pipe:1"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let Ok(Ok(out)) = tokio::time::timeout(FFMPEG_TIMEOUT, cmd.output()).await else {
            continue;
        };
        if out.status.success() && looks_like_jpeg(&out.stdout) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&out.stdout);
            if b64.len() <= MAX_B64_LEN {
                return Some(b64);
            }
        }
    }
    None
}

/// Once at startup: make thumbnails for image/video items that have their file here but no
/// thumbnail (e.g. shared through the web app before thumbnails were made there). Runs in the
/// background, one at a time; the web app shows them on its next refresh.
pub fn spawn_backfill(db: Arc<Database>, data_dir: Arc<String>) {
    tokio::spawn(async move {
        if !crate::media::ffmpeg_available() {
            return;
        }
        let db2 = Arc::clone(&db);
        let Ok(Ok(items)) = tokio::task::spawn_blocking(move || db2.list_items()).await else {
            return;
        };
        let todo: Vec<_> = items
            .into_iter()
            .filter(|i| i.has_file && i.thumbnail_b64.is_empty() && wants_thumb(&i.item_type))
            .collect();
        if todo.is_empty() {
            return;
        }
        let mut made = 0usize;
        for item in &todo {
            let path = Path::new(data_dir.as_str()).join("files").join(&item.id);
            if let Some(t) = generate(&path, &item.item_type).await {
                let (db, id) = (Arc::clone(&db), item.id.clone());
                if let Ok(Err(e)) =
                    tokio::task::spawn_blocking(move || db.update_thumbnail(&id, &t)).await
                {
                    warn!(
                        "thumbnail backfill: cannot store thumbnail for {}: {e}",
                        item.id
                    );
                } else {
                    made += 1;
                }
            }
        }
        info!(
            "thumbnails: made {made} of {} missing image/video thumbnails",
            todo.len()
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JPEG header with an EXIF APP1 block carrying `orientation`, little or big endian.
    fn exif_jpeg(orientation: u16, le: bool) -> Vec<u8> {
        let w16 = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let w32 = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if le { b"II" } else { b"MM" });
        tiff.extend_from_slice(&w16(42));
        tiff.extend_from_slice(&w32(8));
        tiff.extend_from_slice(&w16(1)); // one entry
        tiff.extend_from_slice(&w16(0x0112));
        tiff.extend_from_slice(&w16(3)); // SHORT
        tiff.extend_from_slice(&w32(1));
        tiff.extend_from_slice(&w16(orientation));
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&w32(0));
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&tiff);
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
        j.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        j.extend_from_slice(&app1);
        j.extend_from_slice(&[0xFF, 0xDA, 0, 2]);
        j
    }

    #[test]
    fn reads_exif_orientation() {
        assert_eq!(jpeg_orientation(&exif_jpeg(6, true)), Some(6));
        assert_eq!(jpeg_orientation(&exif_jpeg(8, false)), Some(8));
        assert_eq!(jpeg_orientation(&exif_jpeg(9, true)), None, "out of range");
        assert_eq!(jpeg_orientation(b"\x89PNG\r\n"), None);
        assert_eq!(jpeg_orientation(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), None);
        // Truncated input never panics.
        let j = exif_jpeg(6, true);
        for n in 0..j.len() {
            let _ = jpeg_orientation(&j[..n]);
        }
        assert_eq!(orientation_filter(Some(6)), "transpose=1,");
        assert_eq!(orientation_filter(Some(1)), "");
    }

    #[test]
    fn client_thumbs_must_be_small_jpegs() {
        let jpeg = base64::engine::general_purpose::STANDARD.encode([0xFF, 0xD8, 0xFF, 0xE0, 1, 2]);
        assert_eq!(accept_client_thumb(&jpeg), Some(jpeg.clone()));
        assert_eq!(
            accept_client_thumb(&format!("data:image/jpeg;base64,{jpeg}")),
            Some(jpeg)
        );
        let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n");
        assert_eq!(accept_client_thumb(&png), None);
        assert_eq!(accept_client_thumb("not base64!"), None);
        assert_eq!(accept_client_thumb(&"A".repeat(MAX_B64_LEN + 4)), None);
    }

    #[tokio::test]
    async fn ffmpeg_makes_square_thumbnails_of_photos_and_videos() {
        if !crate::media::ffmpeg_available() {
            eprintln!("ffmpeg not installed — skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("stash-thumb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |args: &[&str], out: &str| {
            let ok = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi"])
                .args(args)
                .arg(dir.join(out))
                .status()
                .unwrap()
                .success();
            assert!(ok);
            dir.join(out)
        };
        let photo = mk(&["-i", "testsrc=size=800x1200", "-frames:v", "1"], "p.jpg");
        let video = mk(
            &[
                "-i",
                "testsrc=size=640x360:rate=25",
                "-t",
                "0.5",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mp4",
            ],
            "v",
        );
        for (p, t) in [(&photo, "image"), (&video, "video")] {
            let b64 = generate(p, t)
                .await
                .unwrap_or_else(|| panic!("no thumbnail for {t}"));
            assert!(accept_client_thumb(&b64).is_some());
        }
        assert!(generate(&photo, "document").await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
