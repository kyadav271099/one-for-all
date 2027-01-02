package com.oneforall.oneforall.ui.downloads

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.webkit.MimeTypeMap
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.InsertDriveFile
import androidx.compose.material.icons.automirrored.filled.OpenInNew
import androidx.compose.material.icons.filled.Bolt
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.VerifiedUser
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import com.oneforall.oneforall.ui.components.FlatProgressBar
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.DownloadTaskDto
import com.oneforall.oneforall.nativebridge.EngineSnapshotDto
import com.oneforall.oneforall.nativebridge.TaskFileEntryDto
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.LiveConnectionSlotUi
import com.oneforall.oneforall.AppExecutors
import com.oneforall.oneforall.ui.LiveTaskStatsUi
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private enum class DetailsTab(val titleRes: Int) {
  DETAILS(R.string.tab_details),
  FILES(R.string.tab_files),
  STATISTICS(R.string.tab_statistics),
}

private const val CT_DETAILS_OVERVIEW = "details_overview_card"
private const val CT_DETAILS_LINK = "details_link_card"
private const val CT_DETAILS_POST_CHECKSUM = "details_post_checksum_card"
private const val CT_DETAILS_DIGESTS = "details_digests_card"
private const val CT_FILE_ROW = "task_file_row"
private const val CT_STATS_CONNECTION = "stats_connection_card"
private const val CT_STATS_INTEGRITY = "stats_integrity_card"
private const val CT_STATS_HEADER = "stats_segments_header"
private const val CT_STATS_EMPTY = "stats_segments_empty"
private const val CT_SEGMENT_ACTIVE = "active_segment_row"
private const val CT_SEGMENT_STATIC = "static_segment_row"

private const val CT_STATS_SPEED_CHART = "stats_speed_chart_card"

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TaskDetailsScreen(
  task: DownloadTaskDto,
  snapshot: EngineSnapshotDto,
  onBack: () -> Unit,
  onPauseResume: (String) -> Unit,
  onSetExpectedChecksum: (taskId: String, algo: String, expectedHex: String) -> Unit = { _, _, _ -> },
  onTriggerVerifyAndRepair: (taskId: String) -> Unit = {},
  liveStatsFlow: StateFlow<LiveTaskStatsUi?>? = null,
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  val tabs = DetailsTab.entries
  val pagerState = rememberPagerState(pageCount = { tabs.size })
  val coroutineScope = rememberCoroutineScope()

  BackHandler(onBack = onBack)

  Column(modifier = modifier.fillMaxSize()) {
    // Compact Top Bar (50.dp + status bar insets)
    Surface(
      color = MaterialTheme.colorScheme.surface,
      tonalElevation = 0.dp,
      modifier = Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.statusBars),
    ) {
      Row(
        modifier =
          Modifier.fillMaxWidth()
            .height(spacing.topBarHeight)
            .padding(horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        IconButton(
          onClick = onBack,
          modifier = Modifier.testTag("details_back_button"),
        ) {
          Icon(
            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
            contentDescription = stringResource(R.string.action_back),
          )
        }
        Text(
          text = task.name.ifBlank { task.url },
          style = MaterialTheme.typography.titleMedium,
          fontWeight = FontWeight.SemiBold,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
          modifier = Modifier.weight(1f),
        )
        if (!task.isCompleted) {
          IconButton(
            onClick = { onPauseResume(task.id) },
            modifier = Modifier.testTag("details_pause_resume_button"),
          ) {
            Icon(
              imageVector = if (task.isActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
              contentDescription =
                stringResource(
                  if (task.isActive) R.string.action_pause else R.string.action_resume
                ),
            )
          }
        }
      }
    }

    // Swipeable 3-tab switcher: Details | Files | Statistics
    PrimaryTabRow(
      selectedTabIndex = pagerState.currentPage,
      containerColor = MaterialTheme.colorScheme.surface,
      modifier = Modifier.fillMaxWidth().testTag("task_details_tab_row"),
    ) {
      tabs.forEachIndexed { index, tab ->
        Tab(
          selected = pagerState.currentPage == index,
          onClick = { coroutineScope.launch { pagerState.animateScrollToPage(index) } },
          modifier = Modifier.height(44.dp).testTag("task_details_tab_${tab.name.lowercase()}"),
          text = {
            Text(
              text = stringResource(tab.titleRes),
              maxLines = 1,
              style = MaterialTheme.typography.labelLarge,
            )
          },
        )
      }
    }

    HorizontalPager(
      state = pagerState,
      modifier = Modifier.fillMaxSize().weight(1f).testTag("task_details_pager"),
    ) { page ->
      when (tabs[page]) {
        DetailsTab.DETAILS ->
          TaskDetailsTabContent(
            task = task,
            onSetExpectedChecksum = onSetExpectedChecksum,
            onTriggerVerifyAndRepair = onTriggerVerifyAndRepair,
          )
        DetailsTab.FILES -> TaskFilesTabContent(task = task)
        DetailsTab.STATISTICS ->
          TaskStatisticsTabContent(
            task = task,
            snapshot = snapshot,
            liveStatsFlow = liveStatsFlow,
          )
      }
    }
  }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TaskDetailsTabContent(
  task: DownloadTaskDto,
  onSetExpectedChecksum: (taskId: String, algo: String, expectedHex: String) -> Unit,
  onTriggerVerifyAndRepair: (taskId: String) -> Unit,
) {
  val context = LocalContext.current
  val spacing = LocalOneForAllSpacing.current
  var showExpectedHashDialog by remember { mutableStateOf(false) }

  val statusText = remember(task.status) { Formatters.formatStatusLabel(task.status) }
  val protocolText = remember(task.protocol) { Formatters.formatProtocolLabel(task.protocol) }
  val sizeText =
    remember(task.downloadedBytes, task.totalBytes) {
      if (task.totalBytes > 0L) {
        "${Formatters.formatBytes(task.downloadedBytes)} / ${Formatters.formatBytes(task.totalBytes)}"
      } else {
        Formatters.formatBytes(task.downloadedBytes)
      }
    }
  val speedText = remember(task.speedBps) { Formatters.formatSpeed(task.speedBps) }
  val durationText = remember(task.durationSecs) { Formatters.formatDuration(task.durationSecs) }
  val createdText =
    remember(task.createdAtEpoch) { Formatters.formatEpochTimestamp(task.createdAtEpoch) }
  val completedAtText =
    remember(task.completedAtEpoch) { Formatters.formatEpochTimestamp(task.completedAtEpoch) }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      item(key = "overview_card", contentType = CT_DETAILS_OVERVIEW) {
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth(),
        ) {
          Column(
            modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
            verticalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            DetailKeyValueRow(
              label = stringResource(R.string.detail_name),
              value = task.name.ifBlank { "—" },
            )
            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
            DetailKeyValueRow(
              label = stringResource(R.string.detail_status),
              value = statusText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_protocol),
              value = protocolText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_size),
              value = sizeText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_speed),
              value = speedText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_duration),
              value = durationText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_created),
              value = createdText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_completed_at),
              value = completedAtText,
            )
            DetailKeyValueRow(
              label = stringResource(R.string.detail_save_path),
              value = task.finalPath.ifBlank { "—" },
            )
            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
            TaskDetailsIntegrityRows(task = task)
          }
        }
      }

      // Download Link card with copy action
      item(key = "download_link_card", contentType = CT_DETAILS_LINK) {
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth(),
        ) {
          Row(
            modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Column(modifier = Modifier.weight(1f)) {
              Text(
                text = stringResource(R.string.detail_download_link),
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.primary,
              )
              Spacer(modifier = Modifier.height(4.dp))
              Text(
                text = task.url,
                style = MaterialTheme.typography.bodySmall,
                fontFamily = FontFamily.Monospace,
                maxLines = 4,
                overflow = TextOverflow.Ellipsis,
              )
            }
            IconButton(
              onClick = { copyTextToClipboard(context, "Download Link", task.url) },
              modifier = Modifier.testTag("details_copy_link_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.ContentCopy,
                contentDescription = stringResource(R.string.action_copy_link),
              )
            }
          }
        }
      }

      // Post-Download Checksum & Auto-Repair Card (pure presentation over Rust PostChecksumReport)
      item(key = "post_checksum_card", contentType = CT_DETAILS_POST_CHECKSUM) {
        PostDownloadChecksumRepairCard(
          task = task,
          context = context,
          onOpenExpectedHashDialog = { showExpectedHashDialog = true },
          onTriggerVerifyAndRepair = { onTriggerVerifyAndRepair(task.id) },
        )
      }

      // All Computed Digests (BLAKE3, CRC32C, CRC32, MD5, SHA-1, SHA-256, SHA-512)
      item(key = "computed_digests_card", contentType = CT_DETAILS_DIGESTS) {
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth().testTag("details_checksums_card"),
        ) {
          Column(
            modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
            verticalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            Text(
              text = stringResource(R.string.section_all_computed_digests),
              style = MaterialTheme.typography.titleSmall,
              fontWeight = FontWeight.SemiBold,
            )
            ChecksumRow(context = context, label = "BLAKE3", value = task.computedChecksums.blake3)
            ChecksumRow(context = context, label = "CRC32C", value = task.computedChecksums.crc32c)
            ChecksumRow(context = context, label = "CRC32", value = task.computedChecksums.crc32)
            ChecksumRow(context = context, label = "MD5", value = task.computedChecksums.md5)
            ChecksumRow(context = context, label = "SHA-1", value = task.computedChecksums.sha1)
            ChecksumRow(context = context, label = "SHA-256", value = task.computedChecksums.sha256)
            if (!task.computedChecksums.sha512.isNullOrBlank()) {
              ChecksumRow(context = context, label = "SHA-512", value = task.computedChecksums.sha512)
            }
          }
        }
      }
    }
  }

  if (showExpectedHashDialog) {
    SetExpectedChecksumDialog(
      context = context,
      initialValue = task.expectedChecksum.orEmpty(),
      onDismiss = { showExpectedHashDialog = false },
      onConfirm = { rawInput ->
        onSetExpectedChecksum(task.id, "auto", rawInput)
        showExpectedHashDialog = false
      },
    )
  }
}

