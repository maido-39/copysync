package com.copysync.android.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.widget.Toast
import android.content.Context
import android.content.Intent
import android.graphics.BitmapFactory
import android.net.Uri
import android.provider.Settings as AndroidSettings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.copysync.android.data.ClipEntity
import com.copysync.android.data.Downloads
import com.copysync.android.data.HistoryCrypto
import com.copysync.android.data.HistoryDb
import com.copysync.android.data.Secrets
import com.copysync.android.data.Settings
import com.copysync.android.net.MdnsDiscovery
import com.copysync.android.net.claimAndStore
import com.copysync.android.net.parsePairQr
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import com.copysync.android.sync.Notifications
import com.copysync.android.sync.DebugLog
import com.copysync.android.sync.SyncService
import com.copysync.android.sync.SyncState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import androidx.core.content.FileProvider
import java.io.File

@Composable
fun AppRoot() {
    val ctx = LocalContext.current
    var paired by remember { mutableStateOf(Settings(ctx).isPaired) }
    Box(Modifier.fillMaxSize()) {
        if (paired) MainScaffold(onUnpair = { paired = false })
        else PairingScreen(onPaired = { paired = true })
        BlockedToastOverlay()
    }
}

// ---------------------------------------------------------------- Pairing

@Composable
internal fun MainScaffold(onUnpair: () -> Unit) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    val dao = remember { HistoryDb.get(ctx).clipDao() }
    var tab by remember { mutableIntStateOf(0) }

    // Save-location picker (works from any tab; triggered by the 받기 button or a
    // notification tap that routes through PendingDownload).
    val pending by PendingDownload.req.collectAsState()
    var current by remember { mutableStateOf<DownloadReq?>(null) }
    val savePicker = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val req = current
        current = null
        PendingDownload.req.value = null
        if (uri != null && req != null) {
            scope.launch {
                withContext(Dispatchers.IO) { runCatching { Downloads.fetchToUri(ctx, req.blobId, uri, req.encrypted, req.encAlg) } }
                    .onSuccess {
                        if (req.rowid >= 0) dao.setLocalPath(req.rowid, uri.toString())
                        Notifications.notifyInfo(ctx, "CopySync", "다운로드 완료: ${req.name}")
                    }
                    .onFailure { Notifications.notifyInfo(ctx, "CopySync", "다운로드 실패: ${it.message}") }
            }
        }
    }
    LaunchedEffect(pending) {
        val p = pending ?: return@LaunchedEffect
        current = p
        savePicker.launch(p.name)
    }

    val tabs = listOf("연결" to "🔗", "기록" to "📋", "설정" to "⚙️", "디버깅" to "🐞")
    Scaffold(containerColor = Color.Transparent, bottomBar = {
        NavigationBar {
            tabs.forEachIndexed { i, (label, icon) ->
                NavigationBarItem(
                    selected = tab == i,
                    onClick = { tab = i },
                    icon = { Text(icon, fontSize = 18.sp) },
                    label = { Text(label) },
                )
            }
        }
    }) { pad ->
        Box(Modifier.padding(pad).fillMaxSize()) {
            when (tab) {
                0 -> ConnectionTab(onUnpair)
                1 -> HistoryTab()
                2 -> SettingsTab()
                else -> DebugTab()
            }
        }
    }
}

// ---------------------------------------------------------------- 연결
