package com.oneforall.oneforall.ui.downloads

import android.content.Context
import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.interaction.MutableInteractionSource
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
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Audiotrack
import androidx.compose.material.icons.filled.BatteryAlert
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.CheckBox
import androidx.compose.material.icons.filled.CheckBoxOutlineBlank
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.ErrorOutline
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Movie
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
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderState
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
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
import com.oneforall.oneforall.nativebridge.MediaStreamFormatDto
import com.oneforall.oneforall.service.BatteryOptimizationHelper
import com.oneforall.oneforall.ui.CategorizedDownloadsUi
import com.oneforall.oneforall.ui.Formatters
import com.oneforall.oneforall.ui.LocalSniffedAssetUi
import com.oneforall.oneforall.ui.UrlProbeUiState
import com.oneforall.oneforall.ui.browser.BrowserTabManager
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import java.util.Locale
import kotlin.math.roundToInt
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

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
  onRenameTask: (taskId: String, newBaseName: String, lockedExt: String) -> Unit,
  modifier: Modifier = Modifier,
  categorizedDownloads: CategorizedDownloadsUi? = null,
  continueDownloadsScreenOff: Boolean = true,
  batteryOptBannerDismissed: Boolean = true,
  onDismissBatteryBanner: () -> Unit = {},
) {
  val context = LocalContext.current
  val lifecycleOwner = LocalLifecycleOwner.current
  val spacing = LocalOneForAllSpacing.current
  val tabs = DownloadsTab.entries
  val pagerState = rememberPagerState(pageCount = { tabs.size })
  val coroutineScope = rememberCoroutineScope()

  var isBatteryExempt by remember { mutableStateOf(true) }
  var initialBatteryCheckCompleted by remember { mutableStateOf(false) }

  LaunchedEffect(context) {
    // Defer PowerManager Binder IPC past initial cold-start frames
    delay(600L)
    isBatteryExempt =
      withContext(Dispatchers.IO) {
        BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context)
      }
    initialBatteryCheckCompleted = true
  }

  DisposableEffect(lifecycleOwner, context) {
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_RESUME && initialBatteryCheckCompleted) {
        coroutineScope.launch(Dispatchers.IO) {
          val exempt = BatteryOptimizationHelper.isIgnoringBatteryOptimizations(context)
          withContext(Dispatchers.Main.immediate) { isBatteryExempt = exempt }
        }
      }
    }
    lifecycleOwner.lifecycle.addObserver(observer)
    onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
  }

  val latestTasks by rememberUpdatedState(
    if (categorizedDownloads != null) {
      categorizedDownloads.downloading + categorizedDownloads.completed + categorizedDownloads.failed
    } else {
      tasks
    }
  )
  val downloadingTasks by remember(categorizedDownloads) {
    derivedStateOf {
      categorizedDownloads?.downloading
        ?: latestTasks.filter { !it.internalHidden && (it.isActive || it.isPaused) }
    }
  }
  val hasActiveDownload by remember(categorizedDownloads) {
    derivedStateOf {
      categorizedDownloads?.hasActive
        ?: downloadingTasks.any { it.isActive || it.isMuxing }
    }
  }
  val completedTasks by remember(categorizedDownloads) {
    derivedStateOf {
      categorizedDownloads?.completed
        ?: latestTasks.filter { !it.internalHidden && it.isCompleted }
    }
  }
  val failedTasks by remember(categorizedDownloads) {
    derivedStateOf {
      categorizedDownloads?.failed
        ?: latestTasks.filter { !it.internalHidden && it.isFailed }
    }
  }

  var selectionMode by remember { mutableStateOf(false) }
  var selectedIds by remember { mutableStateOf(emptySet<String>()) }

  var pendingDeleteIds by remember { mutableStateOf<List<String>?>(null) }
  var pendingUpdateUrlTask by remember { mutableStateOf<DownloadTaskDto?>(null) }
  var pendingRenameTask by remember { mutableStateOf<DownloadTaskDto?>(null) }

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
              onClick = { pendingRenameTask = single },
              modifier = Modifier.testTag("multi_select_rename_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.Edit,
                contentDescription = stringResource(R.string.action_rename),
              )
            }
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
      visible = hasActiveDownload && !isBatteryExempt && !batteryOptBannerDismissed,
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
              onClick = onDismissBatteryBanner,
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
              val taskId = task.id
              val cardActions =
                remember(
                  taskId,
                  selectionMode,
                  isSelected,
                  pageTab,
                  onOpenTaskDetails,
                  onPauseResumeTask,
                ) {
                  DownloadTaskCardActions(
                    onClick = {
                      if (selectionMode) {
                        val updated =
                          if (isSelected) selectedIds - taskId else selectedIds + taskId
                        selectedIds = updated
                        if (updated.isEmpty()) selectionMode = false
                      } else {
                        onOpenTaskDetails(taskId)
                      }
                    },
                    onSelectAll = {
                      selectionMode = true
                      val activeList = currentTabTasks
                      selectedIds = activeList.mapTo(LinkedHashSet(activeList.size)) { it.id }
                    },
                    onSelectSingle = {
                      selectionMode = true
                      selectedIds = selectedIds + taskId
                    },
                    onRename = { pendingRenameTask = latestTasks.firstOrNull { it.id == taskId } },
                    onDelete = { pendingDeleteIds = listOf(taskId) },
                    onUpdateUrl = { pendingUpdateUrlTask = latestTasks.firstOrNull { it.id == taskId } },
                    onDetails = { onOpenTaskDetails(taskId) },
                    onPauseResume = { onPauseResumeTask(taskId) },
                  )
                }

              DownloadTaskCard(
                task = task,
                selectionMode = selectionMode,
                isSelected = isSelected,
                actions = cardActions,
                modifier = Modifier.animateItem(),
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

  pendingRenameTask?.let { taskToRename ->
    RenameTaskDialog(
      task = taskToRename,
      onDismiss = { pendingRenameTask = null },
      onConfirm = { newBaseName, lockedExt ->
        onRenameTask(taskToRename.id, newBaseName, lockedExt)
        pendingRenameTask = null
        selectionMode = false
        selectedIds = emptySet()
      },
    )
  }
}

