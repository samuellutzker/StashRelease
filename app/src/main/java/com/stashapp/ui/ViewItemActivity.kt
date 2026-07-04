package com.stashapp.ui

import android.content.Intent
import android.graphics.BitmapFactory
import android.media.MediaPlayer
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Menu
import android.view.MenuItem
import android.view.View
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.MediaController
import android.widget.ProgressBar
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.lifecycleScope
import com.stashapp.StashApp
import com.stashapp.R
import com.stashapp.data.StashItem
import com.stashapp.databinding.ActivityViewItemBinding
import com.stashapp.sync.SyncSettings
import com.stashapp.sync.SyncState
import com.stashapp.utils.ContentTypeDetector
import com.stashapp.utils.FileOpener
import com.stashapp.utils.FileStorage
import com.stashapp.utils.MediaLinks
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.text.SimpleDateFormat
import java.util.*

class ViewItemActivity : AppCompatActivity() {

    companion object {
        const val EXTRA_ID = "extra_id"
        /** Open straight into the in-place editor (used by the "new note" FAB). */
        const val EXTRA_START_EDIT = "extra_start_edit"
        /** Marks a freshly-created blank note: discarding or saving-empty deletes it. */
        const val EXTRA_IS_NEW = "extra_is_new"
        private const val MENU_PIN = 0
        private const val MENU_EDIT = 1
        private const val MENU_DELETE = 2
        private val LINK_TEXT = listOf("link", "text")
    }

    private var isNewNote = false

    private lateinit var binding: ActivityViewItemBinding
    private lateinit var viewModel: ViewItemViewModel
    private val dateFmt = SimpleDateFormat("EEEE, MMMM d, yyyy  ·  h:mm a", Locale.getDefault())

    private var currentItem: StashItem? = null
    private var isEditing = false
    private var originalContent = ""

    private var mediaPlayer: MediaPlayer? = null
    private val seekHandler = Handler(Looper.getMainLooper())
    private var seekRunnable: Runnable? = null
    private var mediaPullObserved = false
    /** Last pull progress seen for the current item, so observeMediaPull reacts only on transitions. */
    private var lastMediaPullPct: Int? = null
    private var videoMediaController: MediaController? = null
    private var isVideoFullscreen = false
    // On a surface recreation (fullscreen reparent OR orientation change) VideoView loses its play
    // state; we re-seek + resume to these on the next onPrepared. -1 = nothing to restore.
    private var videoRestoreMs = -1
    private var videoRestorePlaying = false
    // True while a fullscreen enter/exit is mid-flight: the reparent momentarily stops playback, so
    // onConfigurationChanged must NOT snapshot the (transiently false) play state during that window.
    private var videoTransitioning = false

    private val videoFsBackCallback = object : OnBackPressedCallback(false) {
        override fun handleOnBackPressed() { exitVideoFullscreen() }
    }

    private val editingBackCallback = object : OnBackPressedCallback(false) {
        override fun handleOnBackPressed() { discardEdit() }
    }

    private val fullscreenBackCallback = object : OnBackPressedCallback(false) {
        override fun handleOnBackPressed() { closeFullscreen() }
    }

    /** Source path for the pending "Save to Files" export (a link's media lives in mediaLocalPath,
     *  not content, so the launcher can't assume currentItem.content). */
    private var pendingSaveSource: String = ""

