package com.copysync.android.capture

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.PersistableBundle
import android.os.SystemClock
import android.provider.OpenableColumns
import android.util.Log
import com.copysync.android.sync.DebugLog
import androidx.core.content.FileProvider
import com.copysync.android.net.sha256Hex
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.Executors

// Collapses the burst of "Denying clipboard access" lines ONE copy produces
// (every background listener is denied at once, within a few ms). Shorter than a
// human can copy twice (~200 ms+): with 350 ms the trailing read still capped
// capture at one per window and lost every 2nd of copies ~180 ms apart; a
// duplicate read of the same content is harmless (echo guard dedups by hash).
private const val DEBOUNCE_MS = 120L

/** A captured clipboard item: plain text, or binary content (image or file). */
sealed interface Captured {
    data class Text(val text: String, val html: String? = null) : Captured
    /** [group] ties several items of ONE copy together (multi-select share/copy),
     *  so the receiver pastes them as one set. */
    data class Binary(val file: File, val mime: String, val name: String, val size: Long, val sha: String, val group: String? = null) : Captured
}

/**
 * Triggers on clipboard changes (system listener + logcat-denial watcher), reads
 * the content — directly when focused, otherwise via a transient overlay. Text is
 * emitted inline; any content URI (image or file) is streamed to a source cache
 * (so large items can be served on demand later) and emitted as Binary.
 */
