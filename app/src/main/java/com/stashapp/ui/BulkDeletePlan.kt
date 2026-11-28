package com.stashapp.ui

import com.stashapp.data.StashItem

/**
 * Pure routing for the bulk-delete "Remove locally only" flow, extracted from
 * [MainActivity.confirmBulkDelete] so the data-loss-critical decision is JVM-unit-testable
 * without an Activity.
 *
 * The single-item swipe path ([ViewItemActivity.confirmDelete]) and this bulk path MUST agree on
 * one thing: a LINK whose media was downloaded to the device must drop only the local copy and
 * keep its server copy on "Remove locally only". Routing such a link through a full server delete
 * is silent data loss — that was bug M1 (2026-07-23 fresh review): the bulk path deleted the link
 * server-side while the dialog only promised to free local space.
 */
object BulkDeletePlan {
    private val LINK_TEXT = listOf("link", "text")

    enum class Action {
        /** Non-link/text item kept locally-only: drop the local file, keep the cloud copy (ghostItem). */
        GHOST_FILE,

        /** Link with downloaded media: drop the local media, keep the link + its server media. */
        GHOST_LINK_MEDIA,

        /** No local copy to keep: the item is permanently removed from the server. */
        FULL_DELETE,
    }

    /**
     * Decide what "Remove locally only" should do for [item].
     *
     * @param mediaFilePresent whether the link's downloaded media file still exists on disk. The
     *   caller performs the `File.exists()` check and passes the result so this stays pure/testable;
     *   this mirrors the `File(item.mediaLocalPath).exists()` gate the single-item path uses.
     */
    fun actionFor(item: StashItem, mediaFilePresent: Boolean): Action = when {
        item.type !in LINK_TEXT -> Action.GHOST_FILE
        item.type == "link" && item.serverHasFile &&
            item.mediaLocalPath.isNotBlank() && mediaFilePresent -> Action.GHOST_LINK_MEDIA
        else -> Action.FULL_DELETE
    }
}
