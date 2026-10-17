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
internal fun PairingScreen(onPaired: () -> Unit) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    var server by remember { mutableStateOf("https://192.168.20.177:8443") }
    var otp by remember { mutableStateOf("") }
    var name by remember { mutableStateOf("android") }
    var pin by remember { mutableStateOf("") }
    var msg by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var scanning by remember { mutableStateOf(false) }
    val found = remember { mutableStateListOf<Pair<String, String>>() }
    val discovery = remember { MdnsDiscovery(ctx) }
    DisposableEffect(Unit) { onDispose { discovery.stop() } }

    fun doPair() {
        busy = true; msg = "페어링 중…"
        scope.launch {
            val result = withContext(Dispatchers.IO) {
                runCatching { claimAndStore(ctx, server.trim(), otp.trim(), name.trim(), pin.trim()) }
            }
            busy = false
            result.onSuccess { SyncService.start(ctx); onPaired() }
                .onFailure { msg = "실패: ${it.message}" }
        }
    }
    // In-app camera QR scanner: decode the admin's pairing QR, fill the fields, pair.
    val scanLauncher = rememberLauncherForActivityResult(ScanContract()) { res ->
        val contents = res.contents
        if (contents != null) {
            runCatching {
                val qr = parsePairQr(contents)
                require(qr.host.isNotBlank() && qr.otp.isNotBlank()) { "host/otp 누락" }
                server = "https://${qr.host}:${qr.port.ifBlank { "8443" }}"
                otp = qr.otp
                pin = qr.spkiPin
            }.onSuccess { msg = "QR 인식됨 — 페어링 중…"; doPair() }
                .onFailure { msg = "QR 형식 오류: ${it.message}" }
        }
    }

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text("기기 페어링", style = MaterialTheme.typography.headlineSmall)
        Text(
            "서버 관리자 화면에서 페어링 코드를 생성해 입력하세요(예: 042-12345678). 핀을 비우면 코드로 서버를 인증합니다(SPAKE2).",
            style = MaterialTheme.typography.bodySmall,
        )
        OutlinedTextField(server, { server = it }, label = { Text("서버 주소") }, singleLine = true, modifier = Modifier.fillMaxWidth())
        OutlinedButton(enabled = !scanning, modifier = Modifier.fillMaxWidth(), onClick = {
            found.clear(); scanning = true
            discovery.start { n, url -> if (found.none { it.second == url }) found.add(n to url) }
            scope.launch { delay(5000); discovery.stop(); scanning = false }
        }) { Text(if (scanning) "검색 중…" else "같은 네트워크에서 서버 검색") }
        found.forEach { (n, url) ->
            TextButton(onClick = { server = url }, modifier = Modifier.fillMaxWidth()) { Text("$n — $url") }
        }
        Button(enabled = !busy, modifier = Modifier.fillMaxWidth(), onClick = {
            scanLauncher.launch(
                ScanOptions().apply {
                    setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                    setPrompt("관리자 화면의 페어링 QR을 비추세요")
                    setBeepEnabled(false)
                    setOrientationLocked(false)
                },
            )
        }) { Text("📷 QR 코드 스캔") }
        Text("— 또는 직접 입력 —", style = MaterialTheme.typography.bodySmall)
        OutlinedTextField(otp, { otp = it }, label = { Text("페어링 코드") }, singleLine = true, modifier = Modifier.fillMaxWidth())
        OutlinedTextField(name, { name = it }, label = { Text("기기 이름") }, singleLine = true, modifier = Modifier.fillMaxWidth())
        OutlinedTextField(pin, { pin = it }, label = { Text("SPKI 핀 (선택)") }, singleLine = true, modifier = Modifier.fillMaxWidth())
        Button(enabled = !busy, onClick = { doPair() }) { Text(if (busy) "페어링 중…" else "페어링") }
        if (msg.isNotEmpty()) Text(msg, color = MaterialTheme.colorScheme.error)
    }
}

// ---------------------------------------------------------------- Tabs shell
