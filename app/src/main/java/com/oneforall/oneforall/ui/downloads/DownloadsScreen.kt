package com.oneforall.oneforall.ui.downloads

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryAlert
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.CheckBox
import androidx.compose.material.icons.filled.CheckBoxOutlineBlank
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.ErrorOutline
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.SelectAll
import androidx.compose.material.icons.filled.VerifiedUser
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderState
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.DownloadTaskDto
import com.oneforall.oneforall.service.BatteryOptimizationHelper
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import kotlin.math.roundToInt
import kotlinx.coroutines.launch

private enum class DownloadsTab(val titleRes: Int) {
  DOWNLOADING(R.string.tab_downloading),
  COMPLETED(R.string.tab_completed),
  FAILED(R.string.tab_failed),
}

private const val CONTENT_TYPE_ACTIVE_TASK = "active_download_task"
private const val CONTENT_TYPE_STATIC_TASK = "static_download_task"

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DownloadsScreen(
  tasks: List<DownloadTaskDto>,
  onOpenTaskDetails: (String) -> Unit,
  onPauseResumeTask: (String) -> Unit,
  onPauseResumeTasks: (Collection<String>) -> Unit,
  onDeleteTasks: (Collection<String>, Boolean) -> Unit,
  onUpdateTaskUrl: (String, String, String?, String?) -> Unit,
  modifier: Modifier = Modifier,
  continueDownloadsScreenOff: Boolean = true,
) {
  val context = LocalContext.current
  val lifecycleOwner = LocalLifecycleOwner.current
  val spacing = LocalOneForAllSpacing.current
  val tabs = DownloadsTab.entries
  val pagerState = rememberPagerState(pageCount = { tabs.size })
  val coroutineScope = rememberCoroutineScope()

  var isBatteryExempt by remember {
    mutableStateOf(BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context))
  }
  var batteryBannerDismissed by remember { mutableStateOf(false) }

  DisposableEffect(lifecycleOwner, context) {
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_RESUME) {
        isBatteryExempt = BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context)
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)
    onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
  }

  val latestTasks by rememberUpdatedState(tasks)
  val downloadingTasks by remember {
    derivedStateOf { latestTasks.filter { !it.internalHidden && (it.isActive || it.isPaused) } }
  }
  val hasActiveDownload by remember {
    derivedStateOf { downloadingTasks.any { it.isActive || it.isMuxing } }
  }
  val completedTasks by remember {
    derivedStateOf { latestTasks.filter { !it.internalHidden && it.isCompleted } }
  }
  val failedTasks by remember {
    derivedStateOf { latestTasks.filter { !it.internalHidden && it.isFailed } }
  }

  var selectionMode by remember { mutableStateOf(false) }
  var selectedIds by remember { mutableStateOf(emptySet<String>()) }

  var pendingDeleteIds by remember { mutableStateOf<List<String>?>(null) }
  var pendingUpdateUrlTask by remember { mutableStateOf<DownloadTaskDto?>(null) }

  val currentTabTasks by remember {
    derivedStateOf {
      when (tabs[pagerState.currentPage]) {
        DownloadsTab.DOWNLOADING -> downloadingTasks
        DownloadsTab.COMPLETED -> completedTasks
        DownloadsTab.FAILED -> failedTasks
      }
    }
  }

  val selectedCount by remember { derivedStateOf { selectedIds.size } }
  val selectedTaskObjects by remember {
    derivedStateOf {
      if (selectedIds.isEmpty()) emptyList() else latestTasks.filter { it.id in selectedIds }
    }
  }
  val anySelectedActive by remember {
    derivedStateOf { selectedTaskObjects.any { it.isActive } }
  }
  val anySelectedNonCompleted by remember {
    derivedStateOf { selectedTaskObjects.any { !it.isCompleted } }
  }
  val singleSelected by remember {
    derivedStateOf { selectedTaskObjects.singleOrNull() }
  }

  BackHandler(enabled = selectionMode) {
    selectionMode = false
    selectedIds = emptySet()
  }

  Column(modifier = modifier.fillMaxSize()) {
    // Multi-select contextual toolbar with all 6 actions
    AnimatedVisibility(visible = selectionMode) {
      Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        tonalElevation = 2.dp,
        modifier = Modifier.fillMaxWidth().testTag("multi_select_action_bar"),
      ) {
        Row(
          modifier = Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
          verticalAlignment = Alignment.CenterVertically,
        ) {
          IconButton(
            onClick = {
              selectionMode = false
              selectedIds = emptySet()
            },
            modifier = Modifier.testTag("multi_select_close_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Close,
              contentDescription = stringResource(R.string.action_close),
            )
          }
          Text(
            text = stringResource(R.string.selected_count, selectedCount),
            style = MaterialTheme.typography.titleMedium,
            color = MaterialTheme.colorScheme.onSecondaryContainer,
            modifier = Modifier.weight(1f),
          )
          IconButton(
            onClick = { selectedIds = currentTabTasks.mapTo(LinkedHashSet(currentTabTasks.size)) { it.id } },
            modifier = Modifier.testTag("multi_select_all_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.SelectAll,
              contentDescription = stringResource(R.string.action_select_all),
            )
          }
          if (selectedCount > 0 && anySelectedNonCompleted) {
            IconButton(
              onClick = {
                onPauseResumeTasks(selectedIds)
                selectionMode = false
                selectedIds = emptySet()
              },
              modifier = Modifier.testTag("multi_select_pause_resume_button"),
            ) {
              Icon(
                imageVector = if (anySelectedActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
                contentDescription =
                  stringResource(
                    if (anySelectedActive) R.string.action_pause else R.string.action_resume
                  ),
              )
            }
          }
          val single = singleSelected
          if (single != null) {
            IconButton(
              onClick = { pendingUpdateUrlTask = single },
              modifier = Modifier.testTag("multi_select_update_url_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.Link,
                contentDescription = stringResource(R.string.action_update_url),
              )
            }
            IconButton(
              onClick = {
                val id = single.id
                selectionMode = false
                selectedIds = emptySet()
                onOpenTaskDetails(id)
              },
              modifier = Modifier.testTag("multi_select_details_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.Info,
                contentDescription = stringResource(R.string.action_details),
              )
            }
          }
          IconButton(
            onClick = {
              if (selectedIds.isNotEmpty()) {
                pendingDeleteIds = selectedIds.toList()
              }
            },
            modifier = Modifier.testTag("multi_select_delete_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Delete,
              contentDescription = stringResource(R.string.action_delete),
            )
          }
        }
      }
    }

    // Compact 3-tab switcher: Downloading | Completed | Failed
    PrimaryTabRow(
      selectedTabIndex = pagerState.currentPage,
      containerColor = MaterialTheme.colorScheme.surface,
      modifier = Modifier.fillMaxWidth().testTag("downloads_tab_row"),
    ) {
      tabs.forEachIndexed { index, tab ->
        val count =
          when (tab) {
            DownloadsTab.DOWNLOADING -> downloadingTasks.size
            DownloadsTab.COMPLETED -> completedTasks.size
            DownloadsTab.FAILED -> failedTasks.size
          }
        val title = stringResource(tab.titleRes)
        Tab(
          selected = pagerState.currentPage == index,
          onClick = { coroutineScope.launch { pagerState.animateScrollToPage(index) } },
          modifier = Modifier.height(44.dp).testTag("downloads_tab_${tab.name.lowercase()}"),
          text = {
            Text(
              text = if (count > 0) "$title ($count)" else title,
              maxLines = 1,
              overflow = TextOverflow.Ellipsis,
              style = MaterialTheme.typography.labelLarge,
            )
          },
        )
      }
    }

    // Non-intrusive battery optimization reminder shown ONLY while a download is actively
    // running AND Android still restricts background activity for the app.
    AnimatedVisibility(
      visible = hasActiveDownload && continueDownloadsScreenOff && !isBatteryExempt && !batteryBannerDismissed,
    ) {
      Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        tonalElevation = 1.dp,
        modifier =
          Modifier.fillMaxWidth()
            .padding(horizontal = spacing.screenHorizontal, vertical = 6.dp)
            .testTag("downloads_battery_opt_banner"),
        shape = MaterialTheme.shapes.medium,
      ) {
        Column(
          modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
          verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
          Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.BatteryAlert,
              contentDescription = null,
              tint = MaterialTheme.colorScheme.onSecondaryContainer,
              modifier = Modifier.size(20.dp),
            )
            Column(modifier = Modifier.weight(1f)) {
              Text(
                text = stringResource(R.string.banner_battery_opt_title),
                style = MaterialTheme.typography.labelLarge,
                fontWeight = FontWeight.SemiBold,
                color = MaterialTheme.colorScheme.onSecondaryContainer,
              )
              Text(
                text = stringResource(R.string.banner_battery_opt_desc),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSecondaryContainer,
              )
            }
            IconButton(
              onClick = { batteryBannerDismissed = true },
              modifier = Modifier.testTag("downloads_battery_banner_dismiss"),
            ) {
              Icon(
                imageVector = Icons.Filled.Close,
                contentDescription = stringResource(R.string.action_close),
                tint = MaterialTheme.colorScheme.onSecondaryContainer,
                modifier = Modifier.size(18.dp),
              )
            }
          }
          FilledTonalButton(
            onClick = {
              BatteryOptimizationHelper.launchRequestIgnoreBatteryOptimizations(context)
            },
            modifier =
              Modifier.fillMaxWidth()
                .testTag("downloads_allow_unrestricted_bg_button"),
          ) {
            Text(text = stringResource(R.string.action_allow_unrestricted_bg))
          }
        }
      }
    }

    // Swipeable 3-page HorizontalPager
    HorizontalPager(
      state = pagerState,
      modifier = Modifier.fillMaxSize().weight(1f).testTag("downloads_pager"),
    ) { page ->
      val pageTab = tabs[page]
      val listForPage =
        when (pageTab) {
          DownloadsTab.DOWNLOADING -> downloadingTasks
          DownloadsTab.COMPLETED -> completedTasks
          DownloadsTab.FAILED -> failedTasks
        }

      if (listForPage.isEmpty()) {
        EmptyDownloadsState(tab = pageTab)
      } else {
        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
          LazyColumn(
            modifier = Modifier.fillMaxSize().widthIn(max = 720.dp),
            contentPadding =
              PaddingValues(
                start = spacing.screenHorizontal,
                end = spacing.screenHorizontal,
                top = spacing.itemGap,
                bottom = 88.dp,
              ),
            verticalArrangement = Arrangement.spacedBy(spacing.itemGap),
          ) {
            items(
              items = listForPage,
              key = { it.id },
              contentType = {
                if (it.isActive) CONTENT_TYPE_ACTIVE_TASK else CONTENT_TYPE_STATIC_TASK
              },
            ) { task ->
              val isSelected = task.id in selectedIds
              val onCardClick =
                remember(task.id, selectionMode, isSelected, onOpenTaskDetails) {
                  {
                    if (selectionMode) {
                      val updated =
                        if (isSelected) selectedIds - task.id else selectedIds + task.id
                      selectedIds = updated
                      if (updated.isEmpty()) selectionMode = false
                    } else {
                      onOpenTaskDetails(task.id)
                    }
                  }
                }
              val onSelectAll =
                remember(pageTab) {
                  {
                    selectionMode = true
                    val activeList = currentTabTasks
                    selectedIds = activeList.mapTo(LinkedHashSet(activeList.size)) { it.id }
                  }
                }
              val onSelectSingle =
                remember(task.id) {
                  {
                    selectionMode = true
                    selectedIds = selectedIds + task.id
                  }
                }
              val onDelete = remember(task.id) { { pendingDeleteIds = listOf(task.id) } }
              val onUpdateUrl = remember(task) { { pendingUpdateUrlTask = task } }
              val onDetails = remember(task.id, onOpenTaskDetails) { { onOpenTaskDetails(task.id) } }
              val onPauseResume =
                remember(task.id, onPauseResumeTask) { { onPauseResumeTask(task.id) } }

              DownloadTaskCard(
                task = task,
                selectionMode = selectionMode,
                isSelected = isSelected,
                onClick = onCardClick,
                onSelectAll = onSelectAll,
                onSelectSingle = onSelectSingle,
                onDelete = onDelete,
                onUpdateUrl = onUpdateUrl,
                onDetails = onDetails,
                onPauseResume = onPauseResume,
              )
            }
          }
        }
      }
    }
  }

  pendingDeleteIds?.let { idsToDelete ->
    DeleteTasksDialog(
      count = idsToDelete.size,
      onDismiss = { pendingDeleteIds = null },
      onConfirm = { deleteFiles ->
        onDeleteTasks(idsToDelete, deleteFiles)
        pendingDeleteIds = null
        selectionMode = false
        selectedIds = emptySet()
      },
    )
  }

  pendingUpdateUrlTask?.let { taskToUpdate ->
    UpdateTaskUrlDialog(
      task = taskToUpdate,
      onDismiss = { pendingUpdateUrlTask = null },
      onConfirm = { newUrl, cookie, referer ->
        onUpdateTaskUrl(taskToUpdate.id, newUrl, cookie, referer)
        pendingUpdateUrlTask = null
        selectionMode = false
        selectedIds = emptySet()
      },
    )
  }
}

