package com.copysync.android.capture

import android.content.Context
import java.io.File

/**
 * The two on-disk clip caches and their eviction policy, in ONE place.
 *
 *  - `clip-src/<sha>`: outbound sources (clipboard captures, Share-sheet files)
 *    and decrypted inbound previews.
 *  - `clip-out/<name>`: files handed to other apps via the FileProvider.
 *
 * Every writer must call [prune] after writing. Before this, only the clipboard
 * capture path pruned: the Share target, the inbound preview cache, and clip-out
 * grew without bound for the life of the install.
 */
object ClipCache {
    const val SRC_CAP_BYTES = 512L * 1024 * 1024
    const val OUT_CAP_BYTES = 128L * 1024 * 1024

    fun srcDir(ctx: Context): File = File(ctx.cacheDir, "clip-src").apply { mkdirs() }
    fun outDir(ctx: Context): File = File(ctx.cacheDir, "clip-out").apply { mkdirs() }

    /** Oldest-first (mtime) eviction until [dir] is within [cap] bytes. */
    fun prune(dir: File, cap: Long) {
        val files = dir.listFiles()?.filter { it.isFile } ?: return
        var total = files.sumOf { it.length() }
        if (total <= cap) return
        for (f in files.sortedBy { it.lastModified() }) {
            if (total <= cap) break
            total -= f.length()
            f.delete()
        }
    }

    /** [prune] over every file below [root] (clip-out keeps one sub-dir per copy);
     *  emptied sub-directories are removed. */
    fun pruneTree(root: File, cap: Long) {
        val files = root.walkTopDown().filter { it.isFile }.toList()
        var total = files.sumOf { it.length() }
        if (total > cap) {
            for (f in files.sortedBy { it.lastModified() }) {
                if (total <= cap) break
                total -= f.length()
                f.delete()
            }
        }
        root.listFiles()?.filter { it.isDirectory && it.list()?.isEmpty() == true }?.forEach { it.delete() }
    }

    fun pruneSrc(ctx: Context) = prune(srcDir(ctx), SRC_CAP_BYTES)
    fun pruneOut(ctx: Context) = pruneTree(outDir(ctx), OUT_CAP_BYTES)
}
