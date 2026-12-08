package com.oneforall.oneforall.ui.browser

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Audiotrack
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Movie
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.MediaFetchResultDto
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.ui.Formatters
import java.util.Locale

private val INVALID_FILENAME_CHARS = Regex("""[^A-Za-z0-9._\- ()]""")

/**
 * Builds a clean suggested filename from the extracted page title and stream format while
 * leaving all protocol, URL, and header routing strictly to Rust's [MediaStreamFormatDto].
 */
fun buildSuggestedMediaFilename(title: String, format: MediaStreamFormatDto): String {
  val rawExt =
    format.container.trim().lowercase(Locale.US).ifBlank {
      if (format.hasVideo) "mp4" else "m4a"
    }
  val ext = if (rawExt == "m3u8" || rawExt == "m3u") "mp4" else rawExt
  val safeBase =
    title.replace(INVALID_FILENAME_CHARS, "_").trim().trim('.').take(80).ifBlank { "media" }
  val safeQuality =
    format.qualityLabel.replace(INVALID_FILENAME_CHARS, "_").trim().take(24)
  return if (safeQuality.isNotEmpty()) {
    "${safeBase}_${safeQuality}.$ext"
  } else {
    "$safeBase.$ext"
  }
}

/**
 * Material 3 Expressive bottom sheet displaying resolved Video qualities (2160p..360p)
 * and Audio qualities (Opus/M4A bitrates) with exact file sizes in MB, launching
 * one-tap 16-connection Rust downloads with the exact `format.protocol` (`"hls"`, `"youtube"`,
 * or `"http"`), `pairedAudioUrl`, `suggestedFilename`, and `requiredHeaders` returned by Rust.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun MediaFetcherBottomSheet(
  mediaResult: MediaFetchResultDto?,
  isLoading: Boolean,
  onDismiss: () -> Unit,
  onRefresh: () -> Unit,
  onDownloadFormat: (suggestedFilename: String, format: MediaStreamFormatDto) -> Unit,
) {
  val sheetState = rememberBottomSheetState(initialValue = SheetValue.Hidden)

  val videoFormats =
    remember(mediaResult) {
      if (mediaResult == null) emptyList()
      else {
        (mediaResult.adaptiveVideoStreams + mediaResult.progressiveStreams)
          .distinctBy { "${it.url}_${it.qualityLabel}_${it.container}_${it.protocol}" }
          .sortedWith(
            compareByDescending<MediaStreamFormatDto> { it.height ?: 0 }
              .thenByDescending { it.fps ?: 0 }
              .thenByDescending { it.bitrateBps }
          )
      }
    }

  val audioFormats =
    remember(mediaResult) {
      mediaResult?.adaptiveAudioStreams
        ?.distinctBy { "${it.url}_${it.qualityLabel}_${it.container}_${it.protocol}" }
        ?.sortedByDescending { it.bitrateBps }
        .orEmpty()
    }

  ModalBottomSheet(
    onDismissRequest = onDismiss,
    sheetState = sheetState,
    modifier = Modifier.testTag("media_fetcher_bottom_sheet"),
  ) {
    Column(modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp)) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Column(modifier = Modifier.weight(1f)) {
          Text(
            text =
              mediaResult?.title?.takeIf { it.isNotBlank() }
                ?: stringResource(R.string.media_fetcher_title),
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.Bold,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
          )
          if (mediaResult != null && (mediaResult.durationSecs > 0L || mediaResult.extractor.isNotBlank())) {
            val meta = buildString {
              if (mediaResult.extractor.isNotBlank()) append(mediaResult.extractor.uppercase(Locale.US))
              if (mediaResult.durationSecs > 0L) {
                if (isNotEmpty()) append(" • ")
                append(Formatters.formatDuration(mediaResult.durationSecs))
              }
            }
            Text(
              text = meta,
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
          }
        }
        IconButton(
          onClick = onRefresh,
          modifier = Modifier.testTag("media_fetcher_refresh_button"),
        ) {
          Icon(
            imageVector = Icons.Filled.Refresh,
            contentDescription = stringResource(R.string.media_fetcher_refresh),
          )
        }
      }

      Spacer(modifier = Modifier.height(8.dp))

      if (isLoading) {
        LinearWavyProgressIndicator(modifier = Modifier.fillMaxWidth())
        Spacer(modifier = Modifier.height(6.dp))
        Text(
          text = stringResource(R.string.media_fetcher_loading),
          style = MaterialTheme.typography.bodySmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(modifier = Modifier.height(16.dp))
      }

      if (!isLoading && videoFormats.isEmpty() && audioFormats.isEmpty()) {
        Text(
          text =
            mediaResult?.error?.takeIf { it.isNotBlank() }
              ?: stringResource(R.string.media_fetcher_empty),
          style = MaterialTheme.typography.bodyMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
          modifier = Modifier.padding(vertical = 20.dp),
        )
      } else {
        val mediaTitle = mediaResult?.title?.takeIf { it.isNotBlank() } ?: "media"
        LazyColumn(
          contentPadding = PaddingValues(bottom = 28.dp),
          verticalArrangement = Arrangement.spacedBy(8.dp),
          modifier = Modifier.fillMaxWidth(),
        ) {
          if (videoFormats.isNotEmpty()) {
            item(key = "hdr_video") {
              Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                modifier = Modifier.padding(top = 4.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Movie,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.primary,
                  modifier = Modifier.size(18.dp),
                )
                Text(
                  text = stringResource(R.string.media_fetcher_video_section),
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
              }
            }

            items(
              items = videoFormats,
              key = { "v_${it.itag}_${it.protocol}_${it.qualityLabel}_${it.url.hashCode()}" },
            ) { fmt ->
              MediaFormatRow(
                format = fmt,
                isAudio = false,
                onClick = {
                  val suggestedFilename = buildSuggestedMediaFilename(mediaTitle, fmt)
                  onDownloadFormat(suggestedFilename, fmt)
                  onDismiss()
                },
              )
            }
          }

          if (audioFormats.isNotEmpty()) {
            item(key = "hdr_audio") {
              Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                modifier = Modifier.padding(top = 8.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Audiotrack,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.secondary,
                  modifier = Modifier.size(18.dp),
                )
                Text(
                  text = stringResource(R.string.media_fetcher_audio_section),
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
              }
            }

            items(
              items = audioFormats,
              key = { "a_${it.itag}_${it.protocol}_${it.qualityLabel}_${it.url.hashCode()}" },
            ) { fmt ->
              MediaFormatRow(
                format = fmt,
                isAudio = true,
                onClick = {
                  val suggestedFilename = buildSuggestedMediaFilename(mediaTitle, fmt)
                  onDownloadFormat(suggestedFilename, fmt)
                  onDismiss()
                },
              )
            }
          }
        }
      }
    }
  }
}

@Composable
private fun MediaFormatRow(
  format: MediaStreamFormatDto,
  isAudio: Boolean,
  onClick: () -> Unit,
) {
  val totalBytes =
    if (!isAudio && format.pairedAudioBytes > 0L && format.contentLengthBytes > 0L) {
      format.contentLengthBytes + format.pairedAudioBytes
    } else {
      format.contentLengthBytes
    }
  val sizeText =
    when {
      totalBytes > 0L -> Formatters.formatMegabytesOrGigabytes(totalBytes)
      format.sizeMb > 0.0 -> String.format(Locale.US, "%.2f MB", format.sizeMb)
      else -> "Stream"
    }

  val subtitleParts = buildList {
    if (format.container.isNotBlank()) add(format.container.uppercase(Locale.US))
    format.codec?.takeIf { it.isNotBlank() }?.let { add(it.substringBefore('.')) }
    if (format.fps != null && format.fps > 30 && !isAudio) add("${format.fps}fps")
    if (format.bitrateBps > 0L && isAudio) add("${format.bitrateBps / 1000L} kbps")
  }

  val isHlsFormat = format.isHls || format.protocol.equals("hls", ignoreCase = true)

  Card(
    shape = MaterialTheme.shapes.small,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier =
      Modifier.fillMaxWidth()
        .testTag("media_format_${format.qualityLabel}_${format.container}")
        .clickable(onClick = onClick),
  ) {
    Row(
      modifier =
        Modifier.fillMaxWidth()
          .heightIn(min = 52.dp)
          .padding(horizontal = 12.dp, vertical = 10.dp),
      verticalAlignment = Alignment.CenterVertically,
    ) {
      Column(modifier = Modifier.weight(1f)) {
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
          Text(
            text = format.qualityLabel.ifBlank { if (isAudio) "Audio" else "Video" },
            style = MaterialTheme.typography.bodyMedium,
            fontWeight = FontWeight.SemiBold,
          )
          if (isHlsFormat) {
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.secondaryContainer,
            ) {
              Text(
                text = "HLS",
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSecondaryContainer,
                modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
              )
            }
          } else if (format.needsFfmpegMux || !format.pairedAudioUrl.isNullOrBlank()) {
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.tertiaryContainer,
            ) {
              Text(
                text = stringResource(R.string.media_fetcher_mux_badge),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onTertiaryContainer,
                modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
              )
            }
          }
        }
        if (subtitleParts.isNotEmpty()) {
          Text(
            text = subtitleParts.joinToString(" • "),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
        }
      }

      Text(
        text = sizeText,
        style = MaterialTheme.typography.labelLarge,
        fontWeight = FontWeight.SemiBold,
        color = MaterialTheme.colorScheme.primary,
      )
      Spacer(modifier = Modifier.width(8.dp))
      Icon(
        imageVector = Icons.Filled.Download,
        contentDescription = stringResource(R.string.action_start_download),
        tint = MaterialTheme.colorScheme.primary,
        modifier = Modifier.size(20.dp),
      )
    }
  }
}