@OptIn(
  ExperimentalFoundationApi::class,
  ExperimentalMaterial3ExpressiveApi::class,
  ExperimentalLayoutApi::class,
)
@Composable
private fun DownloadTaskCard(
  task: DownloadTaskDto,
  selectionMode: Boolean,
  isSelected: Boolean,
  onClick: () -> Unit,
  onSelectAll: () -> Unit,
  onSelectSingle: () -> Unit,
  onDelete: () -> Unit,
  onUpdateUrl: () -> Unit,
  onDetails: () -> Unit,
  onPauseResume: () -> Unit,
) {
  val spacing = LocalOneForAllSpacing.current
  var showContextMenu by remember { mutableStateOf(false) }

  val protocolLabel = remember(task.protocol) { Formatters.formatProtocolLabel(task.protocol) }
  val statusLabel = remember(task.status) { Formatters.formatStatusLabel(task.status) }
  val activeSegmentCount =
    remember(task.isActive, task.segments) {
      if (task.isActive && task.segments.isNotEmpty()) {
        task.segments.count { it.status == "active" || it.status == "connecting" }
      } else {
        -1
      }
    }
  val sizeText =
    remember(task.downloadedBytes, task.totalBytes) {
      if (task.totalBytes > 0L) {
        "${Formatters.formatBytes(task.downloadedBytes)} / ${Formatters.formatBytes(task.totalBytes)}"
      } else {
        Formatters.formatBytes(task.downloadedBytes)
      }
    }
  val rightLabel =
    remember(
      task.status,
      task.speedBps,
      task.downloadedBytes,
      task.totalBytes,
      task.durationSecs,
      task.errorMessage,
    ) {
      when {
        task.isActive -> {
          val pct = (task.progressFraction * 100f).roundToInt()
          "${Formatters.formatSpeed(task.speedBps)} • $pct%"
        }
        task.isCompleted -> Formatters.formatDuration(task.durationSecs)
        task.isFailed -> task.errorMessage?.take(36) ?: statusLabel
        else -> "${(task.progressFraction * 100f).roundToInt()}%"
      }
    }

  val cardContainerColor =
    if (isSelected) {
      MaterialTheme.colorScheme.secondaryContainer
    } else {
      MaterialTheme.colorScheme.surfaceContainerLow
    }

  Card(
    shape = MaterialTheme.shapes.medium,
    colors = CardDefaults.cardColors(containerColor = cardContainerColor),
    modifier =
      Modifier.fillMaxWidth()
        .testTag("download_task_card_${task.id}")
        .combinedClickable(
          onClick = onClick,
          onLongClick = { showContextMenu = true },
        ),
  ) {
    Column(modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding)) {
      Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
      ) {
        if (selectionMode) {
          Icon(
            imageVector =
              if (isSelected) Icons.Filled.CheckBox else Icons.Filled.CheckBoxOutlineBlank,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.primary,
            modifier = Modifier.size(22.dp),
          )
          Spacer(modifier = Modifier.width(8.dp))
        }

        Column(modifier = Modifier.weight(1f)) {
          Text(
            text = task.name.ifBlank { task.url },
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
          )
          Spacer(modifier = Modifier.height(4.dp))
          FlowRow(
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
          ) {
            Surface(
              shape = MaterialTheme.shapes.extraSmall,
              color = MaterialTheme.colorScheme.primaryContainer,
            ) {
              Text(
                text = protocolLabel,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onPrimaryContainer,
                modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
              )
            }
            Text(
              text = statusLabel,
              style = MaterialTheme.typography.labelMedium,
              color =
                when {
                  task.isFailed -> MaterialTheme.colorScheme.error
                  task.isCompleted -> MaterialTheme.colorScheme.tertiary
                  else -> MaterialTheme.colorScheme.onSurfaceVariant
                },
            )
            if (activeSegmentCount >= 0) {
              Text(
                text = "• $activeSegmentCount/${task.maxConnections} conn",
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
              )
            }
            PostChecksumStatusPill(task = task)
          }
        }

        // Combined Pause / Resume icon button on active/paused/failed items
        if (!task.isCompleted) {
          IconButton(
            onClick = onPauseResume,
            modifier = Modifier.testTag("task_pause_resume_${task.id}"),
          ) {
            Icon(
              imageVector = if (task.isActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
              contentDescription =
                stringResource(
                  if (task.isActive) R.string.action_pause else R.string.action_resume
                ),
              tint = MaterialTheme.colorScheme.primary,
            )
          }
        }

        // Context menu anchor (also opened by long-pressing anywhere on the card)
        Box {
          IconButton(
            onClick = { showContextMenu = true },
            modifier = Modifier.testTag("task_menu_${task.id}"),
          ) {
            Icon(
              imageVector = Icons.Filled.MoreVert,
              contentDescription = stringResource(R.string.action_more_options),
            )
          }

          DropdownMenu(
            expanded = showContextMenu,
            onDismissRequest = { showContextMenu = false },
            modifier = Modifier.testTag("task_context_menu_${task.id}"),
          ) {
            // 1. Select All
            DropdownMenuItem(
              text = { Text(stringResource(R.string.action_select_all)) },
              leadingIcon = { Icon(Icons.Filled.SelectAll, contentDescription = null) },
              onClick = {
                showContextMenu = false
                onSelectAll()
              },
              modifier = Modifier.testTag("ctx_select_all"),
            )
            // 2. Select
            DropdownMenuItem(
              text = { Text(stringResource(R.string.action_select)) },
              leadingIcon = { Icon(Icons.Filled.CheckBox, contentDescription = null) },
              onClick = {
                showContextMenu = false
                onSelectSingle()
              },
              modifier = Modifier.testTag("ctx_select"),
            )
            // 3. Combined Pause / Resume
            if (!task.isCompleted) {
              DropdownMenuItem(
                text = {
                  Text(
                    stringResource(
                      if (task.isActive) R.string.action_pause else R.string.action_resume
                    )
                  )
                },
                leadingIcon = {
                  Icon(
                    imageVector =
                      if (task.isActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
                    contentDescription = null,
                  )
                },
                onClick = {
                  showContextMenu = false
                  onPauseResume()
                },
                modifier = Modifier.testTag("ctx_pause_resume"),
              )
            }
            // 4. Update URL
            DropdownMenuItem(
              text = { Text(stringResource(R.string.action_update_url)) },
              leadingIcon = { Icon(Icons.Filled.Link, contentDescription = null) },
              onClick = {
                showContextMenu = false
                onUpdateUrl()
              },
              modifier = Modifier.testTag("ctx_update_url"),
            )
            // 5. Details
            DropdownMenuItem(
              text = { Text(stringResource(R.string.action_details)) },
              leadingIcon = { Icon(Icons.Filled.Info, contentDescription = null) },
              onClick = {
                showContextMenu = false
                onDetails()
              },
              modifier = Modifier.testTag("ctx_details"),
            )
            HorizontalDivider()
            // 6. Delete
            DropdownMenuItem(
              text = {
                Text(
                  text = stringResource(R.string.action_delete),
                  color = MaterialTheme.colorScheme.error,
                )
              },
              leadingIcon = {
                Icon(
                  imageVector = Icons.Filled.Delete,
                  contentDescription = null,
                  tint = MaterialTheme.colorScheme.error,
                )
              },
              onClick = {
                showContextMenu = false
                onDelete()
              },
              modifier = Modifier.testTag("ctx_delete"),
            )
          }
        }
      }

      Spacer(modifier = Modifier.height(8.dp))

      // Material 3 Expressive wavy indicator for active downloads
      if (task.isActive) {
        if (task.totalBytes > 0L) {
          LinearWavyProgressIndicator(
            progress = { task.progressFraction },
            modifier = Modifier.fillMaxWidth().testTag("task_wavy_progress_${task.id}"),
          )
        } else {
          LinearWavyProgressIndicator(
            modifier = Modifier.fillMaxWidth().testTag("task_wavy_progress_${task.id}"),
          )
        }
      } else {
        LinearProgressIndicator(
          progress = { if (task.isCompleted) 1f else task.progressFraction },
          modifier = Modifier.fillMaxWidth(),
          color =
            when {
              task.isFailed -> MaterialTheme.colorScheme.error
              task.isCompleted -> MaterialTheme.colorScheme.tertiary
              else -> MaterialTheme.colorScheme.outline
            },
        )
      }

      Spacer(modifier = Modifier.height(6.dp))

      Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Text(
          text = sizeText,
          style = MaterialTheme.typography.labelMedium,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )

        Text(
          text = rightLabel,
          style = MaterialTheme.typography.labelMedium,
          color =
            if (task.isFailed) {
              MaterialTheme.colorScheme.error
            } else {
              MaterialTheme.colorScheme.primary
            },
          maxLines = 1,
          overflow = TextOverflow.Ellipsis,
        )
      }
    }
  }
}

