package com.copysync.android.net

import org.bouncycastle.crypto.generators.Argon2BytesGenerator
import org.bouncycastle.crypto.params.Argon2Parameters
import org.bouncycastle.jce.ECNamedCurveTable
import org.bouncycastle.math.ec.ECPoint
import java.math.BigInteger
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * SPAKE2 (RFC 9382) over P-256 / SHA-256 / HKDF-SHA256 / HMAC-SHA256 — the
 * device side of pin-less pairing. Byte-compatible with the Go server
 * (`server/internal/spake2`, checked against the RFC vector) and the Rust core;
 * held to the shared vectors in testdata/protocol-vectors.json (`spake2`).
 *
 * The pairing code is the password: the server must prove it knows it (key
 * confirmation) before we accept the SPKI pin it sends, and the pairing result
 * comes back sealed under the shared key. No trust-on-first-use.
 */
object Spake2 {
    enum class Role { A, B }

    private val params = ECNamedCurveTable.getParameterSpec("secp256r1")
    private val curve = params.curve
    private val order: BigInteger = params.n
    private val M: ECPoint = curve.decodePoint(unhex("02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f"))
    private val N: ECPoint = curve.decodePoint(unhex("03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49"))

    class Keys(val ke: ByteArray, val confA: ByteArray, val confB: ByteArray, val tt: ByteArray) {
        /** Check the confirmation MAC the peer of [self] sent. */
        fun verify(self: Role, peerConf: ByteArray): Boolean {
            val want = if (self == Role.A) confB else confA
            return MessageDigest.isEqual(want, peerConf)
        }
    }

    class State internal constructor(
        private val role: Role, private val idA: ByteArray, private val idB: ByteArray,
        private val w: BigInteger, private val x: BigInteger,
    ) {
        /** Our public message (pA for A, pB for B): 65-byte uncompressed SEC1. */
        val msg: ByteArray = run {
            val blind = if (role == Role.A) M else N
            blind.multiply(w).add(params.g.multiply(x)).normalize().getEncoded(false)
        }

        /** Consume the peer's message; nothing is authenticated until [Keys.verify] passes. */
        fun finish(peer: ByteArray): Keys {
            val p = runCatching { curve.decodePoint(peer) }.getOrElse { throw IllegalArgumentException("SPAKE2: peer message is not a valid point") }
            require(!p.isInfinity && p.isValid) { "SPAKE2: peer message is not on the curve" }
            val blindPeer = if (role == Role.A) N else M
            val d = p.subtract(blindPeer.multiply(w))
            require(!d.isInfinity) { "SPAKE2: degenerate peer message" }
            val k = d.multiply(x).normalize().getEncoded(false)
            val (pA, pB) = if (role == Role.A) msg to peer else peer to msg
            return derive(idA, idB, pA, pB, k, w)
        }
    }

    /** Begin with a fresh random ephemeral scalar. */
    fun start(role: Role, idA: ByteArray, idB: ByteArray, w: BigInteger): State {
        var x: BigInteger
        do { x = BigInteger(1, ByteArray(32).also { SecureRandom().nextBytes(it) }) } while (x.signum() == 0 || x >= order)
        return State(role, idA, idB, w, x)
    }

    /** [start] with an explicit ephemeral scalar — ONLY for test vectors. */
    fun startScalar(role: Role, idA: ByteArray, idB: ByteArray, w: BigInteger, x: BigInteger): State = State(role, idA, idB, w, x)

    private fun derive(idA: ByteArray, idB: ByteArray, pA: ByteArray, pB: ByteArray, k: ByteArray, w: BigInteger): Keys {
        val tt = java.io.ByteArrayOutputStream()
        for (f in listOf(idA, idB, pA, pB, k, pad32(w))) {
            tt.write(ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(f.size.toLong()).array())
            tt.write(f)
        }
        val ttb = tt.toByteArray()
        val h = MessageDigest.getInstance("SHA-256").digest(ttb)
        val ke = h.copyOfRange(0, 16)
        val ka = h.copyOfRange(16, 32)
        val kc = hkdfSha256(ka, "ConfirmationKeys".toByteArray(), 32)
        return Keys(ke, hmac(kc.copyOfRange(0, 16), ttb), hmac(kc.copyOfRange(16, 32), ttb), ttb)
    }

    /** HKDF-SHA256 expand (no salt → extract with a zero key, per RFC 5869). */
    private fun hkdfSha256(ikm: ByteArray, info: ByteArray, len: Int): ByteArray {
        val prk = hmac(ByteArray(32), ikm)
        val out = java.io.ByteArrayOutputStream()
        var t = ByteArray(0)
        var i = 1
        while (out.size() < len) {
            t = hmac(prk, t + info + byteArrayOf(i.toByte()))
            out.write(t)
            i++
        }
        return out.toByteArray().copyOf(len)
    }

    private fun hmac(key: ByteArray, msg: ByteArray): ByteArray =
        Mac.getInstance("HmacSHA256").apply { init(SecretKeySpec(key, "HmacSHA256")) }.doFinal(msg)

    private fun pad32(v: BigInteger): ByteArray {
        val b = v.toByteArray().let { if (it.size > 32 && it[0] == 0.toByte()) it.copyOfRange(1, it.size) else it }
        require(b.size <= 32) { "scalar too large" }
        return ByteArray(32 - b.size) + b
    }

    /** Password scalar: Argon2id(code, sha256("copysync-spake2|serverId|nameplate")), 64 bytes mod n. */
    fun w(code: String, serverId: String, nameplate: String): BigInteger {
        val salt = MessageDigest.getInstance("SHA-256").digest("copysync-spake2|$serverId|$nameplate".toByteArray(Charsets.UTF_8))
        val p = Argon2Parameters.Builder(Argon2Parameters.ARGON2_id)
            .withVersion(Argon2Parameters.ARGON2_VERSION_13).withIterations(1).withMemoryAsKB(64 * 1024).withParallelism(4).withSalt(salt).build()
        val out = ByteArray(64)
        Argon2BytesGenerator().apply { init(p) }.generateBytes(code.toByteArray(Charsets.UTF_8), out)
        val w = BigInteger(1, out).mod(order)
        return if (w.signum() == 0) BigInteger.ONE else w
    }

    /** Open the sealed pairing result: AES-128-GCM under ke, nonce(12) ‖ ct‖tag, AAD = sid. */
    fun openResult(ke: ByteArray, aad: ByteArray, raw: ByteArray): ByteArray {
        require(raw.size >= 12) { "sealed result too short" }
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.DECRYPT_MODE, SecretKeySpec(ke, "AES"), GCMParameterSpec(128, raw.copyOfRange(0, 12)))
        c.updateAAD(aad)
        return c.doFinal(raw, 12, raw.size - 12)
    }

    fun unhex(s: String): ByteArray = ByteArray(s.length / 2) { s.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
    fun hex(b: ByteArray): String = b.joinToString("") { "%02x".format(it) }
}
