package com.oneforall.oneforall.ui.browser

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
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
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.InsertDriveFile
import androidx.compose.material.icons.filled.Archive
import androidx.compose.material.icons.filled.Audiotrack
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Image
import androidx.compose.material.icons.filled.LiveTv
import androidx.compose.material.icons.filled.Movie
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.oneforall.oneforall.ui.Formatters
import java.util.Locale

@Immutable
enum class BrowserAssetCategory(val label: String) {
  ALL("All"),
  VIDEOS("Videos"),
  STREAMS("Streams"),
  IMAGES("Images"),
  DOCS("Docs"),
  ARCHIVES("Archives"),
  AUDIO("Audio"),
}

@Immutable
data class BrowserAssetListUi(
  val items: List<BrowserAssetItemUi> = emptyList(),
)

@Immutable
data class BrowserAssetItemUi(
  val id: String,
  val url: String,
  val canonicalUrl: String,
  val kind: String,
  val mimeType: String,
  val filename: String,
  val sizeBytes: Long,
  val pageUrl: String,
  val source: String,
  val confirmedPlayable: Boolean,
  val headerCount: Int,
  val category: BrowserAssetCategory,
  val thumbnailUrl: String? = null,
) {
  val displayTitle: String
    get() =
      filename.takeIf { it.isNotBlank() }
        ?: url.substringAfterLast('/').substringBefore('?').substringBefore('#').takeIf { it.isNotBlank() }
        ?: BrowserTabManager.extractHostDomain(url).ifBlank { "media_asset" }

  val hostLabel: String
    get() = BrowserTabManager.extractHostDomain(url)

  val extensionBadge: String
    get() {
      val ext = Formatters.splitFilenameAndExtension(displayTitle).second.trimStart('.')
      if (ext.isNotEmpty() && ext.length <= 6) return ext.uppercase(Locale.US)
      return when (category) {
        BrowserAssetCategory.STREAMS -> if (kind == "dash") "DASH" else "HLS"
        BrowserAssetCategory.VIDEOS -> "VID"
        BrowserAssetCategory.AUDIO -> "AUD"
        BrowserAssetCategory.IMAGES -> "IMG"
        BrowserAssetCategory.DOCS -> "DOC"
        BrowserAssetCategory.ARCHIVES -> "ARC"
        BrowserAssetCategory.ALL -> "FILE"
      }
    }
}

fun classifyBrowserAssetCategory(
  kind: String,
  filename: String,
  url: String,
  mimeType: String,
): BrowserAssetCategory {
  val k = kind.lowercase(Locale.US)
  val path = url.lowercase(Locale.US).substringBefore('?').substringBefore('#')
  val nameLower = filename.lowercase(Locale.US)
  val mimeLower = mimeType.lowercase(Locale.US)
  val archiveExts = arrayOf(".zip", ".rar", ".7z", ".tar", ".gz", ".xz", ".bz2", ".iso", ".apk", ".dmg", ".exe")
  if (archiveExts.any { path.endsWith(it) || nameLower.endsWith(it) } ||
    mimeLower.contains("zip") || mimeLower.contains("rar") || mimeLower.contains("7z") ||
    mimeLower.contains("package-archive")
  ) {
    return BrowserAssetCategory.ARCHIVES
  }
  return when (k) {
    "hls", "dash" -> BrowserAssetCategory.STREAMS
    "video" -> BrowserAssetCategory.VIDEOS
    "audio" -> BrowserAssetCategory.AUDIO
    "image" -> BrowserAssetCategory.IMAGES
    "document" -> BrowserAssetCategory.DOCS
    else -> when {
      mimeLower.startsWith("video/") -> BrowserAssetCategory.VIDEOS
      mimeLower.startsWith("audio/") -> BrowserAssetCategory.AUDIO
      mimeLower.startsWith("image/") -> BrowserAssetCategory.IMAGES
      mimeLower.contains("mpegurl") || mimeLower.contains("dash+xml") -> BrowserAssetCategory.STREAMS
      else -> BrowserAssetCategory.DOCS
    }
  }
}

