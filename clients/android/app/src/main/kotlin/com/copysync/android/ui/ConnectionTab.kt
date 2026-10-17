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
internal fun ConnectionTab(onUnpair: () -> Unit) {
    val ctx = LocalContext.current
    val settings = remember { Settings(ctx) }
    val status by SyncState.status.collectAsState()
    val connected by SyncState.connected.collectAsState()
    val running by SyncState.running.collectAsState()
    val lastEvent by SyncState.lastEvent.collectAsState()
    val needsRepairLive by SyncState.needsRepair.collectAsState()
    // Persisted copy: the service stops itself on an auth rejection, so after a
    // process restart only the pref remembers why sync is off.
    val needsRepair = needsRepairLive || remember { settings.needsRepair }

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("CopySync", style = MaterialTheme.typography.headlineMedium)
        if (needsRepair) {
            Card(
                colors = CardDefaults.cardColors(
                    containerColor = MaterialTheme.colorScheme.errorContainer,
                    contentColor = MaterialTheme.colorScheme.onErrorContainer,
                ),
            ) {
                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text("서버가 이 기기의 인증을 거부했습니다", style = MaterialTheme.typography.titleSmall)
                    Text(
                        "토큰이 만료되었거나 서버에서 기기가 삭제되었습니다. 동기화가 중지되었습니다 — 아래 '페어링 해제' 후 다시 페어링하세요.",
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
        }
        // Status pill (DESIGN.md): tinted container + leading colored dot + label
        // drawn in the status color. connected=success, running-but-not-connected
        // =warn (재연결 중), stopped/offline=danger. Never white-on-fill.
        val statusColor = when {
            connected -> successColor()
            running -> warnColor()
            else -> MaterialTheme.colorScheme.error
        }
        val statusLabel = when {
            connected -> "연결됨"
            running -> "재연결 중"
            else -> "연결 끊김"
        }
        Card(
            colors = CardDefaults.cardColors(
                containerColor = statusColor.copy(alpha = 0.16f),
                contentColor = statusColor,
            ),
        ) {
            Row(
                Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                StatusDot(statusColor)
                Text(statusLabel, color = statusColor, style = MaterialTheme.typography.titleMedium)
            }
        }
        Text(status, style = MaterialTheme.typography.bodyMedium)
        if (lastEvent.isNotEmpty()) Text("최근: $lastEvent", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        InfoRow("서버", "${settings.serverName ?: "?"}")
        InfoRow("주소", "${settings.serverUrl ?: "?"}")
        InfoRow("기기 이름", "${settings.deviceName ?: "?"}")
        PoolCard()
        RoutingCard()
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick = { SyncService.start(ctx) }) { Text("시작") }
            OutlinedButton(onClick = { SyncService.stop(ctx) }) { Text("중지") }
        }
        Spacer(Modifier.size(8.dp))
        TextButton(onClick = {
            SyncService.stop(ctx)
            Settings(ctx).clear()
            Secrets(ctx).clear()
            onUnpair()
        }) { Text("페어링 해제", color = MaterialTheme.colorScheme.error) }
    }
}

/** Share pool: clips only sync among devices in the same pool. */
@Composable
internal fun PoolCard() {
    val ctx = LocalContext.current
    val pools by SyncState.pools.collectAsState()
    val current by SyncState.currentPool.collectAsState()
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text("공유 풀", style = MaterialTheme.typography.titleSmall)
            Text(
                "같은 풀의 기기끼리만 동기화됩니다 · 현재: $current",
                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            val list = if (pools.isEmpty()) listOf("default") else pools
            Row(
                Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                list.forEach { p ->
                    if (p == current) Button(onClick = {}) { Text(p) }
                    else OutlinedButton(onClick = { SyncService.setPool(ctx, p) }) { Text(p) }
                }
            }
        }
    }
}

/** Routing: pick specific target devices, or leave all unchecked to broadcast. */
@Composable
internal fun RoutingCard() {
    val roster by SyncState.roster.collectAsState()
    val targets by SyncState.targets.collectAsState()
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("전송 대상", style = MaterialTheme.typography.titleSmall)
            if (roster.isEmpty()) {
                Text("연결된 다른 기기가 없습니다 · 전체 전송", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            } else {
                Text(
                    if (targets.isEmpty()) "전체 기기로 브로드캐스트" else "${targets.size}개 기기로만 전송",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                roster.forEach { d ->
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(
                            checked = targets.contains(d.id),
                            onCheckedChange = { on ->
                                val s = SyncState.targets.value.toMutableSet()
                                if (on) s.add(d.id) else s.remove(d.id)
                                SyncState.targets.value = s
                            },
                        )
                        // Presence dot: success when online, muted when offline
                        // (replaces the monochrome ●/○ glyph inheriting text color).
                        StatusDot(if (d.online) successColor() else MaterialTheme.colorScheme.onSurfaceVariant)
                        Spacer(Modifier.width(8.dp))
                        Text(
                            d.name.ifEmpty { d.id.take(8) },
                            Modifier.weight(1f),
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }
                if (targets.isNotEmpty()) {
                    TextButton(onClick = { SyncState.targets.value = emptySet() }) { Text("전체로 초기화") }
                }
            }
        }
    }
}

@Composable
internal fun InfoRow(label: String, value: String) {
    Row(Modifier.fillMaxWidth()) {
        Text(label, modifier = Modifier.width(80.dp), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.bodyMedium)
    }
}

/** A solid colored status/presence dot (replaces monochrome ●/○ bullet glyphs). */
@Composable
internal fun StatusDot(color: Color, size: Dp = 8.dp) {
    Box(Modifier.size(size).clip(CircleShape).background(color))
}

// ---------------------------------------------------------------- 기록