@Composable
private fun PostDownloadChecksumRepairCard(
  task: DownloadTaskDto,
  context: Context,
  onOpenExpectedHashDialog: () -> Unit,
  onTriggerVerifyAndRepair: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current
  val report = task.postChecksumReport

  val primaryComputedHash =
    remember(report?.computedHash, task.computedChecksums) {
      report?.computedHash?.takeIf { it.isNotBlank() }
        ?: task.computedChecksums.blake3
        ?: task.computedChecksums.sha256
        ?: task.computedChecksums.crc32c
        ?: task.computedChecksums.sha512
        ?: task.computedChecksums.sha1
        ?: task.computedChecksums.md5
        ?: task.computedChecksums.crc32
    }

  val primaryAlgoLabel =
    remember(
      report?.algorithmUsed,
      report?.zeroReread,
      task.integrity.zeroRereadCrc32cVerified,
      task.computedChecksums.blake3,
      task.expectedChecksumAlgo,
    ) {
      if (report != null) {
        Formatters.formatChecksumAlgorithmLabel(report.algorithmUsed, report.zeroReread)
      } else if (task.integrity.zeroRereadCrc32cVerified) {
        Formatters.formatChecksumAlgorithmLabel("crc32c", zeroReread = true)
      } else if (!task.computedChecksums.blake3.isNullOrBlank()) {
        Formatters.formatChecksumAlgorithmLabel("blake3", zeroReread = false)
      } else {
        Formatters.formatChecksumAlgorithmLabel(task.expectedChecksumAlgo, zeroReread = false)
      }
    }

  val expectedHash =
    report?.expectedHash?.takeIf { it.isNotBlank() }
      ?: task.expectedChecksum?.takeIf { it.isNotBlank() }

  val canTriggerVerify = !task.isActive && (task.isCompleted || task.isFailed)

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = Modifier.fillMaxWidth().testTag("details_post_checksum_repair_card"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
      ) {
        Row(
          verticalAlignment = Alignment.CenterVertically,
          modifier = Modifier.weight(1f).padding(end = 8.dp),
        ) {
          Icon(
            imageVector = Icons.Filled.VerifiedUser,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.tertiary,
            modifier = Modifier.size(18.dp),
          )
          Spacer(modifier = Modifier.width(6.dp))
          Text(
            text = stringResource(R.string.section_post_checksum_repair),
            style = MaterialTheme.typography.titleSmall,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
          )
        }
        ChecksumVerificationBadge(task = task)
      }

      HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

      DetailKeyValueRow(
        label = stringResource(R.string.post_checksum_algo_label),
        value = primaryAlgoLabel,
      )

      if (report != null && (report.verificationTimeMs > 0L || report.zeroReread || report.throughputMbps > 0.0)) {
        val speedSummary =
          remember(report.verificationTimeMs, report.throughputMbps, report.zeroReread) {
            Formatters.formatVerificationSpeedSummary(
              timeMs = report.verificationTimeMs,
              throughputMbps = report.throughputMbps,
              zeroReread = report.zeroReread,
            )
          }
        DetailKeyValueRow(
          label = stringResource(R.string.post_checksum_speed_label),
          value = speedSummary,
        )
      }

      // Computed hash with one-tap Copy Hash button
      Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
          text = stringResource(R.string.post_checksum_computed_label),
          style = MaterialTheme.typography.labelMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Surface(
          shape = MaterialTheme.shapes.small,
          color = MaterialTheme.colorScheme.surfaceContainerHigh,
          modifier = Modifier.fillMaxWidth(),
        ) {
          Row(
            modifier = Modifier.fillMaxWidth().padding(start = 10.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
          ) {
            Text(
              text = primaryComputedHash ?: stringResource(R.string.checksum_pending),
              style = MaterialTheme.typography.labelSmall,
              fontFamily = FontFamily.Monospace,
              maxLines = 2,
              overflow = TextOverflow.Ellipsis,
              modifier = Modifier.weight(1f),
            )
            if (!primaryComputedHash.isNullOrBlank()) {
              TextButton(
                onClick = { copyTextToClipboard(context, primaryAlgoLabel, primaryComputedHash) },
                modifier = Modifier.testTag("details_copy_computed_hash_button"),
              ) {
                Icon(
                  imageVector = Icons.Filled.ContentCopy,
                  contentDescription = null,
                  modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(4.dp))
                Text(stringResource(R.string.action_copy_hash))
              }
            }
          }
        }
      }

      // Expected hash display OR compact "Paste Expected Hash to Verify" button
      Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
          text = stringResource(R.string.post_checksum_expected_label),
          style = MaterialTheme.typography.labelMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (expectedHash != null) {
          Surface(
            shape = MaterialTheme.shapes.small,
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
            modifier = Modifier.fillMaxWidth(),
          ) {
            Row(
              modifier = Modifier.fillMaxWidth().padding(start = 10.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
              verticalAlignment = Alignment.CenterVertically,
            ) {
              Text(
                text = expectedHash,
                style = MaterialTheme.typography.labelSmall,
                fontFamily = FontFamily.Monospace,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
              )
              IconButton(
                onClick = onOpenExpectedHashDialog,
                modifier = Modifier.testTag("details_edit_expected_hash_button"),
              ) {
                Icon(
                  imageVector = Icons.Filled.Edit,
                  contentDescription = stringResource(R.string.action_edit_expected_hash),
                  modifier = Modifier.size(18.dp),
                )
              }
            }
          }
        } else {
          FilledTonalButton(
            onClick = onOpenExpectedHashDialog,
            modifier = Modifier.fillMaxWidth().testTag("details_paste_expected_hash_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.ContentPaste,
              contentDescription = null,
              modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(stringResource(R.string.action_paste_expected_hash))
          }
        }
      }

      // Auto-Repair telemetry badge & detail message
      if (report != null && (report.repairedBytes > 0L || report.repairAttempts > 0 || !report.detailMessage.isNullOrBlank())) {
        val isError = report.status == "mismatch" || report.status == "repair_failed"
        val isRepaired = report.status == "repaired_and_verified"
        val bannerBg =
          when {
            isError -> MaterialTheme.colorScheme.errorContainer
            isRepaired -> MaterialTheme.colorScheme.tertiaryContainer
            else -> MaterialTheme.colorScheme.secondaryContainer
          }
        val bannerFg =
          when {
            isError -> MaterialTheme.colorScheme.onErrorContainer
            isRepaired -> MaterialTheme.colorScheme.onTertiaryContainer
            else -> MaterialTheme.colorScheme.onSecondaryContainer
          }
        val repairHeadline =
          remember(report.status, report.repairedBytes, report.repairAttempts, report.repairStageUsed, report.detailMessage) {
            when {
              isRepaired -> {
                val repairedStr = Formatters.formatBytes(report.repairedBytes)
                val stageStr = Formatters.formatRepairStageLabel(report.repairStageUsed)
                "Auto-Repaired $repairedStr ($stageStr) · Verified ✓"
              }
              report.repairAttempts > 0 && isError ->
                "Auto-Repair attempted (${report.repairAttempts}×) · ${Formatters.formatRepairStageLabel(report.repairStageUsed)}"
              else -> report.detailMessage.orEmpty()
            }
          }

        if (repairHeadline.isNotBlank()) {
          Surface(
            shape = MaterialTheme.shapes.small,
            color = bannerBg,
            modifier = Modifier.fillMaxWidth().testTag("details_auto_repair_status_banner"),
          ) {
            Row(
              modifier = Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 8.dp),
              verticalAlignment = Alignment.CenterVertically,
              horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
              Icon(
                imageVector = Icons.Filled.Build,
                contentDescription = null,
                tint = bannerFg,
                modifier = Modifier.size(16.dp),
              )
              Column(modifier = Modifier.weight(1f)) {
                Text(
                  text = repairHeadline,
                  style = MaterialTheme.typography.labelMedium,
                  fontWeight = FontWeight.SemiBold,
                  color = bannerFg,
                )
                if (report.detailMessage != null && report.detailMessage != repairHeadline) {
                  Text(
                    text = report.detailMessage,
                    style = MaterialTheme.typography.labelSmall,
                    color = bannerFg,
                  )
                }
              }
            }
          }
        }
      }

      // Manual Verify / Auto-Repair button calling nativeTriggerChecksumVerifyAndRepair
      OutlinedButton(
        onClick = onTriggerVerifyAndRepair,
        enabled = canTriggerVerify,
        modifier = Modifier.fillMaxWidth().testTag("details_trigger_verify_repair_button"),
      ) {
        Icon(
          imageVector = Icons.Filled.Refresh,
          contentDescription = null,
          modifier = Modifier.size(18.dp),
        )
        Spacer(modifier = Modifier.width(8.dp))
        Text(stringResource(R.string.action_verify_auto_repair))
      }
    }
  }
}

