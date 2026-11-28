package com.stashapp.sync

import org.json.JSONArray
import org.json.JSONObject

data class SyncItem(
    val id: String,
    val title: String,
    val content: String,
    val type: String,
    val mimeType: String,
    val isPinned: Boolean,
    val createdAt: Long,
    /** Last-modification time (epoch millis); drives last-writer-wins edit sync. */
    val updatedAt: Long = 0,
    /** True only when the server actually has the file stored */
    val hasFile: Boolean,
    val fileHash: String = "",
    /** Highly-compressed thumbnail for cloud-only items (base64 JPEG, may be blank) */
    val thumbnailB64: String = ""
) {
    fun toJson(): JSONObject = JSONObject().apply {
        put("id", id); put("title", title); put("content", content)
        put("type", type); put("mime_type", mimeType)
        put("is_pinned", isPinned); put("created_at", createdAt)
        put("updated_at", updatedAt)
        put("has_file", hasFile); put("file_hash", fileHash)
        if (thumbnailB64.isNotBlank()) put("thumbnail_b64", thumbnailB64)
    }

    companion object {
        fun fromJson(o: JSONObject) = SyncItem(
            id = o.getString("id"),
            title = o.optString("title"),
            content = o.optString("content"),
            type = o.optString("type", "other"),
            mimeType = o.optString("mime_type"),
            isPinned = o.optBoolean("is_pinned"),
            createdAt = o.optLong("created_at"),
            updatedAt = o.optLong("updated_at"),
            hasFile = o.optBoolean("has_file"),
            fileHash = o.optString("file_hash"),
            thumbnailB64 = o.optString("thumbnail_b64")
        )

        fun listFromJson(arr: JSONArray): List<SyncItem> =
            (0 until arr.length()).map { fromJson(arr.getJSONObject(it)) }
    }
}

/** One downloadable format offered by the server for a stream link (the "Custom…" dialog). */
data class MediaFormat(
    val formatId: String,
    val label: String,
    val height: Int?,
    val ext: String,
    val filesize: Long?
) {
    companion object {
        fun fromJson(o: JSONObject) = MediaFormat(
            formatId = o.optString("format_id"),
            label = o.optString("label"),
            height = if (o.isNull("height")) null else o.optInt("height"),
            ext = o.optString("ext"),
            filesize = if (o.isNull("filesize")) null else o.optLong("filesize")
        )
    }
}

sealed class ServerMsg {
    /** [scram] is null when the server has no SCRAM verifier yet (or predates SCRAM). */
    data class Challenge(val nonce: String, val scram: Scram.Params? = null) : ServerMsg()
    /** [serverSignature] is set when we logged in with SCRAM; it must match what we expect. */
    data class AuthOk(val serverSignature: String? = null) : ServerMsg()
    object AuthFail : ServerMsg()
    data class SyncMeta(val items: List<SyncItem>) : ServerMsg()
    data class ItemAdded(val item: SyncItem) : ServerMsg()
    data class ItemDeleted(val id: String) : ServerMsg()
    data class FileChunk(val id: String, val chunk: String, val index: Int, val total: Int) : ServerMsg()
    data class FileTransferComplete(val id: String) : ServerMsg()
    /** Server rejected a fully-received file because its SHA-256 didn't match. */
    data class FileVerifyFailed(val id: String) : ServerMsg()
    /** How many consecutive chunks (from 0) the server already has for an upload. */
    data class UploadState(val id: String, val received: Int) : ServerMsg()
    /** The item exists but its file isn't on this server yet (transient — retry just this id). */
    data class FileUnavailable(val id: String) : ServerMsg()
    /** Available formats for a stream link (response to list_formats). */
    data class MediaFormats(val id: String, val formats: List<MediaFormat>) : ServerMsg()
    /** Server finished fetching a link's media; it's now stored (has_file) and pullable via request_file. */
    data class MediaReady(val id: String, val mimeType: String, val size: Long) : ServerMsg()
    /** A server-side media fetch/list failed. */
    data class MediaError(val id: String, val message: String) : ServerMsg()
    /** The set of items the server is currently fetching media for (sent on connect). */
    data class MediaFetching(val ids: List<String>) : ServerMsg()
    /** A server-side media fetch started (broadcast to all clients). */
    data class MediaFetchStarted(val id: String) : ServerMsg()
    /** A server-side media fetch ended, success or failure (broadcast to all clients). */
    data class MediaFetchEnded(val id: String) : ServerMsg()
    data class Error(val message: String, val context: String = "") : ServerMsg()
    object Unknown : ServerMsg()