@Composable
fun BrowserBatchAssetsSection(
  assets: BrowserAssetListUi,
  onSingleTapDownload: (String) -> Unit,
  onBatchDownload: (List<String>) -> Unit,
  modifier: Modifier = Modifier,
  torEnabled: Boolean = false,
) {
  val assetItems = assets.items
  var selectMode by remember { mutableStateOf(false) }
  var selectedCategory by remember { mutableStateOf(BrowserAssetCategory.ALL) }
  var selectedIds by remember { mutableStateOf(emptySet<String>()) }

  val filteredAssets =
    remember(assetItems, selectedCategory) {
      if (selectedCategory == BrowserAssetCategory.ALL) {
        assetItems
      } else {
        assetItems.filter { it.category == selectedCategory }
      }
    }

  val availableCategories =
    remember(assetItems) {
      val present = assetItems.mapTo(HashSet()) { it.category }
      BrowserAssetCategory.entries.filter { it == BrowserAssetCategory.ALL || it in present }
    }

  val allFilteredSelected =
    filteredAssets.isNotEmpty() && filteredAssets.all { it.id in selectedIds }

  Column(modifier = modifier.fillMaxWidth()) {
    Row(
      modifier = Modifier.fillMaxWidth(),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.SpaceBetween,
    ) {
      Text(
        text = "${assetItems.size} detected assets",
        style = MaterialTheme.typography.titleSmall,
        fontWeight = FontWeight.SemiBold,
        color = MaterialTheme.colorScheme.onSurface,
      )
      Row(verticalAlignment = Alignment.CenterVertically) {
        if (selectMode && filteredAssets.isNotEmpty()) {
          TextButton(
            onClick = {
              selectedIds =
                if (allFilteredSelected) {
                  selectedIds - filteredAssets.mapTo(HashSet()) { it.id }
                } else {
                  selectedIds + filteredAssets.map { it.id }
                }
            },
            modifier = Modifier.heightIn(min = 48.dp).testTag("batch_select_all_button"),
          ) {
            Text(if (allFilteredSelected) "Deselect All" else "Select All")
          }
        }
        TextButton(
          onClick = {
            selectMode = !selectMode
            if (!selectMode) selectedIds = emptySet()
          },
          modifier = Modifier.heightIn(min = 48.dp).testTag("batch_select_toggle_button"),
        ) {
          Text(if (selectMode) "Done" else "Select")
        }
      }
    }

    if (availableCategories.size > 2) {
      Row(
        modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
      ) {
        availableCategories.forEach { category ->
          val count =
            if (category == BrowserAssetCategory.ALL) assetItems.size
            else assetItems.count { it.category == category }
          FilterChip(
            selected = selectedCategory == category,
            onClick = { selectedCategory = category },
            label = { Text("${category.label} ($count)", maxLines = 1) },
            modifier = Modifier.heightIn(min = 48.dp).testTag("batch_filter_${category.name.lowercase(Locale.US)}"),
          )
        }
      }
      Spacer(modifier = Modifier.height(8.dp))
    }

    LazyColumn(
      modifier = Modifier.fillMaxWidth().heightIn(max = 360.dp).testTag("batch_assets_list"),
      contentPadding = PaddingValues(vertical = 4.dp),
      verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
      items(
        items = filteredAssets,
        key = { it.id },
        contentType = { it.category },
      ) { item ->
        val isChecked = item.id in selectedIds
        BrowserAssetRow(
          item = item,
          selectMode = selectMode,
          isSelected = isChecked,
          torEnabled = torEnabled,
          onClick = {
            if (selectMode) {
              selectedIds = if (isChecked) selectedIds - item.id else selectedIds + item.id
            } else {
              onSingleTapDownload(item.id)
            }
          },
        )
      }
    }

    AnimatedVisibility(
      visible = selectMode && selectedIds.isNotEmpty(),
      enter = fadeIn(),
      exit = fadeOut(),
    ) {
      Button(
        onClick = {
          val toEnqueue = selectedIds.toList()
          selectedIds = emptySet()
          selectMode = false
          onBatchDownload(toEnqueue)
        },
        modifier =
          Modifier.fillMaxWidth()
            .padding(top = 10.dp, bottom = 6.dp)
            .heightIn(min = 52.dp)
            .testTag("batch_download_selected_button"),
        shape = RoundedCornerShape(16.dp),
      ) {
        Icon(
          imageVector = Icons.Filled.Download,
          contentDescription = null,
          modifier = Modifier.size(18.dp),
        )
        Spacer(modifier = Modifier.width(8.dp))
        Text(
          text = "Download Selected (${selectedIds.size})",
          style = MaterialTheme.typography.titleSmall,
          fontWeight = FontWeight.SemiBold,
        )
      }
    }
  }
}