@Composable
private fun SetExpectedChecksumDialog(
  context: Context,
  initialValue: String,
  onDismiss: () -> Unit,
  onConfirm: (String) -> Unit,
) {
  var hashInput by remember { mutableStateOf(initialValue) }
  val detectedHint = remember(hashInput) { Formatters.hintChecksumFormatLabel(hashInput) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(stringResource(R.string.dialog_expected_hash_title)) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
          value = hashInput,
          onValueChange = { hashInput = it },
          label = { Text(stringResource(R.string.post_checksum_expected_label)) },
          placeholder = { Text(stringResource(R.string.field_checksum_placeholder)) },
          textStyle = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
          maxLines = 3,
          trailingIcon = {
            IconButton(
              onClick = {
                val cm =
                  context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                val clipText = cm?.primaryClip?.getItemAt(0)?.coerceToText(context)?.toString()
                if (!clipText.isNullOrBlank()) {
                  hashInput = clipText.trim()
                }
              },
              modifier = Modifier.testTag("expected_hash_dialog_paste_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.ContentPaste,
                contentDescription = stringResource(R.string.action_paste_expected_hash),
              )
            }
          },
          modifier = Modifier.fillMaxWidth().testTag("expected_hash_dialog_input"),
        )
        if (detectedHint != null) {
          IntegrityBadge(
            label = detectedHint,
            containerColor = MaterialTheme.colorScheme.secondaryContainer,
            contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
          )
        }
        Text(
          text = stringResource(R.string.field_checksum_helper),
          style = MaterialTheme.typography.labelSmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }
    },
    confirmButton = {
      Button(
        onClick = { onConfirm(hashInput.trim()) },
        enabled = hashInput.isNotBlank(),
        modifier = Modifier.testTag("expected_hash_dialog_confirm"),
      ) {
        Text(stringResource(R.string.dialog_expected_hash_confirm))
      }
    },
    dismissButton = {
      TextButton(onClick = onDismiss) {
        Text(stringResource(R.string.action_cancel))
      }
    },
  )
}

