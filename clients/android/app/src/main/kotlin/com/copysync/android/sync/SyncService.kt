package com.copysync.android.sync

import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Base64
import android.util.Log
import com.copysync.android.capture.Captured
import com.copysync.android.capture.ClipCache
import com.copysync.android.capture.ClipboardCaptureEngine
import com.copysync.android.data.ClipEntity
import com.copysync.android.data.HistoryCrypto
import com.copysync.android.data.Downloads
import com.copysync.android.data.HistoryDb
import com.copysync.android.data.Secrets
import com.copysync.android.data.Settings
import com.copysync.android.net.Ack
import com.copysync.android.net.BlobClient
import com.copysync.android.net.BlobRequest
import com.copysync.android.net.ClipEvent
import com.copysync.android.net.DeviceInfo
import com.copysync.android.net.Presence
import com.copysync.android.net.Privacy
import com.copysync.android.net.Roster
import com.copysync.android.net.TokenRotate
import com.copysync.android.net.E2eCrypto
import com.copysync.android.net.EncMeta
import com.copysync.android.net.Envelope
import com.copysync.android.net.Hello
import com.copysync.android.net.HelloErr
import com.copysync.android.net.HelloOk
import com.copysync.android.net.MsgType
import com.copysync.android.net.WsClient
import com.copysync.android.net.decodePayload
import com.copysync.android.net.pinnedClient
import com.copysync.android.net.sha256Hex
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineExceptionHandler
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.io.File
import java.util.UUID
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonPrimitive

/**
 * The specialUse foreground service: it hosts the persistent WebSocket session,
 * runs the clipboard capture engine, relays local copies (text + images) to the
 * server, writes inbound clips back, and records history. specialUse avoids the
 * dataSync 6h cap and the BOOT_COMPLETED restriction.
 */
class SyncService : Service() {
    // The handler is the last line of defense: an exception escaping a `launch`
    // otherwise reaches Android's default handler and kills the whole process
    // (and with it the outbound retry queue).
    private val scope = CoroutineScope(
        SupervisorJob() + Dispatchers.IO +
            CoroutineExceptionHandler { _, t -> DebugLog.e("svc", "uncaught exception in service coroutine", t) },
    )
    private val settings by lazy { Settings(this) }
    private val secrets by lazy { Secrets(this) }
    private val dao by lazy { HistoryDb.get(this).clipDao() }

    private var capture: ClipboardCaptureEngine? = null
    @Volatile private var ws: WsClient? = null
    @Volatile private var blob: BlobClient? = null
    // Separate blob channel for INBOUND on-demand preview pulls: the server
    // broker-pulls the bytes from the origin device (up to ~60s), which exceeds
    // the default 10s read timeout the shared `client` uses for the WS + eager
    // ops. Built with a 120s timeout, matching Downloads.kt, so large/slow
    // previews don't spuriously time out and get downgraded to download-on-tap.
    @Volatile private var blobPull: BlobClient? = null
    // The pinned OkHttpClient is reused across reconnects (idiomatic OkHttp: one
    // client owns a Dispatcher executor + ConnectionPool). Rebuilt only when the
    // pin changes (re-pair). Reusing it avoids leaking a Dispatcher/ConnectionPool
    // per reconnect attempt and lets the connection pool aid reconnects.
    @Volatile private var httpClient: okhttp3.OkHttpClient? = null
    @Volatile private var httpPullClient: okhttp3.OkHttpClient? = null
    private var httpClientPin: String? = null

    // P0 — NETWORK BINDING. The socket is otherwise unbound: a Wi-Fi↔cellular
    // switch makes OkHttp redial over cellular against the LAN-only server →
    // SocketTimeout from the clatd 192.0.0.2 464XLAT source. We register a
    // ConnectivityManager callback for a Wi-Fi+INTERNET network, thread the
    // chosen Network's socketFactory into the pinned client so every dial pins to
    // the Wi-Fi/LAN interface, and force a clean WS rebuild on availability change.
    private var connectivityMgr: ConnectivityManager? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    @Volatile private var boundNetwork: Network? = null
    // The pinned client is rebuilt when the bound Network changes (its socketFactory
    // is baked in at build time). Compared alongside the pin in the connect loop.
    private var httpClientNetwork: Network? = null
    // Bumped on every network change so the connect loop's inner wait/session loop
    // exits promptly and rebuilds on the new interface instead of blocking up to a
    // full backoff cycle on the dead one.
    private val netGeneration = java.util.concurrent.atomic.AtomicInteger(0)
    @Volatile private var threshold: Long = 0 // bytes; files over this go on demand (from hello_ok; seeded from Settings)
    @Volatile private var blobCap: Long = 0 // server's per-blob cap (hello_ok); 0 = unknown
    @Volatile private var key: ByteArray? = null // E2E group key (null = off)
    private var kid: String = ""
    @Volatile private var keyChecked = false
    @Volatile private var clearJob: Job? = null
    /** Server's per-frame WS read limit (hello_ok.maxMsg); 0 = unknown. A frame
     *  over it is not rejected with an error — the server closes the socket
     *  (1009), the clip is lost, and OkHttp's send() had already returned true. */
    @Volatile private var maxMsg: Long = 0
    private val PREVIEW_CAP_BYTES = 25L * 1024 * 1024 // images up to this are fetched to show a history thumbnail
    // Atomic: outbound ClipEvents are built from concurrently-launched coroutines
    // on Dispatchers.IO, so the increment must be a single atomic op (not a plain
    // read-modify-write on a non-volatile Long).
    private val seq = java.util.concurrent.atomic.AtomicLong(0)

    // P1 — OUTBOUND RETRY QUEUE. Clips captured while disconnected, or whose send
    // fails (blob upload / not-connected), used to be dropped with only a debug
    // line. We now enqueue the ORIGINAL Captured item into a bounded in-memory
    // queue and re-run the full send pipeline in order once (re)connected (after
    // hello_ok). Sensitive-filtered clips are never enqueued (they return before
    // reaching here). Oldest is dropped when the cap is exceeded.
    // Backlog thresholds (count + age): after a long time offline only the newest
    // few clips of the last hour are sent, not everything copied while away.
    private val OUTBOUND_QUEUE_CAP = 20
    private val OUTBOUND_MAX_AGE_MS = 60L * 60 * 1000
    private val pendingOutbound = java.util.concurrent.ConcurrentLinkedDeque<Pair<Long, Captured>>()
    // Guards the flush so a reconnect racing with an in-progress flush can't run
    // two drains concurrently (which would double-send).
    @Volatile private var flushing = false

    /**
     * Enqueue a clip that could not be sent (offline / blob channel down / send
     * failure), bounded + drop-oldest. Sensitive clips must be filtered BEFORE
     * calling this — never enqueue them.
     */
    private fun enqueueOutbound(c: Captured, why: String) {
        pendingOutbound.addLast(System.currentTimeMillis() to c)
        while (pendingOutbound.size > OUTBOUND_QUEUE_CAP) {
            pendingOutbound.pollFirst()
            DebugLog.w("outbound queue full (cap=$OUTBOUND_QUEUE_CAP) — dropped oldest pending clip")
        }
        DebugLog.i("queued outbound clip ($why); pending=${pendingOutbound.size}")
    }

