package com.stashapp.utils

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * TEST-9: JVM-pure parts of [ContentTypeDetector] — mime → type classification, domain extraction,
 * and link-subtype detection. (isUrl and detect's URL branch use android.util.Patterns, which needs
 * an instrumented/Robolectric runner, so they're intentionally not exercised here.)
 */
class ContentTypeDetectorTest {

    @Test fun classifies_by_mime_prefix() {
        assertEquals("image", ContentTypeDetector.detect("image/png"))
        assertEquals("video", ContentTypeDetector.detect("video/mp4"))
        assertEquals("audio", ContentTypeDetector.detect("audio/mpeg"))
    }

    @Test fun classifies_documents_archives_apk_contact() {
        assertEquals("document", ContentTypeDetector.detect("application/pdf"))
        assertEquals("document", ContentTypeDetector.detect("application/vnd.openxmlformats-officedocument.wordprocessingml.document"))
        assertEquals("archive", ContentTypeDetector.detect("application/zip"))
        assertEquals("apk", ContentTypeDetector.detect("application/vnd.android.package-archive"))
        assertEquals("contact", ContentTypeDetector.detect("text/vcard"))
    }

    @Test fun plain_text_without_url_text_is_text() {
        // No text arg → the URL branch is skipped, so this doesn't touch android.util.Patterns.
        assertEquals("text", ContentTypeDetector.detect("text/plain"))
    }

    @Test fun unknown_mime_is_other() {
        assertEquals("other", ContentTypeDetector.detect("application/x-unknown-thing"))
    }

    @Test fun extract_domain_strips_www_and_path() {
        assertEquals("example.com", ContentTypeDetector.extractDomain("https://www.example.com/a/b?c=d"))
        assertEquals("youtube.com", ContentTypeDetector.extractDomain("https://youtube.com/watch?v=x"))
        assertEquals("", ContentTypeDetector.extractDomain("not a url"))
    }

    @Test fun link_subtype_recognizes_known_hosts() {
        assertEquals("YouTube", ContentTypeDetector.linkSubtype("https://youtu.be/abc"))
        assertEquals("GitHub", ContentTypeDetector.linkSubtype("https://github.com/a/b"))
        assertEquals("Twitter/X", ContentTypeDetector.linkSubtype("https://x.com/user/status/1"))
        // Unknown host → the bare domain is returned.
        assertEquals("example.org", ContentTypeDetector.linkSubtype("https://example.org/page"))
    }
}
