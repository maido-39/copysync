package com.copysync.android.data

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Environment
import android.provider.MediaStore
import com.copysync.android.net.E2eCrypto
import com.copysync.android.net.pinnedClient
import okhttp3.Request
import java.io.File
import java.time.Duration

object Downloads {
    /**
     * Streams a blob (broker-pulls if on demand) into [dest], decrypting E2E as it
     * streams, and verifies the content address (sha256 of the downloaded bytes ==
     * the blob id) before the file appears. Constant memory for chunked E2E and
     * plaintext. Blocking; call off the main thread. Throws on any failure (and
     * leaves no partial file).
     */
    fun fetchToFile(ctx: Context, blobId: String, dest: File, encrypted: Boolean, encAlg: String = "") {
        val tmp = File(dest.parentFile, dest.name + ".part")
        try {
            java.io.BufferedOutputStream(java.io.FileOutputStream(tmp)).use { out ->
                fetch(ctx, blobId, out, encrypted, encAlg, verify = true)
            }
            if (!tmp.renameTo(dest)) { tmp.copyTo(dest, overwrite = true) }
        } finally {
            tmp.delete()
        }
    }

    private fun fetch(ctx: Context, blobId: String, out: java.io.OutputStream, encrypted: Boolean, encAlg: String, verify: Boolean) {
        val settings = Settings(ctx)
        val secrets = Secrets(ctx)
        val token = secrets.token ?: error("not paired")
        val pin = settings.spkiPin ?: error("not paired")
        val base = (settings.serverUrl ?: error("not paired")).trimEnd('/')
        val client = pinnedClient(pin, Duration.ofSeconds(120))
        val req = Request.Builder().url("$base/blob/$blobId").header("Authorization", "Bearer $token").get().build()
        client.newCall(req).execute().use { resp ->
            require(resp.isSuccessful) { "download failed (HTTP ${resp.code})" }
            val md = java.security.MessageDigest.getInstance("SHA-256")
            val body = java.security.DigestInputStream(java.io.BufferedInputStream(resp.body?.byteStream() ?: ByteArray(0).inputStream()), md)
            if (encrypted) {
                val pass = secrets.e2ePass
                val sid = settings.serverId
                require(!pass.isNullOrEmpty() && sid != null) { "encrypted but no passphrase set" }
                val key = E2eCrypto.deriveKey(pass, sid)
                if (encAlg == E2eCrypto.ALG_CHUNKED) E2eCrypto.openStream(key, body, out)
                else out.write(E2eCrypto.open(key, body.readBytes())) // single-shot: small by construction
            } else {
                body.copyTo(out)
            }
            val sink = ByteArray(8192)
            while (body.read(sink) >= 0) { } // hash any trailing bytes too
            if (verify) {
                val got = md.digest().joinToString("") { "%02x".format(it) }
                require(got == blobId.removePrefix("sha256:")) { "blob hash mismatch" }
            }
        }
    }

    /** Downloads a blob (broker-pulls if on demand) into a caller-chosen URI
     *  (e.g. a Storage Access Framework document). Blocking; call off the main thread. */
    fun fetchToUri(ctx: Context, blobId: String, destUri: Uri, encrypted: Boolean, encAlg: String = "") {
        val settings = Settings(ctx)
        val secrets = Secrets(ctx)
        val token = secrets.token ?: error("not paired")
        val pin = settings.spkiPin ?: error("not paired")
        val base = (settings.serverUrl ?: error("not paired")).trimEnd('/')
        val client = pinnedClient(pin, Duration.ofSeconds(120))
        val req = Request.Builder()
            .url("$base/blob/$blobId")
            .header("Authorization", "Bearer $token")
            .get()
            .build()
        client.newCall(req).execute().use { resp ->
            require(resp.isSuccessful) { "download failed (HTTP ${resp.code})" }
            ctx.contentResolver.openOutputStream(destUri).use { out ->
                requireNotNull(out) { "no output stream" }
                if (encrypted) {
                    val pass = secrets.e2ePass
                    val sid = settings.serverId
                    require(!pass.isNullOrEmpty() && sid != null) { "encrypted but no passphrase set" }
                    val key = E2eCrypto.deriveKey(pass, sid)
                    val body = resp.body?.byteStream() ?: ByteArray(0).inputStream()
                    if (encAlg == E2eCrypto.ALG_CHUNKED) {
                        // Chunked AEAD: decrypt as it streams — constant memory for any size.
                        E2eCrypto.openStream(key, java.io.BufferedInputStream(body), out)
                    } else {
                        // Single-shot format: must be opened whole (small by construction —
                        // senders switch to chunked above CHUNKED_MIN).
                        out.write(E2eCrypto.open(key, body.readBytes()))
                    }
                } else {
                    resp.body?.byteStream()?.copyTo(out)
                }
            }
        }
    }

    /**
     * Downloads a blob — triggering an on-demand pull from the source if needed —
     * and saves it under the public Downloads/CopySync folder via MediaStore.
     * Returns the saved file name. Blocking; call off the main thread.
     */
    fun fetchToDownloads(ctx: Context, blobId: String, name: String, mime: String): String {
        val settings = Settings(ctx)
        val token = Secrets(ctx).token ?: error("not paired")
        val pin = settings.spkiPin ?: error("not paired")
        val base = (settings.serverUrl ?: error("not paired")).trimEnd('/')

        val client = pinnedClient(pin, Duration.ofSeconds(120))
        val req = Request.Builder()
            .url("$base/blob/$blobId")
            .header("Authorization", "Bearer $token")
            .get()
            .build()
        client.newCall(req).execute().use { resp ->
            require(resp.isSuccessful) { "download failed (HTTP ${resp.code})" }
            val values = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, name)
                if (mime.isNotEmpty()) put(MediaStore.Downloads.MIME_TYPE, mime)
                put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/CopySync")
            }
            val uri = ctx.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: error("could not create download entry")
            ctx.contentResolver.openOutputStream(uri).use { out ->
                requireNotNull(out) { "no output stream" }
                resp.body?.byteStream()?.copyTo(out)
            }
            return name
        }
    }
}