@Composable
private fun TaskDetailsIntegrityRows(task: DownloadTaskDto) {
  val integrity = task.integrity
  val protocolBadge =
    remember(integrity.tierId, integrity.activeProtocolName) {
      Formatters.formatNegotiatedProtocolBadge(integrity.tierId, integrity.activeProtocolName)
    }

  Row(
    modifier = Modifier.fillMaxWidth().testTag("details_integrity_protocol_row"),
    horizontalArrangement = Arrangement.SpaceBetween,
    verticalAlignment = Alignment.CenterVertically,
  ) {
    Text(
      text = stringResource(R.string.detail_integrity_protocol),
      style = MaterialTheme.typography.bodySmall,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
      modifier = Modifier.padding(end = 8.dp),
    )
    IntegrityBadge(
      label = protocolBadge,
      containerColor = MaterialTheme.colorScheme.primaryContainer,
      contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
    )
  }

  Row(
    modifier = Modifier.fillMaxWidth().testTag("details_etag_guard_row"),
    horizontalArrangement = Arrangement.SpaceBetween,
    verticalAlignment = Alignment.CenterVertically,
  ) {
    Text(
      text = stringResource(R.string.detail_etag_guard),
      style = MaterialTheme.typography.bodySmall,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
      modifier = Modifier.padding(end = 8.dp),
    )
    when {
      integrity.versionChangeDetected ->
        IntegrityBadge(
          label = stringResource(R.string.etag_guard_version_changed),
          containerColor = MaterialTheme.colorScheme.errorContainer,
          contentColor = MaterialTheme.colorScheme.onErrorContainer,
        )
      integrity.etagGuardActive ->
        IntegrityBadge(
          label = stringResource(R.string.etag_guard_active),
          containerColor = MaterialTheme.colorScheme.secondaryContainer,
          contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        )
      else ->
        IntegrityBadge(
          label = stringResource(R.string.etag_guard_inactive),
          containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
          contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
  }

  Row(
    modifier = Modifier.fillMaxWidth().testTag("details_checksum_result_row"),
    horizontalArrangement = Arrangement.SpaceBetween,
    verticalAlignment = Alignment.CenterVertically,
  ) {
    Text(
      text = stringResource(R.string.detail_checksum_result),
      style = MaterialTheme.typography.bodySmall,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
      modifier = Modifier.padding(end = 8.dp),
    )
    ChecksumVerificationBadge(task = task)
  }
}

/**
 * Pure presentation badge mapping Rust verification status snapshots (zero hashing in Kotlin).
 */
@Composable
private fun ChecksumVerificationBadge(task: DownloadTaskDto) {
  val report = task.postChecksumReport
  val hasChecksumMismatch =
    report?.status == "mismatch" ||
      (task.isFailed && task.errorMessage?.contains("checksum", ignoreCase = true) == true)
  val hasAnyComputed =
    !task.computedChecksums.blake3.isNullOrBlank() ||
      !task.computedChecksums.crc32c.isNullOrBlank() ||
      !task.computedChecksums.sha256.isNullOrBlank() ||
      !task.computedChecksums.sha512.isNullOrBlank() ||
      !task.computedChecksums.sha1.isNullOrBlank() ||
      !task.computedChecksums.md5.isNullOrBlank() ||
      !task.computedChecksums.crc32.isNullOrBlank()

  when {
    task.status == "verifying" ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_verifying),
        containerColor = MaterialTheme.colorScheme.primaryContainer,
        contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
      )
    report?.status == "repaired_and_verified" ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_repaired),
        containerColor = MaterialTheme.colorScheme.tertiaryContainer,
        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
      )
    report?.status == "repair_failed" ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_repair_failed),
        containerColor = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
      )
    hasChecksumMismatch ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_mismatch),
        containerColor = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
      )
    (report?.status == "verified" && report.zeroReread) ||
      (task.isCompleted && task.integrity.zeroRereadCrc32cVerified) ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_zero_reread),
        containerColor = MaterialTheme.colorScheme.tertiaryContainer,
        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
      )
    report?.status == "verified" || (task.isCompleted && hasAnyComputed) ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_verified),
        containerColor = MaterialTheme.colorScheme.tertiaryContainer,
        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
      )
    else ->
      IntegrityBadge(
        label = stringResource(R.string.checksum_result_pending),
        containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
      )
  }
}

