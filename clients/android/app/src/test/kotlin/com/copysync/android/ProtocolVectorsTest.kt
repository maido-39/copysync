package com.copysync.android

import com.copysync.android.net.Ack
import com.copysync.android.net.ClipEvent
import com.copysync.android.net.E2eCrypto
import com.copysync.android.net.HelloOk
import com.copysync.android.net.Privacy
import com.copysync.android.net.decodeEnvelope
import com.copysync.android.net.decodePayload
import com.copysync.android.net.json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.util.Base64

/**
 * Cross-implementation protocol vectors — the SAME file is checked by the Go
 * server/copyctl (server/cmd/copyctl/vectors_test.go) and the Rust core
 * (clients/desktop/core/tests/vectors.rs). A drift in this port's wire format,
 * E2E KDF/AEAD or privacy classifier fails here instead of as "Android can't
 * decrypt desktop clips" in the field. Runs on the plain JVM (no Android APIs).
 */
class ProtocolVectorsTest {
    private val vectors: JsonObject by lazy {
        // Gradle runs unit tests with the module dir (app/) as the working directory.
        val candidates = listOf("../../../testdata/protocol-vectors.json", "../../testdata/protocol-vectors.json", "testdata/protocol-vectors.json")
        val f = candidates.map(::File).firstOrNull { it.exists() }
            ?: error("protocol-vectors.json not found from ${File(".").absolutePath}")
        json.parseToJsonElement(f.readText()).jsonObject
    }

    private fun hex(b: ByteArray) = b.joinToString("") { "%02x".format(it) }

    @Test
    fun e2eKeyDerivationAndOpenMatchVectors() {
        val e2e = vectors["e2e"]!!.jsonObject
        val key = E2eCrypto.deriveKey(e2e["passphrase"]!!.jsonPrimitive.content, e2e["serverId"]!!.jsonPrimitive.content)
        assertEquals("Argon2id KDF drifted", e2e["keyHex"]!!.jsonPrimitive.content, hex(key))
        assertEquals("keyId fingerprint drifted", e2e["keyId"]!!.jsonPrimitive.content, E2eCrypto.keyId(key))
        for (s in e2e["samples"]!!.jsonArray) {
            val o = s.jsonObject
            val raw = Base64.getDecoder().decode(o["rawB64"]!!.jsonPrimitive.content)
            val pt = String(E2eCrypto.open(key, raw), Charsets.UTF_8)
            assertEquals(o["plaintext"]!!.jsonPrimitive.content, pt)
            // and our own seal round-trips
            val again = String(E2eCrypto.open(key, E2eCrypto.seal(key, pt.toByteArray())), Charsets.UTF_8)
            assertEquals(pt, again)
        }
    }

    private fun unhex(s: String): ByteArray = ByteArray(s.length / 2) { s.substring(it * 2, it * 2 + 2).toInt(16).toByte() }

    @Test
    fun chunkedAeadMatchesVectors() {
        val e2e = vectors["e2e"]!!.jsonObject
        val key = unhex(e2e["keyHex"]!!.jsonPrimitive.content)
        val cases = e2e["chunked"]!!.jsonArray
        assertTrue(cases.isNotEmpty())
        for (c in cases) {
            val o = c.jsonObject
            val name = o["name"]!!.jsonPrimitive.content
            val pt = unhex(o["plaintextHex"]!!.jsonPrimitive.content)
            val ct = unhex(o["ciphertextHex"]!!.jsonPrimitive.content)
            val prefix = unhex(o["prefixHex"]!!.jsonPrimitive.content)
            val chunk = o["chunkSize"]!!.jsonPrimitive.content.toInt()
            // byte-exact seal with the fixed prefix
            val out = java.io.ByteArrayOutputStream()
            E2eCrypto.sealStream(key, pt.inputStream(), out, prefix, chunk)
            assertEquals("$name: chunked ciphertext drifted", hex(ct), hex(out.toByteArray()))
            // open: stream + in-memory dispatch
            val dec = java.io.ByteArrayOutputStream()
            assertEquals(name, pt.size.toLong(), E2eCrypto.openStream(key, ct.inputStream(), dec))
            assertEquals(name, hex(pt), hex(dec.toByteArray()))
            assertEquals(name, hex(pt), hex(E2eCrypto.openAny(key, E2eCrypto.ALG_CHUNKED, ct)))
            // truncation must fail
            val truncated = runCatching { E2eCrypto.openStream(key, ct.copyOf(ct.size - 1).inputStream(), java.io.ByteArrayOutputStream()) }
            assertTrue("$name: truncated ciphertext accepted", truncated.isFailure)
            // random-prefix seal round-trips, and the wrong alg never mis-decrypts
            val rt = java.io.ByteArrayOutputStream()
            E2eCrypto.sealStream(key, pt.inputStream(), rt)
            assertEquals(name, hex(pt), hex(E2eCrypto.openAny(key, E2eCrypto.ALG_CHUNKED, rt.toByteArray())))
            assertTrue(runCatching { E2eCrypto.open(key, rt.toByteArray()) }.isFailure || pt.isEmpty())
        }
        assertEquals(E2eCrypto.ALG, E2eCrypto.algFor(E2eCrypto.CHUNKED_MIN))
        assertEquals(E2eCrypto.ALG_CHUNKED, E2eCrypto.algFor(E2eCrypto.CHUNKED_MIN + 1))
    }