    /** Flush queued outbound clips in FIFO order after a (re)connect + hello_ok. */
    private fun flushOutbound() {
        if (flushing) return
        if (pendingOutbound.isEmpty()) return
        flushing = true
        scope.launch {
            try {
                // Only drain the items present at flush start. Items that re-fail
                // re-enqueue to the TAIL; capping the drain to the initial count
                // prevents an immediate hot re-retry spin on a persistently-failing
                // clip (it waits for the next reconnect/flush instead).
                var remaining = pendingOutbound.size
                DebugLog.i("flushing $remaining queued outbound clip(s)")
                while (remaining-- > 0 && SyncState.connected.value) {
                    val (at, c) = pendingOutbound.pollFirst() ?: break
                    if (System.currentTimeMillis() - at > OUTBOUND_MAX_AGE_MS) {
                        DebugLog.i("dropping queued outbound clip older than ${OUTBOUND_MAX_AGE_MS / 60000} min")
                        continue
                    }
                    runCatching { sendCaptured(c, fromQueue = true) }
                        .onFailure { DebugLog.e("svc", "queued send failed — dropping", it) }
                }
            } finally {
                flushing = false
            }
        }
    }

    // Doze hardening: a CPU partial wakelock + a high-perf Wi-Fi lock keep the
    // persistent socket alive while the screen is off. Held for the service
    // lifetime; both released in onDestroy.
    private val locks = PowerLocks(this)