    private val createDocumentLauncher = registerForActivityResult(
        ActivityResultContracts.CreateDocument("*/*")
    ) { uri ->
        val item = currentItem ?: return@registerForActivityResult
        if (uri == null) return@registerForActivityResult
        val src = pendingSaveSource.ifBlank { item.content }
        lifecycleScope.launch(Dispatchers.IO) {
            runCatching {
                File(src).inputStream().use { input ->
                    contentResolver.openOutputStream(uri)?.use { output -> input.copyTo(output) }
                }
            }.fold(
                onSuccess = { withContext(Dispatchers.Main) { Toast.makeText(this@ViewItemActivity, "Saved", Toast.LENGTH_SHORT).show() } },
                onFailure = { withContext(Dispatchers.Main) { Toast.makeText(this@ViewItemActivity, "Save failed", Toast.LENGTH_SHORT).show() } }
            )
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityViewItemBinding.inflate(layoutInflater)
        setContentView(binding.root)
        setSupportActionBar(binding.toolbar)
        supportActionBar?.apply { setDisplayHomeAsUpEnabled(true); title = "" }
        onBackPressedDispatcher.addCallback(this, editingBackCallback)
        onBackPressedDispatcher.addCallback(this, fullscreenBackCallback)
        onBackPressedDispatcher.addCallback(this, videoFsBackCallback)
        binding.btnCloseFullscreen.setOnClickListener { closeFullscreen() }
        binding.btnCloseVideoFs.setOnClickListener { exitVideoFullscreen() }

        viewModel = ViewModelProvider(this)[ViewItemViewModel::class.java]

        val id = intent.getLongExtra(EXTRA_ID, -1L)
        if (id == -1L) { finish(); return }
        isNewNote = intent.getBooleanExtra(EXTRA_IS_NEW, false)

        lifecycleScope.launch {
            val item = viewModel.getById(id) ?: run { finish(); return@launch }
            currentItem = item
            bindItem(item)
            invalidateOptionsMenu()
            if (intent.getBooleanExtra(EXTRA_START_EDIT, false)) startEdit()
            // Watch for changes by another client while this view is open. A deletion shows the
            // "unavailable" dialog; any other update refreshes the comment field + placeholder
            // shortcut so that, once a comment is set, tap-to-edit stops firing. We deliberately
            // avoid a full bindItem() here: that re-creates media players and re-decodes previews,
            // which would leak the running MediaPlayer and reset playback on a metadata-only change.
            viewModel.getLiveById(id).observe(this@ViewItemActivity) { updated ->
                when {
                    updated == null && !isFinishing -> showItemUnavailable()
                    updated != null && !isEditing -> {
                        currentItem = updated
                        refreshComment(updated)
                        invalidateOptionsMenu()
                        // Re-render the media button on a server-side change (e.g. fetch completed →
                        // serverHasFile flipped). Guard on blank mediaLocalPath: the local-media
                        // transition is handled by observeMediaPull's clean rebuild, not here.
                        if (updated.type == "link" && updated.mediaLocalPath.isBlank() &&
                            MediaLinks.isEmbeddableVideo(updated.content) &&
                            SyncSettings.isConfigured(this@ViewItemActivity) && updated.syncId.isNotBlank()) {
                            renderMediaState(updated)
                        }
                    }
                }
            }
        }
    }

    // ── Menu (edit icon for text items) ──────────────────────────────────────

    override fun onCreateOptionsMenu(menu: Menu): Boolean {
        val item = currentItem ?: return true
        menu.add(0, MENU_PIN, 0, if (item.isPinned) "Unpin" else "Pin").apply {
            setIcon(R.drawable.ic_pin)
            icon?.mutate()?.setTint(if (item.isPinned) android.graphics.Color.RED else android.graphics.Color.WHITE)
            setShowAsAction(MenuItem.SHOW_AS_ACTION_ALWAYS)
        }
        // Edit is offered for text/link (their comment) and local file items.
        val canEdit = when (item.type) {
            "text", "link" -> true
            else -> item.fileLocal
        }
        if (canEdit) {
            menu.add(0, MENU_EDIT, 1, "Edit").apply {
                setIcon(R.drawable.ic_edit)
                setShowAsAction(MenuItem.SHOW_AS_ACTION_ALWAYS)
            }
        }
        menu.add(0, MENU_DELETE, 2, "Delete").apply {
            setIcon(R.drawable.ic_delete)
            setShowAsAction(MenuItem.SHOW_AS_ACTION_ALWAYS)
        }
        return true
    }

    override fun onOptionsItemSelected(item: MenuItem): Boolean {
        return when (item.itemId) {
            MENU_PIN -> { togglePin(); true }
            MENU_EDIT -> { startEdit(); true }
            MENU_DELETE -> { confirmDelete(); true }
            else -> super.onOptionsItemSelected(item)
        }
    }

    // ── Inline text editing ───────────────────────────────────────────────────

    private fun startEdit() {
        val item = currentItem ?: return
        // Text edits content; links + files edit the comment stored in `title`.
        originalContent = if (item.type == "text") item.content else item.title
        binding.tvContent.setText(originalContent)
        isEditing = true
        editingBackCallback.isEnabled = true

        binding.tvContent.apply {
            isFocusableInTouchMode = true
            isCursorVisible = true
            requestFocus()
            setSelection(text.length)
        }
        getSystemService(InputMethodManager::class.java)
            .showSoftInput(binding.tvContent, InputMethodManager.SHOW_IMPLICIT)

        binding.editActions.visibility = View.VISIBLE
        binding.btnAction.visibility = View.GONE
        binding.btnShare.visibility = View.GONE
        binding.btnCopyLink.visibility = View.GONE
        binding.btnMedia.visibility = View.GONE
        // Hide "Save to Files" while editing the comment — it should only reappear once the
        // user commits or discards the edit (see exitEditMode).
        binding.btnSaveToFiles.visibility = View.GONE

        binding.btnSaveEdit.setOnClickListener { saveEdit() }
        binding.btnDiscardEdit.setOnClickListener { discardEdit() }
    }

    private fun saveEdit() {
        val item = currentItem ?: return
        val text = binding.tvContent.text.toString()
        val now = System.currentTimeMillis()
        // Text: the box is the content (title = first line). File: the box is the comment, which
        // lives in `title`; the file path in `content` is untouched.
        // A brand-new note saved empty is just discarded (delete the placeholder row).
        if (isNewNote && item.type == "text" && text.isBlank()) { deleteNewNoteAndFinish(); return }

        val updatedItem = if (item.type == "text") {
            val newTitle = text.lineSequence().firstOrNull { it.isNotBlank() }?.take(60) ?: ""
            item.copy(content = text, title = newTitle, updatedAt = now)
        } else {
            item.copy(title = text.trim(), updatedAt = now)
        }
        isNewNote = false   // it's a real, saved item now
        exitEditMode()
        lifecycleScope.launch {
            viewModel.updateEdited(item.id, updatedItem.content, updatedItem.title, now)
            currentItem = updatedItem
            if (item.type == "text") binding.btnAction.setOnClickListener { copyToClipboard(updatedItem.content) }
        }
        // Metadata-only edit — don't re-upload the file.
        (application as StashApp).syncClient.pushItem(updatedItem, withFile = false)
    }

    private fun discardEdit() {
        // Discarding a never-saved note removes the placeholder row entirely.
        if (isNewNote) { deleteNewNoteAndFinish(); return }
        binding.tvContent.setText(originalContent)
        exitEditMode()
    }

    /** Delete the blank placeholder created by the "new note" FAB (never pushed, so local-only). */
    private fun deleteNewNoteAndFinish() {
        val item = currentItem
        lifecycleScope.launch {
            if (item != null) viewModel.deleteById(item.id)
            finish()
        }
    }

    private fun exitEditMode() {
        isEditing = false
        editingBackCallback.isEnabled = false
        getSystemService(InputMethodManager::class.java)
            .hideSoftInputFromWindow(binding.tvContent.windowToken, 0)
        binding.tvContent.apply {
            isFocusableInTouchMode = false
            isCursorVisible = false
            clearFocus()
        }
        binding.editActions.visibility = View.GONE
        binding.btnAction.visibility = View.VISIBLE
        binding.btnShare.visibility = View.VISIBLE
        // Restore "Save to Files" (re-derives the local-file-only visibility rule).
        currentItem?.let { bindSaveToFiles(it) }
        // Restore link-only buttons. The Download button's text/handler were set during bindItem
        // and persist; we only toggle visibility (avoid re-binding, which would leak the player).
        currentItem?.let { item ->
            if (item.type == "link") {
                binding.btnCopyLink.visibility = View.VISIBLE
                val hasLocalMedia = item.mediaLocalPath.isNotBlank() && File(item.mediaLocalPath).exists()
                val mediaVisible = MediaLinks.isEmbeddableVideo(item.content) &&
                    (hasLocalMedia || (SyncSettings.isConfigured(this) && item.syncId.isNotBlank()))
                binding.btnMedia.visibility = if (mediaVisible) View.VISIBLE else View.GONE
            }
        }
    }

    // ── Item binding ──────────────────────────────────────────────────────────

    private fun togglePin() {
        val item = currentItem ?: return
        val now = System.currentTimeMillis()
        val updated = item.copy(isPinned = !item.isPinned, updatedAt = now)
        currentItem = updated
        invalidateOptionsMenu()
        lifecycleScope.launch {
            viewModel.setPinned(item.id, updated.isPinned, now)
        }
        (application as StashApp).syncClient.pushItem(updated, withFile = false)
    }

    private fun showItemUnavailable() {
        AlertDialog.Builder(this)
            .setTitle("Item no longer available")
            .setMessage("This item was deleted from another device.")
            .setPositiveButton("OK") { _, _ -> finish() }
            .setCancelable(false)
            .show()
    }

    /** The user's comment for a file item, treating a title that still equals the filename as blank. */
    private fun fileComment(item: StashItem): String =
        if (item.title == item.originalFilename) "" else item.title

    /**
     * Make the comment field's "Add a comment…" placeholder act as a shortcut into edit mode.
     * Only wired for items that store an editable comment (links + local files): when the comment
     * is empty (so the hint is showing) and we're not already editing, a tap reuses the existing
     * [startEdit] flow. When a comment is already set the field just shows it and tapping is inert.
     */
    /**
     * Re-apply the comment-bearing portion of the view after a metadata change (e.g. the user
     * just set a comment, or another device did). Updates the displayed comment/title and
     * re-evaluates the tap-to-edit placeholder shortcut. Cheap — no media/preview re-init.
     */
    private fun refreshComment(item: StashItem) {
        when (item.type) {
            "text" -> {
                binding.tvContent.setText(item.content)
                binding.btnAction.setOnClickListener { copyToClipboard(item.content) }
            }
            "link" -> binding.tvContent.setText(item.title)
            else -> binding.tvContent.setText(fileComment(item))
        }
        enableCommentPlaceholderEdit(item)
    }

    private fun enableCommentPlaceholderEdit(item: StashItem) {
        val canEdit = when (item.type) {
            "link" -> true
            else -> item.fileLocal
        }
        // Only wire the tap shortcut while the comment is blank (placeholder showing). Once a
        // comment is set the field just displays it, so clear any previously-installed listener —
        // otherwise tapping the now-populated field would still drop into edit mode.
        if (canEdit && fileComment(item).isBlank()) {
            binding.tvContent.setOnClickListener {
                if (!isEditing && fileComment(item).isBlank()) startEdit()
            }
        } else {
            binding.tvContent.setOnClickListener(null)
            binding.tvContent.isClickable = false
        }
    }

    private fun bindItem(item: StashItem) {
        binding.tvEmoji.text = ContentTypeDetector.typeEmoji(item.type)
        binding.tvTypeLabel.text = ContentTypeDetector.typeLabel(item.type)
        // Files + links: immutable name/URL in tvTitle. Text items: title shown inline with content.
        binding.tvTitle.text = when (item.type) {
            "link" -> item.content.take(80)
            "text" -> item.title.ifBlank { item.content.take(80) }
            else -> item.originalFilename.ifBlank { ContentTypeDetector.typeLabel(item.type) }
        }
        binding.tvDate.text = dateFmt.format(Date(item.createdAt))

        if (item.fileSize > 0) {
            binding.tvMeta.text = "${item.mimeType}  ·  ${FileStorage.formatSize(item.fileSize)}"
        } else if (item.sourceDomain.isNotBlank()) {
            binding.tvMeta.text = item.sourceDomain
        } else {
            binding.tvMeta.visibility = View.GONE
        }

        if (item.source == "cloud" && !item.fileLocal && item.type !in listOf("link", "text")) {
            bindCloudItem(item)
            return
        }

        if (item.type == "image" && item.fileLocal) {
            // Bound the decode so a high-resolution photo can't exceed the Canvas draw limit.
            val bmp = com.stashapp.utils.BitmapUtils.decodeBounded(item.content, 2048)
            if (bmp != null) {
                binding.ivPreview.setImageBitmap(bmp)
                binding.ivPreview.visibility = View.VISIBLE
                binding.ivPreview.setOnClickListener { openFullscreen() }
            }
        }

        when (item.type) {
            "link" -> {
                binding.tvContent.hint = "Add a comment…"
                binding.tvContent.setText(item.title)
                binding.btnAction.text = "Open Link"
                binding.btnAction.setOnClickListener {
                    startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(item.content)))
                }
                binding.btnCopyLink.visibility = View.VISIBLE
                binding.btnCopyLink.setOnClickListener { copyToClipboard(item.content) }
                // Additional shortcut: tap the URL itself to copy (the button stays for discoverability).
                binding.tvTitle.setOnClickListener { copyToClipboard(item.content) }
                if (MediaLinks.isEmbeddableVideo(item.content)) bindLinkMedia(item)
            }
            "text" -> {
                binding.tvTitle.visibility = View.GONE
                binding.vDivider.visibility = View.GONE
                binding.tvContent.setText(item.content)
                binding.btnAction.text = "Copy Text"
                binding.btnAction.setOnClickListener { copyToClipboard(item.content) }
            }
            "video" -> {
                binding.tvContent.hint = "Add a comment…"
                binding.tvContent.setText(fileComment(item))
                binding.btnAction.text = "Open Externally"
                bindVideo(item)
                binding.btnAction.setOnClickListener { openFile(item) }
            }
            "audio" -> {
                binding.tvContent.hint = "Add a comment…"
                binding.tvContent.setText(fileComment(item))
                binding.btnAction.text = "Open Externally"
                bindAudio(item)
                binding.btnAction.setOnClickListener { openFile(item) }
            }
            else -> {
                binding.tvContent.hint = "Add a comment…"
                binding.tvContent.setText(fileComment(item))
                binding.btnAction.text = "Open File"
                binding.btnAction.setOnClickListener { openFile(item) }
            }
        }

