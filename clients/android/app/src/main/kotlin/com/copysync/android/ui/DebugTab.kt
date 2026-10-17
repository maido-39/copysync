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
internal fun DebugTab() {
    val ctx = LocalContext.current
    val status by SyncState.status.collectAsState()
    val connected by SyncState.connected.collectAsState()
    val lastEvent by SyncState.lastEvent.collectAsState()
    val pkg = ctx.packageName

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("디버깅", style = MaterialTheme.typography.headlineSmall)
        InfoRow("연결", if (connected) "connected" else "offline")
        InfoRow("상태", status)
        InfoRow("최근", lastEvent.ifEmpty { "—" })
        OutlinedButton(onClick = {
            ctx.getSystemService(ClipboardManager::class.java)
                .setPrimaryClip(ClipData.newPlainText("CopySync", "test ${System.currentTimeMillis()}"))
        }) { Text("클립보드 테스트 복사") }

        val dbgOn by DebugLog.enabled.collectAsState()
        val verboseOn by DebugLog.verbose.collectAsState()
        val dbgLines by DebugLog.lines.collectAsState()
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text("이벤트 기록", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall)
                    Switch(checked = dbgOn, onCheckedChange = { DebugLog.enabled.value = it })
                }
                Text(
                    if (dbgOn) "모든 동기화·캡처 이벤트 기록 중 (${dbgLines.size}줄). 문제를 재현한 뒤 공유하세요."
                    else "켜면 모든 이벤트를 기록합니다 (개발/디버깅용).",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text("상세 디버깅", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall)
                    Switch(checked = verboseOn, onCheckedChange = {
                        DebugLog.verbose.value = it
                        Settings(ctx).verboseDebug = it // persist across restarts/crashes
                    })
                }
                Text(
                    if (verboseOn) "모든 이벤트를 ms·스레드·태그와 함께 파일(filesDir/logs/)에 영구 기록 중 — 크래시/강제종료 후에도 남습니다."
                    else "켜면 WS 연결·끊김·재연결·핑/퐁·네트워크 변화·캡처/전송/수신·서비스 수명주기·웨이크락·blob 전송을 빠짐없이 파일에 기록합니다.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(enabled = dbgLines.isNotEmpty(), onClick = {
                        shareLogText(ctx, dbgLines.joinToString("\n"), "CopySync 로그", "copysync-log.txt")
                    }) { Text("로그 공유") }
                    OutlinedButton(onClick = {
                        // Export/share the persisted rotating file (survives crash/kill).
                        val body = DebugLog.fileContents().ifEmpty { dbgLines.joinToString("\n") }
                        shareLogText(ctx, body, "CopySync 상세 로그", "copysync-log-full.txt")
                    }) { Text("로그 내보내기") }
                    OutlinedButton(onClick = { DebugLog.clear() }) { Text("지우기") }
                }
                if (dbgLines.isNotEmpty()) {
                    SelectionContainer {
                        Text(
                            dbgLines.takeLast(60).joinToString("\n"),
                            fontFamily = FontFamily.Monospace, fontSize = 10.sp,
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text("1회 권한 부여 (ADB 또는 Shizuku rish)", style = MaterialTheme.typography.titleSmall)
                SelectionContainer {
                    Text(
                        "pm grant $pkg android.permission.READ_LOGS\n" +
                            "appops set $pkg SYSTEM_ALERT_WINDOW allow",
                        fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                Text(
                    "부여 후 앱을 완전히 종료했다가 다시 여세요 (logcat 권한 적용).",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

// ---------------------------------------------------------------- helpers

/**
 * Share a (possibly multi-MB) log as a FILE via the FileProvider. Passing it as
 * EXTRA_TEXT crashed with TransactionTooLargeException past the ~1 MB Binder
 * limit — exactly when a user with verbose logging tried to send a report.
 */
internal fun shareLogText(ctx: android.content.Context, body: String, subject: String, fileName: String) {
    runCatching {
        val dir = File(ctx.cacheDir, "share").apply { mkdirs() }
        val f = File(dir, fileName)
        f.writeText(body)
        val uri = FileProvider.getUriForFile(ctx, "${ctx.packageName}.fileprovider", f)
        val send = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_SUBJECT, subject)
            putExtra(Intent.EXTRA_STREAM, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        ctx.startActivity(
            Intent.createChooser(send, subject).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION),
        )
    }.onFailure { android.widget.Toast.makeText(ctx, "로그 공유 실패: ${it.message}", android.widget.Toast.LENGTH_LONG).show() }
}
