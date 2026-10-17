package com.copysync.android.data

import android.content.Context

/** Non-secret paired-server configuration, persisted in SharedPreferences. */
class Settings(context: Context) {
    private val prefs = context.getSharedPreferences("copysync", Context.MODE_PRIVATE)

    var serverUrl: String?
        get() = prefs.getString(KEY_URL, null)
        set(v) = prefs.edit().putString(KEY_URL, v).apply()

    var serverName: String?
        get() = prefs.getString(KEY_SRV_NAME, null)
        set(v) = prefs.edit().putString(KEY_SRV_NAME, v).apply()

    var serverId: String?
        get() = prefs.getString(KEY_SRV_ID, null)
        set(v) = prefs.edit().putString(KEY_SRV_ID, v).apply()

    var deviceId: String?
        get() = prefs.getString(KEY_DEV_ID, null)
        set(v) = prefs.edit().putString(KEY_DEV_ID, v).apply()

    var deviceName: String?
        get() = prefs.getString(KEY_DEV_NAME, null)
        set(v) = prefs.edit().putString(KEY_DEV_NAME, v).apply()

    var spkiPin: String?
        get() = prefs.getString(KEY_PIN, null)
        set(v) = prefs.edit().putString(KEY_PIN, v).apply()

    var e2e: Boolean
        get() = prefs.getBoolean(KEY_E2E, false)
        set(v) = prefs.edit().putBoolean(KEY_E2E, v).apply()

    var onDemandThreshold: Long
        get() = prefs.getLong(KEY_THRESH, 0)
        set(v) = prefs.edit().putLong(KEY_THRESH, v).apply()

    var sensitiveMark: Boolean
        get() = prefs.getBoolean(KEY_SENS, false)
        set(v) = prefs.edit().putBoolean(KEY_SENS, v).apply()

    /** Privacy filter: don't sync clips classified sensitive (passwords, cards…). */
    var excludeSensitive: Boolean
        get() = prefs.getBoolean(KEY_EXCLUDE, true)
        set(v) = prefs.edit().putBoolean(KEY_EXCLUDE, v).apply()

    var autoClearSeconds: Int
        get() = prefs.getInt(KEY_AUTOCLEAR, 0)
        set(v) = prefs.edit().putInt(KEY_AUTOCLEAR, v).apply()

    /** User regexes for the privacy filter, one per line (parity with desktop
     *  `custom_patterns` / server `privacy.CompilePatterns`). Stored verbatim so
     *  the editor round-trips; invalid lines are skipped at compile time. */
    var customPatternsRaw: String
        get() = prefs.getString(KEY_CUSTOM_PATTERNS, "") ?: ""
        set(v) = prefs.edit().putString(KEY_CUSTOM_PATTERNS, v).apply()

    var customPatterns: List<String>
        get() = customPatternsRaw.lines().map { it.trim() }.filter { it.isNotEmpty() }
        set(v) { customPatternsRaw = v.joinToString("\n") }

    /** "상세 디버깅": persist every event (ms+thread+tag) to the rotating log file. */
    var verboseDebug: Boolean
        get() = prefs.getBoolean(KEY_VERBOSE, false)
        set(v) = prefs.edit().putBoolean(KEY_VERBOSE, v).apply()

    /** One-shot guard: have we already prompted to ignore battery optimization? */
    var batteryOptAsked: Boolean
        get() = prefs.getBoolean(KEY_BATT_ASKED, false)
        set(v) = prefs.edit().putBoolean(KEY_BATT_ASKED, v).apply()

    /** The server rejected our credentials (token revoked/expired, device deleted):
     *  the service stopped itself and the user must re-pair. Persisted so the
     *  banner survives process death; cleared by the next successful hello_ok
     *  and by [clear] (unpair). */
    var needsRepair: Boolean
        get() = prefs.getBoolean(KEY_NEEDS_REPAIR, false)
        set(v) = prefs.edit().putBoolean(KEY_NEEDS_REPAIR, v).apply()

