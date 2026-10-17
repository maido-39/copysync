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
import com.copysync.android.net.Privacy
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
internal fun SettingsTab() {
    val ctx = LocalContext.current
    val settings = remember { Settings(ctx) }
    var canOverlay by remember { mutableStateOf(AndroidSettings.canDrawOverlays(ctx)) }
    var e2ePass by remember { mutableStateOf(Secrets(ctx).e2ePass ?: "") }
    var sensitive by remember { mutableStateOf(settings.sensitiveMark) }
    var excludeSens by remember { mutableStateOf(settings.excludeSensitive) }
    var keepAwake by remember { mutableStateOf(settings.keepAwake) }
    var autoClear by remember { mutableStateOf(settings.autoClearSeconds) }
    var customPatterns by remember { mutableStateOf(settings.customPatternsRaw) }

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("설정", style = MaterialTheme.typography.headlineSmall)
        ThemeSettingsCard()
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("E2E 암호화 (선택)", style = MaterialTheme.typography.titleSmall)
                Text(
                    "모든 기기에 같은 패스프레이즈를 입력하면 서버가 클립 내용을 볼 수 없습니다(영지식). 비우면 끔.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                OutlinedTextField(e2ePass, { e2ePass = it }, label = { Text("패스프레이즈") }, singleLine = true, modifier = Modifier.fillMaxWidth())
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    Button(onClick = {
                        Secrets(ctx).e2ePass = e2ePass.ifBlank { null }
                        SyncService.restart(ctx)
                    }) { Text("적용 후 재시작") }
                    Text(if (e2ePass.isBlank()) "현재: 꺼짐" else "현재: 켜짐", style = MaterialTheme.typography.bodySmall)
                }
            }
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("백그라운드 캡처 권한", style = MaterialTheme.typography.titleSmall)
                Text("오버레이: ${if (canOverlay) "허용됨 ✓" else "필요함"}")
                if (!canOverlay) {
                    OutlinedButton(onClick = {
                        ctx.startActivity(
                            Intent(
                                AndroidSettings.ACTION_MANAGE_OVERLAY_PERMISSION,
                                Uri.parse("package:${ctx.packageName}"),
                            ),
                        )
                        canOverlay = AndroidSettings.canDrawOverlays(ctx)
                    }) { Text("오버레이 권한 열기") }
                }
                Text(
                    "백그라운드에서 다른 앱의 복사를 잡으려면 READ_LOGS도 필요합니다 (디버깅 탭의 ADB/Shizuku 명령 참고).",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("보안", style = MaterialTheme.typography.titleSmall)
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
                    Text("민감 클립 동기화 제외", modifier = Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                    Switch(checked = excludeSens, onCheckedChange = { excludeSens = it; settings.excludeSensitive = it })
                }
                Text("비밀번호·카드·키 등으로 추정되는 클립은 다른 기기로 보내지 않습니다.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                val invalidPattern = remember(customPatterns) { Privacy.firstInvalidCustom(customPatterns) }
                OutlinedTextField(
                    value = customPatterns,
                    onValueChange = { customPatterns = it; settings.customPatternsRaw = it },
                    label = { Text("민감 패턴(정규식, 한 줄에 하나)") },
                    modifier = Modifier.fillMaxWidth(),
                    minLines = 2, maxLines = 6,
                    isError = invalidPattern != null,
                    supportingText = {
                        val inv = invalidPattern
                        if (inv != null) Text("잘못된 정규식 \"${inv.first}\": ${inv.second}", color = MaterialTheme.colorScheme.error)
                        else Text("일치하는 클립은 민감으로 취급됩니다. 잘못된 줄은 무시됩니다. 예: (?i)api[_-]?key")
                    },
                )
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
                    Text("받은 항목 민감 표시", modifier = Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                    Switch(checked = sensitive, onCheckedChange = { sensitive = it; settings.sensitiveMark = it })
                }
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
                    Text("화면 꺼짐 중에도 연결 유지", modifier = Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                    Switch(checked = keepAwake, onCheckedChange = { keepAwake = it; settings.keepAwake = it; SyncService.restart(ctx) })
                }
                Text("CPU·Wi-Fi 잠금을 상시 보유합니다(배터리 소모 ↑). 끄면 화면이 꺼진 동안 연결이 끊길 수 있고, 밀린 항목은 다시 켤 때 받습니다.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text("자동 삭제 (받은 뒤 클립보드 비우기)", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    listOf(0 to "끔", 30 to "30초", 60 to "1분", 300 to "5분").forEach { (s, label) ->
                        if (autoClear == s) {
                            Button(onClick = { autoClear = s; settings.autoClearSeconds = s }) { Text(label) }
                        } else {
                            OutlinedButton(onClick = { autoClear = s; settings.autoClearSeconds = s }) { Text(label) }
                        }
                    }
                }
            }
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text("서버", style = MaterialTheme.typography.titleSmall)
                InfoRow("이름", settings.serverName ?: "?")
                InfoRow("주소", settings.serverUrl ?: "?")
                InfoRow("E2E", if (settings.e2e) "켜짐" else "꺼짐")
                val t = settings.onDemandThreshold
                InfoRow("온디맨드", if (t > 0) "${formatBytes(t)} 초과 시" else "—")
            }
        }
        Text(
            "큰 파일은 클립보드로 못 보냅니다 — 다른 앱에서 공유 → CopySync 로 보내세요.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

// ---------------------------------------------------------------- 디버깅