@Composable
private fun BrowserAssetRow(
  item: BrowserAssetItemUi,
  selectMode: Boolean,
  isSelected: Boolean,
  torEnabled: Boolean,
  onClick: () -> Unit,
) {
  val shape = RoundedCornerShape(14.dp)
  val borderColor =
    if (isSelected) MaterialTheme.colorScheme.primary
    else MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.65f)
  val containerColor =
    if (isSelected) MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.35f)
    else MaterialTheme.colorScheme.surfaceContainerLow
  val thumbBitmap = rememberThumbnailBitmap(url = item.thumbnailUrl, torEnabled = torEnabled)

  Surface(
    shape = shape,
    color = containerColor,
    border = BorderStroke(1.dp, borderColor),
    modifier =
      Modifier.fillMaxWidth()
        .heightIn(min = 60.dp)
        .clip(shape)
        .clickable(role = Role.Button, onClick = onClick)
        .testTag("batch_asset_row_${item.id}"),
  ) {
    Row(
      modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
      verticalAlignment = Alignment.CenterVertically,
    ) {
      if (selectMode) {
        Checkbox(
          checked = isSelected,
          onCheckedChange = null,
          modifier = Modifier.padding(end = 8.dp),
        )
      } else {
        Surface(
          shape = RoundedCornerShape(10.dp),
          color = MaterialTheme.colorScheme.secondaryContainer,
          modifier = Modifier.size(40.dp),
        ) {
          if (thumbBitmap != null) {
            Image(
              bitmap = thumbBitmap,
              contentDescription = item.category.label,
              contentScale = ContentScale.Crop,
              modifier = Modifier.size(40.dp).clip(RoundedCornerShape(10.dp)),
            )
          } else {
            Box(contentAlignment = Alignment.Center) {
              Icon(
                imageVector = categoryIcon(item.category),
                contentDescription = item.category.label,
                tint = MaterialTheme.colorScheme.onSecondaryContainer,
                modifier = Modifier.size(20.dp),
              )
            }
          }
        }
        Spacer(modifier = Modifier.width(10.dp))
      }

      Column(modifier = Modifier.weight(1f)) {
        Text(
          text = item.displayTitle,
          style = MaterialTheme.typography.bodyMedium,
          fontWeight = FontWeight.SemiBold,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
        )
        Spacer(modifier = Modifier.height(2.dp))
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
          Text(
            text = item.extensionBadge,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.primary,
            fontWeight = FontWeight.Bold,
          )
          if (item.sizeBytes > 0L) {
            Text(
              text = Formatters.formatMegabytesOrGigabytes(item.sizeBytes),
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
          }
          if (item.hostLabel.isNotBlank()) {
            Text(
              text = item.hostLabel,
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
              maxLines = 1,
              overflow = TextOverflow.Ellipsis,
              modifier = Modifier.weight(1f, fill = false),
            )
          }
          if (item.headerCount > 0) {
            Text(
              text = "${item.headerCount}h",
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.tertiary,
              fontWeight = FontWeight.Medium,
            )
          }
        }
      }

      Spacer(modifier = Modifier.width(8.dp))
      if (!selectMode) {
        if (item.confirmedPlayable) {
          Icon(
            imageVector = Icons.Filled.CheckCircle,
            contentDescription = "Session captured",
            tint = MaterialTheme.colorScheme.primary,
            modifier = Modifier.size(16.dp).padding(end = 2.dp),
          )
        }
        Icon(
          imageVector = Icons.Filled.Download,
          contentDescription = "Download asset",
          tint = MaterialTheme.colorScheme.primary,
          modifier = Modifier.size(20.dp),
        )
      }
    }
  }
}

private fun categoryIcon(category: BrowserAssetCategory): ImageVector =
  when (category) {
    BrowserAssetCategory.VIDEOS -> Icons.Filled.Movie
    BrowserAssetCategory.STREAMS -> Icons.Filled.LiveTv
    BrowserAssetCategory.AUDIO -> Icons.Filled.Audiotrack
    BrowserAssetCategory.IMAGES -> Icons.Filled.Image
    BrowserAssetCategory.ARCHIVES -> Icons.Filled.Archive
    BrowserAssetCategory.DOCS,
    BrowserAssetCategory.ALL -> Icons.AutoMirrored.Filled.InsertDriveFile
  }
