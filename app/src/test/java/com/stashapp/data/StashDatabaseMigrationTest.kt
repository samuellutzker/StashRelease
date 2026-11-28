package com.stashapp.data

import android.app.Application
import android.content.Context
import android.database.sqlite.SQLiteDatabase
import androidx.room.Room
import androidx.test.core.app.ApplicationProvider
import com.stashapp.sync.core.RemoteEdit
import com.stashapp.sync.core.withRemoteEdit
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/**
 * TEST-8: runs the real Room migration chain on the JVM (Robolectric's native SQLite).
 *
 * A version-1 database is created by hand with the original schema, then opened through Room at the
 * current version with [StashDatabase.ALL_MIGRATIONS]. Room validates the migrated schema against
 * the entities on open, so a missing/wrong migration fails here instead of crashing users' devices.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34], application = Application::class)
class StashDatabaseMigrationTest {
    private val ctx = ApplicationProvider.getApplicationContext<Context>()
    private val name = "migration-test.db"
    private var room: StashDatabase? = null

    @After fun tearDown() {
        room?.close()
        ctx.deleteDatabase(name)
    }

    private fun createV1() {
        ctx.deleteDatabase(name)
        val file = ctx.getDatabasePath(name).also { it.parentFile?.mkdirs() }
        SQLiteDatabase.openOrCreateDatabase(file, null).use { db ->
            // The original (v1) stash_items table: every column the migrations didn't add.
            db.execSQL(
                "CREATE TABLE IF NOT EXISTS `stash_items` (`id` INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, " +
                    "`title` TEXT NOT NULL, `content` TEXT NOT NULL, `type` TEXT NOT NULL, `mimeType` TEXT NOT NULL, " +
                    "`originalFilename` TEXT NOT NULL, `fileSize` INTEGER NOT NULL, `sourceDomain` TEXT NOT NULL, " +
                    "`thumbnailPath` TEXT NOT NULL, `createdAt` INTEGER NOT NULL)"
            )
            db.execSQL(
                "INSERT INTO stash_items (title, content, type, mimeType, originalFilename, fileSize, sourceDomain, thumbnailPath, createdAt) " +
                    "VALUES ('note', 'hello', 'text', 'text/plain', '', -1, '', '', 1111)"
            )
            db.execSQL(
                "INSERT INTO stash_items (title, content, type, mimeType, originalFilename, fileSize, sourceDomain, thumbnailPath, createdAt) " +
                    "VALUES ('pic', '/files/a.jpg', 'image', 'image/jpeg', 'a.jpg', 42, '', '/thumbs/a', 2222)"
            )
            db.version = 1
        }
    }

    private fun openCurrent(): StashDatabase =
        Room.databaseBuilder(ctx, StashDatabase::class.java, name)
            .addMigrations(*StashDatabase.ALL_MIGRATIONS)
            .allowMainThreadQueries()
            .build()
            .also { room = it }

    @Test fun migratesV1ToCurrentKeepingData() = runBlocking {
        createV1()
        val db = openCurrent()
        // Forces the open → migrations + Room's schema validation.
        val items = db.stashDao().getAllSync().sortedBy { it.createdAt }
        assertEquals(2, items.size)

        val note = items[0]
        assertEquals("hello", note.content)
        assertEquals(1111L, note.updatedAt)        // 4→5 backfills updatedAt = createdAt
        assertFalse(note.isPinned)
        assertEquals("", note.syncId)
        assertEquals("local", note.source)
        assertTrue(note.fileLocal)
        assertFalse(note.removedLocally)
        assertFalse(note.serverHasFile)
        assertEquals("", note.mediaLocalPath)

        val pic = items[1]
        assertEquals("a.jpg", pic.originalFilename)
        assertEquals(42L, pic.fileSize)
        assertEquals("/thumbs/a", pic.thumbnailPath)

        // pending_ops (added in 5→6) is usable.
        assertEquals(0, db.pendingOpDao().getDeleteTombstoneIds().size)
    }

    /** The DAO's remote-edit SQL must implement exactly StashItem.withRemoteEdit (PAR-2). */
    @Test fun applyRemoteEditSqlMatchesReferenceSemantics() = runBlocking {
        ctx.deleteDatabase(name)
        val dao = openCurrent().stashDao()
        val base = StashItem(
            title = "t", content = "https://y.test/v", type = "link", mimeType = "audio/mp4",
            originalFilename = "", sourceDomain = "", createdAt = 1, updatedAt = 100, syncId = "s1",
            fileHash = "h0", mediaLocalPath = "/media/a.m4a", serverHasFile = true,
        )
        val edits = listOf(
            RemoteEdit("s1", "t2", "https://y.test/v", true, 200, "text/plain", "", false),
            RemoteEdit("s1", "t3", "https://y.test/w", false, 300, "video/mp4", "h1", true),
            RemoteEdit("s1", "t4", "https://y.test/w", false, 400, "", "", true),
        )
        var expected = base
        dao.insert(base)
        for (e in edits) {
            dao.applyRemoteEdit(e.syncId, e.title, e.content, e.isPinned, e.updatedAt, e.mimeType, e.fileHash, e.serverHasFile)
            expected = expected.withRemoteEdit(e)
            val got = dao.getBySyncId("s1")!!
            assertEquals(expected.copy(id = got.id), got)
        }
        // And without local media a plain mime does apply.
        dao.removeLinkLocalMedia(dao.getBySyncId("s1")!!.id)
        val e = RemoteEdit("s1", "t5", "https://y.test/w", false, 500, "text/plain", "", false)
        dao.applyRemoteEdit(e.syncId, e.title, e.content, e.isPinned, e.updatedAt, e.mimeType, e.fileHash, e.serverHasFile)
        assertEquals("text/plain", dao.getBySyncId("s1")!!.mimeType)
    }
}