    companion object {
        fun parse(text: String): ServerMsg {
            val o = runCatching { JSONObject(text) }.getOrNull() ?: return Unknown
            return when (o.optString("type")) {
                "challenge" -> Challenge(
                    o.getString("nonce"),
                    o.optJSONObject("scram")?.let { sc ->
                        val salt = sc.optString("salt")
                        val iters = sc.optInt("iterations", 0)
                        if (salt.isNotEmpty() && iters > 0) Scram.Params(salt, iters) else null
                    }
                )
                "auth_ok" -> AuthOk(if (o.isNull("server_signature")) null else o.optString("server_signature"))
                "auth_fail" -> AuthFail
                "sync_meta" -> SyncMeta(SyncItem.listFromJson(o.getJSONArray("items")))
                "item_added" -> ItemAdded(SyncItem.fromJson(o.getJSONObject("item")))
                "item_deleted" -> ItemDeleted(o.getString("id"))
                "file_chunk" -> FileChunk(
                    id = o.getString("id"),
                    chunk = o.getString("chunk"),
                    index = o.getInt("index"),
                    total = o.getInt("total")
                )
                "file_transfer_complete" -> FileTransferComplete(o.getString("id"))
                "file_verify_failed" -> FileVerifyFailed(o.getString("id"))
                "upload_state" -> UploadState(o.getString("id"), o.optInt("received", 0))
                "file_unavailable" -> FileUnavailable(o.getString("id"))
                "media_formats" -> MediaFormats(
                    o.getString("id"),
                    o.optJSONArray("formats")?.let { arr ->
                        (0 until arr.length()).map { MediaFormat.fromJson(arr.getJSONObject(it)) }
                    } ?: emptyList()
                )
                "media_ready" -> MediaReady(o.getString("id"), o.optString("mime_type"), o.optLong("size"))
                "media_error" -> MediaError(o.getString("id"), o.optString("message"))
                "media_fetching" -> MediaFetching(
                    o.optJSONArray("ids")?.let { arr -> (0 until arr.length()).map { arr.getString(it) } } ?: emptyList()
                )
                "media_fetch_started" -> MediaFetchStarted(o.getString("id"))
                "media_fetch_ended" -> MediaFetchEnded(o.getString("id"))
                "error" -> Error(o.optString("message"), o.optString("context"))
                else -> Unknown
            }
        }
    }
}

object ClientMsg {
    /** Legacy login: the raw SHA-256 hex (replayable). Only for servers that don't offer SCRAM. */
    fun auth(hash: String, knownIds: List<String> = emptyList()) = JSONObject().apply {
        put("type", "auth")
        put("hash", hash)
        if (knownIds.isNotEmpty()) put("known_ids", JSONArray(knownIds))
    }.toString()

    /** SCRAM login (see [Scram]). */
    fun authScram(clientNonce: String, proof: String, knownIds: List<String> = emptyList()) = JSONObject().apply {
        put("type", "auth")
        put("client_nonce", clientNonce)
        put("proof", proof)
        if (knownIds.isNotEmpty()) put("known_ids", JSONArray(knownIds))
    }.toString()

    fun syncMeta(items: List<SyncItem>) = JSONObject().apply {
        put("type", "sync_meta")
        put("items", JSONArray().also { arr -> items.forEach { arr.put(it.toJson()) } })
    }.toString()

    fun pushItem(item: SyncItem) = JSONObject().apply {
        put("type", "push_item"); put("item", item.toJson())
    }.toString()

    fun deleteItem(syncId: String) = JSONObject().apply {
        put("type", "delete_item"); put("id", syncId)
    }.toString()

    fun requestFile(syncId: String, fromChunk: Int = 0) = JSONObject().apply {
        put("type", "request_file"); put("id", syncId)
        if (fromChunk > 0) put("from_chunk", fromChunk)
    }.toString()

    fun pushFileChunk(syncId: String, chunk: String, index: Int, total: Int) = JSONObject().apply {
        put("type", "push_file_chunk"); put("id", syncId)
        put("chunk", chunk); put("index", index); put("total", total)
    }.toString()

    fun queryUploadState(syncId: String, total: Int) = JSONObject().apply {
        put("type", "query_upload_state"); put("id", syncId); put("total", total)
    }.toString()

    fun listFormats(syncId: String, url: String) = JSONObject().apply {
        put("type", "list_formats"); put("id", syncId); put("url", url)
    }.toString()

    fun fetchMedia(syncId: String, url: String, height: Int?, audioOnly: Boolean, formatId: String?) =
        JSONObject().apply {
            put("type", "fetch_media"); put("id", syncId); put("url", url)
            if (height != null) put("height", height)
            if (audioOnly) put("audio_only", true)
            if (formatId != null) put("format_id", formatId)
        }.toString()
}
