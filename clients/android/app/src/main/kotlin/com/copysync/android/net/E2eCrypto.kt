package com.copysync.android.net

import org.bouncycastle.crypto.generators.Argon2BytesGenerator
import org.bouncycastle.crypto.params.Argon2Parameters
import java.io.EOFException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Client-side end-to-end crypto, byte-compatible with the Go reference client:
 * Argon2id(passphrase, salt = sha256("copysync-e2e|"+serverId)) → 32-byte key,
 * then AES-256-GCM with a 12-byte nonce prepended to the ciphertext. The server
 * never sees the passphrase or the plaintext.
 */
object E2eCrypto {
    const val ALG = "aes-256-gcm"

    // ---- Chunked AEAD for large payloads (enc.alg = ALG_CHUNKED) ----
    // A single GCM call needs the whole plaintext AND ciphertext in memory, so a
    // 2 GB E2E file cost ~4 GB on each side. The chunked format seals a stream
    // 1 MiB at a time and binds every chunk to its index + a final flag, so a
    // truncated/reordered/spliced blob fails instead of yielding a different
    // file. Byte-compatible with copyctl `sealStream` and the Rust core
    // `e2e::seal_stream` (golden vectors: testdata/protocol-vectors.json).
    //
    //   header  = prefix(8 random) ‖ chunkSize(u32 BE)
    //   nonce_i = prefix ‖ u32 BE(i)
    //   aad_i   = u32 BE(i) ‖ final(0x00|0x01)
    //   chunk_i = AES-256-GCM(key, nonce_i, aad_i, pt_i)   (len(pt_i)+16)
    const val ALG_CHUNKED = "aes-256-gcm-chunked"
    const val CHUNK_SIZE = 1 shl 20
    /** Payloads larger than this are sent chunked; smaller keep the single-shot format. */
    const val CHUNKED_MIN = 4L shl 20
    private const val MAX_CHUNK_SIZE = 16 shl 20
    private const val TAG = 16

    fun algFor(size: Long): String = if (size > CHUNKED_MIN) ALG_CHUNKED else ALG

    private fun readFill(input: InputStream, buf: ByteArray, off: Int): Int {
        var n = off
        while (n < buf.size) {
            val k = input.read(buf, n, buf.size - n)
            if (k < 0) break
            n += k
        }
        return n
    }

    private fun aad(i: Int, fin: Boolean): ByteArray =
        ByteBuffer.allocate(5).putInt(i).put(if (fin) 1 else 0).array()

    /** Encrypt [input] into [out] in the chunked format with a random prefix. */
    fun sealStream(key: ByteArray, input: InputStream, out: OutputStream) =
        sealStream(key, input, out, ByteArray(8).also { SecureRandom().nextBytes(it) }, CHUNK_SIZE)

    /** [sealStream] with a caller-chosen prefix + chunk size (tests/vectors). */
    fun sealStream(key: ByteArray, input: InputStream, out: OutputStream, prefix: ByteArray, chunk: Int) {
        require(prefix.size == 8) { "prefix must be 8 bytes" }
        require(chunk in 1..MAX_CHUNK_SIZE) { "bad chunk size" }
        out.write(ByteBuffer.allocate(12).put(prefix).putInt(chunk).array())
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        val sk = SecretKeySpec(key, "AES")
        val nonce = ByteArray(12).also { prefix.copyInto(it) }
        // Read chunk+1 bytes per round: the extra byte is the look-ahead that says
        // whether this chunk is the last, and is carried into the next round.
        val buf = ByteArray(chunk + 1)
        var carry = 0
        var i = 0
        while (true) {
            val n = readFill(input, buf, carry)
            val fin = n <= chunk
            val ptLen = if (fin) n else chunk
            ByteBuffer.wrap(nonce, 8, 4).putInt(i)
            c.init(Cipher.ENCRYPT_MODE, sk, GCMParameterSpec(128, nonce))
            c.updateAAD(aad(i, fin))
            out.write(c.doFinal(buf, 0, ptLen))
            if (fin) return
            buf[0] = buf[chunk]
            carry = 1
            if (i == -1) error("chunked stream too long")
            i++
        }
    }

