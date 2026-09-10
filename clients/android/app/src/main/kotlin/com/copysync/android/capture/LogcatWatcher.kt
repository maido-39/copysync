package com.copysync.android.capture

import android.util.Log
import kotlin.concurrent.thread

/**
 * Watches the app's own logcat for the system's "Denying clipboard access to
 * <pkg>, application is not in focus" line, which Android emits when a background
 * clipboard read is blocked. That line is the reliable cross-version signal that
 * the clipboard changed while we lacked focus. Requires the READ_LOGS permission
 * (granted via ADB or Shizuku).
 *
 * The `logcat` child can end at any time — logd restarts, `logcat -c`, a buffer
 * error ("Unexpected EOF"), or READ_LOGS not (yet) granted. Before this, the
 * reader thread then just exited with `running` still true, so [start] was a
 * no-op forever and background capture silently died for the life of the
 * service (days). Now the worker respawns the child with a bounded backoff.
 */
class LogcatWatcher(
    private val pkg: String,
    private val onDenied: () -> Unit,
) {
    @Volatile private var running = false
    private var worker: Thread? = null
    @Volatile private var process: Process? = null
    /** Last observed state, for the Debug tab / diagnostics. */
    @Volatile var lastStatus: String = "stopped"
        private set

    fun start() {
        if (running) return
        running = true
        worker = thread(isDaemon = true, name = "copysync-logcat") {
            var backoffMs = 1_000L
            while (running) {
                val startedAt = System.currentTimeMillis()
                try {
                    // -T 1 starts near "now" so we don't replay an old backlog of denials.
                    val proc = ProcessBuilder("logcat", "-T", "1", "-v", "brief")
                        .redirectErrorStream(true)
                        .start()
                    process = proc
                    runCatching { proc.outputStream.close() } // we never write; don't hold the fd
                    lastStatus = "running"
                    proc.inputStream.bufferedReader().useLines { lines ->
                        for (line in lines) {
                            if (!running) break
                            if (line.contains("Denying clipboard access") && line.contains(pkg)) {
                                onDenied()
                            }
                        }
                    }
                    lastStatus = "logcat ended"
                } catch (e: InterruptedException) {
                    break
                } catch (e: Exception) {
                    lastStatus = "error: ${e.message}"
                    Log.w("CopySync", "logcat watcher: ${e.message}")
                } finally {
                    runCatching { process?.destroy() }
                    process = null
                }
                if (!running) break
                // A child that lived a while gets a fresh (short) backoff; one that
                // dies immediately (permission missing) backs off up to 30s.
                if (System.currentTimeMillis() - startedAt > 30_000L) backoffMs = 1_000L
                Log.w("CopySync", "logcat watcher ended ($lastStatus); respawning in ${backoffMs}ms")
                try {
                    Thread.sleep(backoffMs)
                } catch (_: InterruptedException) {
                    break
                }
                backoffMs = (backoffMs * 2).coerceAtMost(30_000L)
            }
            lastStatus = "stopped"
        }
    }

    fun stop() {
        running = false
        runCatching { process?.destroy() }
        process = null
        worker?.interrupt()
        worker = null
    }
}