    /** The share pool the user last chose. Re-applied after every hello_ok so a
     *  change made while offline is not silently reverted to the server's copy. */
    var pool: String?
        get() = prefs.getString(KEY_POOL, null)
        set(v) = prefs.edit().putString(KEY_POOL, v).apply()

    /** Hold a CPU wake lock + high-perf Wi-Fi lock for the whole service lifetime
     *  so the socket survives the screen being off. Costs battery; with the
     *  battery-optimization exemption and OkHttp's 20 s ping many devices stay
     *  connected without it. Default ON (previous behaviour). */
    var keepAwake: Boolean
        get() = prefs.getBoolean(KEY_KEEP_AWAKE, true)
        set(v) = prefs.edit().putBoolean(KEY_KEEP_AWAKE, v).apply()

    // ---- theme / appearance ----
    var themeMode: String
        get() = prefs.getString(KEY_THEME, "system") ?: "system"
        set(v) = prefs.edit().putString(KEY_THEME, v).apply()
    var bgImagePath: String
        get() = prefs.getString(KEY_BG, "") ?: ""
        set(v) = prefs.edit().putString(KEY_BG, v).apply()
    var bgBrightness: Float
        get() = prefs.getFloat(KEY_BRIGHT, 1f)
        set(v) = prefs.edit().putFloat(KEY_BRIGHT, v).apply()
    var bgBlur: Float
        get() = prefs.getFloat(KEY_BLUR, 0f)
        set(v) = prefs.edit().putFloat(KEY_BLUR, v).apply()
    var bgZoom: Float
        get() = prefs.getFloat(KEY_ZOOM, 1f)
        set(v) = prefs.edit().putFloat(KEY_ZOOM, v).apply()
    var bgX: Float
        get() = prefs.getFloat(KEY_BGX, 0f)
        set(v) = prefs.edit().putFloat(KEY_BGX, v).apply()
    var bgY: Float
        get() = prefs.getFloat(KEY_BGY, 0f)
        set(v) = prefs.edit().putFloat(KEY_BGY, v).apply()
    var cardOpacity: Float
        get() = prefs.getFloat(KEY_CARDOP, 1f)
        set(v) = prefs.edit().putFloat(KEY_CARDOP, v).apply()

    val isPaired: Boolean
        get() = !serverUrl.isNullOrEmpty() && !deviceId.isNullOrEmpty() && !spkiPin.isNullOrEmpty()

    fun clear() = prefs.edit().clear().apply()

    private companion object {
        const val KEY_URL = "serverUrl"
        const val KEY_SRV_NAME = "serverName"
        const val KEY_SRV_ID = "serverId"
        const val KEY_DEV_ID = "deviceId"
        const val KEY_DEV_NAME = "deviceName"
        const val KEY_PIN = "spkiPin"
        const val KEY_E2E = "e2e"
        const val KEY_THRESH = "onDemandThreshold"
        const val KEY_SENS = "sensitiveMark"
        const val KEY_EXCLUDE = "excludeSensitive"
        const val KEY_AUTOCLEAR = "autoClearSeconds"
        const val KEY_CUSTOM_PATTERNS = "customPatterns"
        const val KEY_VERBOSE = "verboseDebug"
        const val KEY_BATT_ASKED = "batteryOptAsked"
        const val KEY_NEEDS_REPAIR = "needsRepair"
        const val KEY_POOL = "pool"
        const val KEY_KEEP_AWAKE = "keepAwake"
        const val KEY_THEME = "themeMode"
        const val KEY_BG = "bgImagePath"
        const val KEY_BRIGHT = "bgBrightness"
        const val KEY_BLUR = "bgBlur"
        const val KEY_ZOOM = "bgZoom"
        const val KEY_BGX = "bgX"
        const val KEY_BGY = "bgY"
        const val KEY_CARDOP = "cardOpacity"
    }
}