    /** Decrypt a chunked-format stream; returns the plaintext length. Any
     *  truncation, reordering or tampering throws. */
    fun openStream(key: ByteArray, input: InputStream, out: OutputStream): Long {
        val hdr = ByteArray(12)
        if (readFill(input, hdr, 0) != 12) throw EOFException("chunked ciphertext too short")
        val chunk = ByteBuffer.wrap(hdr, 8, 4).int
        require(chunk in 1..MAX_CHUNK_SIZE) { "bad chunk size" }
        val full = chunk + TAG
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        val sk = SecretKeySpec(key, "AES")
        val nonce = ByteArray(12).also { hdr.copyInto(it, 0, 0, 8) }
        val buf = ByteArray(full + 1)
        var carry = 0
        var i = 0
        var total = 0L
        while (true) {
            val n = readFill(input, buf, carry)
            val fin = n <= full
            val ctLen = if (fin) n else full
            if (ctLen < TAG) throw EOFException("chunked ciphertext truncated")
            ByteBuffer.wrap(nonce, 8, 4).putInt(i)
            c.init(Cipher.DECRYPT_MODE, sk, GCMParameterSpec(128, nonce))
            c.updateAAD(aad(i, fin))
            val pt = c.doFinal(buf, 0, ctLen)
            out.write(pt)
            total += pt.size
            if (fin) return total
            buf[0] = buf[full]
            carry = 1
            if (i == -1) error("chunked stream too long")
            i++
        }
    }

    /** Encrypt an in-memory payload in the format [alg] names (see [algFor]). */
    fun sealAny(key: ByteArray, alg: String, plaintext: ByteArray): ByteArray =
        if (alg == ALG_CHUNKED) java.io.ByteArrayOutputStream(plaintext.size + 64).also {
            sealStream(key, plaintext.inputStream(), it)
        }.toByteArray() else seal(key, plaintext)

    /** Decrypt an in-memory payload sealed with either format, by the clip's `enc.alg`
     *  ("" and [ALG] are the single-shot format). */
    fun openAny(key: ByteArray, alg: String?, raw: ByteArray): ByteArray =
        if (alg == ALG_CHUNKED) java.io.ByteArrayOutputStream(raw.size).also {
            openStream(key, raw.inputStream(), it)
        }.toByteArray() else open(key, raw)

    fun deriveKey(pass: String, serverId: String): ByteArray {
        val salt = MessageDigest.getInstance("SHA-256").digest("copysync-e2e|$serverId".toByteArray(Charsets.UTF_8))
        val params = Argon2Parameters.Builder(Argon2Parameters.ARGON2_id)
            .withVersion(Argon2Parameters.ARGON2_VERSION_13)
            .withIterations(1)
            .withMemoryAsKB(64 * 1024)
            .withParallelism(4)
            .withSalt(salt)
            .build()
        val gen = Argon2BytesGenerator().apply { init(params) }
        val out = ByteArray(32)
        gen.generateBytes(pass.toByteArray(Charsets.UTF_8), out)
        return out
    }

    fun keyId(key: ByteArray): String = sha256Hex(key).substring(0, 16)

    /** nonce(12) ‖ ciphertext‖tag */
    fun seal(key: ByteArray, plaintext: ByteArray): ByteArray {
        val nonce = ByteArray(12).also { SecureRandom().nextBytes(it) }
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
        return nonce + c.doFinal(plaintext)
    }

    fun open(key: ByteArray, raw: ByteArray): ByteArray {
        require(raw.size >= 12) { "ciphertext too short" }
        val nonce = raw.copyOfRange(0, 12)
        val ct = raw.copyOfRange(12, raw.size)
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
        return c.doFinal(ct)
    }
}