@Composable
private fun IntegrityBadge(
  label: String,
  containerColor: androidx.compose.ui.graphics.Color,
  contentColor: androidx.compose.ui.graphics.Color,
) {
  Surface(
    shape = MaterialTheme.shapes.extraSmall,
    color = containerColor,
  ) {
    Text(
      text = label,
      style = MaterialTheme.typography.labelSmall,
      color = contentColor,
      maxLines = 1,
      overflow = TextOverflow.Ellipsis,
      modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
    )
  }
}

@Composable
private fun TelemetryMetricTile(
  label: String,
  value: String,
  modifier: Modifier = Modifier,
) {
  Surface(
    shape = MaterialTheme.shapes.small,
    color = MaterialTheme.colorScheme.surfaceContainerHigh,
    modifier = modifier,
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 8.dp),
      verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
      Text(
        text = label,
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
      )
      Text(
        text = value,
        style = MaterialTheme.typography.labelLarge,
        fontWeight = FontWeight.SemiBold,
        color = MaterialTheme.colorScheme.onSurface,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
      )
    }
  }
}

@Composable
private fun DetailKeyValueRow(label: String, value: String) {
  Row(
    modifier = Modifier.fillMaxWidth(),
    horizontalArrangement = Arrangement.SpaceBetween,
    verticalAlignment = Alignment.Top,
  ) {
    Text(
      text = label,
      style = MaterialTheme.typography.bodySmall,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
      modifier = Modifier.padding(end = 12.dp),
    )
    Text(
      text = value,
      style = MaterialTheme.typography.bodySmall,
      fontWeight = FontWeight.Medium,
      maxLines = 2,
      overflow = TextOverflow.Ellipsis,
    )
  }
}

@Composable
private fun ChecksumRow(context: Context, label: String, value: String?) {
  val pendingText = stringResource(R.string.checksum_pending)
  Row(
    modifier = Modifier.fillMaxWidth(),
    verticalAlignment = Alignment.CenterVertically,
  ) {
    Text(
      text = label,
      style = MaterialTheme.typography.labelMedium,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
      modifier = Modifier.width(68.dp),
    )
    Text(
      text = value ?: pendingText,
      style = MaterialTheme.typography.labelSmall,
      fontFamily = FontFamily.Monospace,
      maxLines = 1,
      overflow = TextOverflow.Ellipsis,
      modifier = Modifier.weight(1f),
    )
    if (!value.isNullOrBlank()) {
      IconButton(
        onClick = { copyTextToClipboard(context, label, value) },
      ) {
        Icon(
          imageVector = Icons.Filled.ContentCopy,
          contentDescription = stringResource(R.string.action_copy_link),
          modifier = Modifier.size(16.dp),
        )
      }
    }
  }
}

@Composable
private fun TaskFilesTabContent(task: DownloadTaskDto) {
  val context = LocalContext.current
  val spacing = LocalOneForAllSpacing.current
  val coroutineScope = rememberCoroutineScope()

  val displayFiles =
    remember(task.files, task.finalPath, task.name, task.totalBytes, task.downloadedBytes) {
      if (task.files.isNotEmpty()) {
        task.files
      } else if (task.finalPath.isNotBlank()) {
        listOf(
          TaskFileEntryDto(
            index = 0,
            relativePath = task.name.ifBlank { File(task.finalPath).name },
            sizeBytes = task.totalBytes,
            downloadedBytes = task.downloadedBytes,
            selected = true,
          )
        )
      } else {
        emptyList()
      }
    }

  if (displayFiles.isEmpty()) {
    Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
      Text(
        text = stringResource(R.string.files_empty),
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
      )
    }
    return
  }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      items(
        items = displayFiles,
        key = { "${it.index}_${it.relativePath}" },
        contentType = { CT_FILE_ROW },
      ) { entry ->
        val fileSizeText =
          remember(entry.downloadedBytes, entry.sizeBytes) {
            "${Formatters.formatBytes(entry.downloadedBytes)} / ${Formatters.formatBytes(entry.sizeBytes)}"
          }
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier =
            Modifier.fillMaxWidth()
              .testTag("task_file_row_${entry.index}")
              .clickable { openTaskFile(coroutineScope, context, task, entry) },
        ) {
          Column(modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
              Icon(
                imageVector = Icons.AutoMirrored.Filled.InsertDriveFile,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(22.dp),
              )
              Spacer(modifier = Modifier.width(10.dp))
              Column(modifier = Modifier.weight(1f)) {
                Text(
                  text = entry.relativePath,
                  style = MaterialTheme.typography.bodyMedium,
                  fontWeight = FontWeight.Medium,
                  maxLines = 2,
                  overflow = TextOverflow.Ellipsis,
                )
                Text(
                  text = fileSizeText,
                  style = MaterialTheme.typography.labelSmall,
                  color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
              }
              Icon(
                imageVector = Icons.AutoMirrored.Filled.OpenInNew,
                contentDescription = stringResource(R.string.action_open_file),
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.size(18.dp),
              )
            }
            Spacer(modifier = Modifier.height(6.dp))
            FlatProgressBar(
              progress = { entry.progressFraction },
              modifier = Modifier.fillMaxWidth(),
            )
          }
        }
      }
    }
  }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class, ExperimentalLayoutApi::class)