/**
 * Compact Material 3 status pill rendering Rust post-download verification & auto-repair state.
 */
@Composable
private fun PostChecksumStatusPill(task: DownloadTaskDto) {
  val report = task.postChecksumReport
  val pillData =
    when {
      task.status == "verifying" && (report?.repairedBytes ?: 0L) > 0L -> {
        val repairedFormatted = remember(report?.repairedBytes) {
          Formatters.formatBytes(report?.repairedBytes ?: 0L)
        }
        Triple(
          stringResource(R.string.card_pill_auto_repairing, repairedFormatted),
          MaterialTheme.colorScheme.secondaryContainer,
          MaterialTheme.colorScheme.onSecondaryContainer,
        )
      }
      task.status == "verifying" -> {
        val shortAlgo =
          remember(report?.algorithmUsed, task.expectedChecksumAlgo) {
            val rawAlgo =
              report?.algorithmUsed?.takeIf { it != "auto" && it != "none" }
                ?: task.expectedChecksumAlgo.takeIf { it != "auto" && it != "none" }
                ?: "blake3"
            when (rawAlgo.lowercase()) {
              "blake3" -> "BLAKE3"
              "crc32c" -> "CRC32C"
              "sha256" -> "SHA-256"
              "sha512" -> "SHA-512"
              "sha1" -> "SHA-1"
              "md5" -> "MD5"
              "crc32" -> "CRC32"
              else -> rawAlgo.uppercase()
            }
          }
        Triple(
          stringResource(R.string.card_pill_verifying_algo, shortAlgo),
          MaterialTheme.colorScheme.primaryContainer,
          MaterialTheme.colorScheme.onPrimaryContainer,
        )
      }
      report?.status == "repaired_and_verified" ->
        Triple(
          stringResource(R.string.card_pill_repaired_verified),
          MaterialTheme.colorScheme.tertiaryContainer,
          MaterialTheme.colorScheme.onTertiaryContainer,
        )
      report?.status == "verified" ||
        (task.isCompleted && task.integrity.zeroRereadCrc32cVerified) ->
        Triple(
          stringResource(R.string.card_pill_verified),
          MaterialTheme.colorScheme.tertiaryContainer,
          MaterialTheme.colorScheme.onTertiaryContainer,
        )
      report?.status == "mismatch" || report?.status == "repair_failed" ->
        Triple(
          stringResource(R.string.card_pill_mismatch),
          MaterialTheme.colorScheme.errorContainer,
          MaterialTheme.colorScheme.onErrorContainer,
        )
      else -> null
    } ?: return

  val (label, bgColor, fgColor) = pillData
  val icon =
    when {
      task.status == "verifying" && (report?.repairedBytes ?: 0L) > 0L -> Icons.Filled.Build
      report?.status == "mismatch" || report?.status == "repair_failed" -> Icons.Filled.ErrorOutline
      else -> Icons.Filled.VerifiedUser
    }

  Surface(
    shape = MaterialTheme.shapes.extraSmall,
    color = bgColor,
    modifier = Modifier.testTag("task_checksum_pill_${task.id}"),
  ) {
    Row(
      modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
      Icon(
        imageVector = icon,
        contentDescription = null,
        tint = fgColor,
        modifier = Modifier.size(12.dp),
      )
      Text(
        text = label,
        style = MaterialTheme.typography.labelSmall,
        color = fgColor,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
      )
    }
  }
}