        enableCommentPlaceholderEdit(item)
        bindShare(item)
        bindSaveToFiles(item)
    }

    // ── Embedded stream player (YouTube etc.) ──────────────────────────────────

    /**
     * A clean 16:9 thumbnail preview for a recognized stream link. Tapping it opens the link in the
     * external app (YouTube) — in-app playback of the *online* video was dropped: YouTube refuses
     * /embed in a WebView (error 152) and the watch page only plays in portrait with no landscape,
     * which is worse than just handing off to the YouTube app. (Once the media is DOWNLOADED it does
     * play in-app via the local player — that path is unaffected.)
     */
    private fun bindYouTubePreview(videoId: String, url: String) {
        binding.embedContainer.visibility = View.VISIBLE
        loadYouTubeThumbnail(videoId)
        val open = View.OnClickListener { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url))) }
        binding.embedContainer.setOnClickListener(open)
        binding.ivEmbedThumb.setOnClickListener(open)
        binding.ivEmbedPlay.setOnClickListener(open)
    }

    /** Fetch the video's thumbnail into the preview. hqdefault is always available; centerCrop trims
     *  its 4:3 letterbox so the 16:9 frame shows just the video. */
    private fun loadYouTubeThumbnail(videoId: String) {
        lifecycleScope.launch {
            val bmp = withContext(Dispatchers.IO) {
                runCatching {
                    java.net.URL("https://img.youtube.com/vi/$videoId/hqdefault.jpg")
                        .openStream().use { BitmapFactory.decodeStream(it) }
                }.getOrNull()
            }
            if (bmp != null) binding.ivEmbedThumb.setImageBitmap(bmp)
        }
    }

    // ── Stream-link media: server download + pull-to-device (yt-dlp via server) ──

    /**
     * Wires the media UI for a recognized stream link. Three states:
     *  1. media already local → real in-app player, embed hidden;
     *  2. media on the server (serverHasFile) → "Download to device" (pull);
     *  3. nothing yet → embed preview + "Download…" (server fetch with a resolution choice).
     */
    private fun bindLinkMedia(item: StashItem) {
        val localMedia = item.mediaLocalPath.takeIf { it.isNotBlank() && File(it).exists() }
        if (localMedia != null) {
            binding.embedContainer.visibility = View.GONE
            val audio = downloadedIsAudio(item, localMedia)
            // Show the real media type (the link may still carry the "text/plain" mime it was shared with).
            binding.tvMeta.text = "${if (audio) "audio/mp4" else "video/mp4"}  ·  ${FileStorage.formatSize(File(localMedia).length())}"
            binding.tvMeta.visibility = View.VISIBLE
            if (audio) bindAudio(item, localMedia) else bindVideo(item, localMedia)
            // Downloaded: offer opening it in an external player (Save to Files is handled by
            // bindSaveToFiles; Open Link stays as the primary button).
            binding.btnMedia.visibility = View.VISIBLE
            binding.btnMedia.text = "Open"
            binding.btnMedia.isEnabled = true
            binding.progressBar.visibility = View.GONE
            binding.btnMedia.setOnClickListener { openFile(mediaFileItem(item, localMedia)) }
            return
        }

        MediaLinks.youTubeId(item.content)?.let { bindYouTubePreview(it, item.content) }

        // Server-delegated download needs a configured sync server AND the item to exist on it.
        if (!SyncSettings.isConfigured(this) || item.syncId.isBlank()) {
            binding.btnMedia.visibility = View.GONE
            return
        }
        observeMediaFetching(item.syncId)
        renderMediaState(item)
    }

    /** Sets the media button for a non-local link item across its states: on-server → pull; a fetch
     *  in flight (tracked on the sync client, so it survives navigation) → spinner; else → Download. */
    private fun renderMediaState(item: StashItem) {
        binding.btnMedia.visibility = View.VISIBLE
        val syncClient = (application as StashApp).syncClient
        when {
            item.serverHasFile -> {
                binding.progressBar.visibility = View.GONE
                binding.btnMedia.text = "Download to device"
                binding.btnMedia.isEnabled = true
                observeMediaPull(item)
                binding.btnMedia.setOnClickListener { startMediaPull(item) }
            }
            syncClient.isFetchingMedia(item.syncId) -> {
                binding.progressBar.isIndeterminate = true
                binding.progressBar.visibility = View.VISIBLE
                binding.btnMedia.text = "Fetching on server"
                binding.btnMedia.isEnabled = false
                binding.btnMedia.setOnClickListener(null)
            }
            else -> {
                binding.progressBar.visibility = View.GONE
                binding.btnMedia.text = "Download"
                binding.btnMedia.isEnabled = true
                binding.btnMedia.setOnClickListener { showMediaDownloadDialog(item) }
            }
        }
    }

    /** A synthetic file-item view of a link's downloaded media, so the file open/save helpers (which
     *  read content/type/mimeType/originalFilename) work against the media path, not the URL. Always
     *  emits a real media mime (video/mp4 or audio/mp4) so "Open" offers video/audio apps — the link's
     *  own mimeType is often the stale "text/plain" from when the URL was shared. */
    private fun mediaFileItem(item: StashItem, path: String): StashItem {
        val audio = downloadedIsAudio(item, path)
        val ext = if (audio) "m4a" else "mp4"
        val base = FileOpener.sanitizeFilename(item.title.ifBlank { "video" })
        return item.copy(
            content = path,
            type = if (audio) "audio" else "video",
            fileLocal = true,
            mimeType = if (audio) "audio/mp4" else "video/mp4",
            originalFilename = if (base.endsWith(".$ext")) base else "$base.$ext"
        )
    }

    /** Whether a link's downloaded media is audio-only. Trusts a media mimeType if present; otherwise
     *  (the link still carries text/plain) probes the file for a video track. */
    private fun downloadedIsAudio(item: StashItem, path: String): Boolean = when {
        item.mimeType.startsWith("audio/") -> true
        item.mimeType.startsWith("video/") -> false
        else -> runCatching {
            val r = android.media.MediaMetadataRetriever()
            try {
                r.setDataSource(path)
                // No video track ⇒ audio-only. try/finally so a throw still releases the retriever.
                r.extractMetadata(android.media.MediaMetadataRetriever.METADATA_KEY_HAS_VIDEO) != "yes"
            } finally {
                r.release()
            }
        }.getOrDefault(false)
    }

    private var mediaFetchingObserved = false
    /** Re-render the media button whenever the set of in-flight server fetches changes. */
    private fun observeMediaFetching(syncId: String) {
        if (mediaFetchingObserved) return
        mediaFetchingObserved = true
        (application as StashApp).syncClient.mediaFetching.observe(this) {
            currentItem?.let { if (it.type == "link" && it.mediaLocalPath.isBlank()) renderMediaState(it) }
        }
    }

    /** Re-uses the file-download progress stream (keyed by syncId) to drive the pull-to-device button. */
    private fun observeMediaPull(item: StashItem) {
        if (mediaPullObserved) return
        mediaPullObserved = true
        val syncClient = (application as StashApp).syncClient
        syncClient.downloadProgress.observe(this) { progressMap ->
            val pct = progressMap[item.syncId]
            val wasActive = lastMediaPullPct != null
            lastMediaPullPct = pct
            when (pct) {
                // Only act on an active→null transition (a download that was in-flight just finished
                // or cleared). The idle/initial emissions — where this id was never present — would
                // otherwise hit the DB and reset the button on every unrelated progress update.
                null -> if (wasActive) lifecycleScope.launch {
                    val updated = viewModel.getBySyncId(item.syncId)
                    if (updated != null && updated.mediaLocalPath.isNotBlank()) {
                        // Media landed on this device → rebuild cleanly into the local-player state.
                        finish(); startActivity(intent.putExtra(EXTRA_ID, updated.id))
                    } else {
                        binding.progressBar.visibility = View.GONE
                        binding.btnMedia.text = "Download to device"
                        binding.btnMedia.isEnabled = true
                    }
                }
                in Int.MIN_VALUE..-1 -> {
                    binding.progressBar.visibility = View.GONE
                    binding.btnMedia.text = "Download failed — tap to retry"
                    binding.btnMedia.isEnabled = true
                }
                else -> {
                    binding.progressBar.visibility = View.VISIBLE
                    binding.progressBar.progress = pct
                    binding.btnMedia.text = if (pct > 0) "Downloading $pct%" else "Downloading"
                    binding.btnMedia.isEnabled = false
                }
            }
        }
    }

    private fun startMediaPull(item: StashItem) {
        val syncClient = (application as StashApp).syncClient
        if (syncClient.state.value != SyncState.CONNECTED) {
            Toast.makeText(this, "Not connected to sync server", Toast.LENGTH_SHORT).show(); return
        }
        syncClient.requestFile(item.syncId)
        binding.progressBar.visibility = View.VISIBLE
        binding.progressBar.progress = 0
        binding.btnMedia.text = "Downloading"
        binding.btnMedia.isEnabled = false
    }

    private fun showMediaDownloadDialog(item: StashItem) {
        val syncClient = (application as StashApp).syncClient
        if (syncClient.state.value != SyncState.CONNECTED) {
            Toast.makeText(this, "Not connected to sync server", Toast.LENGTH_SHORT).show(); return
        }
        val labels = arrayOf("Best quality", "1080p", "720p", "480p", "Audio only", "Custom")
        var choice = 0
        AlertDialog.Builder(this)
            .setTitle("Download on server")
            .setSingleChoiceItems(labels, choice) { _, which -> choice = which }
            .setPositiveButton("Download") { _, _ ->
                when (choice) {
                    0 -> startServerFetch(item, null, false, null)
                    1 -> startServerFetch(item, 1080, false, null)
                    2 -> startServerFetch(item, 720, false, null)
                    3 -> startServerFetch(item, 480, false, null)
                    4 -> startServerFetch(item, null, true, null)
                    else -> showCustomFormatDialog(item)
                }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showCustomFormatDialog(item: StashItem) {
        val syncClient = (application as StashApp).syncClient
        // Scanning formats runs yt-dlp on the server and can take a while on a small box, so show a
        // real spinner and let the user cancel it (which cancels the request). Build + show the
        // spinner BEFORE launching so the coroutine can never reference an unassigned `loading`.
        lateinit var job: kotlinx.coroutines.Job
        val loading: AlertDialog = AlertDialog.Builder(this)
            .setView(spinnerRow("Scanning formats on the server…"))
            .setNegativeButton("Cancel") { _, _ -> job.cancel() }
            .setOnCancelListener { job.cancel() }
            .create()
        loading.show()
        job = lifecycleScope.launch {
            try {
                val formats = syncClient.listFormats(item.syncId, item.content)
                loading.dismiss()
                if (formats.isEmpty()) {
                    Toast.makeText(this@ViewItemActivity, "No formats found", Toast.LENGTH_SHORT).show()
                    return@launch
                }
                var choice = 0
                val labels = formats.map { f ->
                    val size = f.filesize?.let { "  ·  ${FileStorage.formatSize(it)}" } ?: ""
                    f.label + size
                }.toTypedArray()
                AlertDialog.Builder(this@ViewItemActivity)
                    .setTitle("Choose format")
                    .setSingleChoiceItems(labels, choice) { _, which -> choice = which }
                    .setPositiveButton("Download") { _, _ ->
                        val f = formats[choice]
                        val isAudio = f.height == null
                        startServerFetch(item, null, isAudio, if (isAudio) null else f.formatId)
                    }
                    .setNegativeButton("Cancel", null)
                    .show()
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                if (loading.isShowing) loading.dismiss()
                if (!isFinishing) Toast.makeText(this@ViewItemActivity, "Couldn't load formats: ${e.message}", Toast.LENGTH_LONG).show()
            }
        }
    }

    /** A small "[spinner]  text" row for indeterminate dialogs. */
    private fun spinnerRow(text: String): View {
        val dp = resources.displayMetrics.density
        val pad = (20 * dp).toInt()
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = android.view.Gravity.CENTER_VERTICAL
            setPadding(pad, pad, pad, pad)
            val size = (28 * dp).toInt()
            addView(ProgressBar(this@ViewItemActivity).apply {
                layoutParams = LinearLayout.LayoutParams(size, size)
            })
            addView(TextView(this@ViewItemActivity).apply {
                this.text = text
                setPadding(pad, 0, 0, 0)
            })
        }
    }

    private fun startServerFetch(item: StashItem, height: Int?, audioOnly: Boolean, formatId: String?) {
        // Fire-and-forget on the sync client: the fetch runs there (survives leaving the screen), and
        // the UI reflects it via the mediaFetching observer → renderMediaState. On success the item's
        // serverHasFile flips (media_ready) and the getLiveById observer re-renders to "Download to
        // device"; on failure the client toasts the error.
        (application as StashApp).syncClient.startMediaFetch(item.syncId, item.content, height, audioOnly, formatId)
        renderMediaState(item)
    }

    // ── Video ─────────────────────────────────────────────────────────────────

    private fun bindVideo(item: StashItem, mediaPath: String = item.content) {
        binding.videoContainer.visibility = View.VISIBLE

        if (item.thumbnailPath.isNotBlank()) {
            com.stashapp.utils.BitmapUtils.decodeBounded(item.thumbnailPath, 2048)?.let {
                binding.ivVideoPoster.setImageBitmap(it)
            }
        }

        val mc = MediaController(this)
        mc.setAnchorView(binding.videoContainer)
        binding.videoView.setMediaController(mc)
        binding.videoView.setVideoPath(mediaPath)
        videoMediaController = mc

        val startPlayback = {
            binding.ivVideoPoster.visibility = View.GONE
            binding.ivVideoPlay.visibility = View.GONE
            binding.videoView.visibility = View.VISIBLE
            binding.btnVideoFullscreen.visibility = View.VISIBLE
            binding.videoView.start()
        }
        binding.ivVideoPoster.setOnClickListener { startPlayback() }
        binding.ivVideoPlay.setOnClickListener { startPlayback() }
        binding.btnVideoFullscreen.setOnClickListener { enterVideoFullscreen() }

        binding.videoView.setOnPreparedListener {
            // After a surface recreation (reparent to/from fullscreen, or rotation) restore position
            // and resume — VideoView drops the play state on surfaceDestroyed. On the initial load
            // videoRestoreMs is -1, so we correctly stay paused until the user taps play.
            if (videoRestoreMs >= 0) {
                binding.videoView.seekTo(videoRestoreMs)
                if (videoRestorePlaying) binding.videoView.start()
            }
        }
        binding.videoView.setOnCompletionListener {
            binding.videoView.visibility = View.GONE
            binding.ivVideoPoster.visibility = View.VISIBLE
            binding.ivVideoPlay.visibility = View.VISIBLE
            binding.btnVideoFullscreen.visibility = View.GONE
            binding.videoView.seekTo(0)
        }
    }

    /** Reparent the (single) VideoView into a fullscreen overlay + rotate to landscape. Reparenting
     *  recreates its surface, so we hand the playback position across. */
    private fun enterVideoFullscreen() {
        if (isVideoFullscreen) return
        rememberVideoState()
        beginVideoTransition()
        (binding.videoView.parent as? android.view.ViewGroup)?.removeView(binding.videoView)
        binding.videoFsHost.addView(
            binding.videoView,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT, android.view.Gravity.CENTER)
        )
        videoMediaController?.setAnchorView(binding.videoFsHost)
        binding.videoFsOverlay.visibility = View.VISIBLE
        setSystemBarsVisible(false)
        isVideoFullscreen = true
        videoFsBackCallback.isEnabled = true
        // Rotate last: the config change recreates the surface, and onPrepared restores playback.
        requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
    }

    private fun exitVideoFullscreen() {
        if (!isVideoFullscreen) return
        rememberVideoState()
        beginVideoTransition()
        binding.videoFsHost.removeView(binding.videoView)
        // Back to index 0 of the inline container so the poster/play/fullscreen overlays stay on top.
        binding.videoContainer.addView(
            binding.videoView, 0,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT, android.view.Gravity.CENTER)
        )
        videoMediaController?.setAnchorView(binding.videoContainer)
        binding.videoFsOverlay.visibility = View.GONE
        setSystemBarsVisible(true)
        isVideoFullscreen = false
        videoFsBackCallback.isEnabled = false
        requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    }

    /** Snapshot the video's position + play state so onPrepared can resume it after the surface is
     *  recreated by a reparent or a rotation. */
    private fun rememberVideoState() {
        videoRestoreMs = binding.videoView.currentPosition
        videoRestorePlaying = binding.videoView.isPlaying
    }

    /** Mark the fullscreen enter/exit window, during which onConfigurationChanged must not re-snapshot
     *  the transiently-stopped play state. Cleared once the reparent + rotation have settled. */
    private fun beginVideoTransition() {
        videoTransitioning = true
        seekHandler.postDelayed({ videoTransitioning = false }, 1200)
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        // A manual rotation recreates the VideoView surface (and drops play state); capture it first.
        // During a fullscreen transition the intended state is already captured, so don't overwrite it.
        if (!videoTransitioning && binding.videoContainer.visibility == View.VISIBLE) rememberVideoState()
    }

    private fun setSystemBarsVisible(visible: Boolean) {
        val controller = WindowInsetsControllerCompat(window, binding.root)
        if (visible) {
            controller.show(WindowInsetsCompat.Type.systemBars())
        } else {
            controller.hide(WindowInsetsCompat.Type.systemBars())
            controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    // ── Audio ─────────────────────────────────────────────────────────────────

    private fun bindAudio(item: StashItem, mediaPath: String = item.content) {
        binding.audioPlayerCard.visibility = View.VISIBLE
        val player = MediaPlayer()
        runCatching {
            player.setDataSource(mediaPath)
            player.setOnPreparedListener { mp ->
                binding.seekBar.max = mp.duration
                binding.tvPosition.text = "0:00 / ${formatDuration(mp.duration)}"
            }
            player.setOnCompletionListener {
                binding.btnPlayPause.setImageResource(android.R.drawable.ic_media_play)
                seekRunnable?.let { seekHandler.removeCallbacks(it) }
            }
            player.prepareAsync()
        }.onFailure { binding.audioPlayerCard.visibility = View.GONE }
        mediaPlayer = player

        binding.btnPlayPause.setOnClickListener {
            if (player.isPlaying) {
                player.pause()
                binding.btnPlayPause.setImageResource(android.R.drawable.ic_media_play)
                seekRunnable?.let { seekHandler.removeCallbacks(it) }
            } else {
                player.start()
                binding.btnPlayPause.setImageResource(android.R.drawable.ic_media_pause)
                startSeekUpdate()
            }
        }

        binding.seekBar.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(sb: SeekBar, progress: Int, fromUser: Boolean) {
                if (fromUser) {
                    player.seekTo(progress)
                    binding.tvPosition.text = "${formatDuration(progress)} / ${formatDuration(player.duration)}"
                }
            }
            override fun onStartTrackingTouch(sb: SeekBar) {}
            override fun onStopTrackingTouch(sb: SeekBar) {}
        })
    }

    private fun startSeekUpdate() {
        seekRunnable?.let { seekHandler.removeCallbacks(it) }
        val r = object : Runnable {
            override fun run() {
                val mp = mediaPlayer ?: return
                if (mp.isPlaying) {
                    binding.seekBar.progress = mp.currentPosition
                    binding.tvPosition.text = "${formatDuration(mp.currentPosition)} / ${formatDuration(mp.duration)}"
                    seekHandler.postDelayed(this, 500)
                }
            }
        }
        seekRunnable = r
        seekHandler.post(r)
    }

    private fun formatDuration(ms: Int): String {
        val s = ms / 1000
        return "%d:%02d".format(s / 60, s % 60)
    }

    // ── Fullscreen image preview ──────────────────────────────────────────────

    private fun openFullscreen() {
        binding.ivFullscreen.setImageDrawable(binding.ivPreview.drawable)
        binding.fullscreenOverlay.visibility = View.VISIBLE
        fullscreenBackCallback.isEnabled = true
        // Go edge-to-edge once; don't repeat on every bar-hide call (causes layout thrashing).
        WindowCompat.setDecorFitsSystemWindows(window, false)
        // Keep the close button below the status bar at all times — when bars appear transiently
        // the inset listener fires and the button nudges down so it stays visible and tappable.
        ViewCompat.setOnApplyWindowInsetsListener(binding.btnCloseFullscreen) { view, insets ->
            val topBar = insets.getInsets(WindowInsetsCompat.Type.statusBars()).top
            val margin8dp = (8 * resources.displayMetrics.density + 0.5f).toInt()
            val lp = view.layoutParams as android.widget.FrameLayout.LayoutParams
            lp.topMargin = topBar + margin8dp
            view.layoutParams = lp
            insets
        }
        hideSystemBars()
        // Tapping the image re-hides the bars if the user pulled them down.
        binding.ivFullscreen.setOnClickListener { hideSystemBars() }
    }

    private fun closeFullscreen() {
        binding.ivFullscreen.setOnClickListener(null)
        ViewCompat.setOnApplyWindowInsetsListener(binding.btnCloseFullscreen, null)
        (binding.btnCloseFullscreen.layoutParams as android.widget.FrameLayout.LayoutParams)
            .topMargin = (8 * resources.displayMetrics.density + 0.5f).toInt()
        binding.fullscreenOverlay.visibility = View.GONE
        fullscreenBackCallback.isEnabled = false
        WindowCompat.setDecorFitsSystemWindows(window, true)
        WindowInsetsControllerCompat(window, binding.fullscreenOverlay)
            .show(WindowInsetsCompat.Type.systemBars())
    }

    private fun hideSystemBars() {
        WindowInsetsControllerCompat(window, binding.fullscreenOverlay).let {
            it.hide(WindowInsetsCompat.Type.systemBars())
            it.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_DEFAULT
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    private fun openFile(item: StashItem) =
        com.stashapp.utils.FileOpener.openExternally(this, item, lifecycleScope)

    private fun sharableUri(item: StashItem): Uri =
        com.stashapp.utils.FileOpener.sharableUri(this, item)

    private fun copyToClipboard(text: String) {
        val clipboard = getSystemService(android.content.ClipboardManager::class.java)
        clipboard.setPrimaryClip(android.content.ClipData.newPlainText("stash", text))
        Toast.makeText(this, "Copied", Toast.LENGTH_SHORT).show()
    }

    private fun bindShare(item: StashItem) {
        if (!item.fileLocal && item.type !in listOf("link", "text")) {
            binding.btnShare.visibility = View.GONE
            return
        }
        binding.btnShare.setOnClickListener {
            if (item.type == "link" || item.type == "text") {
                val intent = Intent(Intent.ACTION_SEND).apply {
                    type = "text/plain"
                    putExtra(Intent.EXTRA_TEXT, item.content)
                }
                startActivity(Intent.createChooser(intent, "Share via"))
            } else {
                // Build the (correctly-named) URI off the main thread, then show the chooser.
                lifecycleScope.launch {
                    val uri = runCatching { withContext(Dispatchers.IO) { sharableUri(item) } }.getOrNull()
                    if (uri == null) {
                        Toast.makeText(this@ViewItemActivity, "Cannot share this file", Toast.LENGTH_SHORT).show()
                        return@launch
                    }
                    val intent = Intent(Intent.ACTION_SEND).apply {
                        type = item.mimeType.ifBlank { "*/*" }
                        putExtra(Intent.EXTRA_STREAM, uri)
                        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    }
                    startActivity(Intent.createChooser(intent, "Share via"))
                }
            }
        }
    }

    private fun bindSaveToFiles(item: StashItem) {
        // A downloaded stream-link's media lives in mediaLocalPath; regular files in content.
        val linkMedia = if (item.type == "link")
            item.mediaLocalPath.takeIf { it.isNotBlank() && File(it).exists() } else null
        val source = when {
            item.type !in LINK_TEXT && item.fileLocal -> item.content
            linkMedia != null -> linkMedia
            else -> null
        }
        if (source == null) {
            binding.btnSaveToFiles.visibility = View.GONE
            return
        }
        binding.btnSaveToFiles.visibility = View.VISIBLE
        binding.btnSaveToFiles.setOnClickListener {
            pendingSaveSource = source
            val name = if (linkMedia != null) mediaFileItem(item, source).originalFilename
                else FileOpener.sanitizeFilename(
                    item.originalFilename.ifBlank { item.title }.ifBlank { File(item.content).name }
                )
            createDocumentLauncher.launch(name)
        }
    }

    // ── Cloud download ────────────────────────────────────────────────────────

    private fun bindCloudItem(item: StashItem) {
        binding.tvContent.setText("This file is in cloud storage. Download it to open.")
        binding.btnAction.text = "☁  Download File"
        binding.btnShare.visibility = View.GONE
        binding.btnSaveToFiles.visibility = View.GONE

        val syncClient = (application as StashApp).syncClient

        syncClient.downloadProgress.observe(this) { progressMap ->
            val pct = progressMap[item.syncId]
            when {
                pct == null -> {
                    lifecycleScope.launch {
                        val updated = viewModel.getBySyncId(item.syncId)
                        if (updated != null && updated.fileLocal) {
                            finish()
                            startActivity(intent.putExtra(EXTRA_ID, updated.id))
                        } else {
                            binding.progressBar.visibility = View.GONE
                            binding.btnAction.text = "☁  Download File"
                            binding.btnAction.isEnabled = true
                        }
                    }
                }
                pct < 0 -> {
                    binding.progressBar.visibility = View.GONE
                    binding.btnAction.text = "⚠  Download failed — tap to retry"
                    binding.btnAction.isEnabled = true
                    Toast.makeText(this, "Download failed — file may not exist on server yet", Toast.LENGTH_LONG).show()
                }
                else -> {
                    binding.progressBar.visibility = View.VISIBLE
                    binding.progressBar.progress = pct
                    binding.btnAction.text = if (pct > 0) "Downloading… $pct%" else "Downloading…"
                    binding.btnAction.isEnabled = false
                }
            }
        }

        // Show thumbnail poster for cloud images/videos
        if (item.thumbnailPath.isNotBlank()) {
            val bmp = com.stashapp.utils.BitmapUtils.decodeBounded(item.thumbnailPath, 2048)
            if (bmp != null) {
                if (item.type == "video") {
                    binding.videoContainer.visibility = View.VISIBLE
                    binding.ivVideoPoster.setImageBitmap(bmp)
                    binding.ivVideoPlay.visibility = View.GONE
                } else {
                    binding.ivPreview.setImageBitmap(bmp)
                    binding.ivPreview.visibility = View.VISIBLE
                    binding.ivPreview.setOnClickListener { openFullscreen() }
                }
            }
        }

        binding.btnAction.setOnClickListener {
            if (syncClient.state.value != SyncState.CONNECTED) {
                Toast.makeText(this, "Not connected to sync server", Toast.LENGTH_SHORT).show()
                return@setOnClickListener
            }
            AlertDialog.Builder(this)
                .setTitle("Download file?")
                .setMessage("This will download the file from the sync server.")
                .setPositiveButton("Download") { _, _ ->
                    syncClient.requestFile(item.syncId)
                    binding.progressBar.visibility = View.VISIBLE
                    binding.progressBar.progress = 0
                    binding.btnAction.text = "Downloading…"
                    binding.btnAction.isEnabled = false
                }
                .setNegativeButton("Cancel", null)
                .show()
        }
    }

    // ── Delete ──────────────────────────────────────────────────────────────────

    private fun confirmDelete() {
        val item = currentItem ?: return
        val syncClient = (application as StashApp).syncClient
        val connected = syncClient.state.value == SyncState.CONNECTED && item.syncId.isNotBlank()
        val isFileItem = item.type !in LINK_TEXT
        val cloudOnly = isFileItem && !item.fileLocal
        // A link with downloaded media can also drop just the local copy (keeping the link + server media).
        val linkHasLocalMedia = item.type == "link" && item.serverHasFile &&
            item.mediaLocalPath.isNotBlank() && File(item.mediaLocalPath).exists()

        val builder = AlertDialog.Builder(this).setTitle("Remove from Stash?")
        if (connected && ((isFileItem && !cloudOnly) || linkHasLocalMedia)) {
            builder
                .setPositiveButton("Remove everywhere") { _, _ -> performFullDelete(item) }
                .setNeutralButton("Remove locally only") { _, _ ->
                    if (linkHasLocalMedia) ghostLinkMedia(item) else ghostItem(item)
                }
                .setNegativeButton("Cancel", null)
        } else {
            builder
                .setPositiveButton("Remove") { _, _ -> performFullDelete(item) }
                .setNegativeButton("Cancel", null)
        }
        builder.show()
    }

    private fun performFullDelete(item: StashItem) {
        deleteLocalFilesFor(item)
        // Record a durable delete tombstone for synced items, even offline, so the deletion is
        // flushed on reconnect and a stale sync_meta can't resurrect the item.
        if (item.syncId.isNotBlank()) (application as StashApp).syncClient.deleteItem(item.syncId)
        lifecycleScope.launch {
            viewModel.deleteById(item.id)
            finish()
        }
    }

    /** "Remove locally only": drop the local file but keep the cloud copy (item becomes cloud-only). */
    private fun ghostItem(item: StashItem) {
        deleteLocalFilesFor(item, dropThumbnail = false)
        lifecycleScope.launch {
            viewModel.setCloudOnly(item.id)
            finish()
        }
    }

    /** "Remove locally only" for a link's downloaded media: delete the local media (+ poster) but keep
     *  the link and its server copy, so it reverts to the "Download to device" state. Unlike ghostItem,
     *  this must NOT clear content — that's the link's URL. */
    private fun ghostLinkMedia(item: StashItem) {
        (application as StashApp).syncClient.cancelDownload(item.syncId)
        if (item.mediaLocalPath.isNotBlank()) runCatching { File(item.mediaLocalPath).delete() }
        if (item.thumbnailPath.isNotBlank()) runCatching { File(item.thumbnailPath).delete() }
        lifecycleScope.launch {
            viewModel.removeLinkLocalMedia(item.id)
            finish()
        }
    }

    private fun deleteLocalFilesFor(item: StashItem, dropThumbnail: Boolean = true) {
        val syncClient = (application as StashApp).syncClient
        if (item.type !in LINK_TEXT) {
            if (item.syncId.isNotBlank()) syncClient.cancelDownload(item.syncId)
            if (item.content.isNotBlank()) runCatching { File(item.content).delete() }
            com.stashapp.utils.FileOpener.deleteShareCache(this, item)
        }
        // Stream-link items keep their downloaded media in mediaLocalPath (content stays the URL), so
        // it isn't covered above — remove it explicitly, else it lingers on disk after deletion.
        if (item.mediaLocalPath.isNotBlank()) {
            if (item.syncId.isNotBlank()) syncClient.cancelDownload(item.syncId)
            runCatching { File(item.mediaLocalPath).delete() }
        }
        if (dropThumbnail && item.thumbnailPath.isNotBlank()) runCatching { File(item.thumbnailPath).delete() }
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────────

    override fun onPause() {
        super.onPause()
        binding.videoView.pause()
        mediaPlayer?.pause()
        binding.btnPlayPause.setImageResource(android.R.drawable.ic_media_play)
        seekRunnable?.let { seekHandler.removeCallbacks(it) }
    }

    override fun onDestroy() {
        super.onDestroy()
        seekRunnable?.let { seekHandler.removeCallbacks(it) }
        // Release the VideoView's underlying MediaPlayer/Surface so it doesn't leak past the activity.
        binding.videoView.stopPlayback()
        mediaPlayer?.release()
        mediaPlayer = null
    }

    override fun onSupportNavigateUp(): Boolean {
        onBackPressedDispatcher.onBackPressed()
        return true
    }
}
