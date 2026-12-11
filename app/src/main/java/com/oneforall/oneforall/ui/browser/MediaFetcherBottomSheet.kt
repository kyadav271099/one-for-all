package com.oneforall.oneforall.ui.browser

import androidx.compose.foundation.BorderStroke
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
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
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
import com.oneforall.oneforall.nativebridge.UrlProbeResultDto
import com.oneforall.oneforall.ui.Formatters
import java.util.Locale

private val INVALID_FILENAME_CHARS = Regex("""[^A-Za-z0-9._\- ()]""")

fun resolveLockedExtensionForFormat(format: MediaStreamFormatDto): String =
  Formatters.resolveFormatDotExtension(format)

fun buildDefaultMediaBaseName(title: String, format: MediaStreamFormatDto?): String {
  val safeBase =
    title.replace(INVALID_FILENAME_CHARS, "_").trim().trim('.').take(80).ifBlank { "media" }
  val safeQuality =
    format?.qualityLabel?.replace(INVALID_FILENAME_CHARS, "_")?.trim()?.take(24).orEmpty()
  return if (safeQuality.isNotEmpty() && !safeBase.endsWith("_$safeQuality", ignoreCase = true)) {
    "${safeBase}_$safeQuality"
  } else {
    safeBase
  }
}

private fun formatIdentityKey(format: MediaStreamFormatDto): String =
  "${format.itag}_${format.protocol}_${format.qualityLabel}_${format.container}_${format.url.hashCode()}"

