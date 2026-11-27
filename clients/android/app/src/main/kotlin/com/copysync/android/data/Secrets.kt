package com.copysync.android.data

import android.content.Context
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey

/** The device bearer token, stored encrypted (AES-256, Keystore-backed master key). */
class Secrets(context: Context) {
    private val prefs by lazy {
        val masterKey = MasterKey.Builder(context)
            .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
            .build()
        EncryptedSharedPreferences.create(
            context,
            "copysync_secrets",
            masterKey,
            EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
            EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
        )
    }

    var token: String?
        get() = prefs.getString("token", null)
        // commit(): the new token must be on disk before it is used (the server
        // retires the old one on first use; a lost async write = locked out).
        set(v) { prefs.edit().putString("token", v).commit() }

    /** Optional E2E passphrase (empty/null = E2E off). */
    var e2ePass: String?
        get() = prefs.getString("e2ePass", null)
        set(v) = prefs.edit().putString("e2ePass", v).apply()

    /** Random 32-byte AES key (base64) for at-rest history encryption; generated
     *  once on first use. See [HistoryCrypto]. */
    var historyKey: String?
        get() = prefs.getString("historyKey", null)
        set(v) = prefs.edit().putString("historyKey", v).apply()

    /** Forget the pairing secrets. The history key is KEPT: the history rows
     *  stay in the DB, and without their key they would all decrypt to "". */
    fun clear() = prefs.edit().remove("token").remove("e2ePass").apply()
}
