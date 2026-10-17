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
