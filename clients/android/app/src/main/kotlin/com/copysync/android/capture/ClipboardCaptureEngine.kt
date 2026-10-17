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
    data class Binary(val file: File, val mime: String, val name: String, val size: Long, val sha: String) : Captured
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
        val captured = readClip()
        if (captured == null) {
            lastStatus = "read blocked/empty"
            DebugLog.i("capture: read blocked/empty")
            return
        }
        val key = captured.dedupKey()
        if (guard.seenRecently(key)) {
            lastStatus = "echo-suppressed"
            DebugLog.i("capture: echo-suppressed")
            return
        }
        guard.mark(key)
        lastActivitySha = key
        lastStatus = "captured"
        DebugLog.i("capture: emitting ${captured.describe()}")
        onCaptured(captured)
    }

    fun readClip(): Captured? {
        clipboard.primaryClip?.let { clipToCaptured(it) }?.let { return it }
        val clip = overlay.readWithFocus() ?: return null
        return clipToCaptured(clip)
    }

    private fun clipToCaptured(clip: ClipData): Captured? {
        if (clip.itemCount == 0) return null
        val item = clip.getItemAt(0)
        item.uri?.let { uri -> cacheUri(uri, clip)?.let { return it } }
        val text = item.coerceToText(context)?.toString()
        return if (!text.isNullOrEmpty()) Captured.Text(text, item.htmlText) else null
    }

    /** Stream a content URI to the source cache, computing its sha256. */
    private fun cacheUri(uri: Uri, clip: ClipData): Captured.Binary? {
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
        return Captured.Binary(dest, mime, name, size, sha)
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

    /** Write an inbound image to the clipboard via a FileProvider URI. */
    fun applyInboundImage(bytes: ByteArray, name: String, sensitive: Boolean = false) =
        applyInboundFile(bytes, name, sensitive)

    /** Write an inbound file of ANY type to the clipboard via a FileProvider URI,
     *  so a sub-threshold file is immediately pasteable (no manual download). */
    fun applyInboundFile(bytes: ByteArray, name: String, sensitive: Boolean = false) {
        val sha = sha256Hex(bytes)
        guard.mark(sha)
        lastActivitySha = sha
        val clip = imageClip(bytes, name) ?: return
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

    private fun imageClip(bytes: ByteArray, name: String): ClipData? = runCatching {
        val dir = File(context.cacheDir, "clip-out").apply { mkdirs() }
        // Sanitize a remote-controlled name to a bare basename to prevent path
        // traversal (e.g. "../../databases/history.db"). Strip any directory
        // component using both separators and reject empty/"."/".." results.
        val safe = name.substringAfterLast('/').substringAfterLast('\\')
            .ifBlank { "file" }
            .let { if (it == "." || it == "..") "file" else it }
        val f = File(dir, safe)
        // Defense-in-depth: never write outside the intended directory.
        if (!f.canonicalPath.startsWith(dir.canonicalPath + File.separator)) return@runCatching null
        f.writeBytes(bytes)
        ClipCache.prune(dir, ClipCache.OUT_CAP_BYTES)
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", f)
        ClipData.newUri(context.contentResolver, "CopySync", uri)
    }.getOrNull()
}

private fun Captured.dedupKey(): String = when (this) {
    is Captured.Text -> sha256Hex(text)
    is Captured.Binary -> sha
}

private fun Captured.describe(): String = when (this) {
    is Captured.Text -> "${text.length} chars"
    is Captured.Binary -> "$name $size bytes ($mime)"
}