    @Test
    fun spake2MatchesVectors() {
        val sp = vectors["spake2"]!!.jsonObject
        fun g(k: String) = sp[k]!!.jsonPrimitive.content
        val w = com.copysync.android.net.Spake2.w(g("code"), g("serverId"), g("nameplate"))
        assertEquals("W() derivation drifted", g("wHex"), String.format("%064x", w))
        val x = java.math.BigInteger(1, unhex(g("xHex")))
        val y = java.math.BigInteger(1, unhex(g("yHex")))
        val a = com.copysync.android.net.Spake2.startScalar(com.copysync.android.net.Spake2.Role.A, g("idA").toByteArray(), g("idB").toByteArray(), w, x)
        val b = com.copysync.android.net.Spake2.startScalar(com.copysync.android.net.Spake2.Role.B, g("idA").toByteArray(), g("idB").toByteArray(), w, y)
        assertEquals(g("pAHex"), hex(a.msg))
        assertEquals(g("pBHex"), hex(b.msg))
        val ka = a.finish(b.msg)
        val kb = b.finish(a.msg)
        assertEquals(g("keHex"), hex(ka.ke))
        assertEquals(g("confAHex"), hex(ka.confA))
        assertEquals(g("confBHex"), hex(kb.confB))
        assertTrue(ka.verify(com.copysync.android.net.Spake2.Role.A, kb.confB))
        assertTrue(kb.verify(com.copysync.android.net.Spake2.Role.B, ka.confA))
        // RFC 9382 vector (A="server", B="client"): the group math is right, not just self-consistent.
        val rw = java.math.BigInteger(1, unhex("2ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5f"))
        val rx = java.math.BigInteger(1, unhex("43dd0fd7215bdcb482879fca3220c6a968e66d70b1356cac18bb26c84a78d729"))
        val ry = java.math.BigInteger(1, unhex("dcb60106f276b02606d8ef0a328c02e4b629f84f89786af5befb0bc75b6e66be"))
        val ra = com.copysync.android.net.Spake2.startScalar(com.copysync.android.net.Spake2.Role.A, "server".toByteArray(), "client".toByteArray(), rw, rx)
        val rb = com.copysync.android.net.Spake2.startScalar(com.copysync.android.net.Spake2.Role.B, "server".toByteArray(), "client".toByteArray(), rw, ry)
        val rk = ra.finish(rb.msg)
        assertEquals("0e0672dc86f8e45565d338b0540abe69", hex(rk.ke))
        assertEquals("58ad4aa88e0b60d5061eb6b5dd93e80d9c4f00d127c65b3b35b1b5281fee38f0", hex(rk.confA))
        assertEquals("d3e2e547f1ae04f2dbdbf0fc4b79f8ecff2dff314b5d32fe9fcef2fb26dc459b", hex(rk.confB))
        // wrong password ⇒ confirmation fails
        val bad = com.copysync.android.net.Spake2.start(com.copysync.android.net.Spake2.Role.A, g("idA").toByteArray(), g("idB").toByteArray(), com.copysync.android.net.Spake2.w("00000000", g("serverId"), g("nameplate")))
        assertTrue(!bad.finish(b.msg).verify(com.copysync.android.net.Spake2.Role.A, b.finish(bad.msg).confB))
    }

