use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Challenge {
        nonce: String,
        /// SCRAM parameters (see `auth.rs`). Absent when the server has no verifier yet; clients
        /// then fall back to legacy auth (unless they've already done SCRAM with this server).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scram: Option<crate::auth::ScramParams>,
    },
    AuthOk {
        /// Base64 SCRAM server signature, present when the client authenticated with a proof. The
        /// client must check it: only a server holding the verifier can produce it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_signature: Option<String>,
    },
    AuthFail,
    SyncMeta {
        items: Vec<Item>,
    },
    ItemAdded {
        item: Item,
    },
    ItemDeleted {
        id: String,
    },
    FileChunk {
        id: String,
        chunk: String,
        index: u32,
        total: u32,
    },
    FileTransferComplete {
        id: String,
    },
    /// Sent when a fully-received file's SHA-256 does not match the item's recorded
    /// file_hash. The server discards the file; the client should re-upload.
    FileVerifyFailed {
        id: String,
    },
    /// How many consecutive chunks (from index 0) the server already has for an upload.
    UploadState {
        id: String,
        received: u32,
    },
    /// The item exists but its file isn't on this server yet (e.g. a mirror hasn't pulled it).
    /// Transient + keyed to the id so the client can retry just that download.
    FileUnavailable {
        id: String,
    },
    /// Available formats for a stream link, in response to `ListFormats` (the "Custom…" dialog).
    MediaFormats {
        id: String,
        formats: Vec<MediaFormat>,
    },
    /// The server finished fetching a stream link's media (yt-dlp). The file is now stored under
    /// files/<id> with `has_file` set; the client can pull it on demand via `RequestFile`. Carries
    /// the media mime so the client renders the right player without disturbing edit timestamps.
    MediaReady {
        id: String,
        mime_type: String,
        size: u64,
    },
    /// The server-side media fetch failed (bad url, yt-dlp/extractor error, etc.).
    MediaError {
        id: String,
        message: String,
    },
    /// The set of items the server is currently fetching media for. Sent to a client right after it
    /// authenticates, so a fresh/reconnecting client (and any second client) shows the in-progress
    /// "downloading" state.
    MediaFetching {
        ids: Vec<String>,
    },
    /// Broadcast when a server-side media fetch begins.
    MediaFetchStarted {
        id: String,
    },
    /// Broadcast when a server-side media fetch ends (whether it succeeded or failed).
    MediaFetchEnded {
        id: String,
    },
    Error {
        message: String,
    },
}

/// A single downloadable format for a stream link (subset of yt-dlp's format list), shown in the
/// "Custom…" resolution dialog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFormat {
    pub format_id: String,
    /// Human label, e.g. "720p mp4" or "audio only (m4a)".
    pub label: String,
    #[serde(default)]
    pub height: Option<u32>,
    pub ext: String,
    #[serde(default)]
    pub filesize: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Either SCRAM (`client_nonce` + `proof`, see `auth.rs`) or legacy (`hash`: the SHA-256 hex
    /// of the password — replayable, kept for older clients). known_ids: item syncIds the client
    /// already has (server omits thumbnail_b64 for these in the SyncMeta response).
    Auth {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_nonce: Option<String>,
        /// Base64 SCRAM ClientProof.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<String>,
        #[serde(default)]
        known_ids: Vec<String>,
    },
    SyncMeta {
        items: Vec<Item>,
    },
    PushItem {
        item: Item,
    },
    DeleteItem {
        id: String,
    },
    /// from_chunk: resume download from this chunk index (0 = full download).
    RequestFile {
        id: String,
        #[serde(default)]
        from_chunk: u32,
    },
    PushFileChunk {
        id: String,
        chunk: String,
        index: u32,
        total: u32,
    },
    /// Ask how many consecutive chunks the server already has for a pending upload.
    /// `total` is the uploader's chunk count; if it doesn't match the server's saved
    /// partial (e.g. the chunk size changed between versions), the server restarts from 0.
    QueryUploadState {
        id: String,
        #[serde(default)]
        total: u32,
    },
    /// Ask the server to list the downloadable formats for a stream link (Custom dialog).
    ListFormats {
        id: String,
        url: String,
    },
    /// Ask the server to download a stream link's media (via yt-dlp) and store it under files/<id>.
    /// `audio_only` extracts audio; otherwise `format_id` (an explicit pick) wins over `height`
    /// (a bucket cap), and both absent means best available.
    FetchMedia {
        id: String,
        url: String,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        audio_only: bool,
        #[serde(default)]
        format_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub mime_type: String,
    pub is_pinned: bool,
    pub created_at: i64,
    /// Last-modification timestamp (epoch millis). Drives last-writer-wins on edits.
    /// Defaults to 0 for older clients; treated as created_at in that case.
    #[serde(default)]
    pub updated_at: i64,
    pub has_file: bool,
    #[serde(default)]
    pub file_hash: String,
    #[serde(default)]
    pub thumbnail_b64: String,
}

impl Item {
    /// Effective modification time — falls back to created_at for clients that
    /// don't send updated_at yet.
    pub fn effective_updated_at(&self) -> i64 {
        self.updated_at.max(self.created_at)
    }
}
