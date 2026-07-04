package com.stashapp.utils

import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL

/**
 * Best-effort fetch of a web page's <title>, used to auto-fill a stashed link's comment. Deliberately
 * dependency-light (HttpURLConnection) and bounded (reads at most 64 KiB — the <title> lives in the
 * <head>) so it can't hang or slurp a huge page.
 */
object LinkTitle {

    private val TITLE_RE =
        Regex("<title[^>]*>(.*?)</title>", setOf(RegexOption.IGNORE_CASE, RegexOption.DOT_MATCHES_ALL))
    private val CHARSET_RE = Regex("charset=([\\w-]+)", RegexOption.IGNORE_CASE)

    private const val BROWSER_UA =
        "Mozilla/5.0 (Linux; Android 13) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Mobile Safari/537.36"
    // Paywalled/bot-walled sites (e.g. NYTimes) block browsers but whitelist link-preview crawlers so
    // social shares get a title/image. We fall back to this to read their og:title.
    private const val PREVIEW_UA = "WhatsApp/2.23.20.0"

    /** Returns the page title for [url], or null on any failure. Blocking — call from an IO context. */
    fun fetch(url: String): String? {
        // YouTube serves a consent/bot wall to plain GETs, so <title> scraping returns nothing useful.
        // Its oembed API returns the real video title as JSON with no such gate.
        MediaLinks.youTubeId(url)?.let { id ->
            oembedTitle("https://www.youtube.com/oembed?url=https://youtu.be/$id&format=json")?.let { return it }
        }
        return htmlTitle(url)
    }

    // Try a normal browser first; if the site blocks it (paywall/bot wall), retry as a link-preview
    // crawler, which such sites whitelist so their og: tags are served.
    private fun htmlTitle(url: String): String? =
        htmlTitleWith(url, BROWSER_UA) ?: htmlTitleWith(url, PREVIEW_UA)

    private fun htmlTitleWith(url: String, ua: String): String? = runCatching {
        val conn = openConn(url, ua).apply { setRequestProperty("Accept", "text/html,application/xhtml+xml") }
        try {
            if (conn.responseCode !in 200..399) return null
            val ctype = conn.contentType.orEmpty()
            if (ctype.isNotEmpty() && !ctype.contains("html", ignoreCase = true)) return null
            val charset = CHARSET_RE.find(ctype)?.groupValues?.get(1)
                ?.let { runCatching { charset(it) }.getOrNull() } ?: Charsets.UTF_8
            val html = String(conn.inputStream.readBounded(64 * 1024), charset)
            val raw = rawTitle(html) ?: return null
            clean(android.text.Html.fromHtml(raw.trim(), android.text.Html.FROM_HTML_MODE_LEGACY).toString())
        } finally {
            conn.disconnect()
        }
    }.getOrNull()

    /** The raw (still HTML-encoded) page title: prefer the social meta tags — cleaner, and present
     *  even when a site's <title> is generic or JS-rendered — then fall back to <title>. Pure so it
     *  is unit-tested directly (the HTML-entity decode + network fetch are thin wrappers around it). */
    internal fun rawTitle(html: String): String? =
        metaContent(html, "og:title")
            ?: metaContent(html, "twitter:title")
            ?: TITLE_RE.find(html)?.groupValues?.get(1)?.takeIf { it.isNotBlank() }

    /** The content of a <meta property|name="key"> tag (either attribute order), or null. */
    private fun metaContent(html: String, key: String): String? {
        val k = Regex.escape(key)
        val propThenContent = Regex(
            "<meta[^>]+(?:property|name)=[\"']$k[\"'][^>]*?content=[\"']([^\"']*)[\"']",
            RegexOption.IGNORE_CASE
        )
        val contentThenProp = Regex(
            "<meta[^>]+content=[\"']([^\"']*)[\"'][^>]*?(?:property|name)=[\"']$k[\"']",
            RegexOption.IGNORE_CASE
        )
        return (propThenContent.find(html) ?: contentThenProp.find(html))
            ?.groupValues?.get(1)?.takeIf { it.isNotBlank() }
    }

    private fun oembedTitle(oembedUrl: String): String? = runCatching {
        val conn = openConn(oembedUrl).apply { setRequestProperty("Accept", "application/json") }
        try {
            if (conn.responseCode !in 200..299) return null
            val json = String(conn.inputStream.readBounded(64 * 1024), Charsets.UTF_8)
            clean(org.json.JSONObject(json).optString("title"))
        } finally {
            conn.disconnect()
        }
    }.getOrNull()

    private fun openConn(url: String, ua: String = BROWSER_UA) =
        (URL(url).openConnection() as HttpURLConnection).apply {
            instanceFollowRedirects = true
            connectTimeout = 8000
            readTimeout = 8000
            setRequestProperty("User-Agent", ua)
        }

    private fun clean(s: String): String? =
        s.replace(Regex("\\s+"), " ").trim().takeIf { it.isNotBlank() }?.take(200)

    private fun InputStream.readBounded(limit: Int): ByteArray {
        val out = ByteArrayOutputStream()
        val buf = ByteArray(4096)
        var total = 0
        while (total < limit) {
            val n = read(buf)
            if (n < 0) break
            out.write(buf, 0, n)
            total += n
        }
        return out.toByteArray()
    }
}