@Composable
private fun EmptyDownloadsState(tab: DownloadsTab) {
  val (icon, titleRes, subtitleRes) =
    when (tab) {
      DownloadsTab.DOWNLOADING ->
        Triple(Icons.Filled.Download, R.string.empty_downloading_title, R.string.empty_downloading_subtitle)
      DownloadsTab.COMPLETED ->
        Triple(Icons.Filled.CheckCircle, R.string.empty_completed_title, R.string.empty_completed_subtitle)
      DownloadsTab.FAILED ->
        Triple(Icons.Filled.ErrorOutline, R.string.empty_failed_title, R.string.empty_failed_subtitle)
    }

  Box(
    modifier = Modifier.fillMaxSize().padding(24.dp),
    contentAlignment = Alignment.Center,
  ) {
    Column(
      horizontalAlignment = Alignment.CenterHorizontally,
      verticalArrangement = Arrangement.spacedBy(8.dp),
      modifier = Modifier.widthIn(max = 360.dp),
    ) {
      Surface(
        shape = MaterialTheme.shapes.large,
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        modifier = Modifier.size(64.dp),
      ) {
        Box(contentAlignment = Alignment.Center) {
          Icon(
            imageVector = icon,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.primary,
            modifier = Modifier.size(30.dp),
          )
        }
      }
      Text(
        text = stringResource(titleRes),
        style = MaterialTheme.typography.titleMedium,
        fontWeight = FontWeight.SemiBold,
      )
      Text(
        text = stringResource(subtitleRes),
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
      )
    }
  }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun AddDownloadDialog(
  defaultConnections: Int,
  onDismiss: () -> Unit,
  onConfirm: (url: String, fileName: String?, maxConnections: Int, expectedChecksum: String?) -> Unit,
) {
  var url by remember { mutableStateOf("") }
  var fileName by remember { mutableStateOf("") }
  var checksum by remember { mutableStateOf("") }
  var checksumExpanded by remember { mutableStateOf(false) }
  val connectionsSliderState =
    remember(defaultConnections) {
      SliderState(
        defaultConnections.coerceIn(1, 32).toFloat(),
        30,
        1f..32f,
      )
    }
  val detectedHint = remember(checksum) { Formatters.hintChecksumFormatLabel(checksum) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(stringResource(R.string.dialog_add_title)) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedTextField(
          value = url,
          onValueChange = { url = it },
          label = { Text(stringResource(R.string.field_url_label)) },
          placeholder = { Text(stringResource(R.string.field_url_placeholder)) },
          singleLine = false,
          maxLines = 3,
          modifier = Modifier.fillMaxWidth().testTag("add_download_url_input"),
        )
        OutlinedTextField(
          value = fileName,
          onValueChange = { fileName = it },
          label = { Text(stringResource(R.string.field_filename_optional)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("add_download_filename_input"),
        )

        // Collapsible Expected Checksum (Optional) section — parsing/validation delegated to Rust
        Surface(
          shape = MaterialTheme.shapes.small,
          color = MaterialTheme.colorScheme.surfaceContainerLow,
          modifier = Modifier.fillMaxWidth(),
        ) {
          Column(modifier = Modifier.fillMaxWidth()) {
            Row(
              modifier =
                Modifier.fillMaxWidth()
                  .heightIn(min = 48.dp)
                  .clickable { checksumExpanded = !checksumExpanded }
                  .padding(horizontal = 10.dp, vertical = 6.dp)
                  .testTag("add_download_checksum_toggle"),
              verticalAlignment = Alignment.CenterVertically,
              horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
              Icon(
                imageVector = Icons.Filled.VerifiedUser,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(18.dp),
              )
              Text(
                text = stringResource(R.string.field_checksum_optional),
                style = MaterialTheme.typography.labelLarge,
                modifier = Modifier.weight(1f),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
              )
              if (detectedHint != null) {
                Surface(
                  shape = MaterialTheme.shapes.extraSmall,
                  color = MaterialTheme.colorScheme.secondaryContainer,
                  modifier = Modifier.testTag("add_download_checksum_hint_badge"),
                ) {
                  Text(
                    text = detectedHint,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSecondaryContainer,
                    modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
                  )
                }
              }
              Icon(
                imageVector =
                  if (checksumExpanded) Icons.Filled.ExpandLess else Icons.Filled.ExpandMore,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
              )
            }

            AnimatedVisibility(visible = checksumExpanded) {
              Column(
                modifier = Modifier.fillMaxWidth().padding(start = 10.dp, end = 10.dp, bottom = 10.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp),
              ) {
                OutlinedTextField(
                  value = checksum,
                  onValueChange = { checksum = it },
                  placeholder = { Text(stringResource(R.string.field_checksum_placeholder)) },
                  textStyle = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                  singleLine = false,
                  maxLines = 2,
                  supportingText = {
                    Text(
                      text = stringResource(R.string.field_checksum_helper),
                      style = MaterialTheme.typography.labelSmall,
                    )
                  },
                  modifier = Modifier.fillMaxWidth().testTag("add_download_checksum_input"),
                )
              }
            }
          }
        }

        Column {
          Text(
            text =
              stringResource(
                R.string.field_connections_label,
                connectionsSliderState.value.roundToInt(),
              ),
            style = MaterialTheme.typography.labelLarge,
          )
          Slider(
            state = connectionsSliderState,
            onValueChange = { connectionsSliderState.value = it },
            modifier = Modifier.testTag("add_download_connections_slider"),
          )
        }
      }
    },
    confirmButton = {
      Button(
        onClick = {
          onConfirm(
            url,
            fileName.ifBlank { null },
            connectionsSliderState.value.roundToInt(),
            checksum.ifBlank { null },
          )
        },
        enabled = url.isNotBlank(),
        modifier = Modifier.testTag("add_download_confirm_button"),
      ) {
        Text(stringResource(R.string.action_start_download))
      }
    },
    dismissButton = {
      TextButton(
        onClick = onDismiss,
        modifier = Modifier.testTag("add_download_cancel_button"),
      ) {
        Text(stringResource(R.string.action_cancel))
      }
    },
  )
}

@Composable
private fun DeleteTasksDialog(
  count: Int,
  onDismiss: () -> Unit,
  onConfirm: (deleteFiles: Boolean) -> Unit,
) {
  var deleteAlsoFromStorage by remember { mutableStateOf(false) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = {
      Text(
        if (count > 1) {
          stringResource(R.string.dialog_delete_title_multi, count)
        } else {
          stringResource(R.string.dialog_delete_title)
        }
      )
    },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Text(stringResource(R.string.dialog_delete_message))
        Row(
          verticalAlignment = Alignment.CenterVertically,
          modifier = Modifier.fillMaxWidth(),
        ) {
          Checkbox(
            checked = deleteAlsoFromStorage,
            onCheckedChange = { deleteAlsoFromStorage = it },
            modifier = Modifier.testTag("delete_also_storage_checkbox"),
          )
          Spacer(modifier = Modifier.width(6.dp))
          Text(
            text = stringResource(R.string.dialog_delete_also_file),
            style = MaterialTheme.typography.bodyMedium,
          )
        }
      }
    },
    confirmButton = {
      Button(
        onClick = { onConfirm(deleteAlsoFromStorage) },
        colors =
          ButtonDefaults.buttonColors(
            containerColor = MaterialTheme.colorScheme.error,
            contentColor = MaterialTheme.colorScheme.onError,
          ),
        modifier = Modifier.testTag("delete_confirm_button"),
      ) {
        Text(stringResource(R.string.action_delete))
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
private fun UpdateTaskUrlDialog(
  task: DownloadTaskDto,
  onDismiss: () -> Unit,
  onConfirm: (newUrl: String, cookie: String?, referer: String?) -> Unit,
) {
  var newUrl by remember { mutableStateOf(task.url) }
  var cookie by remember { mutableStateOf(task.customHeaders["Cookie"].orEmpty()) }
  var referer by remember { mutableStateOf(task.customHeaders["Referer"].orEmpty()) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(stringResource(R.string.dialog_update_url_title)) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedTextField(
          value = newUrl,
          onValueChange = { newUrl = it },
          label = { Text(stringResource(R.string.field_new_url_label)) },
          maxLines = 3,
          modifier = Modifier.fillMaxWidth().testTag("update_url_input"),
        )
        OutlinedTextField(
          value = cookie,
          onValueChange = { cookie = it },
          label = { Text(stringResource(R.string.field_cookie_optional)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("update_url_cookie_input"),
        )
        OutlinedTextField(
          value = referer,
          onValueChange = { referer = it },
          label = { Text(stringResource(R.string.field_referer_optional)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("update_url_referer_input"),
        )
      }
    },
    confirmButton = {
      Button(
        onClick = { onConfirm(newUrl, cookie.ifBlank { null }, referer.ifBlank { null }) },
        enabled = newUrl.isNotBlank(),
        modifier = Modifier.testTag("update_url_confirm_button"),
      ) {
        Text(stringResource(R.string.action_update_and_resume))
      }
    },
    dismissButton = {
      TextButton(onClick = onDismiss) {
        Text(stringResource(R.string.action_cancel))
      }
    },
  )
}
