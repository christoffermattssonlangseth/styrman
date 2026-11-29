// A file an agent showed you (`styr show`): images inline, other files (PDF, SVG) as a
// card. Tap either to open it in the system viewer (zoom, share, save).

package com.christoffermattssonlangseth.styrman.ui

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.graphics.BitmapFactory
import android.text.format.Formatter
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.Image
import androidx.compose.material.icons.filled.PictureAsPdf
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import com.christoffermattssonlangseth.styrman.DaemonConnection
import com.christoffermattssonlangseth.styrman.SharedFile
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

@Composable
fun SharedFileRow(connection: DaemonConnection, sessionId: String, file: SharedFile) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var image by remember(file.file) { mutableStateOf<ImageBitmap?>(null) }
    var failed by remember(file.file) { mutableStateOf<String?>(null) }
    val shape = RoundedCornerShape(14.dp)

    LaunchedEffect(file.file) {
        if (!file.isImage) return@LaunchedEffect
        try {
            val bytes = connection.sharedFile(sessionId, file.file)
            image = withContext(Dispatchers.Default) { decode(bytes) }
            if (image == null) failed = "Couldn't show this image."
        } catch (e: DaemonConnection.FileError) {
            failed = e.message
        }
    }

    fun open() = scope.launch {
        try {
            val bytes = connection.sharedFile(sessionId, file.file)
            view(context, file, bytes)
        } catch (e: DaemonConnection.FileError) {
            failed = e.message
        } catch (e: ActivityNotFoundException) {
            failed = "No app on this phone can open this file."
        } catch (e: Exception) {
            failed = "Couldn't open it."
        }
    }

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        val img = image
        when {
            file.isImage && img != null -> Image(
                img, contentDescription = file.caption ?: file.name,
                contentScale = ContentScale.Fit, alignment = Alignment.CenterStart,
                modifier = Modifier.fillMaxWidth().heightIn(max = 360.dp).clip(shape)
                    .border(1.dp, MaterialTheme.colorScheme.outlineVariant, shape)
                    .clickable { open() },
            )
            file.isImage && failed == null -> Box(
                Modifier.fillMaxWidth().height(200.dp).background(MaterialTheme.colorScheme.surfaceContainer, shape),
                contentAlignment = Alignment.Center,
            ) { CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp) }
            else -> FileCard(file, shape) { open() }
        }
        file.caption?.let {
            Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        failed?.let {
            Text(it, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
private fun FileCard(file: SharedFile, shape: RoundedCornerShape, onClick: () -> Unit) {
    val context = LocalContext.current
    Row(
        Modifier.fillMaxWidth().clip(shape).background(MaterialTheme.colorScheme.surfaceContainer)
            .border(1.dp, MaterialTheme.colorScheme.outlineVariant, shape)
            .clickable(onClick = onClick).padding(10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(
            Modifier.size(44.dp).background(MaterialTheme.colorScheme.surfaceContainerHighest, RoundedCornerShape(10.dp)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                if (file.mime == "application/pdf") Icons.Filled.PictureAsPdf else Icons.Filled.Image, null,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Column(Modifier.weight(1f)) {
            Text(file.name, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium,
                maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(Formatter.formatShortFileSize(context, file.bytes), style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Icon(Icons.Filled.ChevronRight, "Open", tint = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** Decoded at most ~1600 px a side: a big photo at full size would waste memory. */
private fun decode(bytes: ByteArray): ImageBitmap? {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    var sample = 1
    while (maxOf(bounds.outWidth, bounds.outHeight) / (sample * 2) >= 1600) sample *= 2
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts)?.asImageBitmap()
}

/** The system viewer needs a file with the right name: a copy under its own name, in the
 *  cache folder the FileProvider shares (res/xml/file_paths.xml). */
private suspend fun view(context: Context, file: SharedFile, bytes: ByteArray) {
    val name = file.name.substringAfterLast('/').trim().takeUnless { it.isEmpty() || it == "." || it == ".." } ?: "file"
    val folder = file.file.filter { it.isLetterOrDigit() || it in "._-" }.takeUnless { it.all { c -> c == '.' } } ?: "file"
    val copy = File(context.cacheDir, "open/$folder/$name")
    withContext(Dispatchers.IO) {
        if (!copy.isFile) {
            copy.parentFile?.mkdirs()
            copy.writeBytes(bytes)
        }
    }
    val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", copy)
    val intent = Intent(Intent.ACTION_VIEW)
        .setDataAndType(uri, file.mime.ifEmpty { "application/octet-stream" })
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
    context.startActivity(intent)
}
