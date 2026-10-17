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
internal fun HistoryTab() {
    val ctx = LocalContext.current
    val dao = remember { HistoryDb.get(ctx).clipDao() }
    var query by remember { mutableStateOf("") }
    // History text/name are encrypted at rest — decrypt the recent window in
    // memory and filter there (LIKE can't search ciphertext columns).
    val raw by remember { dao.recent() }.collectAsState(initial = emptyList())
    // Decrypt once per DB emission (300 rows × 2 AES-GCM), NOT once per search
    // keystroke — the filter alone is keyed on the query.
    val decrypted = remember(raw) {
        raw.map { it.copy(text = HistoryCrypto.open(ctx, it.text), name = HistoryCrypto.open(ctx, it.name)) }
    }
    val history = remember(decrypted, query) {
        if (query.isBlank()) decrypted
        else decrypted.filter { it.text.contains(query, true) || it.name.contains(query, true) }
    }

    Column(Modifier.fillMaxSize().padding(12.dp)) {
        OutlinedTextField(
            query, { query = it },
            label = { Text("기록 검색") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )
        Spacer(Modifier.size(8.dp))
        if (history.isEmpty()) {
            Text("기록이 없습니다.", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        } else {
            LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                items(history, key = { it.rowid }) { e -> HistoryCard(e) }
            }
        }
    }
}

@Composable
internal fun HistoryCard(e: ClipEntity) {
    val ctx = LocalContext.current
    Card(
        Modifier.fillMaxWidth().clickable(enabled = e.kind == "text" && e.text.isNotEmpty()) {
            // Tap a text clip to put it back on the clipboard (desktop Quick Panel
            // parity); the capture engine re-syncs it like any normal copy.
            ctx.getSystemService(ClipboardManager::class.java)
                .setPrimaryClip(ClipData.newPlainText("CopySync", e.text))
            Toast.makeText(ctx, "클립보드에 복사됨", Toast.LENGTH_SHORT).show()
        },
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
    ) {
        Row(Modifier.padding(12.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.size(46.dp), contentAlignment = Alignment.Center) {
                val thumb = if (e.kind == "image" || e.mime.startsWith("video/")) rememberThumb(ctx, e) else null
                if (thumb != null) {
                    Image(
                        thumb, contentDescription = null,
                        modifier = Modifier.size(46.dp).clip(RoundedCornerShape(8.dp)),
                        contentScale = ContentScale.Crop,
                    )
                } else {
                    Text(iconFor(e), fontSize = 24.sp)
                }
            }
            Spacer(Modifier.size(12.dp))
            Column(Modifier.weight(1f)) {
                val dir = if (e.direction == "in") "←" else "→"
                val title = if (e.kind == "text") e.text.replace("\n", " ").trim() else e.name.ifEmpty { e.text }
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    KindTag(e)
                    Text("$dir $title", maxLines = 2, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                }
                if (e.kind == "file" && e.mime.startsWith("text/") && e.localPath != null) {
                    val snip = rememberTextSnippet(ctx, e.localPath)
                    if (!snip.isNullOrEmpty()) Text(
                        snip.trim(), maxLines = 3,
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                val meta = buildString {
                    if (e.kind != "text") {
                        append(e.mime.ifEmpty { e.kind })
                        if (e.sizeBytes > 0) append(" · ${formatBytes(e.sizeBytes)}")
                        append(" · ")
                    }
                    append(relTime(e.ts))
                }
                Text(meta, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            val canDownload = e.direction == "in" && e.blobId.isNotEmpty() &&
                (e.kind == "file" || e.kind == "image") && e.localPath == null
            when {
                canDownload -> TextButton(onClick = {
                    PendingDownload.req.value = DownloadReq(e.blobId, e.name.ifEmpty { "file" }, e.mime, e.rowid, e.enc, e.encAlg)
                }) { Text("⬇ 받기") }
                e.localPath != null -> Text("✓ 저장됨", style = MaterialTheme.typography.bodySmall, color = successColor())
            }
        }
    }
}

/**
 * Small kind-tag chip (DESIGN.md): container = tagColor @ 18% (dark) / 14% (light),
 * label drawn in tagColor. Three reserved hues — text/image/file.
 */
@Composable
internal fun KindTag(e: ClipEntity) {
    val dark = isDarkTheme()
    val m = e.mime.lowercase()
    val (label, tagColor) = when {
        e.kind == "text" -> "📝 텍스트" to (if (dark) Color(0xFF3FB94F) else Color(0xFF117A33))
        e.kind == "image" || m.startsWith("image/") || m.startsWith("video/") ->
            "🖼 이미지" to (if (dark) Color(0xFFA78BFA) else Color(0xFF7E22CE))
        else -> "📎 파일" to (if (dark) Color(0xFF5B9CF6) else Color(0xFF1D4ED8))
    }
    Box(
        Modifier
            .clip(RoundedCornerShape(8.dp))
            .background(tagColor.copy(alpha = if (dark) 0.18f else 0.14f))
            .padding(horizontal = 7.dp, vertical = 2.dp),
    ) {
        Text(label, color = tagColor, fontSize = 11.5.sp)
    }
}

// ---------------------------------------------------------------- 설정

internal fun iconFor(e: ClipEntity): String {
    val m = e.mime.lowercase()
    val ext = e.name.substringAfterLast('.', "").lowercase()
    return when {
        e.kind == "text" -> "🔤"
        m.startsWith("image/") -> "🖼️"
        m.startsWith("video/") -> "🎞️"
        m.startsWith("audio/") -> "🎵"
        m.contains("pdf") -> "📕"
        ext in setOf("zip", "rar", "7z", "tar", "gz", "apk") -> "📦"
        else -> "📄"
    }
}

internal fun formatBytes(b: Long): String = when {
    b >= 1024L * 1024 * 1024 -> "%.1f GB".format(b / 1024.0 / 1024 / 1024)
    b >= 1024L * 1024 -> "%.1f MB".format(b / 1024.0 / 1024)
    b >= 1024 -> "%.0f KB".format(b / 1024.0)
    else -> "$b B"
}

internal fun relTime(ts: Long): String {
    val d = System.currentTimeMillis() - ts
    return when {
        d < 60_000 -> "방금"
        d < 3_600_000 -> "${d / 60_000}분 전"
        d < 86_400_000 -> "${d / 3_600_000}시간 전"
        else -> "${d / 86_400_000}일 전"
    }
}

@Composable
internal fun rememberThumb(ctx: Context, e: ClipEntity): ImageBitmap? {
    val isVideo = e.mime.startsWith("video/")
    val sha = e.blobId.removePrefix("sha256:")
    val thumbPath = if (sha.isNotEmpty()) File(File(ctx.cacheDir, "clip-thumb"), sha).absolutePath else null
    val cachePath = if (sha.isNotEmpty()) File(File(ctx.cacheDir, "clip-src"), sha).absolutePath else null
    val state = produceState<ImageBitmap?>(initialValue = null, key1 = sha, key2 = e.localPath ?: "") {
        value = withContext(Dispatchers.IO) {
            // 1) dedicated preview cache (items we sent + decoded video frames),
            // 2) decrypted on-demand cache (items we received),
            // 3) the downloaded SAF file.
            thumbPath?.let { decodeThumb(it) }
                ?: cachePath?.let { decodeThumb(it) }
                ?: if (isVideo) e.localPath?.let { videoFrameUri(ctx, it) }
                else e.localPath?.let { decodeThumbUri(ctx, it) }
        }
    }
    return state.value
}

internal fun decodeThumb(path: String, maxPx: Int = 256): ImageBitmap? = runCatching {
    val f = File(path)
    if (!f.exists()) return null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(path, bounds)
    if (bounds.outWidth <= 0) return null
    var sample = 1
    while (bounds.outWidth / sample > maxPx || bounds.outHeight / sample > maxPx) sample *= 2
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    BitmapFactory.decodeFile(path, opts)?.asImageBitmap()
}.getOrNull()

/** Decode a downsampled thumbnail from a content:// URI (downloaded files). */
internal fun decodeThumbUri(ctx: Context, uriStr: String, maxPx: Int = 256): ImageBitmap? = runCatching {
    val uri = Uri.parse(uriStr)
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    ctx.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, bounds) }
    if (bounds.outWidth <= 0) return null
    var sample = 1
    while (bounds.outWidth / sample > maxPx || bounds.outHeight / sample > maxPx) sample *= 2
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    ctx.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, opts) }?.asImageBitmap()
}.getOrNull()

/** A representative frame from a downloaded video, for history previews. */
internal fun videoFrameUri(ctx: Context, uriStr: String): ImageBitmap? = runCatching {
    val mmr = android.media.MediaMetadataRetriever()
    try {
        mmr.setDataSource(ctx, Uri.parse(uriStr))
        mmr.getFrameAtTime(0)?.asImageBitmap()
    } finally {
        mmr.release()
    }
}.getOrNull()

/** First ~400 chars of a downloaded text file, for history previews. */
@Composable
internal fun rememberTextSnippet(ctx: Context, uriStr: String): String? {
    val state = produceState<String?>(initialValue = null, key1 = uriStr) {
        value = withContext(Dispatchers.IO) {
            runCatching {
                ctx.contentResolver.openInputStream(Uri.parse(uriStr))?.use { input ->
                    val buf = ByteArray(4096)
                    val n = input.read(buf).coerceAtLeast(0)
                    String(buf, 0, n).take(400)
                }
            }.getOrNull()
        }
    }
    return state.value
}