@Composable
private fun TaskStatisticsTabContent(
  task: DownloadTaskDto,
  snapshot: EngineSnapshotDto,
  liveStatsFlow: StateFlow<LiveTaskStatsUi?>?,
) {
  val spacing = LocalOneForAllSpacing.current
  val rawLiveStats =
    if (liveStatsFlow != null) {
      val collected by liveStatsFlow.collectAsStateWithLifecycle()
      collected?.takeIf { it.taskId == task.id }
    } else {
      null
    }

  // Merge live 250ms Rust telemetry over the summary snapshot so stats NEVER freeze stale.
  val liveConnections =
    remember(rawLiveStats, task.segments) {
      rawLiveStats?.connections
        ?: task.segments.sortedBy { it.connectionIndex }.map { s ->
          LiveConnectionSlotUi(
            connectionIndex = s.connectionIndex,
            startByte = s.startByte,
            currentByte = s.startByte + s.downloadedBytes,
            endByte = s.endByte,
            downloadedBytes = s.downloadedBytes,
            cumulativeDownloadedBytes = s.downloadedBytes,
            speedBps = s.speedBps,
            status = s.status,
            retryCount = s.retryCount,
            lastError = s.lastError,
          )
        }
    }
  val displayDownloaded = rawLiveStats?.downloadedBytes ?: task.downloadedBytes
  val displayTotal = rawLiveStats?.totalBytes ?: task.totalBytes
  val displaySpeedBps = rawLiveStats?.speedBps ?: task.speedBps
  val displayAvgSpeedBps = rawLiveStats?.avgSpeedBps ?: 0L
  val displayEtaSeconds = rawLiveStats?.etaSeconds ?: task.etaSeconds
  val displayIsActive = rawLiveStats?.isActive ?: task.isActive
  val displayProgress =
    if (displayTotal > 0L) {
      (displayDownloaded.toDouble() / displayTotal.toDouble()).toFloat().coerceIn(0f, 1f)
    } else {
      0f
    }
  val displayTargetConns = rawLiveStats?.targetConnections ?: task.maxConnections.coerceAtLeast(1)
  val activeSegmentCount =
    rawLiveStats?.activeConnections
      ?: liveConnections.count {
        it.status == "active" || it.status == "connecting" || it.status == "retrying"
      }
  val speedHistory = rawLiveStats?.speedHistoryBps ?: emptyList()

  val speedText = remember(displaySpeedBps) { Formatters.formatSpeed(displaySpeedBps) }
  val avgSpeedText = remember(displayAvgSpeedBps) { Formatters.formatSpeed(displayAvgSpeedBps) }
  val etaText =
    remember(displayEtaSeconds, displayIsActive) {
      if (displayIsActive && displayEtaSeconds != null && displayEtaSeconds >= 0L) {
        Formatters.formatDuration(displayEtaSeconds)
      } else {
        "—"
      }
    }
  val downloadedLabel = remember(displayDownloaded) { Formatters.formatBytes(displayDownloaded) }
  val totalLabel =
    remember(displayTotal) {
      if (displayTotal > 0L) Formatters.formatBytes(displayTotal) else "—"
    }
  val progressPercent =
    remember(displayProgress, displayTotal) {
      if (displayTotal > 0L) "${(displayProgress * 100f).toInt()}%" else "—"
    }
  val integrity = task.integrity
  val protocolBadge =
    remember(integrity.tierId, integrity.activeProtocolName) {
      Formatters.formatNegotiatedProtocolBadge(integrity.tierId, integrity.activeProtocolName)
    }
  val blockSizeLabel =
    remember(integrity.repairUnitBytes) {
      Formatters.formatBinaryBlockSize(integrity.repairUnitBytes)
    }
  val savedLabel =
    remember(integrity.bytesSavedByPinpointRepair) {
      Formatters.formatBytes(integrity.bytesSavedByPinpointRepair)
    }

  Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    LazyColumn(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
      contentPadding = PaddingValues(spacing.screenHorizontal),
      verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
    ) {
      // Real-time Connection Status & Live Overall Progress card
      item(key = "connection_status_card", contentType = CT_STATS_CONNECTION) {
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth().testTag("stats_connection_status_card"),
        ) {
          Column(
            modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
            verticalArrangement = Arrangement.spacedBy(10.dp),
          ) {
            Row(
              modifier = Modifier.fillMaxWidth(),
              horizontalArrangement = Arrangement.SpaceBetween,
              verticalAlignment = Alignment.CenterVertically,
            ) {
              Text(
                text =
                  stringResource(
                    if (displayIsActive) R.string.stats_connection_status
                    else R.string.stats_overall_summary
                  ),
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.SemiBold,
              )
              Text(
                text = speedText,
                style = MaterialTheme.typography.labelLarge,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.primary,
              )
            }

            FlatProgressBar(
              progress = { displayProgress },
              modifier = Modifier.fillMaxWidth().testTag("stats_overall_progress"),
            )

            Row(
              modifier = Modifier.fillMaxWidth(),
              horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
              TelemetryMetricTile(
                label = stringResource(R.string.stats_downloaded_total),
                value = "$downloadedLabel / $totalLabel",
                modifier = Modifier.weight(1.3f).testTag("stats_downloaded_tile"),
              )
              TelemetryMetricTile(
                label = stringResource(R.string.stats_progress),
                value = progressPercent,
                modifier = Modifier.weight(0.7f).testTag("stats_progress_tile"),
              )
            }

            Row(
              modifier = Modifier.fillMaxWidth(),
              horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
              TelemetryMetricTile(
                label = stringResource(R.string.stats_avg_speed),
                value = avgSpeedText,
                modifier = Modifier.weight(1f).testTag("stats_avg_speed_tile"),
              )
              TelemetryMetricTile(
                label = stringResource(R.string.stats_eta),
                value = etaText,
                modifier = Modifier.weight(1f).testTag("stats_eta_tile"),
              )
            }

            FlowRow(
              horizontalArrangement = Arrangement.spacedBy(8.dp),
              verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
              if (snapshot.torSocks5hEnabled) {
                TransportBadge(
                  label = stringResource(R.string.stats_orbot_badge),
                  icon = Icons.Filled.Security,
                  containerColor = MaterialTheme.colorScheme.secondaryContainer,
                  contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                )
              } else if (snapshot.quicEnabled) {
                TransportBadge(
                  label = stringResource(R.string.stats_quic_badge),
                  icon = Icons.Filled.Bolt,
                  containerColor = MaterialTheme.colorScheme.primaryContainer,
                  contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
                )
              } else {
                TransportBadge(
                  label = stringResource(R.string.stats_direct_badge),
                  icon = Icons.Filled.Bolt,
                  containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                  contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                )
              }

              Surface(
                shape = MaterialTheme.shapes.extraSmall,
                color = MaterialTheme.colorScheme.tertiaryContainer,
              ) {
                Text(
                  text =
                    "${stringResource(R.string.stats_active_connections)}: $activeSegmentCount / $displayTargetConns",
                  style = MaterialTheme.typography.labelMedium,
                  color = MaterialTheme.colorScheme.onTertiaryContainer,
                  modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
                )
              }
            }
          }
        }
      }

      // Live speed history Canvas sparkline/area chart (shown when active or history exists)
      if (displayIsActive || speedHistory.isNotEmpty()) {
        item(key = "speed_history_chart", contentType = CT_STATS_SPEED_CHART) {
          LiveSpeedSparklineCard(
            samples = speedHistory,
            currentSpeedBps = displaySpeedBps,
          )
        }
      }

      // Compact Integrity & Auto-Repair Telemetry card
      item(key = "integrity_telemetry_card", contentType = CT_STATS_INTEGRITY) {
        Card(
          shape = MaterialTheme.shapes.medium,
          colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
          modifier = Modifier.fillMaxWidth().testTag("stats_integrity_telemetry_card"),
        ) {
          Column(
            modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
            verticalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            Row(
              modifier = Modifier.fillMaxWidth(),
              horizontalArrangement = Arrangement.SpaceBetween,
              verticalAlignment = Alignment.CenterVertically,
            ) {
              Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(
                  imageVector = Icons.Filled.VerifiedUser,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.primary,
                  modifier = Modifier.size(18.dp),
                )
                Spacer(modifier = Modifier.width(6.dp))
                Text(
                  text = stringResource(R.string.section_integrity_telemetry),
                  style = MaterialTheme.typography.titleSmall,
                  fontWeight = FontWeight.SemiBold,
                )
              }
              IntegrityBadge(
                label = blockSizeLabel,
                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
              )
            }

            FlowRow(
              horizontalArrangement = Arrangement.spacedBy(6.dp),
              verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
              IntegrityBadge(
                label = protocolBadge,
                containerColor = MaterialTheme.colorScheme.primaryContainer,
                contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
              )
              if (integrity.etagGuardActive) {
                IntegrityBadge(
                  label = stringResource(R.string.integrity_etag_guard_badge),
                  containerColor = MaterialTheme.colorScheme.secondaryContainer,
                  contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                )
              }
              if (integrity.zeroRereadCrc32cVerified) {
                IntegrityBadge(
                  label = stringResource(R.string.integrity_zero_reread_badge),
                  containerColor = MaterialTheme.colorScheme.tertiaryContainer,
                  contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
                )
              }
              if (integrity.versionChangeDetected) {
                IntegrityBadge(
                  label = stringResource(R.string.integrity_version_changed_badge),
                  containerColor = MaterialTheme.colorScheme.errorContainer,
                  contentColor = MaterialTheme.colorScheme.onErrorContainer,
                )
              }
            }

            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

            Row(
              modifier = Modifier.fillMaxWidth(),
              horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
              TelemetryMetricTile(
                label = stringResource(R.string.integrity_verified_blocks),
                value = integrity.verifiedBlocks.toString(),
                modifier = Modifier.weight(1f).testTag("stats_verified_blocks_tile"),
              )
              TelemetryMetricTile(
                label = stringResource(R.string.integrity_repaired_blocks),
                value = "${integrity.repairedBlocks} · $savedLabel",
                modifier = Modifier.weight(1f).testTag("stats_repaired_blocks_tile"),
              )
            }

            if (!integrity.activeMirrorUrl.isNullOrBlank()) {
              DetailKeyValueRow(
                label = stringResource(R.string.integrity_active_mirror),
                value = integrity.activeMirrorUrl,
              )
            }
          }
        }
      }

      item(key = "segments_header", contentType = CT_STATS_HEADER) {
        Text(
          text = stringResource(R.string.stats_segments_title, liveConnections.size),
          style = MaterialTheme.typography.titleSmall,
          fontWeight = FontWeight.SemiBold,
          modifier = Modifier.padding(top = 4.dp),
        )
      }

      if (liveConnections.isEmpty()) {
        item(key = "empty_segments", contentType = CT_STATS_EMPTY) {
          Text(
            text = stringResource(R.string.stats_no_segments),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
        }
      } else {
        // Live list of ALL 0..N connections with individual byte-range progress bars,
        // state pills, retries, and exact MB/GB + speed telemetry.
        items(
          items = liveConnections,
          key = { it.connectionIndex },
          contentType = {
            if (it.status == "active" || it.status == "connecting" || it.status == "retrying") {
              CT_SEGMENT_ACTIVE
            } else {
              CT_SEGMENT_STATIC
            }
          },
        ) { segment ->
          SegmentProgressRow(segment = segment)
        }
      }
    }
  }
}

