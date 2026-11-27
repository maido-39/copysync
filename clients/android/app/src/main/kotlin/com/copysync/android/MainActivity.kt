package com.copysync.android

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.os.Build
import android.os.Bundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.ui.Modifier
import com.copysync.android.data.Settings
import com.copysync.android.data.Secrets
import com.copysync.android.net.claimAndStore
import com.copysync.android.sync.SyncService
import com.copysync.android.ui.AppRoot
import com.copysync.android.ui.CopySyncTheme
import com.copysync.android.ui.ThemeState
import com.copysync.android.ui.DownloadReq
import com.copysync.android.ui.PendingDownload

class MainActivity : ComponentActivity() {
    override fun onResume() {
        super.onResume()
        com.copysync.android.capture.ClipboardCaptureEngine.uiVisible = true
    }

    override fun onPause() {
        com.copysync.android.capture.ClipboardCaptureEngine.uiVisible = false
        super.onPause()
    }

    private val requestNotif =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (Build.VERSION.SDK_INT >= 33) {
            requestNotif.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
        handleDeepLink(intent)
        // Ensure the sync service is running whenever a paired app is opened.
        if (Settings(this).isPaired) SyncService.start(this)
        ThemeState.load(this)
        setContent {
            CopySyncTheme { AppRoot() }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleDeepLink(intent)
    }

    /** True for debug builds only (`android:debuggable`), never for a release APK. */
    private val isDebuggable: Boolean
        get() = (applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0

    /**
     * Intent-driven pairing and a test-copy trigger for scripted/headless runs
     * (emulator tests):
     *   am start -n .../.MainActivity -e cs_server URL -e cs_otp CODE -e cs_name NAME [-e cs_pin B64]
     *   am start -n .../.MainActivity -e cs_copy "text to copy"
     *
     * DEBUG BUILDS ONLY. This activity is exported (it is the launcher), so any
     * installed app could otherwise fire these extras and silently re-pair the
     * device to an attacker's server (with TOFU when no pin is given) — every
     * later copy would then leave for that server with nothing shown in the UI.
     */
    private fun handleDeepLink(intent: Intent?) {
        intent ?: return
        val wantsPair = intent.hasExtra("cs_server")
        val wantsCopy = intent.hasExtra("cs_copy")
        Log.i(TAG, "deepLink: hasCopy=$wantsCopy hasPair=$wantsPair")
        if ((wantsPair || wantsCopy) && !isDebuggable) {
            Log.w(TAG, "ignoring cs_server/cs_copy extras: not a debug build")
        } else {
            handleTestExtras(intent)
        }
        // Notification tap on a received file → trigger the save-location picker.
        intent.getStringExtra("cs_dl_blob")?.let { blobId ->
            PendingDownload.req.value = DownloadReq(
                blobId = blobId,
                name = intent.getStringExtra("cs_dl_name") ?: "file",
                mime = intent.getStringExtra("cs_dl_mime") ?: "*/*",
                encrypted = intent.getBooleanExtra("cs_dl_enc", false),
                encAlg = intent.getStringExtra("cs_dl_alg").orEmpty(),
            )
        }
    }

    private fun handleTestExtras(intent: Intent) {
        val server = intent.getStringExtra("cs_server")
        val otp = intent.getStringExtra("cs_otp")
        val name = intent.getStringExtra("cs_name")
        if (server != null && otp != null && name != null) {
            val ctx = applicationContext
            Thread {
                runCatching { claimAndStore(ctx, server, otp, name, intent.getStringExtra("cs_pin").orEmpty()) }
                    .onSuccess {
                        intent.getStringExtra("cs_e2e")?.let { p -> Secrets(ctx).e2ePass = p.ifBlank { null } }
                        Log.i(TAG, "auto-paired as ${it.deviceId}")
                        SyncService.start(ctx)
                    }
                    .onFailure { Log.e(TAG, "auto-pair failed: ${it.message}") }
            }.start()
        }
        intent.getStringExtra("cs_copy")?.let { text ->
            getSystemService(ClipboardManager::class.java)
                .setPrimaryClip(ClipData.newPlainText("CopySync", text))
            Log.i(TAG, "test copied (${text.length} chars)")
        }
    }

    private companion object {
        const val TAG = "CopySync"
    }
}