@Immutable
private data class DownloadTaskCardActions(
  val onClick: () -> Unit,
  val onSelectAll: () -> Unit,
  val onSelectSingle: () -> Unit,
  val onRename: () -> Unit,
  val onDelete: () -> Unit,
  val onUpdateUrl: () -> Unit,
  val onDetails: () -> Unit,
  val onPauseResume: () -> Unit,
)

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun DownloadTaskCard(
  task: DownloadTaskDto,
  selectionMode: Boolean,
  isSelected: Boolean,
  actions: DownloadTaskCardActions,
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  var showContextMenu by remember { mutableStateOf(false) }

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
      modifier
        .fillMaxWidth()
        .testTag("download_task_card_${task.id}")
        .combinedClickable(
          onClick = actions.onClick,
          onLongClick = { showContextMenu = true },
        ),
  ) {
    Column(modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding)) {
      DownloadCardHeader(
        task = task,
        selectionMode = selectionMode,
        isSelected = isSelected,
        showContextMenu = showContextMenu,
        onShowContextMenuChange = { showContextMenu = it },
        actions = actions,
      )

      Spacer(modifier = Modifier.height(8.dp))

      DownloadCardProgressSection(task = task)

      if (task.isFailed) {
        Spacer(modifier = Modifier.height(8.dp))
        DownloadCardErrorBanner(
          taskId = task.id,
          errorMessage = task.errorMessage,
          onRetry = actions.onPauseResume,
        )
      }
    }
  }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun DownloadCardHeader(
  task: DownloadTaskDto,
  selectionMode: Boolean,
  isSelected: Boolean,
  showContextMenu: Boolean,
  onShowContextMenuChange: (Boolean) -> Unit,
  actions: DownloadTaskCardActions,
) {
  val protocolLabel = remember(task.protocol) { Formatters.formatProtocolLabel(task.protocol) }
  val statusLabel =
    remember(task.status, task.isMuxing) {
      if (task.isMuxing) "Merging" else Formatters.formatStatusLabel(task.status)
    }
  val activeSegmentCount =
    remember(task.isActive, task.isMuxing, task.segments) {
      if (task.isActive && !task.isMuxing && task.segments.isNotEmpty()) {
        task.segments.count {
          it.status == "active" || it.status == "connecting" || it.status == "retrying"
        }
      } else {
        -1
      }
    }

  Row(
    modifier = Modifier.fillMaxWidth(),
    verticalAlignment = Alignment.CenterVertically,
  ) {
    if (selectionMode) {
      Icon(
        imageVector = if (isSelected) Icons.Filled.CheckBox else Icons.Filled.CheckBoxOutlineBlank,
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

    DownloadCardActionRow(
      task = task,
      showContextMenu = showContextMenu,
      onShowContextMenuChange = onShowContextMenuChange,
      actions = actions,
    )
  }
}

@Composable
private fun DownloadCardActionRow(
  task: DownloadTaskDto,
  showContextMenu: Boolean,
  onShowContextMenuChange: (Boolean) -> Unit,
  actions: DownloadTaskCardActions,
) {
  // Combined Pause / Resume icon button on active/paused items (failed cards show Retry in error banner)
  if (!task.isCompleted && !task.isFailed) {
    IconButton(
      onClick = actions.onPauseResume,
      modifier = Modifier.testTag("task_pause_resume_${task.id}"),
    ) {
      Icon(
        imageVector = if (task.isActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
        contentDescription =
          stringResource(if (task.isActive) R.string.action_pause else R.string.action_resume),
        tint = MaterialTheme.colorScheme.primary,
      )
    }
  }

  // Context menu anchor (also opened by long-pressing anywhere on the card)
  Box {
    IconButton(
      onClick = { onShowContextMenuChange(true) },
      modifier = Modifier.testTag("task_menu_${task.id}"),
    ) {
      Icon(
        imageVector = Icons.Filled.MoreVert,
        contentDescription = stringResource(R.string.action_more_options),
      )
    }

    if (showContextMenu) {
      DropdownMenu(
        expanded = true,
        onDismissRequest = { onShowContextMenuChange(false) },
        modifier = Modifier.testTag("task_context_menu_${task.id}"),
      ) {
        DropdownMenuItem(
          text = { Text(stringResource(R.string.action_select_all)) },
          leadingIcon = { Icon(Icons.Filled.SelectAll, contentDescription = null) },
          onClick = {
            onShowContextMenuChange(false)
            actions.onSelectAll()
          },
          modifier = Modifier.testTag("ctx_select_all"),
        )
        DropdownMenuItem(
          text = { Text(stringResource(R.string.action_select)) },
          leadingIcon = { Icon(Icons.Filled.CheckBox, contentDescription = null) },
          onClick = {
            onShowContextMenuChange(false)
            actions.onSelectSingle()
          },
          modifier = Modifier.testTag("ctx_select"),
        )
        if (!task.isCompleted) {
          DropdownMenuItem(
            text = {
              Text(
                stringResource(if (task.isActive) R.string.action_pause else R.string.action_resume)
              )
            },
            leadingIcon = {
              Icon(
                imageVector = if (task.isActive) Icons.Filled.Pause else Icons.Filled.PlayArrow,
                contentDescription = null,
              )
            },
            onClick = {
              onShowContextMenuChange(false)
              actions.onPauseResume()
            },
            modifier = Modifier.testTag("ctx_pause_resume"),
          )
        }
        DropdownMenuItem(
          text = { Text(stringResource(R.string.action_rename)) },
          leadingIcon = { Icon(Icons.Filled.Edit, contentDescription = null) },
          onClick = {
            onShowContextMenuChange(false)
            actions.onRename()
          },
          modifier = Modifier.testTag("ctx_rename"),
        )
        DropdownMenuItem(
          text = { Text(stringResource(R.string.action_update_url)) },
          leadingIcon = { Icon(Icons.Filled.Link, contentDescription = null) },
          onClick = {
            onShowContextMenuChange(false)
            actions.onUpdateUrl()
          },
          modifier = Modifier.testTag("ctx_update_url"),
        )
        DropdownMenuItem(
          text = { Text(stringResource(R.string.action_details)) },
          leadingIcon = { Icon(Icons.Filled.Info, contentDescription = null) },
          onClick = {
            onShowContextMenuChange(false)
            actions.onDetails()
          },
          modifier = Modifier.testTag("ctx_details"),
        )
        HorizontalDivider()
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
            onShowContextMenuChange(false)
            actions.onDelete()
          },
          modifier = Modifier.testTag("ctx_delete"),
        )
      }
    }
  }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun DownloadCardProgressSection(task: DownloadTaskDto) {
  val statusLabel =
    remember(task.status, task.isMuxing) {
      if (task.isMuxing) "Merging" else Formatters.formatStatusLabel(task.status)
    }
  val mergingLabel = stringResource(R.string.status_merging_tracks)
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
      task.isMuxing,
      task.speedBps,
      task.etaSeconds,
      task.downloadedBytes,
      task.totalBytes,
      task.durationSecs,
      statusLabel,
      mergingLabel,
    ) {
      when {
        task.isMuxing -> mergingLabel
        task.isActive -> {
          val pct = (task.progressFraction * 100f).roundToInt()
          val etaSecs =
            task.etaSeconds?.takeIf { it > 0L }
              ?: if (task.speedBps > 0L && task.totalBytes > task.downloadedBytes) {
                (task.totalBytes - task.downloadedBytes) / task.speedBps
              } else {
                null
              }
          buildString {
            append(Formatters.formatSpeed(task.speedBps))
            append(" • ")
            append(pct)
            append("%")
            if (etaSecs != null && etaSecs in 1L..86_400L) {
              append(" • ")
              append(Formatters.formatDuration(etaSecs))
            }
          }
        }
        task.isCompleted -> Formatters.formatDuration(task.durationSecs)
        task.isFailed -> statusLabel
        else -> "${(task.progressFraction * 100f).roundToInt()}%"
      }
    }

  TaskProgressIndicatorLeaf(
    taskId = task.id,
    isMuxing = task.isMuxing,
    isActive = task.isActive,
    isCompleted = task.isCompleted,
    isFailed = task.isFailed,
    hasTotalBytes = task.totalBytes > 0L,
    targetProgress = if (task.isCompleted) 1f else task.progressFraction.coerceIn(0f, 1f),
  )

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

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun TaskProgressIndicatorLeaf(
  taskId: String,
  isMuxing: Boolean,
  isActive: Boolean,
  isCompleted: Boolean,
  isFailed: Boolean,
  hasTotalBytes: Boolean,
  targetProgress: Float,
) {
  val animatedProgress by
    animateFloatAsState(
      targetValue = targetProgress,
      animationSpec = spring(stiffness = Spring.StiffnessMediumLow),
      label = "download_task_progress_$taskId",
    )

  if (isMuxing) {
    LinearProgressIndicator(
      modifier = Modifier.fillMaxWidth().testTag("task_progress_$taskId"),
    )
  } else if (isActive) {
    if (hasTotalBytes) {
      LinearProgressIndicator(
        progress = { animatedProgress },
        modifier = Modifier.fillMaxWidth().testTag("task_progress_$taskId"),
      )
    } else {
      LinearProgressIndicator(
        modifier = Modifier.fillMaxWidth().testTag("task_progress_$taskId"),
      )
    }
  } else {
    LinearProgressIndicator(
      progress = { animatedProgress },
      modifier = Modifier.fillMaxWidth(),
      color =
        when {
          isFailed -> MaterialTheme.colorScheme.error
          isCompleted -> MaterialTheme.colorScheme.tertiary
          else -> MaterialTheme.colorScheme.outline
        },
    )
  }
}

@Composable
private fun DownloadCardErrorBanner(
  taskId: String,
  errorMessage: String?,
  onRetry: () -> Unit,
) {
  Surface(
    shape = MaterialTheme.shapes.small,
    color = MaterialTheme.colorScheme.errorContainer,
    modifier = Modifier.fillMaxWidth().testTag("task_error_banner_$taskId"),
  ) {
    Row(
      modifier =
        Modifier.fillMaxWidth().padding(start = 10.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
      verticalAlignment = Alignment.CenterVertically,
      horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
      Icon(
        imageVector = Icons.Filled.ErrorOutline,
        contentDescription = null,
        tint = MaterialTheme.colorScheme.onErrorContainer,
        modifier = Modifier.size(18.dp),
      )
      Text(
        text =
          errorMessage?.trim()?.takeIf { it.isNotEmpty() }
            ?: stringResource(R.string.error_download_failed_generic),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onErrorContainer,
        maxLines = 2,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.weight(1f),
      )
      TextButton(
        onClick = onRetry,
        colors =
          ButtonDefaults.textButtonColors(
            contentColor = MaterialTheme.colorScheme.onErrorContainer
          ),
        modifier = Modifier.heightIn(min = 48.dp).testTag("task_retry_button_$taskId"),
      ) {
        Text(
          text = stringResource(R.string.action_retry),
          style = MaterialTheme.typography.labelLarge,
          fontWeight = FontWeight.SemiBold,
          maxLines = 1,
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

@OptIn(
  ExperimentalMaterial3ExpressiveApi::class,
  ExperimentalLayoutApi::class,
)
@Composable
fun AddDownloadBottomSheet(
  probeState: UrlProbeUiState,
  defaultConnections: Int,
  savePath: String,
  onProbeUrl: (url: String, immediate: Boolean) -> Unit,
  onClearProbe: () -> Unit,
  onDismiss: () -> Unit,
  onConfirmDirect: (
    url: String,
    fileName: String?,
    originalExt: String?,
    maxConnections: Int,
    expectedChecksum: String?,
    mimeType: String?,
    knownTotalBytes: Long?,
    knownSupportsRange: Boolean?,
  ) -> Unit,
  onConfirmMedia: (
    format: MediaStreamFormatDto,
    fileName: String,
    originalExt: String?,
    maxConnections: Int,
    videoId: String?,
  ) -> Unit,
  initialClipboardUrl: String? = null,
  sniffedAssets: List<LocalSniffedAssetUi> = emptyList(),
  onReadClipboardAsync: (suspend () -> String?)? = null,
  onProbeUrlWithHeaders: ((url: String, headers: Map<String, String>, immediate: Boolean) -> Unit)? = null,
) {
  val coroutineScope = rememberCoroutineScope()

  // Seed URL synchronously from RAM cache (<0.1ms) — ZERO Binder IPC on FAB tap or Frame 0!
  var url by remember(initialClipboardUrl) { mutableStateOf(initialClipboardUrl.orEmpty()) }
  var pendingDeferredProbe by remember(initialClipboardUrl) {
    mutableStateOf(!initialClipboardUrl.isNullOrBlank())
  }
  var baseName by remember { mutableStateOf("") }
  var lockedExt by remember { mutableStateOf("") }
  var userEditedName by remember { mutableStateOf(false) }
  var selectedFormatIndex by remember { mutableStateOf(0) }
  var checksum by remember { mutableStateOf("") }
  var checksumExpanded by remember { mutableStateOf(false) }
  var sheetVisible by remember { mutableStateOf(false) }
  var isDismissing by remember { mutableStateOf(false) }

  val connectionsSliderState =
    remember(defaultConnections) {
      SliderState(
        defaultConnections.coerceIn(1, 32).toFloat(),
        30,
        1f..32f,
      )
    }

  val dismissWithAnimation: () -> Unit = {
    if (!isDismissing) {
      isDismissing = true
      sheetVisible = false
      onClearProbe()
      coroutineScope.launch {
        delay(175L)
        onDismiss()
      }
    }
  }

  BackHandler(enabled = !isDismissing, onBack = dismissWithAnimation)

  // Start the in-window slide-up on Frame 0 and defer the Rust network probe past the animation.
  LaunchedEffect(Unit) {
    sheetVisible = true
    val clipUrl = initialClipboardUrl?.trim()?.takeIf { it.isNotEmpty() }
    if (clipUrl != null) {
      withFrameNanos { }
      delay(160L)
      if (!isDismissing && url.trim() == clipUrl) {
        pendingDeferredProbe = false
        onProbeUrl(clipUrl, true)
      }
    }
  }

  val probeResult = probeState.result
  val mediaFormats =
    remember(probeResult) {
      if (probeResult != null && probeResult.isMediaPage && probeResult.formats.isNotEmpty()) {
        probeResult.formats
      } else {
        emptyList()
      }
    }
  val selectedFormat = mediaFormats.getOrNull(selectedFormatIndex) ?: mediaFormats.firstOrNull()

  // Populate extension-locked baseName & lockedExt whenever Rust probe completes
  LaunchedEffect(probeResult) {
    val res = probeResult ?: return@LaunchedEffect
    if (!res.ok) return@LaunchedEffect
    pendingDeferredProbe = false
    selectedFormatIndex = 0
    val probedExt =
      when {
        res.isMediaPage && res.formats.isNotEmpty() ->
          Formatters.resolveFormatDotExtension(res.formats.first())
        else ->
          Formatters.normalizeDotExtension(res.extension)
            ?: Formatters.normalizeDotExtension(
              Formatters.splitFilenameAndExtension(res.filename).second
            )
            ?: Formatters.normalizeDotExtension(
              Formatters.splitFilenameAndExtension(
                res.resolvedUrl.substringBefore('?').substringBefore('#')
              ).second
            )
            ?: ""
      }
    val probedBase =
      when {
        res.baseName.isNotBlank() -> res.baseName.trim()
        res.filename.isNotBlank() -> Formatters.splitFilenameAndExtension(res.filename).first
        res.title.isNotBlank() -> res.title.trim()
        else -> ""
      }
    lockedExt = probedExt
    if (!userEditedName && probedBase.isNotEmpty()) {
      val initialQualityTag =
        if (res.isMediaPage && res.formats.isNotEmpty()) {
          Formatters.buildQualityFilenameTag(res.formats.first())
        } else {
          ""
        }
      baseName =
        if (initialQualityTag.isNotEmpty() && !probedBase.endsWith("_$initialQualityTag", ignoreCase = true)) {
          "${probedBase}_$initialQualityTag"
        } else {
          probedBase
        }
    }
  }

  // Keep lockedExt and quality suffix automatically synchronized when switching selected media quality
  LaunchedEffect(selectedFormat) {
    val fmt = selectedFormat ?: return@LaunchedEffect
    lockedExt = Formatters.resolveFormatDotExtension(fmt)
    if (!userEditedName) {
      val res = probeResult
      val rawBase =
        if (res != null) {
          when {
            res.baseName.isNotBlank() -> res.baseName.trim()
            res.filename.isNotBlank() -> Formatters.splitFilenameAndExtension(res.filename).first
            res.title.isNotBlank() -> res.title.trim()
            else -> ""
          }
        } else {
          ""
        }
      if (rawBase.isNotEmpty()) {
        val qualityTag = Formatters.buildQualityFilenameTag(fmt)
        baseName =
          if (qualityTag.isNotEmpty() && !rawBase.endsWith("_$qualityTag", ignoreCase = true)) {
            "${rawBase}_$qualityTag"
          } else {
            rawBase
          }
      }
    }
  }

  // Pure in-window animated overlay — zero Android Dialog window creation, zero blur, zero shader miss!
  Box(
    modifier =
      Modifier.fillMaxSize()
        .testTag("add_download_bottom_sheet"),
    contentAlignment = Alignment.BottomCenter,
  ) {
    AnimatedVisibility(
      visible = sheetVisible,
      enter = fadeIn(animationSpec = tween(160, easing = FastOutSlowInEasing)),
      exit = fadeOut(animationSpec = tween(150, easing = FastOutSlowInEasing)),
    ) {
      Box(
        modifier =
          Modifier.fillMaxSize()
            .background(Color.Black.copy(alpha = 0.44f))
            .clickable(
              interactionSource = remember { MutableInteractionSource() },
              indication = null,
              onClick = dismissWithAnimation,
            ),
      )
    }

    AnimatedVisibility(
      visible = sheetVisible,
      enter =
        slideInVertically(
          animationSpec = tween(180, easing = FastOutSlowInEasing),
          initialOffsetY = { it / 2 },
        ) + fadeIn(animationSpec = tween(140, easing = FastOutSlowInEasing)),
      exit =
        slideOutVertically(
          animationSpec = tween(160, easing = FastOutSlowInEasing),
          targetOffsetY = { it },
        ) + fadeOut(animationSpec = tween(130, easing = FastOutSlowInEasing)),
    ) {
      Surface(
        shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        tonalElevation = 0.dp,
        shadowElevation = 0.dp,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        modifier =
          Modifier.fillMaxWidth()
            .widthIn(max = 640.dp)
            .statusBarsPadding()
            .imePadding()
            .navigationBarsPadding(),
      ) {
        Column(
          modifier =
            Modifier.fillMaxWidth()
              .verticalScroll(rememberScrollState())
              .padding(start = 16.dp, end = 16.dp, top = 10.dp, bottom = 22.dp),
          verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
          // Lightweight drag handle visual (no blur/shadow)
          Box(
            modifier =
              Modifier.align(Alignment.CenterHorizontally)
                .width(36.dp)
                .height(4.dp)
                .clip(RoundedCornerShape(2.dp))
                .background(MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.35f)),
          )

          Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
          ) {
            Text(
              text = stringResource(R.string.sheet_download_link_title),
              style = MaterialTheme.typography.titleLarge,
              fontWeight = FontWeight.Bold,
            )
            IconButton(
              onClick = dismissWithAnimation,
              modifier = Modifier.testTag("add_download_close_button"),
            ) {
              Icon(
                imageVector = Icons.Filled.Close,
                contentDescription = stringResource(R.string.action_close),
              )
            }
          }

          // 1. URL Input Leaf Composable (Paste reads clipboard off main thread!)
          AddDownloadUrlField(
            url = url,
            onUrlChange = { next, isPaste ->
              url = next
              userEditedName = false
              pendingDeferredProbe = false
              onProbeUrl(next, isPaste)
            },
            onClear = {
              url = ""
              baseName = ""
              lockedExt = ""
              userEditedName = false
              pendingDeferredProbe = false
              onClearProbe()
            },
            onPasteClick = {
              val reader = onReadClipboardAsync ?: return@AddDownloadUrlField
              coroutineScope.launch {
                val pasted = reader()?.trim()
                if (!pasted.isNullOrBlank()) {
                  url = pasted
                  userEditedName = false
                  pendingDeferredProbe = false
                  onProbeUrl(pasted, true)
                }
              }
            },
          )

          // 2. Instant Local Browser Sniffed Assets (available immediately on Frame 0)
          if (sniffedAssets.isNotEmpty()) {
            AddDownloadSniffedAssetsSection(
              assets = sniffedAssets,
              selectedUrl = url,
              onSelectAsset = { asset ->
                url = asset.url
                userEditedName = false
                pendingDeferredProbe = false
                if (onProbeUrlWithHeaders != null && asset.headers.isNotEmpty()) {
                  onProbeUrlWithHeaders(asset.url, asset.headers, true)
                } else {
                  onProbeUrl(asset.url, true)
                }
              },
            )
          }

          // 3. Lightweight "Inspecting link..." chip during open animation OR active probe progress
          AddDownloadProbeStatusSection(
            url = url,
            pendingDeferredProbe = pendingDeferredProbe,
            isLoading = probeState.isLoading,
            probeResult = probeResult,
            selectedFormat = selectedFormat,
            lockedExt = lockedExt,
            onDownloadDirectly = {
              val conns = connectionsSliderState.value.roundToInt()
              val origExt = lockedExt.trimStart('.').takeIf { it.isNotEmpty() }
              val combinedName =
                if (baseName.isNotBlank()) {
                  Formatters.combineFilenameWithLockedExtension(baseName, lockedExt)
                } else {
                  null
                }
              onConfirmDirect(
                url.trim(),
                combinedName,
                origExt,
                conns,
                checksum.ifBlank { null },
                null,
                null,
                null,
              )
            },
          )

          // 4. Extension-Locked Editable Filename Box
          OutlinedTextField(
            value = baseName,
            onValueChange = { next ->
              userEditedName = true
              baseName = next
            },
            label = {
              Text(
                stringResource(
                  if (lockedExt.isNotEmpty()) R.string.field_filename_label
                  else R.string.field_filename_optional
                )
              )
            },
            singleLine = true,
            trailingIcon =
              if (lockedExt.isNotEmpty()) {
                {
                  Surface(
                    shape = MaterialTheme.shapes.extraSmall,
                    color = MaterialTheme.colorScheme.tertiaryContainer,
                    modifier =
                      Modifier.padding(end = 8.dp).testTag("add_download_locked_ext_pill"),
                  ) {
                    Text(
                      text = lockedExt,
                      style = MaterialTheme.typography.labelMedium,
                      fontFamily = FontFamily.Monospace,
                      fontWeight = FontWeight.Bold,
                      color = MaterialTheme.colorScheme.onTertiaryContainer,
                      modifier = Modifier.padding(horizontal = 7.dp, vertical = 3.dp),
                    )
                  }
                }
              } else {
                null
              },
            supportingText =
              if (lockedExt.isNotEmpty()) {
                { Text(stringResource(R.string.label_locked_extension)) }
              } else {
                null
              },
            modifier = Modifier.fillMaxWidth().testTag("add_download_filename_input"),
          )

          // 5. Scrollable ALL-Qualities Selector when URL is a YouTube / Media page
          if (mediaFormats.isNotEmpty()) {
            AddDownloadQualityList(
              mediaFormats = mediaFormats,
              selectedFormatIndex = selectedFormatIndex,
              onSelectIndex = { selectedFormatIndex = it },
            )
          }

          // 6. Save Path Summary Row
          Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.Folder,
              contentDescription = null,
              tint = MaterialTheme.colorScheme.onSurfaceVariant,
              modifier = Modifier.size(16.dp),
            )
            Text(
              text = "${stringResource(R.string.label_save_path)}: $savePath",
              style = MaterialTheme.typography.labelSmall,
              color = MaterialTheme.colorScheme.onSurfaceVariant,
              maxLines = 1,
              overflow = TextOverflow.Ellipsis,
            )
          }

          // 7. Collapsible Expected Checksum (Optional) leaf section
          if (mediaFormats.isEmpty()) {
            AddDownloadChecksumSection(
              checksum = checksum,
              expanded = checksumExpanded,
              onToggleExpanded = { checksumExpanded = !checksumExpanded },
              onChecksumChange = { checksum = it },
            )
          }

          // 8. Connections Slider (1..32)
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

          // 9. Primary Download CTA
          Button(
            onClick = {
              val conns = connectionsSliderState.value.roundToInt()
              val origExt = lockedExt.trimStart('.').takeIf { it.isNotEmpty() }
              if (selectedFormat != null) {
                val combinedName =
                  Formatters.combineFilenameWithLockedExtension(
                    baseName.ifBlank { probeResult?.baseName ?: probeResult?.title ?: "media" },
                    lockedExt,
                  )
                val ytId = BrowserTabManager.extractYouTubeVideoId(url)
                onConfirmMedia(selectedFormat, combinedName, origExt, conns, ytId)
              } else {
                val targetUrl = probeResult?.resolvedUrl?.takeIf { it.isNotBlank() } ?: url
                val combinedName =
                  if (baseName.isNotBlank()) {
                    Formatters.combineFilenameWithLockedExtension(baseName, lockedExt)
                  } else {
                    probeResult?.filename?.takeIf { it.isNotBlank() }
                  }
                val okProbe = probeResult?.takeIf { it.ok }
                onConfirmDirect(
                  targetUrl,
                  combinedName,
                  origExt,
                  conns,
                  checksum.ifBlank { null },
                  okProbe?.mimeType?.takeIf { it.isNotBlank() },
                  okProbe?.totalBytes?.takeIf { it > 0L },
                  okProbe?.supportsRange,
                )
              }
            },
            enabled = url.isNotBlank() && !probeState.isLoading,
            modifier =
              Modifier.fillMaxWidth()
                .heightIn(min = 48.dp)
                .testTag("add_download_confirm_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Download,
              contentDescription = null,
              modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(stringResource(R.string.action_download))
          }
        }
      }
    }
  }
}

@Composable
private fun AddDownloadUrlField(
  url: String,
  onUrlChange: (next: String, isPaste: Boolean) -> Unit,
  onClear: () -> Unit,
  onPasteClick: () -> Unit,
) {
  OutlinedTextField(
    value = url,
    onValueChange = { next ->
      val isPaste = kotlin.math.abs(next.length - url.length) >= 6
      onUrlChange(next, isPaste)
    },
    label = { Text(stringResource(R.string.field_url_label)) },
    placeholder = { Text(stringResource(R.string.field_url_placeholder)) },
    singleLine = false,
    maxLines = 3,
    trailingIcon = {
      Row(verticalAlignment = Alignment.CenterVertically) {
        if (url.isNotEmpty()) {
          IconButton(
            onClick = onClear,
            modifier = Modifier.testTag("add_download_clear_url_button"),
          ) {
            Icon(
              imageVector = Icons.Filled.Close,
              contentDescription = stringResource(R.string.action_clear),
            )
          }
        }
        IconButton(
          onClick = onPasteClick,
          modifier = Modifier.testTag("add_download_paste_button"),
        ) {
          Icon(
            imageVector = Icons.Filled.ContentPaste,
            contentDescription = stringResource(R.string.action_paste),
          )
        }
      }
    },
    modifier = Modifier.fillMaxWidth().testTag("add_download_url_input"),
  )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun AddDownloadSniffedAssetsSection(
  assets: List<LocalSniffedAssetUi>,
  selectedUrl: String,
  onSelectAsset: (LocalSniffedAssetUi) -> Unit,
) {
  Column(
    modifier = Modifier.fillMaxWidth().testTag("add_download_sniffed_assets"),
    verticalArrangement = Arrangement.spacedBy(6.dp),
  ) {
    Text(
      text = stringResource(R.string.label_browser_sniffed_assets, assets.size),
      style = MaterialTheme.typography.labelMedium,
      fontWeight = FontWeight.SemiBold,
      color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    FlowRow(
      horizontalArrangement = Arrangement.spacedBy(6.dp),
      verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
      assets.forEachIndexed { idx, asset ->
        val isSelected = selectedUrl == asset.url
        Surface(
          shape = MaterialTheme.shapes.small,
          color =
            if (isSelected) MaterialTheme.colorScheme.primaryContainer
            else MaterialTheme.colorScheme.surfaceContainerHigh,
          border =
            if (isSelected) BorderStroke(1.dp, MaterialTheme.colorScheme.primary) else null,
          modifier =
            Modifier.heightIn(min = 48.dp)
              .clip(MaterialTheme.shapes.small)
              .clickable { onSelectAsset(asset) }
              .testTag("add_download_sniffed_chip_$idx"),
        ) {
          Row(
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
          ) {
            Icon(
              imageVector = Icons.Filled.Link,
              contentDescription = null,
              modifier = Modifier.size(16.dp),
              tint =
                if (isSelected) MaterialTheme.colorScheme.onPrimaryContainer
                else MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(
              text = asset.label,
              style = MaterialTheme.typography.labelSmall,
              maxLines = 1,
              overflow = TextOverflow.Ellipsis,
              color =
                if (isSelected) MaterialTheme.colorScheme.onPrimaryContainer
                else MaterialTheme.colorScheme.onSurfaceVariant,
              modifier = Modifier.widthIn(max = 220.dp),
            )
          }
        }
      }
    }
  }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class, ExperimentalLayoutApi::class)
@Composable
private fun AddDownloadProbeStatusSection(
  url: String,
  pendingDeferredProbe: Boolean,
  isLoading: Boolean,
  probeResult: com.oneforall.oneforall.nativebridge.UrlProbeResultDto?,
  selectedFormat: MediaStreamFormatDto?,
  lockedExt: String,
  onDownloadDirectly: () -> Unit,
) {
  if (pendingDeferredProbe && !isLoading && url.isNotBlank()) {
    Surface(
      shape = MaterialTheme.shapes.small,
      color = MaterialTheme.colorScheme.surfaceContainerHigh,
      modifier = Modifier.testTag("add_download_inspecting_chip"),
    ) {
      Row(
        modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
      ) {
        CircularProgressIndicator(
          modifier = Modifier.size(14.dp),
          strokeWidth = 2.dp,
        )
        Text(
          text = stringResource(R.string.probe_inspecting_link),
          style = MaterialTheme.typography.labelSmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }
    }
  }

  AnimatedVisibility(visible = isLoading) {
    Column(
      modifier = Modifier.fillMaxWidth().testTag("add_download_probe_loading"),
      verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
      LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
      Text(
        text = stringResource(R.string.probe_fetching_info),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
      )
    }
  }

  if (!isLoading && probeResult != null && !probeResult.ok && url.isNotBlank()) {
    Surface(
      shape = MaterialTheme.shapes.small,
      color = MaterialTheme.colorScheme.surfaceContainerHigh,
      modifier = Modifier.fillMaxWidth(),
    ) {
      Column(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
      ) {
        Text(
          text =
            probeResult.error?.takeIf { it.isNotBlank() }
              ?: stringResource(R.string.probe_failed_manual_hint),
          style = MaterialTheme.typography.bodySmall,
          color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Button(
          onClick = onDownloadDirectly,
          modifier =
            Modifier.fillMaxWidth()
              .heightIn(min = 48.dp)
              .testTag("add_download_directly_button"),
        ) {
          Icon(
            imageVector = Icons.Filled.Download,
            contentDescription = null,
            modifier = Modifier.size(18.dp),
          )
          Spacer(modifier = Modifier.width(8.dp))
          Text(stringResource(R.string.action_download_directly))
        }
      }
    }
  }

  if (!isLoading && probeResult != null && probeResult.ok) {
    val displayBytes =
      when {
        selectedFormat != null -> {
          val vidBytes = selectedFormat.contentLengthBytes.takeIf { it > 0L } ?: selectedFormat.totalBytes
          val audBytes = selectedFormat.pairedAudioBytes
          if (selectedFormat.hasVideo && vidBytes > 0L && audBytes > 0L && selectedFormat.contentLengthBytes > 0L) {
            vidBytes + audBytes
          } else {
            vidBytes
          }
        }
        else -> probeResult.totalBytes
      }
    val formatChipLabel =
      Formatters.resolveDownloadFormatChip(
        selectedFormat = selectedFormat,
        lockedExt = lockedExt,
        probeExtension = probeResult.extension,
        probeFilename = probeResult.filename,
        probeMimeType = probeResult.mimeType,
      )

    FlowRow(
      horizontalArrangement = Arrangement.spacedBy(6.dp),
      verticalArrangement = Arrangement.spacedBy(6.dp),
      modifier = Modifier.fillMaxWidth().testTag("add_download_probe_meta_chips"),
    ) {
      if (!formatChipLabel.isNullOrBlank()) {
        Surface(
          shape = MaterialTheme.shapes.extraSmall,
          color = MaterialTheme.colorScheme.tertiaryContainer,
          modifier = Modifier.testTag("add_download_format_chip"),
        ) {
          Text(
            text = formatChipLabel,
            style = MaterialTheme.typography.labelSmall,
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.Bold,
            color = MaterialTheme.colorScheme.onTertiaryContainer,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
          )
        }
      }
      if (displayBytes > 0L) {
        Surface(
          shape = MaterialTheme.shapes.extraSmall,
          color = MaterialTheme.colorScheme.secondaryContainer,
          modifier = Modifier.testTag("add_download_size_chip"),
        ) {
          Text(
            text = Formatters.formatBytes(displayBytes),
            style = MaterialTheme.typography.labelSmall,
            fontWeight = FontWeight.SemiBold,
            color = MaterialTheme.colorScheme.onSecondaryContainer,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
          )
        }
      }
      if (probeResult.supportsRange) {
        Surface(
          shape = MaterialTheme.shapes.extraSmall,
          color = MaterialTheme.colorScheme.primaryContainer,
        ) {
          Text(
            text = stringResource(R.string.badge_range_supported),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onPrimaryContainer,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
          )
        }
      }
    }
  }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun AddDownloadQualityList(
  mediaFormats: List<MediaStreamFormatDto>,
  selectedFormatIndex: Int,
  onSelectIndex: (Int) -> Unit,
) {
  Column(
    modifier = Modifier.fillMaxWidth(),
    verticalArrangement = Arrangement.spacedBy(6.dp),
  ) {
    Text(
      text = stringResource(R.string.label_select_quality, mediaFormats.size),
      style = MaterialTheme.typography.labelLarge,
      fontWeight = FontWeight.SemiBold,
    )
    val indexedFormats = remember(mediaFormats) { mediaFormats.withIndex().toList() }
    LazyColumn(
      modifier =
        Modifier.fillMaxWidth()
          .heightIn(max = 260.dp)
          .testTag("add_download_quality_list"),
      verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
      items(
        items = indexedFormats,
        key = { (idx, fmt) ->
          "probe_fmt_${idx}_${fmt.videoFormatId.orEmpty()}_${fmt.itag}_${fmt.qualityLabel}_${fmt.container}_${fmt.codec.orEmpty()}"
        },
        contentType = { (_, fmt) ->
          if (!fmt.hasVideo && fmt.hasAudio) "audio_fmt" else "video_fmt"
        },
      ) { (idx, fmt) ->
        val isSelected = idx == selectedFormatIndex
        val isAudioOnly = !fmt.hasVideo && fmt.hasAudio
        val totalBytes =
          when {
            !isAudioOnly && fmt.pairedAudioBytes > 0L && fmt.contentLengthBytes > 0L ->
              fmt.contentLengthBytes + fmt.pairedAudioBytes
            fmt.totalBytes > 0L -> fmt.totalBytes
            else -> fmt.contentLengthBytes
          }
        val sizeLabel =
          when {
            totalBytes > 0L -> Formatters.formatMegabytesOrGigabytes(totalBytes)
            fmt.sizeMb > 0.0 -> String.format(Locale.US, "%.2f MB", fmt.sizeMb)
            else -> "Stream"
          }
        val dotExt = Formatters.resolveFormatDotExtension(fmt)
        val codecChip = Formatters.formatCodecDisplayBadge(fmt.codec, isAudioOnly)
        val extraInfo =
          buildList {
            if (!isAudioOnly && fmt.fps != null && fmt.fps > 30 && !fmt.qualityLabel.contains("${fmt.fps}")) {
              add("${fmt.fps}fps")
            }
            if (isAudioOnly && fmt.bitrateBps > 0L) add("${fmt.bitrateBps / 1000L} kbps")
          }.joinToString(" • ")

        Surface(
          shape = MaterialTheme.shapes.small,
          color =
            if (isSelected) MaterialTheme.colorScheme.primaryContainer
            else MaterialTheme.colorScheme.surfaceContainerLow,
          border =
            if (isSelected) BorderStroke(1.dp, MaterialTheme.colorScheme.primary) else null,
          modifier =
            Modifier.fillMaxWidth()
              .clickable { onSelectIndex(idx) }
              .testTag("probe_quality_item_$idx"),
        ) {
          Row(
            modifier =
              Modifier.fillMaxWidth()
                .heightIn(min = 50.dp)
                .padding(horizontal = 10.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
          ) {
            RadioButton(
              selected = isSelected,
              onClick = { onSelectIndex(idx) },
            )
            Icon(
              imageVector = if (isAudioOnly) Icons.Filled.Audiotrack else Icons.Filled.Movie,
              contentDescription = null,
              tint =
                if (isAudioOnly) MaterialTheme.colorScheme.secondary
                else MaterialTheme.colorScheme.primary,
              modifier = Modifier.size(18.dp),
            )
            Column(
              modifier = Modifier.weight(1f),
              verticalArrangement = Arrangement.spacedBy(3.dp),
            ) {
              Text(
                text = fmt.qualityLabel.ifBlank { if (isAudioOnly) "Audio" else "Video" },
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
              )
              FlowRow(
                horizontalArrangement = Arrangement.spacedBy(5.dp),
                verticalArrangement = Arrangement.spacedBy(3.dp),
              ) {
                Surface(
                  shape = MaterialTheme.shapes.extraSmall,
                  color = MaterialTheme.colorScheme.tertiaryContainer,
                ) {
                  Text(
                    text = dotExt,
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    color = MaterialTheme.colorScheme.onTertiaryContainer,
                    modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
                  )
                }
                if (codecChip != null) {
                  Surface(
                    shape = MaterialTheme.shapes.extraSmall,
                    color = MaterialTheme.colorScheme.secondaryContainer,
                  ) {
                    Text(
                      text = codecChip,
                      style = MaterialTheme.typography.labelSmall,
                      fontWeight = FontWeight.SemiBold,
                      color = MaterialTheme.colorScheme.onSecondaryContainer,
                      modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
                    )
                  }
                }
                if (extraInfo.isNotEmpty()) {
                  Text(
                    text = extraInfo,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(top = 1.dp),
                  )
                }
              }
            }
            Text(
              text = sizeLabel,
              style = MaterialTheme.typography.labelMedium,
              fontWeight = FontWeight.SemiBold,
              color = MaterialTheme.colorScheme.primary,
            )
          }
        }
      }
    }
  }
}

@Composable
private fun AddDownloadChecksumSection(
  checksum: String,
  expanded: Boolean,
  onToggleExpanded: () -> Unit,
  onChecksumChange: (String) -> Unit,
) {
  val detectedHint = remember(checksum) { Formatters.hintChecksumFormatLabel(checksum) }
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
            .clickable(onClick = onToggleExpanded)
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
          imageVector = if (expanded) Icons.Filled.ExpandLess else Icons.Filled.ExpandMore,
          contentDescription = null,
          tint = MaterialTheme.colorScheme.onSurfaceVariant,
        )
      }

      AnimatedVisibility(visible = expanded) {
        Column(
          modifier =
            Modifier.fillMaxWidth().padding(start = 10.dp, end = 10.dp, bottom = 10.dp),
          verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
          OutlinedTextField(
            value = checksum,
            onValueChange = onChecksumChange,
            placeholder = { Text(stringResource(R.string.field_checksum_placeholder)) },
            textStyle =
              MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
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
}

@Composable
private fun RenameTaskDialog(
  task: DownloadTaskDto,
  onDismiss: () -> Unit,
  onConfirm: (newBaseName: String, lockedExt: String) -> Unit,
) {
  val (initialBase, lockedExt) =
    remember(task.id, task.name) { Formatters.splitFilenameAndExtension(task.name) }
  var baseName by remember(task.id, task.name) { mutableStateOf(initialBase) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(stringResource(R.string.dialog_rename_title)) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
          value = baseName,
          onValueChange = { baseName = it },
          label = { Text(stringResource(R.string.field_filename_label)) },
          singleLine = true,
          trailingIcon =
            if (lockedExt.isNotEmpty()) {
              {
                Surface(
                  shape = MaterialTheme.shapes.extraSmall,
                  color = MaterialTheme.colorScheme.tertiaryContainer,
                  modifier = Modifier.padding(end = 8.dp).testTag("rename_locked_ext_pill"),
                ) {
                  Text(
                    text = lockedExt,
                    style = MaterialTheme.typography.labelMedium,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    color = MaterialTheme.colorScheme.onTertiaryContainer,
                    modifier = Modifier.padding(horizontal = 7.dp, vertical = 3.dp),
                  )
                }
              }
            } else {
              null
            },
          supportingText =
            if (lockedExt.isNotEmpty()) {
              { Text(stringResource(R.string.label_locked_extension)) }
            } else {
              null
            },
          modifier = Modifier.fillMaxWidth().testTag("rename_task_input"),
        )
      }
    },
    confirmButton = {
      Button(
        onClick = { onConfirm(baseName, lockedExt) },
        enabled = baseName.isNotBlank(),
        modifier = Modifier.testTag("rename_task_confirm_button"),
      ) {
        Text(stringResource(R.string.action_save))
      }
    },
    dismissButton = {
      TextButton(
        onClick = onDismiss,
        modifier = Modifier.testTag("rename_task_cancel_button"),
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