/**
 * Material 3 Expressive bottom sheet displaying ALL resolved Video qualities (2160p down to 144p)
 * and Audio qualities (Opus/M4A bitrates) with exact file sizes in MB/GB, an extension-locked
 * editable filename field (automatically updating the locked extension suffix when switching
 * between `.mp4`, `.webm`, `.m4a`, etc.), and one-tap Rust downloads.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun MediaFetcherBottomSheet(
  mediaResult: MediaFetchResultDto?,
  isLoading: Boolean,
  onDismiss: () -> Unit,
  onRefresh: () -> Unit,
  onDownloadFormat: (
    suggestedFilename: String,
    originalExt: String?,
    format: MediaStreamFormatDto,
  ) -> Unit,
  isYouTubePage: Boolean = false,
  errorMessage: String? = null,
  directFileProbe: UrlProbeResultDto? = null,
  onFormatSelected: (MediaStreamFormatDto) -> Unit = {},
  onDownloadDirectFile: ((UrlProbeResultDto, String) -> Unit)? = null,
) {
  val sheetState = rememberBottomSheetState(initialValue = SheetValue.Hidden)

  val videoFormats =
    remember(mediaResult) {
      if (mediaResult == null) emptyList()
      else {
        (mediaResult.adaptiveVideoStreams + mediaResult.progressiveStreams)
          .distinctBy { "${it.url}_${it.qualityLabel}_${it.container}_${it.protocol}_${it.itag}" }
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
        ?.distinctBy { "${it.url}_${it.qualityLabel}_${it.container}_${it.protocol}_${it.itag}" }
        ?.sortedByDescending { it.bitrateBps }
        .orEmpty()
    }

  val allFormats = remember(videoFormats, audioFormats) { videoFormats + audioFormats }
  val mediaTitle = mediaResult?.title?.takeIf { it.isNotBlank() } ?: "media"

  var selectedFormatKey by remember(mediaResult?.videoId, mediaTitle) {
    mutableStateOf(allFormats.firstOrNull()?.let(::formatIdentityKey))
  }
  val selectedFormat =
    remember(allFormats, selectedFormatKey) {
      allFormats.firstOrNull { formatIdentityKey(it) == selectedFormatKey }
        ?: allFormats.firstOrNull()
    }

  var userEditedName by remember(mediaResult?.videoId, mediaTitle) { mutableStateOf(false) }
  var editableBaseName by remember(mediaResult?.videoId, mediaTitle) {
    mutableStateOf(buildDefaultMediaBaseName(mediaTitle, allFormats.firstOrNull()))
  }

  LaunchedEffect(allFormats) {
    if (selectedFormatKey == null || allFormats.none { formatIdentityKey(it) == selectedFormatKey }) {
      selectedFormatKey = allFormats.firstOrNull()?.let(::formatIdentityKey)
    }
  }

  LaunchedEffect(selectedFormat, userEditedName) {
    val fmt = selectedFormat ?: return@LaunchedEffect
    if (!userEditedName) {
      editableBaseName = buildDefaultMediaBaseName(mediaTitle, fmt)
    }
  }

  var directFileBaseName by remember(directFileProbe?.resolvedUrl, directFileProbe?.filename) {
    val probe = directFileProbe
    mutableStateOf(
      probe?.baseName?.takeIf { it.isNotBlank() }
        ?: probe?.filename?.let { Formatters.splitFilenameAndExtension(it).first }.orEmpty()
          .ifBlank { "download" }
    )
  }

  val lockedExt =
    remember(selectedFormat) {
      selectedFormat?.let(::resolveLockedExtensionForFormat) ?: ".mp4"
    }

  fun dispatchFormatDownload(format: MediaStreamFormatDto) {
    val fmtExt = resolveLockedExtensionForFormat(format)
    val cleanBase =
      if (userEditedName) {
        editableBaseName.trim().ifEmpty { buildDefaultMediaBaseName(mediaTitle, format) }
      } else {
        buildDefaultMediaBaseName(mediaTitle, format)
      }
    val finalName = Formatters.combineFilenameWithLockedExtension(cleanBase, fmtExt)
    onDownloadFormat(finalName, fmtExt.trimStart('.'), format)
    onDismiss()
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
          text =
            stringResource(
              if (isYouTubePage) R.string.media_fetcher_fetching_youtube
              else R.string.media_fetcher_loading
            ),
          style = MaterialTheme.typography.bodySmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
          modifier = Modifier.testTag("media_fetcher_loading_status"),
        )
        Spacer(modifier = Modifier.height(16.dp))
      }

      val validDirectProbe =
        directFileProbe?.takeIf { it.ok && allFormats.isEmpty() && !it.isMediaPage }
      if (!isLoading && videoFormats.isEmpty() && audioFormats.isEmpty() && validDirectProbe == null) {
        val displayError =
          errorMessage?.trim()?.takeIf { it.isNotEmpty() }
            ?: mediaResult?.error?.trim()?.takeIf { it.isNotEmpty() }
            ?: stringResource(R.string.media_fetcher_empty)
        Column(
          modifier = Modifier.fillMaxWidth().padding(top = 8.dp, bottom = 24.dp),
          verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
          Surface(
            shape = MaterialTheme.shapes.small,
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
            modifier = Modifier.fillMaxWidth().testTag("media_fetcher_error_card"),
          ) {
            Text(
              text = displayError,
              style = MaterialTheme.typography.bodyMedium,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
              modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
            )
          }
          Button(
            onClick = onRefresh,
            modifier =
              Modifier.fillMaxWidth()
                .heightIn(min = 48.dp)
                .testTag("media_fetcher_retry_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Refresh,
              contentDescription = null,
              modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(stringResource(R.string.action_retry))
          }
        }
      } else if (validDirectProbe != null && onDownloadDirectFile != null) {
        val directExt =
          Formatters.normalizeDotExtension(validDirectProbe.extension)
            ?: Formatters.normalizeDotExtension(
              Formatters.splitFilenameAndExtension(validDirectProbe.filename).second
            )
            ?: ""
        val directSizeText =
          if (validDirectProbe.totalBytes > 0L) {
            Formatters.formatMegabytesOrGigabytes(validDirectProbe.totalBytes)
          } else {
            null
          }
        OutlinedTextField(
          value = directFileBaseName,
          onValueChange = { directFileBaseName = it },
          label = { Text(stringResource(R.string.field_filename_label)) },
          singleLine = true,
          trailingIcon =
            if (directExt.isNotEmpty()) {
              {
                Surface(
                  shape = MaterialTheme.shapes.extraSmall,
                  color = MaterialTheme.colorScheme.tertiaryContainer,
                  modifier =
                    Modifier.padding(end = 8.dp).testTag("media_fetcher_direct_locked_ext_pill"),
                ) {
                  Text(
                    text = directExt,
                    style = MaterialTheme.typography.labelMedium,
                    fontWeight = FontWeight.Bold,
                    color = MaterialTheme.colorScheme.onTertiaryContainer,
                    modifier = Modifier.padding(horizontal = 7.dp, vertical = 3.dp),
                  )
                }
              }
            } else {
              null
            },
          modifier = Modifier.fillMaxWidth().testTag("media_fetcher_direct_filename_input"),
        )
        Spacer(modifier = Modifier.height(8.dp))
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
          if (directExt.isNotEmpty()) {
            Surface(
              shape = MaterialTheme.shapes.small,
              color = MaterialTheme.colorScheme.tertiaryContainer,
            ) {
              Text(
                text = directExt,
                style = MaterialTheme.typography.labelMedium,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.onTertiaryContainer,
                modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
              )
            }
          }
          if (directSizeText != null) {
            Surface(
              shape = MaterialTheme.shapes.small,
              color = MaterialTheme.colorScheme.secondaryContainer,
            ) {
              Text(
                text = directSizeText,
                style = MaterialTheme.typography.labelMedium,
                fontWeight = FontWeight.SemiBold,
                color = MaterialTheme.colorScheme.onSecondaryContainer,
                modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
              )
            }
          }
        }
        Spacer(modifier = Modifier.height(14.dp))
        Button(
          onClick = {
            val finalName =
              Formatters.combineFilenameWithLockedExtension(
                directFileBaseName.trim().ifEmpty { validDirectProbe.baseName.ifBlank { "download" } },
                directExt,
              )
            onDownloadDirectFile(validDirectProbe, finalName)
            onDismiss()
          },
          modifier =
            Modifier.fillMaxWidth()
              .padding(bottom = 24.dp)
              .heightIn(min = 48.dp)
              .testTag("media_fetcher_download_direct_button"),
        ) {
          Icon(
            imageVector = Icons.Filled.Download,
            contentDescription = null,
            modifier = Modifier.size(18.dp),
          )
          Spacer(modifier = Modifier.width(8.dp))
          Text(
            text =
              buildString {
                append(stringResource(R.string.action_download))
                if (directExt.isNotEmpty()) append(" $directExt")
                if (directSizeText != null) append(" · $directSizeText")
              },
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
          )
        }
      } else if (allFormats.isNotEmpty()) {
        // Extension-locked editable filename box: user edits ONLY baseName; locked extension
        // updates automatically when switching between MP4 / WebM / M4A / Opus formats.
        OutlinedTextField(
          value = editableBaseName,
          onValueChange = {
            editableBaseName = it
            userEditedName = true
          },
          label = { Text(stringResource(R.string.field_filename_label)) },
          singleLine = true,
          trailingIcon = {
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.tertiaryContainer,
              modifier = Modifier.padding(end = 8.dp).testTag("media_fetcher_locked_ext_pill"),
            ) {
              Text(
                text = lockedExt,
                style = MaterialTheme.typography.labelMedium,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.onTertiaryContainer,
                modifier = Modifier.padding(horizontal = 7.dp, vertical = 3.dp),
              )
            }
          },
          modifier = Modifier.fillMaxWidth().testTag("media_fetcher_filename_input"),
        )

        Spacer(modifier = Modifier.height(10.dp))

        LazyColumn(
          contentPadding = PaddingValues(bottom = 12.dp),
          verticalArrangement = Arrangement.spacedBy(8.dp),
          modifier =
            Modifier.fillMaxWidth()
              .heightIn(max = 360.dp)
              .testTag("media_fetcher_formats_list"),
        ) {
          if (videoFormats.isNotEmpty()) {
            item(key = "hdr_video") {
              Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                modifier = Modifier.padding(top = 2.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Movie,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.primary,
                  modifier = Modifier.size(18.dp),
                )
                Text(
                  text = "${stringResource(R.string.media_fetcher_video_section)} (${videoFormats.size})",
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
              }
            }

            items(
              items = videoFormats,
              key = { "v_${formatIdentityKey(it)}" },
            ) { fmt ->
              val key = formatIdentityKey(fmt)
              MediaFormatRow(
                format = fmt,
                isAudio = false,
                isSelected = key == selectedFormatKey,
                onSelect = {
                  selectedFormatKey = key
                  onFormatSelected(fmt)
                },
                onQuickDownload = {
                  onFormatSelected(fmt)
                  dispatchFormatDownload(fmt)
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
                  text = "${stringResource(R.string.media_fetcher_audio_section)} (${audioFormats.size})",
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
              }
            }

            items(
              items = audioFormats,
              key = { "a_${formatIdentityKey(it)}" },
            ) { fmt ->
              val key = formatIdentityKey(fmt)
              MediaFormatRow(
                format = fmt,
                isAudio = true,
                isSelected = key == selectedFormatKey,
                onSelect = {
                  selectedFormatKey = key
                  onFormatSelected(fmt)
                },
                onQuickDownload = {
                  onFormatSelected(fmt)
                  dispatchFormatDownload(fmt)
                },
              )
            }
          }
        }

        if (selectedFormat != null) {
          Spacer(modifier = Modifier.height(6.dp))
          Button(
            onClick = { dispatchFormatDownload(selectedFormat) },
            modifier =
              Modifier.fillMaxWidth()
                .padding(bottom = 24.dp)
                .heightIn(min = 48.dp)
                .testTag("media_fetcher_download_selected_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Download,
              contentDescription = null,
              modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(
              text =
                "${stringResource(R.string.action_download)} ${selectedFormat.qualityLabel.ifBlank { lockedExt.trimStart('.').uppercase(Locale.US) }}",
              maxLines = 1,
              overflow = TextOverflow.Ellipsis,
            )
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
  isSelected: Boolean,
  onSelect: () -> Unit,
  onQuickDownload: () -> Unit,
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
    colors =
      CardDefaults.cardColors(
        containerColor =
          if (isSelected) MaterialTheme.colorScheme.primaryContainer
          else MaterialTheme.colorScheme.surfaceContainerLow,
      ),
    border = if (isSelected) BorderStroke(1.dp, MaterialTheme.colorScheme.primary) else null,
    modifier =
      Modifier.fillMaxWidth()
        .testTag("media_format_${format.qualityLabel}_${format.container}")
        .clickable(onClick = onSelect),
  ) {
    Row(
      modifier =
        Modifier.fillMaxWidth()
          .heightIn(min = 52.dp)
          .padding(start = 12.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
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
          if (format.isCappedFallback) {
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.errorContainer,
            ) {
              Text(
                text = stringResource(R.string.media_fetcher_capped_fallback_badge),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onErrorContainer,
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
      Spacer(modifier = Modifier.width(2.dp))
      IconButton(
        onClick = onQuickDownload,
        modifier = Modifier.testTag("media_format_download_${format.qualityLabel}_${format.container}"),
      ) {
        Icon(
          imageVector = Icons.Filled.Download,
          contentDescription = stringResource(R.string.action_start_download),
          tint = MaterialTheme.colorScheme.primary,
          modifier = Modifier.size(20.dp),
        )
      }
    }
  }
}
