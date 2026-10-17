package com.copysync.android.net

import android.content.Context
import com.copysync.android.data.Secrets
import com.copysync.android.data.Settings
import kotlinx.serialization.Serializable
import kotlinx.serialization.decodeFromString
import kotlinx.serialization.encodeToString
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody

@Serializable
data class ServerInfo(
    val serverId: String = "",
    val serverName: String = "",
    val spkiPin: String = "",
    val proto: Int = 0,
)

@Serializable
private data class ClaimRequest(
    val otp: String,
    val deviceName: String,
    val platform: String = "android",
)

@Serializable
data class ClaimResult(
    val deviceId: String = "",
    val token: String = "",
    val serverId: String = "",
    val serverName: String = "",
    val e2e: Boolean = false,
)

/** Pairing QR payload — the JSON the admin UI encodes into the QR code. */
@Serializable
data class PairQr(
    val serverId: String = "",
    val serverName: String = "",
    val host: String = "",
    val port: String = "",
    val spkiPin: String = "",
    val otp: String = "",
)

/** Parse a scanned pairing QR payload. */
fun parsePairQr(s: String): PairQr = json.decodeFromString(s)



/** Handles the HTTP side of device pairing. */
object PairingClient {
    private val JSON = "application/json".toMediaType()

    /**
     * Fetch the server's identity + pin. When [pin] is non-blank the connection
     * is SPKI-pinned to that key (consistent with WsClient/data-plane pinning),
     * so a MITM cannot answer. Only when [pin] is blank does this fall back to an
     * unverified (trust-on-first-use) connection for initial pin discovery.
     */
    fun fetchServerInfo(serverUrl: String, pin: String = ""): ServerInfo {
        val req = Request.Builder().url(serverUrl.trimEnd('/') + "/pair/serverinfo").get().build()
        val client = if (pin.isNotBlank()) pinnedClient(pin) else insecureClient()
        client.newCall(req).execute().use { resp ->
            val body = resp.body?.string().orEmpty()
            require(resp.isSuccessful) { "serverinfo HTTP ${resp.code}" }
            return json.decodeFromString(body)
        }
    }

    /** Redeem an OTP over the pinned connection and return the device credentials. */
    fun claim(client: OkHttpClient, serverUrl: String, otp: String, deviceName: String): ClaimResult {
        val payload = json.encodeToString(ClaimRequest(otp = otp, deviceName = deviceName))
        val req = Request.Builder()
            .url(serverUrl.trimEnd('/') + "/pair/claim")
            .post(payload.toRequestBody(JSON))
            .build()
        client.newCall(req).execute().use { resp ->
            val body = resp.body?.string().orEmpty()
            require(resp.isSuccessful) { "pair failed (HTTP ${resp.code}): $body" }
            return json.decodeFromString(body)
        }
    }
}

@Serializable
private data class SpakeStartResp(val sid: String = "", val serverId: String = "", val pB: String = "", val confB: String = "")

@Serializable
private data class SpakeFinishResp(val sealed: String = "")

@Serializable
private data class SpakeResult(
    val deviceId: String = "", val token: String = "", val serverId: String = "", val serverName: String = "",
    val spkiPin: String = "", val e2e: Boolean = false,
)

/**
 * Pin-less pairing via SPAKE2 (RFC 9382): the code "<nameplate>-<secret>" is
 * the password. The server must prove it knows the code before we accept the
 * SPKI pin it sends; the result comes back sealed under the shared key. Runs
 * over an unauthenticated connection on purpose — the PAKE authenticates.
 * Returns the claim plus the authenticated pin.
 */
private fun spakeClaim(serverUrl: String, code: String, deviceName: String): Pair<ClaimResult, String> {
    val dash = code.indexOf('-')
    require(dash > 0 && dash < code.length - 1) { "페어링 코드 형식이 아닙니다 (예: 042-12345678). QR로 페어링하거나 서버 핀을 직접 입력하세요." }
    val nameplate = code.substring(0, dash)
    val secret = code.substring(dash + 1)
    val base = serverUrl.trimEnd('/')
    val client = insecureClient()
    val info = PairingClient.fetchServerInfo(serverUrl) // public: the server id for the transcript
    val st = Spake2.start(Spake2.Role.A, deviceName.toByteArray(), info.serverId.toByteArray(), Spake2.w(secret, info.serverId, nameplate))
    val b64 = android.util.Base64.NO_WRAP
    val startBody = json.encodeToString(mapOf("nameplate" to nameplate, "deviceName" to deviceName, "pA" to android.util.Base64.encodeToString(st.msg, b64)))
    val start: SpakeStartResp = client.newCall(
        Request.Builder().url("$base/pair/spake2/start").post(startBody.toRequestBody("application/json".toMediaType())).build(),
    ).execute().use { resp ->
        val body = resp.body?.string().orEmpty()
        require(resp.isSuccessful) { "pair failed (HTTP ${resp.code}): $body" }
        json.decodeFromString(body)
    }
    require(start.serverId == info.serverId) { "pair failed: server id changed mid-pairing" }
    val keys = st.finish(android.util.Base64.decode(start.pB, b64))
    require(keys.verify(Spake2.Role.A, android.util.Base64.decode(start.confB, b64))) {
        "서버가 이 페어링 코드를 알고 있음을 증명하지 못했습니다 (코드 오류 또는 중간자)"
    }
    val finBody = json.encodeToString(mapOf("sid" to start.sid, "confA" to android.util.Base64.encodeToString(keys.confA, b64), "platform" to "android"))
    val fin: SpakeFinishResp = client.newCall(
        Request.Builder().url("$base/pair/spake2/finish").post(finBody.toRequestBody("application/json".toMediaType())).build(),
    ).execute().use { resp ->
        val body = resp.body?.string().orEmpty()
        require(resp.isSuccessful) { "pair failed (HTTP ${resp.code}): $body" }
        json.decodeFromString(body)
    }
    val plain = Spake2.openResult(keys.ke, start.sid.toByteArray(), android.util.Base64.decode(fin.sealed, b64))
    val r: SpakeResult = json.decodeFromString(String(plain, Charsets.UTF_8))
    require(r.spkiPin.isNotBlank()) { "pair failed: server returned no pin" }
    com.copysync.android.sync.DebugLog.i("pairing: SPAKE2 OK — pin learnt authenticated (serverId=${r.serverId})")
    return ClaimResult(deviceId = r.deviceId, token = r.token, serverId = r.serverId, serverName = r.serverName, e2e = r.e2e) to r.spkiPin
}

/**
 * Pairs and persists credentials in one step. With an out-of-band pin (QR or
 * manual entry) the claim runs over a connection pinned to it; without one,
 * SPAKE2 pairing authenticates the server with the code itself and returns
 * the pin — there is no trust-on-first-use path any more. Blocking; call off
 * the main thread.
 */
fun claimAndStore(ctx: Context, serverUrl: String, otp: String, deviceName: String, pinOpt: String): ClaimResult {
    val (result, pin) = if (pinOpt.isNotBlank()) {
        PairingClient.claim(pinnedClient(pinOpt), serverUrl, otp, deviceName) to pinOpt
    } else {
        spakeClaim(serverUrl, otp.trim(), deviceName)
    }
    Settings(ctx).apply {
        this.serverUrl = serverUrl
        serverName = result.serverName.ifBlank { serverUrl }
        serverId = result.serverId
        deviceId = result.deviceId
        this.deviceName = deviceName
        spkiPin = pin
        e2e = result.e2e
    }
    Secrets(ctx).token = result.token
    return result
}