class ClipboardCaptureEngine(
    private val context: Context,
    private val onCaptured: (Captured) -> Unit,
) {
    private val clipboard = context.getSystemService(ClipboardManager::class.java)
    private val overlay = OverlayController(context)
    private val guard = EchoGuard()
    private val worker = Executors.newSingleThreadExecutor()

    private val listener = ClipboardManager.OnPrimaryClipChangedListener { trigger() }
    private val logcat = LogcatWatcher(context.packageName) { trigger() }

    @Volatile var lastStatus: String = "idle"
        private set

    @Volatile private var lastTriggerAt = 0L

    @Volatile var lastActivitySha: String = "" // last captured/applied content hash
        private set

    private val srcDir: File get() = File(context.cacheDir, "clip-src").apply { mkdirs() }

    fun start() {
        runCatching { clipboard.addPrimaryClipChangedListener(listener) }
        logcat.start()
        lastStatus = "watching"
    }

    fun stop() {
        runCatching { clipboard.removePrimaryClipChangedListener(listener) }
        logcat.stop()
        worker.shutdownNow()
    }

    fun canOverlay(): Boolean = overlay.canOverlay()

    /** The held on-demand source file for a blob id, if we still have it. */
    fun heldFile(blobId: String): File? {
        // The id comes from the server: only a well-formed content address may
        // become a file name (no "sha256:../../shared_prefs/…").
        if (!Regex("^sha256:[0-9a-f]{64}$").matches(blobId)) return null
        val f = File(srcDir, blobId.removePrefix("sha256:"))
        return if (f.exists()) f else null
    }

    /** A trailing read is already scheduled for the current debounce window. */
    private val trailingPending = java.util.concurrent.atomic.AtomicBoolean(false)

    private fun trigger() {
        if (worker.isShutdown) return
        // A single copy makes the system deny every background listener at once;
        // collapse that burst into one read. Inside the window the trigger is NOT
        // dropped (that permanently lost the second of two copies < 350 ms apart —
        // e.g. an inbound clip applied to the clipboard followed by the user's own
        // copy; measured: exactly every 2nd of 100 rapid copies): one TRAILING read
        // is scheduled for the end of the window instead.
        val now = SystemClock.elapsedRealtime()
        val sinceLast = now - lastTriggerAt
        if (sinceLast < DEBOUNCE_MS) {
            if (trailingPending.compareAndSet(false, true)) {
                val delay = DEBOUNCE_MS - sinceLast
                worker.execute {
                    try { Thread.sleep(delay) } catch (_: InterruptedException) { }
                    trailingPending.set(false)
                    lastTriggerAt = SystemClock.elapsedRealtime()
                    DebugLog.i("clipboard change trigger (trailing)")
                    readAndEmit()
                }
            }
            return
        }
        lastTriggerAt = now
        DebugLog.i("clipboard change trigger")
        worker.execute { readAndEmit() }
    }

    /** One capture pass on the worker thread: read, echo-suppress, emit. */
    private fun readAndEmit() {
        val items = readClip()
        if (items.isEmpty()) {
            lastStatus = "read blocked/empty"
            DebugLog.i("capture: read blocked/empty")
            return
        }
        // A multi-item copy (several images/files) is deduped as ONE unit, so an
        // echo of our own multi-file inbound clip is suppressed as a whole.
        val key = items.joinToString("|") { it.dedupKey() }
        if (guard.seenRecently(key) || (items.size == 1 && guard.seenRecently(items[0].dedupKey()))) {
            lastStatus = "echo-suppressed"
            DebugLog.i("capture: echo-suppressed")
            return
        }
        guard.mark(key)
        lastActivitySha = key
        lastStatus = "captured"
        for (c in items) {
            DebugLog.i("capture: emitting ${c.describe()}")
            onCaptured(c)
        }
    }

    fun readClip(): List<Captured> {
        // Read directly ONLY while our UI is in front. From the background a direct
        // read is denied AND logged ("Denying clipboard access to <pkg>") — which the
        // LogcatWatcher took for a new copy, re-read, got denied again… a
        // self-sustaining loop (~4 overlay pops/s, forever). In the background go
        // straight to the transient-focus overlay, which is never denied.
        if (uiVisible) {
            clipboard.primaryClip?.let { clipToCaptured(it) }?.takeIf { it.isNotEmpty() }?.let { return it }
        }
        val clip = overlay.readWithFocus() ?: return emptyList()
        return clipToCaptured(clip)
    }

    companion object {
        /** Our activity is resumed (set by MainActivity): direct clipboard reads are allowed. */
        @Volatile @JvmStatic var uiVisible = false
    }

    private fun clipToCaptured(clip: ClipData): List<Captured> {
        if (clip.itemCount == 0) return emptyList()
        val own = "${context.packageName}.fileprovider"
        // Every URI item (multi-select copy), not just the first; they share a group.
        val uris = (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
        if (uris.isNotEmpty()) {
            // Our own FileProvider URIs are always an echo of an inbound clip we wrote.
            if (uris.all { it.authority == own }) return emptyList()
            val group = if (uris.size > 1) java.util.UUID.randomUUID().toString() else null
            val bins = uris.filter { it.authority != own }.mapNotNull { cacheUri(it, clip, group) }
            if (bins.isNotEmpty()) return bins
        }
        val item = clip.getItemAt(0)
        val text = item.coerceToText(context)?.toString()
        return if (!text.isNullOrEmpty()) listOf(Captured.Text(text, item.htmlText)) else emptyList()
    }

    /** Stream a content URI to the source cache, computing its sha256. */
    private fun cacheUri(uri: Uri, clip: ClipData, group: String? = null): Captured.Binary? {
        val mime = context.contentResolver.getType(uri)
            ?: clip.description?.takeIf { it.mimeTypeCount > 0 }?.getMimeType(0)
            ?: "application/octet-stream"
        val name = queryName(uri) ?: defaultName(mime)
        val dir = srcDir
        val tmp = File(dir, "tmp-${SystemClock.elapsedRealtimeNanos()}")
        val (sha, size) = runCatching {
            context.contentResolver.openInputStream(uri).use { input ->
                requireNotNull(input) { "no input stream" }
                val md = MessageDigest.getInstance("SHA-256")
                var total = 0L
                tmp.outputStream().use { out ->
                    val buf = ByteArray(64 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        out.write(buf, 0, n)
                        md.update(buf, 0, n)
                        total += n
                    }
                }
                Pair(md.digest().joinToString("") { "%02x".format(it) }, total)
            }
        }.getOrElse {
            tmp.delete()
            DebugLog.w("capture: could not read uri: ${it.message}")
            return null
        }
        if (size == 0L) {
            tmp.delete()
            return null
        }
        val dest = File(dir, sha)
        if (dest.exists()) tmp.delete() else tmp.renameTo(dest)
        pruneCache(dir)
        return Captured.Binary(dest, mime, name, size, sha, group)
    }

    private fun queryName(uri: Uri): String? = runCatching {
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst() && !c.isNull(0)) c.getString(0) else null
        }
    }.getOrNull()

    private fun defaultName(mime: String): String =
        "clip." + mime.substringAfter('/').substringBefore(';').ifEmpty { "bin" }

    private fun pruneCache(dir: File) = ClipCache.prune(dir, ClipCache.SRC_CAP_BYTES)

    /** Write inbound text to the clipboard (echo-suppressed). */
    fun applyInbound(text: String, html: String? = null, sensitive: Boolean = false) {
        val sha = sha256Hex(text)
        guard.mark(sha)
        lastActivitySha = sha
        val clip = if (!html.isNullOrEmpty()) ClipData.newHtmlText("CopySync", text, html)
        else ClipData.newPlainText("CopySync", text)
        if (sensitive) markSensitive(clip)
        writeClip(clip)
    }

    /**
     * WRITING the clipboard needs no focus on any Android version (AOSP
     * ClipboardService: `OP_WRITE_CLIPBOARD → "Writing is allowed without
     * focus."`); only reads are gated. Routing writes through the focus overlay
     * stole window focus from the foreground app on every received clip (games
     * paused, IMEs closed, video controls popped). The overlay stays read-only.
     */
    private fun writeClip(clip: ClipData) {
        runCatching { clipboard.setPrimaryClip(clip) }
            .onFailure { DebugLog.w("setPrimaryClip failed: ${it.message}") }
    }

    /** The multi-file copy currently on the clipboard: group id + its URIs. */
    private var groupUris: Pair<String, MutableList<Uri>>? = null

    /**
     * Put an inbound file (any type, image included) on the clipboard via a
     * FileProvider URI so it is immediately pasteable. [file] is MOVED into the
     * clip-out cache. Members of one [group] (several files / a folder) are
     * accumulated into ONE multi-item clip instead of replacing each other.
     */
    fun applyInboundFile(file: File, name: String, sha: String, group: String?, sensitive: Boolean = false) {
        val uri = exportFile(file, name, group ?: sha.take(16)) ?: return
        val uris = if (group != null && groupUris?.first == group) {
            groupUris!!.second.apply { add(uri) }
        } else {
            mutableListOf(uri).also { groupUris = if (group != null) group to it else null }
        }
        val clip = ClipData.newUri(context.contentResolver, "CopySync", uris[0])
        for (u in uris.drop(1)) clip.addItem(context.contentResolver, ClipData.Item(u))
        guard.mark(sha)
        lastActivitySha = sha
        if (sensitive) markSensitive(clip)
        writeClip(clip)
    }

    /** Flag a clip so keyboards/UI obfuscate its preview (password-like content). */
    private fun markSensitive(clip: ClipData) {
        runCatching {
            clip.description.extras = PersistableBundle().apply {
                putBoolean("android.content.extra.IS_SENSITIVE", true)
            }
        }
    }

    /** Clear the OS clipboard if nothing newer was copied since [sha] was written
     *  (writing/clearing the clipboard is allowed from the background). */
    fun clearIfStill(sha: String) {
        if (lastActivitySha != sha) return
        runCatching { clipboard.clearPrimaryClip() }
        lastActivitySha = ""
    }

    private fun exportFile(src: File, name: String, sub: String): Uri? = runCatching {
        val root = File(context.cacheDir, "clip-out")
        // One sub-directory per copy, so two members of a group with the same
        // base name (Folder/a.txt, Folder/sub/a.txt) don't overwrite each other.
        val dir = File(root, sub.filter { it.isLetterOrDigit() || it == '-' }.ifEmpty { "x" })
            .let { d -> generateSequence(0) { it + 1 }.map { if (it == 0) d else File(root, "${d.name}-$it") }.first { !File(it, safeName(name)).exists() } }
            .apply { mkdirs() }
        val f = File(dir, safeName(name))
        // Defense-in-depth: never write outside the intended directory.
        if (!f.canonicalPath.startsWith(root.canonicalPath + File.separator)) return@runCatching null
        if (!src.renameTo(f)) { src.copyTo(f, overwrite = true); src.delete() }
        ClipCache.pruneTree(root, ClipCache.OUT_CAP_BYTES)
        FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", f)
    }.getOrNull()

    /** A remote-controlled name reduced to a bare basename (no path traversal,
     *  e.g. "../../databases/history.db" → "history.db"; folder copies arrive as
     *  "Folder/sub/a.txt" and land as "a.txt"). */
    private fun safeName(name: String): String =
        name.substringAfterLast('/').substringAfterLast('\\')
            .ifBlank { "file" }
            .let { if (it == "." || it == "..") "file" else it }
}

private fun Captured.dedupKey(): String = when (this) {
    is Captured.Text -> sha256Hex(text)
    is Captured.Binary -> sha
}

private fun Captured.describe(): String = when (this) {
    is Captured.Text -> "${text.length} chars"
    is Captured.Binary -> "$name $size bytes ($mime)"
}
