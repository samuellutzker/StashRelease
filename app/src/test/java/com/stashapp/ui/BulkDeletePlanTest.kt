package com.stashapp.ui

import com.stashapp.data.StashItem
import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * JVM unit tests for [BulkDeletePlan] — the routing behind the bulk "Remove locally only" flow.
 *
 * Regression coverage for bug M1 (2026-07-23 fresh review): a LINK whose media was downloaded to
 * the device must, under "Remove locally only", drop only the local copy (GHOST_LINK_MEDIA) and
 * NOT be deleted from the server (FULL_DELETE). Full delete stays reserved for the explicit
 * "Remove everywhere" path. This must match the single-item swipe path in ViewItemActivity.
 */
class BulkDeletePlanTest {
    private fun item(
        type: String,
        serverHasFile: Boolean = false,
        mediaLocalPath: String = "",
        fileLocal: Boolean = type in listOf("link", "text"),
    ) = StashItem(
        title = "t", content = if (type == "link") "https://example.com" else "",
        type = type, mimeType = "", originalFilename = "", sourceDomain = "",
        syncId = "sync-1", serverHasFile = serverHasFile, mediaLocalPath = mediaLocalPath,
        fileLocal = fileLocal,
    )

    /** M1: a link with downloaded media present on disk keeps the server copy, not a delete. */
    @Test fun linkWithDownloadedMedia_localOnly_doesNotDeleteFromServer() {
        val link = item("link", serverHasFile = true, mediaLocalPath = "/data/media/1.m4a")
        assertEquals(
            BulkDeletePlan.Action.GHOST_LINK_MEDIA,
            BulkDeletePlan.actionFor(link, mediaFilePresent = true),
        )
    }

    /** A plain link (no downloaded media) still gets a full server delete on "Remove locally only". */
    @Test fun plainLink_localOnly_fullDeletes() {
        val link = item("link")
        assertEquals(
            BulkDeletePlan.Action.FULL_DELETE,
            BulkDeletePlan.actionFor(link, mediaFilePresent = false),
        )
    }

    /** A link marked serverHasFile but whose local media file is gone from disk must not pretend to
     *  keep a local copy — it falls back to full delete, matching the File.exists() gate. */
    @Test fun linkWithMediaPath_butFileMissing_fullDeletes() {
        val link = item("link", serverHasFile = true, mediaLocalPath = "/data/media/gone.m4a")
        assertEquals(
            BulkDeletePlan.Action.FULL_DELETE,
            BulkDeletePlan.actionFor(link, mediaFilePresent = false),
        )
    }

    /** A link whose media the server never confirmed cannot be kept "server-side only". */
    @Test fun linkWithoutServerFile_fullDeletes() {
        val link = item("link", serverHasFile = false, mediaLocalPath = "/data/media/1.m4a")
        assertEquals(
            BulkDeletePlan.Action.FULL_DELETE,
            BulkDeletePlan.actionFor(link, mediaFilePresent = true),
        )
    }

    /** Text items have no local copy to keep — full delete. */
    @Test fun textItem_localOnly_fullDeletes() {
        val text = item("text")
        assertEquals(
            BulkDeletePlan.Action.FULL_DELETE,
            BulkDeletePlan.actionFor(text, mediaFilePresent = false),
        )
    }

    /** A downloaded file item is ghosted (local file dropped, cloud copy kept), never full-deleted. */
    @Test fun localFileItem_localOnly_ghostsKeepingCloud() {
        val file = item("image", serverHasFile = true, fileLocal = true)
        assertEquals(
            BulkDeletePlan.Action.GHOST_FILE,
            BulkDeletePlan.actionFor(file, mediaFilePresent = false),
        )
    }
}
