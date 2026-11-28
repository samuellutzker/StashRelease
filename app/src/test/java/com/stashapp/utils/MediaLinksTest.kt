package com.stashapp.utils

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MediaLinksTest {

    private val id = "dQw4w9WgXcQ"

    @Test fun watchUrl() = assertEquals(id, MediaLinks.youTubeId("https://www.youtube.com/watch?v=$id"))

    @Test fun watchUrlWithExtraParams() =
        assertEquals(id, MediaLinks.youTubeId("https://youtube.com/watch?v=$id&t=42s&list=abc"))

    @Test fun shortLink() = assertEquals(id, MediaLinks.youTubeId("https://youtu.be/$id"))

    @Test fun shortLinkWithTimestamp() =
        assertEquals(id, MediaLinks.youTubeId("https://youtu.be/$id?t=90"))

    @Test fun shorts() = assertEquals(id, MediaLinks.youTubeId("https://www.youtube.com/shorts/$id"))

    @Test fun embed() = assertEquals(id, MediaLinks.youTubeId("https://www.youtube.com/embed/$id"))

    @Test fun live() = assertEquals(id, MediaLinks.youTubeId("https://youtube.com/live/$id"))

    @Test fun mobileHost() = assertEquals(id, MediaLinks.youTubeId("https://m.youtube.com/watch?v=$id"))

    @Test fun musicHost() =
        assertEquals(id, MediaLinks.youTubeId("https://music.youtube.com/watch?v=$id"))

    @Test fun nonYouTubeReturnsNull() =
        assertNull(MediaLinks.youTubeId("https://vimeo.com/123456789"))

    @Test fun youtubeHomepageHasNoVideo() =
        assertNull(MediaLinks.youTubeId("https://www.youtube.com/"))

    @Test fun malformedIdRejected() =
        assertNull(MediaLinks.youTubeId("https://youtu.be/tooShort"))

    @Test fun garbageInputReturnsNull() = assertNull(MediaLinks.youTubeId("not a url at all"))

    @Test fun isEmbeddableMatchesId() {
        org.junit.Assert.assertTrue(MediaLinks.isEmbeddableVideo("https://youtu.be/$id"))
        org.junit.Assert.assertFalse(MediaLinks.isEmbeddableVideo("https://example.com"))
    }

    @Test fun isEmbeddableCoversShortlistHostsAndSubdomains() {
        val supported = listOf(
            "https://vimeo.com/123456789",
            "https://www.dailymotion.com/video/x8abc",
            "https://dai.ly/x8abc",
            "https://streamable.com/abcde",
            "https://twitter.com/u/status/1",
            "https://x.com/u/status/1",
            "https://www.reddit.com/r/videos/comments/x/y/",
            "https://v.redd.it/abcdef",
            "https://www.tiktok.com/@u/video/123",
            "https://clips.twitch.tv/AbcDef",
            "https://soundcloud.com/artist/track",
            "https://artist.bandcamp.com/track/song",
        )
        for (u in supported) org.junit.Assert.assertTrue("should be supported: $u", MediaLinks.isEmbeddableVideo(u))
    }

    @Test fun isEmbeddableRejectsNonStreamLinks() {
        for (u in listOf("https://news.example.com/article", "https://github.com/a/b", "not a url")) {
            org.junit.Assert.assertFalse("should be rejected: $u", MediaLinks.isEmbeddableVideo(u))
        }
    }
}