    /** Coarse network type for the verbose log (wifi / cellular / ethernet / none). */
    private fun networkType(): String {
        return runCatching {
            val cm = getSystemService(ConnectivityManager::class.java) ?: return "unknown"
            val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return "none"
            when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "vpn"
                else -> "other"
            }
        }.getOrDefault("unknown")
    }

    /** Build the outbound `targets` field from the user's routing selection. */
    private fun currentTargets(): JsonElement {
        val sel = SyncState.targets.value
        return if (sel.isEmpty()) JsonPrimitive("all")
        else JsonArray(sel.map { JsonPrimitive(it) })
    }

    private fun scheduleAutoClear(sha: String) {
        val sec = settings.autoClearSeconds
        if (sec <= 0) return
        clearJob?.cancel()
        clearJob = scope.launch {
            delay(sec * 1000L)
            capture?.clearIfStill(sha)
            DebugLog.i("auto-clear fired (${sec}s)")
        }
    }

    /**
     * Derive the E2E key from the stored passphrase + serverId once (Argon2 is slow).
     * Synchronized: two coroutines entering concurrently (reconnect flush + a fresh
     * capture) must both wait for the derivation — otherwise the second sees
     * `keyChecked == true` with `key == null` and sends PLAINTEXT with E2E "on".
     */
    @Synchronized
    private fun ensureKey() {
        if (keyChecked) return
        val pass = secrets.e2ePass
        val sid = settings.serverId
        if (!pass.isNullOrEmpty() && !sid.isNullOrEmpty()) {
            // A throw here (OOM on a low-heap phone) leaves keyChecked false, so the
            // next clip retries instead of silently going out as PLAINTEXT.
            key = E2eCrypto.deriveKey(pass, sid)
            kid = E2eCrypto.keyId(key!!)
            DebugLog.i("E2E enabled (keyId=$kid)")
        }
        keyChecked = true
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        DebugLog.v("svc") { "onCreate" }
        Notifications.ensureChannels(this)
        // Known before the first hello_ok of this process (a Share right at start
        // was otherwise uploaded eagerly to every peer, however large).
        threshold = settings.onDemandThreshold
        acquireLocks()
        registerNetworkCallback()
    }

    /**
     * P0 — bind the socket to the Wi-Fi/LAN interface. Request a network with
     * TRANSPORT_WIFI + INTERNET capability and remember it as [boundNetwork]; the
     * connect loop threads its socketFactory into the pinned client so every dial
     * leaves that interface (never the clatd 192.0.0.2 cellular path against the
     * LAN-only server). onAvailable/onLost bump [netGeneration] + kick the ws so a
     * clean rebuild happens on the correct interface. minSdk 29 → callbacks are
     * always available; guarded defensively anyway.
     */
    private fun registerNetworkCallback() {
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java) ?: return
            connectivityMgr = cm
            val req = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .build()
            val cb = object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    boundNetwork = network
                    netGeneration.incrementAndGet()
                    DebugLog.i("network available (wifi) → binding socket + forcing reconnect")
                    forceReconnect("network available")
                }

                override fun onLost(network: Network) {
                    if (boundNetwork == network) {
                        boundNetwork = null
                        netGeneration.incrementAndGet()
                        DebugLog.w("bound network lost → will rebuild on next available interface")
                        forceReconnect("network lost")
                    }
                }
            }
            networkCallback = cb
            // requestNetwork keeps a Wi-Fi network up (and reports the specific one);
            // registerDefaultNetworkCallback would follow the system default even when
            // it flips to cellular, which is exactly what we want to avoid here.
            cm.requestNetwork(req, cb)
            DebugLog.v("svc") { "NetworkCallback registered (TRANSPORT_WIFI + INTERNET)" }
        }.onFailure { DebugLog.e("svc", "registerNetworkCallback failed", it) }
    }

    /**
     * Whether a VPN currently carries the default route. A socket bound to the raw
     * Wi-Fi [Network] bypasses the tunnel (that is what per-network socketFactory
     * means), so a server reachable only through the VPN would become unreachable
     * exactly while Wi-Fi is up. In that case dial unbound (system default route).
     */
    private fun vpnActive(): Boolean {
        val cm = connectivityMgr ?: return false
        val caps = runCatching { cm.getNetworkCapabilities(cm.activeNetwork) }.getOrNull() ?: return false
        return caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
    }

    /** Tear the current WS down so the connect loop redials immediately on the
     *  freshly-chosen interface (rather than waiting out a backoff on a dead one). */
    private fun forceReconnect(why: String) {
        if (!SyncState.running.value) return
        DebugLog.v("svc") { "forceReconnect ($why)" }
        runCatching { ws?.close() }
    }

    /** Acquire a PARTIAL_WAKE_LOCK + a high-perf Wi-Fi lock for the service lifetime. */
    private fun acquireLocks() = locks.acquire(settings.keepAwake)

    private fun releaseLocks() = locks.release()

    /**
     * On the first paired run, prompt the user to exempt CopySync from battery
     * optimization (the #1 lever against Doze killing the socket). Guarded by
     * isIgnoringBatteryOptimizations + a one-shot pref so we never nag.
     */
    private fun maybePromptBatteryOptimization() {
        if (settings.batteryOptAsked) return
        val pm = getSystemService(PowerManager::class.java) ?: return
        if (pm.isIgnoringBatteryOptimizations(packageName)) {
            settings.batteryOptAsked = true
            DebugLog.v("svc") { "already exempt from battery optimization" }
            return
        }
        settings.batteryOptAsked = true
        runCatching {
            val intent = Intent(android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                data = android.net.Uri.parse("package:$packageName")
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            startActivity(intent)
            DebugLog.v("svc") { "prompted ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS" }
        }.onFailure { DebugLog.e("svc", "battery-optimization prompt failed", it) }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        DebugLog.v("svc") { "onStartCommand action=${intent?.action ?: "none"} flags=$flags startId=$startId net=${networkType()}" }
        startForegroundCompat("starting…")
        if (intent?.action == ACTION_STOP || !settings.isPaired) {
            DebugLog.v("svc") { "stopSelf (stop action or not paired)" }
            stopSelf()
            return START_NOT_STICKY
        }
        if (!SyncState.running.value) {
            SyncState.running.value = true
            maybePromptBatteryOptimization()
            startCapture()
            startConnectLoop()
        }
        if (intent?.action == ACTION_RESTART) {
            // "적용 후 재시작" used to be stop()+start(): with both intents already
            // queued, the STOP's stopSelf() won and the service just ended. Apply
            // in place instead: forget the derived E2E key (re-derived from the
            // new passphrase on the next hello_ok) and redial.
            keyChecked = false
            key = null
            kid = ""
            DebugLog.i("restart requested — re-deriving E2E key + reconnecting")
            // Also re-apply the power-lock preference (keepAwake toggle).
            releaseLocks()
            acquireLocks()
            forceReconnect("restart")
        }
        if (intent?.action == ACTION_SHARE_FILE) {
            handleShare(intent)
        }
        if (intent?.action == ACTION_SET_POOL) {
            intent.getStringExtra(EXTRA_POOL)?.let { p ->
                settings.pool = p
                SyncState.currentPool.value = p
                if (ws?.setPool(p) == true) {
                    DebugLog.i("pool -> $p")
                } else {
                    // Offline: the UI already shows the new pool; it is re-sent on
                    // the next hello_ok (before, it was silently lost and the UI
                    // snapped back to the server's value on reconnect).
                    DebugLog.i("pool -> $p (offline; applied after reconnect)")
                    SyncState.lastEvent.value = "풀 '$p'은(는) 재연결 후 적용됩니다"
                }
                refreshNotification()
            }
        }
        return START_STICKY
    }

    private fun handleShare(intent: Intent) {
        val sha = intent.getStringExtra("sha") ?: return
        val name = intent.getStringExtra("name") ?: "file"
        val mime = intent.getStringExtra("mime") ?: "application/octet-stream"
        val size = intent.getLongExtra("size", 0)
        val group = intent.getStringExtra("group")
        val file = File(File(cacheDir, "clip-src"), sha)
        if (!file.exists()) {
            DebugLog.w("shared file missing: $sha")
            return
        }
        DebugLog.i("share → sending $name ($size bytes)")
        onCaptured(Captured.Binary(file, mime, name, size, sha, group))
    }

    private fun startCapture() {
        if (capture != null) return
        capture = ClipboardCaptureEngine(this) { onCaptured(it) }.also { it.start() }
    }

    /** User privacy regexes (I-M3), recompiled only when the stored setting text changes. */
    @Volatile private var customCache: Pair<String, List<Regex>>? = null
    private fun customPatterns(): List<Regex> {
        val raw = settings.customPatternsRaw
        customCache?.let { if (it.first == raw) return it.second }
        return Privacy.compileCustom(raw).also { customCache = raw to it }
    }

    private fun onCaptured(c: Captured) {
        // Sensitive-filter FIRST, on capture, so a filtered clip is never persisted
        // to history nor enqueued into the retry queue. Non-sensitive clips proceed
        // to sendCaptured (which enqueues on failure/offline).
        if (c is Captured.Text && settings.excludeSensitive) {
            val sens = Privacy.classify(c.text, customPatterns())
            if (sens != null) {
                SyncState.lastEvent.value = "🔒 민감(${sens.label}) — 동기화 안 함"
                SyncState.blockedToast.value =
                    BlockedClip(sens.label, c.text.take(90), System.currentTimeMillis())
                DebugLog.i("sensitive clip filtered (not synced): ${sens.label}")
                DebugLog.v("capture") { "SKIP send: sensitive (${sens.label})" }
                return
            }
        }
        scope.launch {
            // A throwing send (source file pruned, disk full on dao.insert, OOM
            // sealing a huge file) must not take the service down with it.
            runCatching { sendCaptured(c, fromQueue = false) }
                .onFailure { DebugLog.e("svc", "send failed — clip dropped", it) }
        }
    }

    /**
     * Run the full outbound send pipeline for one captured clip. On a
     * disconnected/failed send the clip is enqueued for retry (P1) instead of
     * being dropped. Sensitive clips are already filtered out in onCaptured.
     * [fromQueue] items re-enqueue to the TAIL on failure so a permanently-failing
     * head does not block the rest of the drain.
     */
    private suspend fun sendCaptured(c: Captured, fromQueue: Boolean) {
        run {
            when (c) {
                is Captured.Text -> {
                    ensureKey()
                    val sha = sha256Hex(c.text)
                    DebugLog.v("capture") { "text captured: ${c.text.toByteArray().size} bytes, sha=${sha.take(12)}, html=${c.html != null}" }
                    if (!fromQueue) dao.insert(
                        ClipEntity(
                            clipId = UUID.randomUUID().toString(), ts = System.currentTimeMillis(),
                            direction = "out", origin = settings.deviceId.orEmpty(),
                            text = HistoryCrypto.seal(this@SyncService, c.text), sha = sha,
                            enc = key != null,
                        ),
                    )
                    var inline = c.text
                    var wireSha = sha
                    var encMeta: EncMeta? = null
                    key?.let { k ->
                        val raw = E2eCrypto.seal(k, c.text.toByteArray())
                        inline = Base64.encodeToString(raw, Base64.NO_WRAP)
                        wireSha = sha256Hex(raw)
                        encMeta = EncMeta("aes-256-gcm", kid)
                    }
                    val htmlField: String? = c.html?.takeIf { it.isNotEmpty() }?.let { h ->
                        key?.let { k -> Base64.encodeToString(E2eCrypto.seal(k, h.toByteArray()), Base64.NO_WRAP) } ?: h
                    }
                    val mimes = if (htmlField != null) listOf("text/html", "text/plain") else listOf("text/plain")
                    val ev = ClipEvent(
                        id = UUID.randomUUID().toString(), seq = seq.incrementAndGet(), mime = mimes,
                        inlineText = inline, html = htmlField,
                        size = c.text.toByteArray().size.toLong(), sha256 = wireSha, enc = encMeta,
                        targets = currentTargets(),
                    )
                    // Refuse a frame over the server's read limit (mirrors the desktop):
                    // sending it would only tear the connection down and lose the clip.
                    val frameBytes = WsClient.clipFrameBytes(ev)
                    if (maxMsg > 0 && frameBytes > maxMsg) {
                        SyncState.lastEvent.value = "⚠ 텍스트가 서버 한도(${maxMsg / 1024}KB) 초과 — 동기화 안 함"
                        DebugLog.w("text clip ${frameBytes}B exceeds server maxMsg ${maxMsg}B — not sent")
                        return
                    }
                    val sent = ws?.sendClip(ev)
                    if (sent != true) {
                        // Not connected (ws null) or the frame couldn't be enqueued
                        // on the socket: queue for retry after (re)connect instead of
                        // dropping. Enqueue the ORIGINAL plaintext Captured (re-sealed
                        // on flush) so E2E/key changes stay correct.
                        enqueueOutbound(c, "text send failed (ws=${ws != null})")
                        return
                    }
                    SyncState.lastEvent.value = "↑ ${c.text.take(40)}"
                    DebugLog.i("local copy -> sendClip (ws=${ws != null}, sent=$sent, e2e=${key != null})")
                }
                is Captured.Binary -> {
                    ensureKey()
                    DebugLog.v("capture") { "binary captured: ${c.name} kind=${if (c.mime.startsWith("image/")) "image" else "file"} mime=${c.mime} size=${c.size} sha=${c.sha.take(12)}" }
                    if (!c.file.exists()) {
                        // Pruned from the cache while it sat in the retry queue: retrying
                        // can never succeed (and readBytes() would throw).
                        DebugLog.w("source file for '${c.name}' is gone (cache pruned?) — dropping")
                        return
                    }
                    val cap = blobCap
                    if (cap > 0 && c.size > cap) {
                        // Advertised anyway it would be pulled, its PUT refused (413), and the
                        // peer would time out 60 s later while history said "sent".
                        DebugLog.w("'${c.name}' (${c.size} bytes) exceeds the server blob cap ($cap) — not sent")
                        SyncState.lastEvent.value = "× ${c.name}: 서버 허용 크기 초과"
                        refreshNotification()
                        return
                    }
                    // Snapshot both channels: a reconnect can null/replace them mid-send,
                    // and `blob?.put` on a null would otherwise read as SUCCESS.
                    val b = blob
                    val w = ws
                    if (b == null || w == null) {
                        // No live blob channel / socket (down or connecting): queue the
                        // clip for retry after (re)connect instead of dropping it. This
                        // is the most common "my file didn't sync" cause.
                        DebugLog.w("no blob channel for '${c.name}' (${c.size} bytes, connected=${SyncState.connected.value}, net=${networkType()}) — queuing for retry")
                        enqueueOutbound(c, "no blob channel")
                    } else {
                        val kind = if (c.mime.startsWith("image/")) "image" else "file"
                        val dev = settings.deviceId.orEmpty()
                        val k = key
                        // Keep a local PLAINTEXT preview for the history thumbnail, addressed by the
                        // advertised blobId. clip-src can't serve this: it holds ciphertext (E2E
                        // on-demand) or is deleted right after upload, so previews of what we just
                        // sent would always come up empty.
                        fun stashThumb(blobId: String) {
                            runCatching {
                                val td = File(cacheDir, "clip-thumb").apply { mkdirs() }
                                val dst = File(td, blobId.removePrefix("sha256:"))
                                when {
                                    kind == "image" -> c.file.copyTo(dst, overwrite = true)
                                    c.mime.startsWith("video/") -> {
                                        val mmr = android.media.MediaMetadataRetriever()
                                        try {
                                            mmr.setDataSource(c.file.absolutePath)
                                            mmr.getFrameAtTime(0)?.let { bmp ->
                                                java.io.FileOutputStream(dst).use {
                                                    bmp.compress(android.graphics.Bitmap.CompressFormat.PNG, 90, it)
                                                }
                                            }
                                        } finally { mmr.release() }
                                    }
                                    else -> return@runCatching
                                }
                                val files = td.listFiles()?.sortedBy { it.lastModified() } ?: return@runCatching
                                var total = files.sumOf { it.length() }; var i = 0
                                while (total > 120L * 1024 * 1024 && i < files.size) {
                                    total -= files[i].length(); files[i].delete(); i++
                                }
                            }
                        }
                        if (k != null) {
                            // E2E: seal to a ciphertext FILE (hashing as it is written) and
                            // address + advertise by the ciphertext hash. Above CHUNKED_MIN the
                            // chunked AEAD streams the source, so a large file is never
                            // resident in memory (it used to be read whole, then sealed whole).
                            val alg = E2eCrypto.algFor(c.size)
                            val tmp = File(ClipCache.srcDir(this), "sealing-${UUID.randomUUID()}")
                            val ctSha = runCatching {
                                val md = java.security.MessageDigest.getInstance("SHA-256")
                                java.security.DigestOutputStream(java.io.BufferedOutputStream(java.io.FileOutputStream(tmp)), md).use { out ->
                                    if (alg == E2eCrypto.ALG_CHUNKED) {
                                        java.io.BufferedInputStream(java.io.FileInputStream(c.file)).use { E2eCrypto.sealStream(k, it, out) }
                                    } else {
                                        out.write(E2eCrypto.seal(k, c.file.readBytes()))
                                    }
                                }
                                md.digest().joinToString("") { "%02x".format(it) }
                            }.getOrElse {
                                tmp.delete()
                                DebugLog.w("e2e seal failed for '${c.name}': ${it.message}")
                                return
                            }
                            val ctFile = File(ClipCache.srcDir(this), ctSha)
                            if (!tmp.renameTo(ctFile)) { tmp.copyTo(ctFile, overwrite = true); tmp.delete() }
                            ClipCache.pruneSrc(this)
                            val blobId = "sha256:$ctSha"
                            stashThumb(blobId)
                            val em = EncMeta(alg, kid)
                            // The clip frame's send result was ignored before: a socket that
                            // dropped right after the blob upload lost the clip, deleted the
                            // source, and still recorded "sent" in history.
                            if (threshold > 0 && c.size > threshold) {
                                // On demand: the ciphertext file stays parked in clip-src and is
                                // streamed by putFile when the server's blob_request arrives.
                                if (!w.sendClip(ClipEvent(id = UUID.randomUUID().toString(), seq = seq.incrementAndGet(), mime = listOf(c.mime), name = c.name, blobId = blobId, onDemand = true, size = c.size, sha256 = ctSha, enc = em, targets = currentTargets(), group = c.group))) {
                                    enqueueOutbound(c, "on-demand advertise not sent")
                                    return
                                }
                            } else {
                                DebugLog.v("blob") { "putFile attempt (e2e ciphertext, alg=$alg, ${ctFile.length()} bytes, $blobId)" }
                                val r = runCatching { b.putFile(ctFile, "application/octet-stream", blobId) }
                                if (r.isFailure) {
                                    DebugLog.w("e2e blob.putFile failed for '${c.name}' (${c.size} bytes, $blobId) — queuing for retry: ${r.exceptionOrNull()?.message}")
                                    enqueueOutbound(c, "e2e blob.put failed")
                                    return
                                }
                                DebugLog.v("blob") { "putFile result OK (e2e $blobId)" }
                                if (!w.sendClip(ClipEvent(id = UUID.randomUUID().toString(), seq = seq.incrementAndGet(), mime = listOf(c.mime), name = c.name, blobId = blobId, onDemand = false, size = c.size, sha256 = ctSha, enc = em, targets = currentTargets(), group = c.group))) {
                                    enqueueOutbound(c, "clip frame not sent after e2e upload")
                                    return
                                }
                                ctFile.delete() // eager: uploaded, nothing left to serve
                            }
                            c.file.delete()
                            dao.insert(fileEntity(UUID.randomUUID().toString(), "out", dev, ctSha, kind, blobId, c.name, c.size, c.mime, enc = true, encAlg = alg))
                            SyncState.lastEvent.value = "↑ ${c.name} (e2e ${c.size / 1024}KB)"
                            DebugLog.i("sent e2e ${c.name} ${c.size} bytes ($blobId)")
                        } else {
                            val blobId = "sha256:" + c.sha
                            stashThumb(blobId)
                            if (threshold > 0 && c.size > threshold) {
                                if (!w.sendClip(ClipEvent(id = UUID.randomUUID().toString(), seq = seq.incrementAndGet(), mime = listOf(c.mime), name = c.name, blobId = blobId, onDemand = true, size = c.size, sha256 = c.sha, targets = currentTargets(), group = c.group))) {
                                    enqueueOutbound(c, "on-demand advertise not sent")
                                    return
                                }
                                dao.insert(fileEntity(UUID.randomUUID().toString(), "out", dev, c.sha, kind, blobId, c.name, c.size, c.mime))
                                SyncState.lastEvent.value = "↑ ${c.name} (on-demand ${c.size / 1024}KB)"
                            } else {
                                DebugLog.v("blob") { "putFile attempt (${c.name}, ${c.size} bytes, $blobId)" }
                                val r = runCatching { b.putFile(c.file, c.mime, blobId) }
                                if (r.isFailure) {
                                    DebugLog.w("blob.putFile failed for '${c.name}' (${c.size} bytes, $blobId) — queuing for retry: ${r.exceptionOrNull()?.message}")
                                    enqueueOutbound(c, "blob.putFile failed")
                                    return
                                }
                                DebugLog.v("blob") { "putFile result OK ($blobId)" }
                                if (!w.sendClip(ClipEvent(id = UUID.randomUUID().toString(), seq = seq.incrementAndGet(), mime = listOf(c.mime), name = c.name, blobId = blobId, onDemand = false, size = c.size, sha256 = c.sha, targets = currentTargets(), group = c.group))) {
                                    enqueueOutbound(c, "clip frame not sent after upload")
                                    return
                                }
                                dao.insert(fileEntity(UUID.randomUUID().toString(), "out", dev, c.sha, kind, blobId, c.name, c.size, c.mime))
                                c.file.delete()
                                SyncState.lastEvent.value = "↑ ${c.name} (${c.size / 1024}KB)"
                            }
                        }
                    }
                }
            }
            dao.prune(300)
            refreshNotification()
        }
    }

    /** Files up to this are fetched automatically and put on the clipboard. */
    private val AUTO_APPLY_CAP = 100L * 1024 * 1024

    /**
     * An inbound image/file: download it (streamed to disk, decrypted as it
     * streams — no whole-file copies in memory) and put it on the clipboard so it
     * pastes natively, like a text clip. Applies to eager AND on-demand blobs up
     * to [AUTO_APPLY_CAP] (on-demand ones only on an unmetered network, so a big
     * file isn't silently pulled over mobile data); anything else is recorded as
     * "downloadable" (tap to save). Members of one copy (ev.group) accumulate
     * into one multi-item clip.
     */
    private suspend fun receiveBlob(ev: ClipEvent, imageMime: String?) {
        val blobId = ev.blobId ?: return
        val nm = ev.name ?: imageMime?.let { "image." + it.substringAfter('/').substringBefore(';').ifEmpty { "img" } } ?: "file"
        val mime = ev.mime.firstOrNull() ?: "*/*"
        val kind = if (imageMime != null) "image" else "file"
        val enc = ev.enc != null
        val encAlg = ev.enc?.alg.orEmpty()
        val metered = runCatching { getSystemService(ConnectivityManager::class.java)?.isActiveNetworkMetered ?: true }.getOrDefault(true)
        val auto = ev.size in 1L..AUTO_APPLY_CAP && (!ev.onDemand || !metered)
        suspend fun downloadable(why: String) {
            dao.insert(fileEntity(ev.id, "in", ev.originDeviceId, ev.sha256, kind, blobId, nm, ev.size, mime, enc = enc, encAlg = encAlg))
            if (!ev.queued) Notifications.notifyDownloadable(this, ev.originDeviceId, blobId, nm, mime, enc, encAlg)
            SyncState.lastEvent.value = "↓ $nm (download)"
            DebugLog.i("received file metadata: $nm (${ev.size} bytes, onDemand=${ev.onDemand}, e2e=$enc) — $why")
        }
        if (!auto) return downloadable(if (ev.size > AUTO_APPLY_CAP) "over auto-apply cap" else "on-demand over metered network")
        ensureKey()
        val tmp = File(File(cacheDir, "clip-in").apply { mkdirs() }, blobId.removePrefix("sha256:") + "-" + UUID.randomUUID())
        val ok = runCatching { Downloads.fetchToFile(this, blobId, tmp, enc, encAlg) }
            .onFailure { DebugLog.w("inbound $kind fetch/decrypt failed for $blobId: ${it.message}") }
            .isSuccess
        if (!ok) { tmp.delete(); return downloadable("fetch failed") }
        val size = tmp.length()
        val plainSha = runCatching {
            tmp.inputStream().use { inp -> // streamed: the file may be ~100 MB
                val md = java.security.MessageDigest.getInstance("SHA-256")
                val buf = ByteArray(64 * 1024)
                while (true) { val n = inp.read(buf); if (n < 0) break; md.update(buf, 0, n) }
                md.digest().joinToString("") { "%02x".format(it) }
            }
        }.getOrDefault(ev.sha256)
        // Small images: keep a decrypted preview for the history thumbnail + notification.
        val thumb: ByteArray? = if (imageMime != null && size <= PREVIEW_CAP_BYTES) runCatching { tmp.readBytes() }.getOrNull() else null
        // In clip-thumb, NOT clip-src: clip-src is what blob_request serves, and a
        // decrypted preview filed under the ciphertext id would be handed to the server.
        thumb?.let {
            runCatching {
                val td = File(cacheDir, "clip-thumb").apply { mkdirs() }
                File(td, blobId.removePrefix("sha256:")).writeBytes(it)
                ClipCache.prune(td, 120L * 1024 * 1024)
            }
        }
        capture?.applyInboundFile(tmp, nm, plainSha, ev.group, settings.sensitiveMark)
        tmp.delete() // moved by applyInboundFile; removes it if that failed
        scheduleAutoClear(plainSha)
        dao.insert(fileEntity(ev.id, "in", ev.originDeviceId, ev.sha256.ifEmpty { plainSha }, kind, blobId, nm, size, mime, enc = enc, encAlg = encAlg))
        val label = (if (imageMime != null) "🖼 " else "📎 ") + nm.substringAfterLast('/')
        if (!ev.queued && (ev.group == null || groupNotified.add(ev.group))) {
            Notifications.notifyClip(this, ev.originDeviceId, if (ev.group != null) "$label 외 여러 파일" else label, thumb)
        }
        SyncState.lastEvent.value = "↓ ${nm.substringAfterLast('/')} → 클립보드"
        DebugLog.i("received $kind → clipboard: $nm ($size bytes, onDemand=${ev.onDemand}, e2e=$enc, group=${ev.group})")
    }

    /** Groups already announced (one notification per multi-file copy). */
    private val groupNotified: MutableSet<String> = java.util.Collections.newSetFromMap(object : java.util.LinkedHashMap<String, Boolean>() {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, Boolean>?) = size > 64
    })

    private fun fileEntity(
        clipId: String, dir: String, origin: String, sha: String,
        kind: String, blobId: String, name: String, size: Long, mime: String, enc: Boolean = false,
        encAlg: String = "",
    ) = ClipEntity(
        clipId = clipId, ts = System.currentTimeMillis(), direction = dir, origin = origin,
        text = HistoryCrypto.seal(this@SyncService, "($kind) $name"), sha = sha, kind = kind,
        blobId = blobId, name = HistoryCrypto.seal(this@SyncService, name), sizeBytes = size, mime = mime, enc = enc,
        encAlg = encAlg,
    )

    private fun startConnectLoop() {
        scope.launch {
            var backoff = 1000L
            var attempt = 0
            while (isActive && SyncState.running.value) {
                try {
                    val url = settings.serverUrl
                    val pin = settings.spkiPin
                    val token = secrets.token
                    val devId = settings.deviceId
                    if (url == null || pin == null || token == null || devId == null) {
                        // Credentials vanished while running: stop the service so
                        // onDestroy → releaseLocks() runs. A plain `break` would leave
                        // the foreground service alive holding the CPU wakelock +
                        // high-perf Wi-Fi lock forever with zero networking work.
                        update("not paired")
                        SyncState.running.value = false
                        stopSelf()
                        break
                    }
                    attempt++
                    // Snapshot the interface-bound network for this attempt + the
                    // generation we build against, so the inner loops can detect a
                    // mid-session network flip and rebuild promptly.
                    val net = if (vpnActive()) null else boundNetwork
                    val genAtBuild = netGeneration.get()
                    // Reuse one pinned client across reconnects; rebuild only when the
                    // pin (re-pair) OR the bound network changes. The socketFactory is
                    // baked into the client at build time, so a new Network needs a new
                    // client to pin dials to the fresh interface. Shut the old clients'
                    // executor/pool down before replacing to avoid a leak.
                    if (httpClientPin != pin || httpClientNetwork != net) {
                        listOfNotNull(httpClient, httpPullClient).forEach { old ->
                            runCatching { old.dispatcher.executorService.shutdown(); old.connectionPool.evictAll() }
                        }
                        val sf = net?.socketFactory
                        httpClient = pinnedClient(pin, socketFactory = sf)
                        // Long-timeout client for inbound on-demand preview pulls
                        // (the server broker-pulls from the origin, up to ~60s).
                        httpPullClient = pinnedClient(pin, java.time.Duration.ofSeconds(120), socketFactory = sf)
                        httpClientPin = pin
                        httpClientNetwork = net
                        DebugLog.v("ws") { "pinned client (re)built (net=${if (net != null) "wifi-bound" else if (boundNetwork != null) "unbound:vpn" else "unbound"})" }
                    }
                    val client = httpClient!!
                    val w = WsClient(client)
                    ws = w
                    blob = BlobClient(client, url, token)
                    blobPull = BlobClient(httpPullClient!!, url, token)
                    // Inbound handling is split in two: CLIP frames go through a
                    // per-session ORDERED worker (one at a time — a later clip must not
                    // overtake an earlier one on the clipboard), while control frames
                    // (ack, presence, roster, token_rotate) are handled right on the
                    // collector. Before, everything was serialized behind one handle():
                    // an on-demand preview pull (up to 135s) blocked all inbound, the
                    // 128-frame buffer overflowed, and a token_rotate dropped there
                    // meant the NEXT reconnect was refused.
                    val clipQueue = Channel<Envelope>(256, BufferOverflow.DROP_OLDEST)
                    val incomingJob = launch {
                        launch {
                            for (env in clipQueue) {
                                runCatching { handle(env) }
                                    .onFailure { DebugLog.e("ws", "수신 클립 처리 오류", it) }
                            }
                        }
                        w.incoming.collect { env ->
                            if (env.t == MsgType.CLIP) {
                                clipQueue.trySend(env)
                            } else {
                                runCatching { handle(env) }
                                    .onFailure { DebugLog.e("ws", "수신 프레임 처리 오류(${env.t})", it) }
                            }
                        }
                    }
                    // try/finally so the collector coroutine + socket are torn down on
                    // EVERY exit path. Without it, an exception after the launch (e.g.
                    // w.connect or the URL rewrite throwing) would jump to the outer
                    // catch and loop again, orphaning the incomingJob collector (a hot
                    // SharedFlow that never completes) → coroutine/WsClient leak.
                    try {
                        val wsUrl = url.replaceFirst("https://", "wss://")
                            .replaceFirst("http://", "ws://").trimEnd('/') + "/ws"
                        DebugLog.v("ws") { "connect attempt #$attempt → $wsUrl (net=${networkType()}, backoff=${backoff}ms)" }
                        update("connecting…")
                        w.connect(wsUrl, object : WsClient.Listener {
                            // Session guard: OkHttp can deliver a STALE onOpen/onClosed for
                            // a socket we already abandoned (close() on a connecting socket
                            // completes the connect first), clobbering the NEW session's
                            // connected flag / status text.
                            override fun onOpen() {
                                if (ws !== w) { DebugLog.v("ws") { "stale onOpen ignored" }; return }
                                SyncState.connected.value = true
                                DebugLog.v("ws") { "onOpen → sending hello (dev=$devId, net=${networkType()})" }
                                w.sendHello(
                                    Hello(deviceId = devId, deviceName = settings.deviceName ?: "android", token = token),
                                )
                                update("connected")
                            }

                            override fun onClosed(reason: String) {
                                if (ws !== w) { DebugLog.v("ws") { "stale onClosed ignored ($reason)" }; return }
                                SyncState.connected.value = false
                                DebugLog.w("연결 끊김: $reason · 자동 재연결 시도")
                                update("disconnected: $reason")
                            }
                        })

                        var waited = 0
                        // `failed` lets a refused/failed dial break out of the 8s open-wait at
                        // once instead of burning the whole window (reconnect took ~10s).
                        while (isActive && !w.connected.value && !w.failed && waited < 8000 && netGeneration.get() == genAtBuild) {
                            delay(200); waited += 200
                        }
                        if (w.connected.value) { backoff = 1000L; DebugLog.v("ws") { "connected; backoff reset to 1000ms" } }
                        else DebugLog.v("ws") { "connect attempt #$attempt did not open within ${waited}ms" }
                        // Also break the hold loop on a network flip so we rebuild the
                        // pinned client on the new interface without waiting a full cycle.
                        while (isActive && SyncState.running.value && w.connected.value && netGeneration.get() == genAtBuild) {
                            delay(1000)
                        }
                    } finally {
                        SyncState.connected.value = false
                        DebugLog.v("ws") { "session ended (running=${SyncState.running.value}); tearing down socket" }
                        incomingJob.cancel()
                        clipQueue.close()
                        w.close()
                        blob = null
                        blobPull = null
                    }
                } catch (e: Exception) {
                    // SAFE FIX: a CancellationException means the scope is being torn
                    // down (service stopping). Rethrow it so teardown is not mislabeled
                    // as a connection error and the loop unwinds cleanly.
                    if (e is CancellationException) {
                        DebugLog.v("ws") { "connect loop cancelled (teardown)" }
                        throw e
                    }
                    DebugLog.e("ws", "연결/실행 오류 (attempt #$attempt, net=${networkType()})", e)
                    update("error: ${e.message ?: e.javaClass.simpleName}")
                    SyncState.connected.value = false
                }
                if (!SyncState.running.value) break
                DebugLog.v("ws") { "reconnect in ${backoff}ms (next attempt #${attempt + 1})" }
                delay(backoff)
                backoff = (backoff * 2).coerceAtMost(30_000L)
            }
        }
    }

    private suspend fun handle(env: Envelope) {
        when (env.t) {
            MsgType.HELLO_OK -> {
                val ok = runCatching { env.decodePayload<HelloOk>() }
                    .onFailure { DebugLog.w("HELLO_OK 디코딩 실패: ${it.message}") }.getOrNull()
                threshold = ok?.onDemandThreshold ?: 0
                settings.onDemandThreshold = threshold
                maxMsg = ok?.maxMsg ?: 0
                blobCap = ok?.blobCap ?: 0
                if (settings.needsRepair) settings.needsRepair = false
                SyncState.needsRepair.value = false
                if (ok?.e2e == true) {
                    // The server rejects every plaintext clip while E2E is enforced;
                    // without a local passphrase every copy would "send" into nothing.
                    ensureKey()
                    if (key == null) {
                        SyncState.lastEvent.value = "⚠ 서버가 E2E 필수 — 설정에서 E2E 패스프레이즈를 입력하세요"
                        DebugLog.w("server enforces E2E but no passphrase is set: outbound clips will be rejected")
                    }
                }
                SyncState.roster.value = ok?.roster ?: emptyList()
                SyncState.pools.value = ok?.pools?.ifEmpty { listOf("default") } ?: listOf("default")
                val serverPool = ok?.pool?.ifEmpty { "default" } ?: "default"
                val wanted = settings.pool
                if (!wanted.isNullOrEmpty() && wanted != serverPool && ws?.setPool(wanted) == true) {
                    DebugLog.i("pool: re-applying '$wanted' chosen while offline (server had '$serverPool')")
                    SyncState.currentPool.value = wanted
                } else {
                    SyncState.currentPool.value = serverPool
                }
                update("synced with ${ok?.serverName ?: "server"}")
                refreshNotification()
                // P1 — hello_ok means the session is fully usable (threshold known,
                // blob channel live): drain any clips queued while disconnected/failed.
                flushOutbound()
            }
            MsgType.ACK -> {
                val a = runCatching { env.decodePayload<Ack>() }.getOrNull()
                DebugLog.i("ack ${a?.id}: status=${a?.status} queuedFor=${a?.queuedFor} message=${a?.message}")
                if (a?.status == "rejected") {
                    val why = when (a.message) {
                        "e2e_required" -> "E2E 암호화 필요 — 설정에서 패스프레이즈를 입력하세요"
                        "bad_blob_id" -> "잘못된 blob id"
                        else -> a.message.ifEmpty { "사유 없음" }
                    }
                    SyncState.lastEvent.value = "⚠ 서버가 클립 거부: $why"
                    DebugLog.w("clip ${a.id} rejected by server: ${a.message}")
                }
            }
            MsgType.ROSTER -> {
                val r = runCatching { env.decodePayload<Roster>() }.getOrNull()
                if (r != null) SyncState.roster.value = r.devices
            }
            MsgType.PRESENCE -> {
                val p = runCatching { env.decodePayload<Presence>() }.getOrNull() ?: return
                val cur = SyncState.roster.value.toMutableList()
                val i = cur.indexOfFirst { it.id == p.device.id }
                val d: DeviceInfo = p.device.copy(online = p.online)
                if (i >= 0) cur[i] = d else cur.add(d)
                SyncState.roster.value = cur
            }
            MsgType.TOKEN_ROTATE -> {
                val tr = runCatching { env.decodePayload<TokenRotate>() }.getOrNull()
                if (tr != null && tr.token.isNotEmpty()) {
                    secrets.token = tr.token
                    DebugLog.i("bearer token rotated + saved")
                }
            }
            MsgType.BLOB_REQUEST -> {
                val br = runCatching { env.decodePayload<BlobRequest>() }.getOrNull() ?: return
                val f = capture?.heldFile(br.id)
                if (f == null) {
                    DebugLog.w("blob_request for unheld blob ${br.id}")
                } else {
                    runCatching { blob?.putFile(f, "application/octet-stream", br.id) }
                        .onSuccess { DebugLog.i("served on demand: ${br.id} (${f.length()} bytes)") }
                        .onFailure { DebugLog.w("serve failed: ${it.message}") }
                }
            }
            MsgType.CLIP -> {
                val ev = runCatching { env.decodePayload<ClipEvent>() }
                    .onFailure { DebugLog.w("받은 클립 디코딩 실패: ${it.message}") }.getOrNull() ?: return
                val imageMime = ev.mime.firstOrNull { it.startsWith("image/") }
                when {
                    ev.inlineText != null -> {
                        ensureKey()
                        var text = ev.inlineText!!
                        var readable = true
                        if (ev.enc != null) {
                            val k = key
                            val dec = if (k != null && (ev.enc!!.keyId.isEmpty() || ev.enc!!.keyId == kid))
                                runCatching { String(E2eCrypto.open(k, Base64.decode(text, Base64.NO_WRAP))) }.getOrNull() else null
                            if (dec != null) text = dec else { text = "[encrypted — no matching key]"; readable = false; DebugLog.w("받은 텍스트 복호화 실패 — 일치하는 E2E 키 없음 (keyId=${ev.enc!!.keyId})") }
                        }
                        dao.insert(
                            ClipEntity(
                                clipId = ev.id, ts = System.currentTimeMillis(), direction = "in",
                                origin = ev.originDeviceId, text = HistoryCrypto.seal(this@SyncService, text),
                                sha = ev.sha256.ifEmpty { sha256Hex(text) }, enc = ev.enc != null,
                            ),
                        )
                        val sensitive = Privacy.classify(text, customPatterns()) != null
                        if (sensitive) {
                            // Received password-like clip: purge from history after a short TTL.
                            scope.launch { delay(45_000L); runCatching { dao.deleteByClipId(ev.id) } }
                        }
                        if (readable) {
                            var html: String? = ev.html?.takeIf { it.isNotEmpty() }
                            if (html != null && ev.enc != null) {
                                val k = key
                                html = if (k != null) runCatching { String(E2eCrypto.open(k, Base64.decode(html, Base64.NO_WRAP))) }.getOrNull() else null
                            }
                            DebugLog.v("apply") { "applying inbound text to clipboard (${text.toByteArray().size} bytes, html=${html != null})" }
                            capture?.applyInbound(text, html, settings.sensitiveMark)
                            scheduleAutoClear(sha256Hex(text))
                        }
                        // A password-like clip was purged from history after 45s yet shown
                        // in full in a heads-up popup and kept in the ongoing notification
                        // (both visible on the lock screen). Mask it everywhere.
                        if (sensitive) {
                            if (!ev.queued) Notifications.notifyClip(this, ev.originDeviceId, "🔒 민감한 내용 (미리보기 숨김)", secret = true)
                            SyncState.lastEvent.value = "↓ 🔒 민감한 내용"
                        } else {
                            if (!ev.queued) Notifications.notifyClip(this, ev.originDeviceId, text)
                            SyncState.lastEvent.value = "↓ ${text.take(40)}"
                        }
                        DebugLog.i("received text (e2e=${ev.enc != null}, readable=$readable, sensitive=$sensitive)")
                    }
                    ev.blobId != null -> receiveBlob(ev, imageMime)
                    else -> DebugLog.i("ignoring unsupported clip (mime=${ev.mime})")
                }
                dao.prune(300)
                refreshNotification()
            }
            MsgType.HELLO_ERR, MsgType.ERROR -> {
                val he = runCatching { env.decodePayload<HelloErr>() }.getOrNull()
                val code = he?.code ?: "error"
                val message = he?.message ?: ""
                DebugLog.w("server rejected: $code${if (message.isNotEmpty()) " — $message" else ""}")
                update("rejected: $code${if (message.isNotEmpty()) " — $message" else ""}")
                // Credential/auth rejections won't recover by retrying the same
                // dead token — stop the reconnect loop and surface a re-pair CTA
                // instead of spinning forever re-sending it.
                if (code == "unauthorized" || code == "bad_hello") {
                    SyncState.needsRepair.value = true
                    settings.needsRepair = true
                    SyncState.running.value = false
                    DebugLog.w("auth rejected ($code) — re-pair required; stopping service")
                    // Stopping only the loop left a zombie foreground service holding
                    // the CPU wakelock + high-perf Wi-Fi lock with zero networking, for
                    // days. stopSelf → onDestroy releases locks, capture, callbacks.
                    stopSelf()
                }
            }
            else -> DebugLog.w("unhandled frame type: ${env.t}")
        }
    }

    private fun update(s: String) {
        SyncState.status.value = s
        DebugLog.i("status: $s")
        refreshNotification()
    }

    private fun refreshNotification() {
        if (destroyed) return
        val text = SyncState.lastEvent.value.ifEmpty { SyncState.status.value }
        runCatching {
            getSystemService(NotificationManager::class.java).notify(
                Notifications.SERVICE_NOTIF_ID,
                Notifications.serviceNotification(this, text, SyncState.connected.value),
            )
        }
    }

    private fun startForegroundCompat(text: String) {
        val n = Notifications.serviceNotification(this, text, SyncState.connected.value)
        when {
            Build.VERSION.SDK_INT >= 34 ->
                startForeground(Notifications.SERVICE_NOTIF_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
            else ->
                startForeground(Notifications.SERVICE_NOTIF_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        }
    }

    @Volatile private var destroyed = false

    override fun onDestroy() {
        destroyed = true
        DebugLog.v("svc") { "onDestroy" }
        SyncState.running.value = false
        SyncState.connected.value = false
        capture?.stop()
        capture = null
        // Null first: the server's close frame then fails the `ws !== w` session
        // guard instead of re-posting a "disconnected" notification for a dead service.
        ws.also { ws = null }?.close()
        // Release the ConnectivityManager NetworkCallback (P0).
        runCatching { networkCallback?.let { connectivityMgr?.unregisterNetworkCallback(it) } }
            .onFailure { DebugLog.w("unregisterNetworkCallback failed: ${it.message}") }
        networkCallback = null
        connectivityMgr = null
        boundNetwork = null
        // Release the reused OkHttpClients' Dispatcher executors + ConnectionPools.
        listOfNotNull(httpClient, httpPullClient).forEach { c ->
            runCatching { c.dispatcher.executorService.shutdown(); c.connectionPool.evictAll() }
        }
        httpClient = null
        httpPullClient = null
        httpClientPin = null
        releaseLocks()
        scope.cancel()
        super.onDestroy()
    }

    companion object {
        const val ACTION_STOP = "com.copysync.android.STOP"
        const val ACTION_RESTART = "com.copysync.android.RESTART"
        const val ACTION_SHARE_FILE = "com.copysync.android.SHARE_FILE"
        const val ACTION_SET_POOL = "com.copysync.android.SET_POOL"
        const val EXTRA_POOL = "pool"

        fun start(ctx: Context) {
            val i = Intent(ctx, SyncService::class.java)
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(i) else ctx.startService(i)
        }

        /** Switch this device's share pool (from the app or a notification action). */
        fun setPool(ctx: Context, pool: String) {
            val i = Intent(ctx, SyncService::class.java).apply {
                action = ACTION_SET_POOL
                putExtra(EXTRA_POOL, pool)
            }
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(i) else ctx.startService(i)
        }

        /** Send a file already cached in clip-src/<sha> (used by the Share target). */
        fun shareFile(ctx: Context, sha: String, name: String, mime: String, size: Long, group: String? = null) {
            val i = Intent(ctx, SyncService::class.java).apply {
                action = ACTION_SHARE_FILE
                putExtra("group", group)
                putExtra("sha", sha)
                putExtra("name", name)
                putExtra("mime", mime)
                putExtra("size", size)
            }
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(i) else ctx.startService(i)
        }

        fun stop(ctx: Context) {
            ctx.startService(Intent(ctx, SyncService::class.java).apply { action = ACTION_STOP })
        }

        /** Re-read secrets (E2E passphrase) and reconnect without stopping the service. */
        fun restart(ctx: Context) {
            val i = Intent(ctx, SyncService::class.java).apply { action = ACTION_RESTART }
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(i) else ctx.startService(i)
        }
    }
}