    @Test
    fun privacyClassifierParity() {
        val p = vectors["privacy"]!!.jsonObject
        val custom = p["customPatterns"]!!.jsonArray.map { Regex(it.jsonPrimitive.content) }
        for (c in p["cases"]!!.jsonArray) {
            val o = c.jsonObject
            val text = o["text"]!!.jsonPrimitive.content
            val want = o["label"]?.takeIf { it !is JsonNull }?.jsonPrimitive?.contentOrNull
            val got = Privacy.classify(text, custom)?.label
            assertEquals("classify(${text.take(40)})", want, got)
        }
    }

    @Test
    fun wireFramesDecodeWithTheSameFieldNames() {
        for (f in vectors["frames"]!!.jsonArray) {
            val o = f.jsonObject
            val name = o["name"]!!.jsonPrimitive.content
            val env = decodeEnvelope(o["frame"]!!.jsonPrimitive.content)
            assertNotNull("$name: envelope", env)
            assertEquals(name, o["type"]!!.jsonPrimitive.content, env!!.t)
            val exp = o["expect"]!!.jsonObject
            when (env.t) {
                "clip" -> {
                    val ev = env.decodePayload<ClipEvent>()
                    assertEquals(name, exp["id"]!!.jsonPrimitive.content, ev.id)
                    exp["originDeviceId"]?.let { assertEquals(name, it.jsonPrimitive.content, ev.originDeviceId) }
                    exp["seq"]?.let { assertEquals(name, it.jsonPrimitive.long, ev.seq) }
                    exp["inlineText"]?.let { assertEquals(name, it.jsonPrimitive.content, ev.inlineText) }
                    exp["targetsAll"]?.let { assertEquals(name, JsonPrimitive("all"), ev.targets) }
                    (exp["targets"] as? JsonArray)?.let { assertEquals(name, it, ev.targets) }
                    exp["blobId"]?.let { assertEquals(name, it.jsonPrimitive.content, ev.blobId) }
                    exp["onDemand"]?.let { assertEquals(name, it.jsonPrimitive.boolean, ev.onDemand) }
                    exp["encKeyId"]?.let { assertEquals(name, it.jsonPrimitive.content, ev.enc?.keyId) }
                    // Re-encoding keeps the camelCase names and the targets union.
                    val again = json.encodeToJsonElement(ClipEvent.serializer(), ev).jsonObject
                    assertTrue("$name: originDeviceId", again.containsKey("originDeviceId"))
                    assertTrue("$name: sha256", again.containsKey("sha256"))
                    assertEquals("$name: targets", ev.targets, again["targets"])
                }
                "hello_ok" -> {
                    val ok = env.decodePayload<HelloOk>()
                    assertEquals(name, exp["serverId"]!!.jsonPrimitive.content, ok.serverId)
                    assertEquals(name, exp["e2e"]!!.jsonPrimitive.boolean, ok.e2e)
                    assertEquals(name, exp["maxMsg"]!!.jsonPrimitive.long, ok.maxMsg)
                    assertEquals(name, exp["onDemandThreshold"]!!.jsonPrimitive.long, ok.onDemandThreshold)
                    assertEquals(name, exp["pool"]!!.jsonPrimitive.content, ok.pool)
                    assertEquals(name, exp["pools"]!!.jsonArray.map { it.jsonPrimitive.content }, ok.pools)
                }
                "ack" -> {
                    val a = env.decodePayload<Ack>()
                    assertEquals(name, exp["id"]!!.jsonPrimitive.content, a.id)
                    assertEquals(name, exp["status"]!!.jsonPrimitive.content, a.status)
                    assertEquals(name, exp["message"]!!.jsonPrimitive.content, a.message)
                }
                else -> assertNull("unexpected frame type in vectors: ${env.t}", env)
            }
        }
    }
}