@Composable
private fun LiveSpeedSparklineCard(
  samples: List<Long>,
  currentSpeedBps: Long,
) {
  val spacing = LocalOneForAllSpacing.current
  val lineColor = MaterialTheme.colorScheme.primary
  val fillColor = lineColor.copy(alpha = 0.16f)
  val gridColor = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.45f)
  val peakBps = remember(samples, currentSpeedBps) {
    maxOf(samples.maxOrNull() ?: 0L, currentSpeedBps)
  }
  val peakLabel = remember(peakBps) { Formatters.formatSpeed(peakBps) }

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = Modifier.fillMaxWidth().testTag("stats_speed_chart_card"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding),
      verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Text(
          text = stringResource(R.string.stats_speed_graph_title),
          style = MaterialTheme.typography.titleSmall,
          fontWeight = FontWeight.SemiBold,
        )
        Text(
          text = stringResource(R.string.stats_peak_speed, peakLabel),
          style = MaterialTheme.typography.labelMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }

      val linePath = remember { Path() }
      val fillPath = remember { Path() }
      Canvas(
        modifier = Modifier.fillMaxWidth().height(76.dp).testTag("stats_speed_sparkline_canvas"),
      ) {
        val w = size.width
        val h = size.height
        val midY = h * 0.5f
        drawLine(
          color = gridColor,
          start = Offset(0f, midY),
          end = Offset(w, midY),
          strokeWidth = 1.dp.toPx(),
        )
        drawLine(
          color = gridColor,
          start = Offset(0f, h),
          end = Offset(w, h),
          strokeWidth = 1.dp.toPx(),
        )
        val plotSamples =
          when {
            samples.size >= 2 -> samples
            samples.size == 1 -> listOf(samples[0], currentSpeedBps)
            else -> listOf(0L, currentSpeedBps)
          }
        val maxVal = (plotSamples.maxOrNull() ?: 0L).coerceAtLeast(1L).toFloat()
        val padTop = 4.dp.toPx()
        val usableH = (h - padTop - 2.dp.toPx()).coerceAtLeast(1f)
        val stepX = w / (plotSamples.size - 1).coerceAtLeast(1)

        linePath.reset()
        fillPath.reset()
        plotSamples.forEachIndexed { idx, value ->
          val x = idx * stepX
          val y = padTop + usableH * (1f - (value.toFloat() / maxVal).coerceIn(0f, 1f))
          if (idx == 0) {
            linePath.moveTo(x, y)
            fillPath.moveTo(x, h)
            fillPath.lineTo(x, y)
          } else {
            linePath.lineTo(x, y)
            fillPath.lineTo(x, y)
          }
        }
        fillPath.lineTo(w, h)
        fillPath.close()

        drawPath(path = fillPath, color = fillColor)
        drawPath(
          path = linePath,
          color = lineColor,
          style = Stroke(width = 2.dp.toPx(), cap = StrokeCap.Round, join = StrokeJoin.Round),
        )
      }
    }
  }
}

