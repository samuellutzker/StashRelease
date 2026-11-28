package com.stashapp.utils

import java.net.URI

/**
 * Recognizes stashed links that point at an embeddable/downloadable video stream. Currently
 * YouTube only; extend [youTubeId] with more hosts (Vimeo, etc.) as the media feature grows.
 *
 * Deliberately uses [java.net.URI] (not android.net.Uri) so the parsing is pure-JVM testable.
 */
object MediaLinks {

    private val ID_RE = Regex("[A-Za-z0-9_-]{11}")

    /**
     * The YouTube video id for [url], or null if it isn't a recognizable YouTube video link.
     * Handles the common forms:
     *   youtu.be/<id>
     *   (m.|music.|www.)youtube.com/watch?v=<id>
     *   youtube.com/shorts/<id>, /embed/<id>, /live/<id>, /v/<id>
     */
    fun youTubeId(url: String): String? {
        val uri = runCatching { URI(url.trim()) }.getOrNull() ?: return null
        val host = uri.host?.lowercase()?.removePrefix("www.") ?: return null
        val segs = uri.path.orEmpty().split('/').filter { it.isNotEmpty() }

        val raw: String? = when (host) {
            "youtu.be" -> segs.firstOrNull()
            "youtube.com", "m.youtube.com", "music.youtube.com" -> when (segs.firstOrNull()) {
                "shorts", "embed", "live", "v" -> segs.getOrNull(1)
                else -> queryParam(uri.rawQuery, "v")
            }
            else -> null
        }
        // YouTube ids are 11 chars of [A-Za-z0-9_-]; guard against picking up junk path parts.
        return raw?.takeIf { ID_RE.matches(it) }
    }

    /**
     * Hosts whose links yt-dlp can download server-side. The server is generic (it hands any URL to
     * yt-dlp), so this list is purely the client-side gate that decides when to offer the media
     * "Download…" UI. Curated to public, no-login, well-supported platforms to avoid offering the
     * button on plain article/text links. Only YouTube also gets an in-app thumbnail preview
     * (see [youTubeId]); the rest are download-only.
     */
    private val STREAM_HOSTS = setOf(
        "youtube.com", "youtu.be",
        "vimeo.com", "dailymotion.com", "dai.ly", "streamable.com",
        "twitter.com", "x.com", "reddit.com", "redd.it", "tiktok.com",
        "twitch.tv", "soundcloud.com", "bandcamp.com",
    )

    /** Whether [url] points at a stream we can download (via yt-dlp) and therefore show media UI for. */
    fun isEmbeddableVideo(url: String): Boolean {
        val host = runCatching { URI(url.trim()).host }.getOrNull()
            ?.lowercase()?.removePrefix("www.") ?: return false
        return STREAM_HOSTS.any { host == it || host.endsWith(".$it") }
    }

    private fun queryParam(rawQuery: String?, key: String): String? =
        rawQuery?.split('&')?.firstNotNullOfOrNull { pair ->
            val idx = pair.indexOf('=')
            if (idx > 0 && pair.substring(0, idx) == key) pair.substring(idx + 1) else null
        }
}