@Composable
private fun TransportBadge(
  label: String,
  icon: androidx.compose.ui.graphics.vector.ImageVector,
  containerColor: Color,
  contentColor: Color,
) {
  Surface(
    shape = MaterialTheme.shapes.extraSmall,
    color = containerColor,
  ) {
    Row(
      modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
      Icon(
        imageVector = icon,
        contentDescription = null,
        tint = contentColor,
        modifier = Modifier.size(14.dp),
      )
      Text(
        text = label,
        style = MaterialTheme.typography.labelMedium,
        color = contentColor,
      )
    }
  }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun SegmentProgressRow(segment: LiveConnectionSlotUi) {
  val spacing = LocalOneForAllSpacing.current
  val isRunning = segment.status == "active"
  val isConnecting = segment.status == "connecting"
  val statusLabel =
    remember(segment.status) {
      if (segment.status == "completed") "Done" else Formatters.formatStatusLabel(segment.status)
    }
  val metricsLabel =
    remember(segment.downloadedBytes, segment.totalBytes, segment.speedBps, isRunning) {
      val downloadedStr = Formatters.formatMegabytesOrGigabytes(segment.downloadedBytes)
      val totalStr = Formatters.formatMegabytesOrGigabytes(segment.totalBytes)
      val amountText =
        if (segment.totalBytes > 0L) "$downloadedStr / $totalStr" else downloadedStr
      if (isRunning && segment.speedBps > 0L) {
        "$amountText • ${Formatters.formatSpeed(segment.speedBps)}"
      } else {
        amountText
      }
    }

  Card(
    shape = MaterialTheme.shapes.small,
    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
    modifier = Modifier.fillMaxWidth().testTag("segment_row_${segment.connectionIndex}"),
  ) {
    Column(
      modifier = Modifier.fillMaxWidth().padding(horizontal = spacing.cardPadding, vertical = 10.dp),
      verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Row(
          verticalAlignment = Alignment.CenterVertically,
          horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
          Text(
            text = stringResource(R.string.stats_segment_label, segment.connectionIndex + 1),
            style = MaterialTheme.typography.labelLarge,
            fontWeight = FontWeight.SemiBold,
          )
          Surface(
            shape = MaterialTheme.shapes.extraSmall,
            color =
              when (segment.status) {
                "active" -> MaterialTheme.colorScheme.primaryContainer
                "connecting" -> MaterialTheme.colorScheme.secondaryContainer
                "completed" -> MaterialTheme.colorScheme.tertiaryContainer
                "retrying" -> MaterialTheme.colorScheme.errorContainer
                "stolen" -> MaterialTheme.colorScheme.surfaceContainerHighest
                else -> MaterialTheme.colorScheme.surfaceContainerHigh
              },
          ) {
            Text(
              text = statusLabel,
              style = MaterialTheme.typography.labelSmall,
              color =
                when (segment.status) {
                  "active" -> MaterialTheme.colorScheme.onPrimaryContainer
                  "connecting" -> MaterialTheme.colorScheme.onSecondaryContainer
                  "completed" -> MaterialTheme.colorScheme.onTertiaryContainer
                  "retrying" -> MaterialTheme.colorScheme.onErrorContainer
                  else -> MaterialTheme.colorScheme.onSurfaceVariant
                },
              modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
            )
          }
          if (segment.retryCount > 0) {
            Text(
              text = stringResource(R.string.stats_retries_badge, segment.retryCount),
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.error,
            )
          }
        }

        // Exact downloaded amount in MB / GB + live per-connection speed
        Text(
          text = metricsLabel,
          style = MaterialTheme.typography.labelMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }

      FlatProgressBar(
        progress = if (isConnecting) ({ 0f }) else ({ segment.progressFraction }),
        color =
          when {
            isConnecting -> MaterialTheme.colorScheme.secondary
            isRunning -> MaterialTheme.colorScheme.primary
            segment.status == "completed" -> MaterialTheme.colorScheme.tertiary
            segment.status == "retrying" -> MaterialTheme.colorScheme.error
            else -> MaterialTheme.colorScheme.primary
          },
        modifier = Modifier.fillMaxWidth(),
      )

      if (segment.status == "retrying" && !segment.lastError.isNullOrBlank()) {
        Text(
          text = segment.lastError,
          style = MaterialTheme.typography.labelSmall,
          color = MaterialTheme.colorScheme.error,
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
        )
      }
    }
  }
}

private fun copyTextToClipboard(context: Context, label: String, text: String) {
  val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
  cm.setPrimaryClip(ClipData.newPlainText(label, text))
  Toast.makeText(context, "$label copied", Toast.LENGTH_SHORT).show()
}

private fun openTaskFile(
  scope: CoroutineScope,
  context: Context,
  task: DownloadTaskDto,
  entry: TaskFileEntryDto,
) {
  val appCtx = context.applicationContext
  scope.launch(AppExecutors.ioDispatcher) {
    val baseFile = File(task.finalPath)
    val targetFile =
      when {
        baseFile.isFile -> baseFile
        baseFile.isDirectory -> File(baseFile, entry.relativePath)
        else -> File(baseFile.parentFile ?: File("/"), entry.relativePath)
      }

    if (!targetFile.exists()) {
      withContext(Dispatchers.Main.immediate) {
        Toast.makeText(
          appCtx,
          appCtx.getString(R.string.error_file_not_found),
          Toast.LENGTH_SHORT,
        ).show()
      }
      return@launch
    }

    val uri =
      runCatching {
        FileProvider.getUriForFile(appCtx, "${appCtx.packageName}.fileprovider", targetFile)
      }.getOrNull() ?: return@launch

    val ext = targetFile.extension.lowercase()
    val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "*/*"
    val intent =
      Intent(Intent.ACTION_VIEW).apply {
        setDataAndType(uri, mime)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      }

    withContext(Dispatchers.Main.immediate) {
      runCatching { context.startActivity(intent) }.onFailure {
        Toast.makeText(
          appCtx,
          appCtx.getString(R.string.error_no_app_to_open),
          Toast.LENGTH_SHORT,
        ).show()
      }
    }
  }
}
